//! Il nucleo: sonda del video, piano del comando ffmpeg ed esecuzione con avanzamento.
//! Nessuna dipendenza dall'interfaccia: lo userà sia la riga di comando sia la finestra GTK.

use crate::encoder::{Codec, DefEncoder, Famiglia};
use crate::i18n::{num, t, tf};
use crate::ffmpeg::InfoFfmpeg;
use crate::rileva::{Prova, Rilevamento};
use crate::tempo::{self, Taglio};
use std::collections::VecDeque;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::SystemTime;

// ------------------------------------------------------------------ sonda

#[derive(Debug, Clone)]
pub struct InfoVideo {
    pub percorso: PathBuf,
    /// Dimensioni come appaiono a schermo (rotazione dei telefoni già applicata)
    pub larghezza: u32,
    pub altezza: u32,
    pub durata: f64,
    pub fps: f64,
    pub dimensione: u64,
    pub tracce_audio: Vec<Traccia>,
    pub sottotitoli: Vec<Traccia>,
    /// Video HDR (HDR10 o HLG), di solito a 10 bit
    pub hdr: bool,
    /// Data di ripresa scritta nel file, come la dà ffprobe
    pub ripreso: Option<String>,
    /// Data di modifica del file
    pub modificato: Option<SystemTime>,
}

/// Una traccia audio o di sottotitoli. `indice` conta solo le tracce dello stesso tipo
/// (0 = prima traccia audio), come in `-map 0:a:0`.
#[derive(Debug, Clone, PartialEq)]
pub struct Traccia {
    pub indice: usize,
    pub codec: String,
    /// Codice di tre lettere come lo scrive il file (ita, eng…); None se manca o è «und»
    pub lingua: Option<String>,
    pub titolo: Option<String>,
    pub canali: Option<u32>,
    pub predefinita: bool,
    pub forzata: bool,
}

impl Traccia {
    /// «ita · AAC 5.1 · Commento» (per i menu e il log).
    pub fn descrizione(&self) -> String {
        let mut parti = vec![self.lingua.clone().unwrap_or_else(|| "?".into())];
        let mut codec = nome_codec(&self.codec);
        match self.canali {
            Some(1) => codec += " mono",
            Some(2) => codec += " stereo",
            Some(6) => codec += " 5.1",
            Some(8) => codec += " 7.1",
            Some(n) if n > 0 => codec += &format!(" {n}ch"),
            _ => {}
        }
        parti.push(codec);
        if let Some(t) = &self.titolo {
            parti.push(t.clone());
        }
        parti.join(" · ")
    }

    /// Sottotitoli a immagine (Blu-ray, DVD, DVB): in un MP4 non entrano.
    pub fn a_immagine(&self) -> bool {
        !matches!(self.codec.as_str(), "subrip" | "srt" | "ass" | "ssa" | "mov_text" | "webvtt" | "text")
    }
}

fn nome_codec(c: &str) -> String {
    match c {
        "hdmv_pgs_subtitle" => "PGS".into(),
        "dvd_subtitle" => "VobSub".into(),
        "dvb_subtitle" => "DVB".into(),
        "subrip" => "SRT".into(),
        "mov_text" => "mov_text".into(),
        "truehd" => "TrueHD".into(),
        "pcm_s16le" | "pcm_s24le" | "pcm_s32le" => "PCM".into(),
        altro => altro.to_uppercase(),
    }
}

/// Codici di lingua: «it» e «ita» sono la stessa cosa, come «fre» e «fra», «ger» e «deu».
fn lingua_normale(l: &str) -> String {
    let l = l.trim().to_lowercase();
    match l.as_str() {
        "it" | "ita" | "italiano" | "italian" => "ita",
        "en" | "eng" | "inglese" | "english" => "eng",
        "fr" | "fre" | "fra" | "francese" | "french" => "fra",
        "de" | "ger" | "deu" | "tedesco" | "german" => "deu",
        "es" | "spa" | "spagnolo" | "spanish" => "spa",
        "pt" | "por" | "portoghese" | "portuguese" => "por",
        "ja" | "jpn" | "giapponese" | "japanese" => "jpn",
        "zh" | "chi" | "zho" | "cinese" | "chinese" => "zho",
        "nl" | "dut" | "nld" => "nld",
        "ru" | "rus" => "rus",
        _ => return l,
    }
    .into()
}

/// Quali tracce audio o di sottotitoli tenere.
#[derive(Debug, Clone, PartialEq)]
pub enum Regola {
    Tutte,
    Nessuna,
    /// Codici di lingua (ita, eng… oppure it, en)
    Lingue(Vec<String>),
    /// Tracce scelte a mano (indici fra le tracce dello stesso tipo)
    Indici(Vec<usize>),
}

impl Regola {
    /// «tutte», «nessuna», «prima», «ita,eng» (anche in inglese: all, none, first).
    pub fn da_testo(s: &str) -> Regola {
        match s.trim().to_lowercase().as_str() {
            "tutte" | "tutti" | "all" => Regola::Tutte,
            "nessuna" | "nessuno" | "none" | "" => Regola::Nessuna,
            "prima" | "first" => Regola::Indici(vec![0]),
            l => Regola::Lingue(l.split([',', ' ', ';']).filter(|x| !x.is_empty()).map(String::from).collect()),
        }
    }

    pub fn applica(&self, tracce: &[Traccia]) -> Vec<usize> {
        match self {
            Regola::Tutte => tracce.iter().map(|t| t.indice).collect(),
            Regola::Nessuna => vec![],
            Regola::Indici(v) => tracce.iter().filter(|t| v.contains(&t.indice)).map(|t| t.indice).collect(),
            Regola::Lingue(l) => {
                let volute: Vec<String> = l.iter().map(|x| lingua_normale(x)).collect();
                tracce
                    .iter()
                    .filter(|t| t.lingua.as_deref().is_some_and(|x| volute.contains(&lingua_normale(x))))
                    .map(|t| t.indice)
                    .collect()
            }
        }
    }
}

impl InfoVideo {
    /// Il numero dei «p»: 1080 sia per 1920×1080 sia per un video verticale 1080×1920.
    pub fn lato_corto(&self) -> u32 {
        self.larghezza.min(self.altezza)
    }
    pub fn verticale(&self) -> bool {
        self.altezza > self.larghezza
    }
}

/// ffprobe accanto a ffmpeg (stessa installazione), altrimenti quello nel PATH.
pub fn ffprobe_per(ffmpeg: &str) -> PathBuf {
    let vicino = Path::new(ffmpeg).with_file_name("ffprobe");
    if vicino.is_file() {
        vicino
    } else {
        PathBuf::from("ffprobe")
    }
}

fn frazione(v: &serde_json::Value) -> f64 {
    let s = v.as_str().unwrap_or("");
    match s.split_once('/') {
        Some((a, b)) => match (a.parse::<f64>(), b.parse::<f64>()) {
            (Ok(a), Ok(b)) if b != 0.0 => a / b,
            _ => 0.0,
        },
        None => s.parse().unwrap_or(0.0),
    }
}

pub fn sonda(ffprobe: &Path, percorso: &Path) -> Result<InfoVideo, String> {
    let out = Command::new(ffprobe)
        .args([
            "-v",
            "error",
            "-show_entries",
            "stream=codec_type,codec_name,width,height,avg_frame_rate,r_frame_rate,channels,color_transfer\
             :stream_disposition=attached_pic,default,forced:stream_side_data=rotation\
             :stream_tags=rotate,language,title,creation_time\
             :format=duration:format_tags=creation_time",
            "-of",
            "json",
        ])
        .arg(percorso)
        .stdin(Stdio::null())
        .output()
        .map_err(|e| tf("impossibile avviare ffprobe: {}", &[&e]))?;
    let dati = std::fs::metadata(percorso).ok();
    let dimensione = dati.as_ref().map_or(0, |m| m.len());
    let mut info = analizza_sonda(&String::from_utf8_lossy(&out.stdout), percorso, dimensione)?;
    info.modificato = dati.and_then(|m| m.modified().ok());
    Ok(info)
}

pub fn analizza_sonda(json: &str, percorso: &Path, dimensione: u64) -> Result<InfoVideo, String> {
    let d: serde_json::Value = serde_json::from_str(json).map_err(|_| t("file non leggibile").to_string())?;
    let flussi = d["streams"].as_array().cloned().unwrap_or_default();
    let video = flussi
        .iter()
        .find(|s| s["codec_type"] == "video" && s["disposition"]["attached_pic"].as_i64().unwrap_or(0) == 0)
        .ok_or_else(|| t("nessun flusso video trovato").to_string())?;
    let (w, h) = (video["width"].as_u64().unwrap_or(0) as u32, video["height"].as_u64().unwrap_or(0) as u32);
    if w == 0 || h == 0 {
        return Err(t("risoluzione non rilevata").into());
    }
    let rotazione = video["side_data_list"]
        .as_array()
        .and_then(|l| l.iter().find_map(|s| s["rotation"].as_f64()))
        .or_else(|| video["tags"]["rotate"].as_str().and_then(|r| r.parse().ok()))
        .unwrap_or(0.0);
    let ruotato = (rotazione.abs().round() as i64) % 180 == 90;
    let fps = match frazione(&video["avg_frame_rate"]) {
        f if f > 0.0 => f,
        _ => frazione(&video["r_frame_rate"]),
    };
    let tracce = |tipo: &str| -> Vec<Traccia> {
        flussi
            .iter()
            .filter(|s| s["codec_type"] == tipo)
            .enumerate()
            .map(|(i, s)| {
                let tag = |k: &str| s["tags"][k].as_str().map(str::trim).filter(|x| !x.is_empty()).map(String::from);
                Traccia {
                    indice: i,
                    codec: s["codec_name"].as_str().unwrap_or("?").to_string(),
                    lingua: tag("language").filter(|l| l != "und"),
                    titolo: tag("title"),
                    canali: s["channels"].as_u64().map(|c| c as u32),
                    predefinita: s["disposition"]["default"].as_i64().unwrap_or(0) == 1,
                    forzata: s["disposition"]["forced"].as_i64().unwrap_or(0) == 1,
                }
            })
            .collect()
    };
    Ok(InfoVideo {
        percorso: percorso.to_path_buf(),
        larghezza: if ruotato { h } else { w },
        altezza: if ruotato { w } else { h },
        durata: d["format"]["duration"].as_str().and_then(|s| s.parse().ok()).unwrap_or(0.0),
        fps,
        dimensione,
        tracce_audio: tracce("audio"),
        sottotitoli: tracce("subtitle"),
        hdr: matches!(video["color_transfer"].as_str(), Some("smpte2084" | "arib-std-b67")),
        ripreso: [&d["format"]["tags"]["creation_time"], &video["tags"]["creation_time"]]
            .iter()
            .find_map(|v| v.as_str())
            // le macchine senza orologio scrivono l'anno zero dei file MP4 (1904) o di Unix (1970)
            .filter(|s| !s.starts_with("1904-") && !s.starts_with("1970-"))
            .map(String::from),
        modificato: None,
    })
}

// ------------------------------------------------------------------ opzioni e backend

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Audio {
    Copia,
    Aac,
}

#[derive(Debug, Clone)]
pub struct Opzioni {
    /// Lato corto massimo (720 = «720p»); None = originale
    pub risoluzione: Option<u32>,
    pub fps_max: Option<u32>,
    /// Scala 0–51, più basso = qualità migliore
    pub qualita: u8,
    pub audio: Audio,
    pub prefisso: String,
    pub separatore: String,
    /// None = stessa cartella del file originale
    pub cartella: Option<PathBuf>,
    pub tracce_audio: Regola,
    pub sottotitoli: Regola,
    /// Specchia l'immagine (sinistra ↔ destra)
    pub capovolgi: bool,
    /// Nome scelto per il file in uscita, senza estensione; None = automatico
    pub nome: Option<String>,
    /// Butta via il risultato quando non è più piccolo dell'originale
    pub scarta_piu_grandi: bool,
    /// Rifai il lavoro anche se il risultato c'è già (con un numero in più nel nome)
    pub rifai: bool,
}

impl Default for Opzioni {
    fn default() -> Self {
        Opzioni {
            risoluzione: Some(720),
            fps_max: None,
            qualita: 32,
            audio: Audio::Copia,
            prefisso: "Znew_".into(),
            separatore: "-".into(),
            cartella: None,
            tracce_audio: Regola::Tutte,
            sottotitoli: Regola::Nessuna,
            capovolgi: false,
            nome: None,
            scarta_piu_grandi: false,
            rifai: false,
        }
    }
}

/// Un encoder scelto, con il dispositivo e la sigla da mettere nel nome del file.
#[derive(Debug, Clone)]
pub struct Backend {
    pub encoder: &'static DefEncoder,
    pub nodo: Option<String>,
    pub sigla: String,
    pub descrizione: String,
    /// Multipli (larghezza, altezza) a cui ritagliare il video prima dell'encoder
    pub allineamento: (u32, u32),
    pub capacita: Capacita,
}

/// Cosa si può fare con questo encoder e questo ffmpeg. `pianifica_verificata` parte da quello
/// che è possibile in teoria e lo controlla con una prova.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Capacita {
    /// Codifica a 10 bit (per l'HDR)
    pub dieci_bit: bool,
    /// ffmpeg sa convertire l'HDR in SDR
    pub sdr: bool,
    /// HEVC con l'etichetta «hvc1», l'unica che iPhone e Mac riproducono
    pub hvc1: bool,
}

impl Capacita {
    pub fn teoriche(e: &DefEncoder) -> Capacita {
        // H.264 a 10 bit esiste, ma quasi nessun lettore lo decodifica in hardware
        Capacita { dieci_bit: e.codec != Codec::H264, sdr: true, hvc1: e.codec == Codec::Hevc }
    }
}

impl Backend {
    /// Allineamento da usare quando non è stato misurato.
    pub fn allineamento_predefinito(f: Famiglia) -> (u32, u32) {
        match f {
            Famiglia::Vaapi => (16, 16),
            _ => (1, 1),
        }
    }

    pub fn da_prova(p: &Prova, r: &Rilevamento) -> Option<Backend> {
        let encoder = crate::encoder::cerca(&p.encoder)?;
        let gpu = p.gpu.and_then(|i| r.gpu.get(i));
        let sigla = match encoder.famiglia {
            Famiglia::Vaapi => gpu.map_or("GPU", |g| g.produttore.sigla()).to_string(),
            Famiglia::Nvenc => "NVENC".into(),
            Famiglia::Software => "CPU".into(),
        };
        let descrizione = match gpu {
            Some(g) => tf("{} su {}", &[&encoder.nome, &g.nome]),
            None => tf("{} sulla CPU", &[&encoder.nome]),
        };
        Some(Backend {
            encoder,
            nodo: if encoder.famiglia == Famiglia::Vaapi { gpu.and_then(|g| g.nodo.clone()) } else { None },
            sigla,
            descrizione,
            allineamento: p.allineamento.unwrap_or_else(|| Backend::allineamento_predefinito(encoder.famiglia)),
            capacita: Capacita::teoriche(encoder),
        })
    }
}

// ------------------------------------------------------------------ piano

#[derive(Debug, Clone)]
pub struct Piano {
    pub argomenti: Vec<String>,
    pub uscita: PathBuf,
    pub temporaneo: PathBuf,
    /// Lato corto del risultato (il numero dei «p»)
    pub risoluzione: u32,
    /// Durata attesa del risultato, per la percentuale
    pub durata: f64,
    pub note: Vec<String>,
    /// Dimensioni del video che arrivano all'encoder prima di un eventuale ritaglio
    pub previste: (u32, u32),
    /// Dimensioni che riceve davvero l'encoder
    pub finali: (u32, u32),
    /// Data di modifica da dare al risultato (quella dell'originale)
    pub data: Option<SystemTime>,
}

impl Piano {
    /// Aggiunge « (2)», « (3)»… al nome del risultato.
    pub fn numera(&mut self, n: u32) {
        let base = self.uscita.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
        let est = self.uscita.extension().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
        let nome = format!("{base} ({n}).{est}");
        self.temporaneo = self.uscita.with_file_name(format!("tmp_{nome}"));
        self.uscita = self.uscita.with_file_name(nome);
        // il file da scrivere è sempre l'ultimo argomento
        *self.argomenti.last_mut().expect("argomenti") = self.temporaneo.to_string_lossy().into_owned();
    }
}

/// Esito della prova dell'encoder con le dimensioni esatte di un video.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Verifica {
    /// Dimensioni provate (quelle del video da comprimere)
    pub originali: (u32, u32),
    /// Cosa ne ha fatto l'encoder
    pub prodotte: (u32, u32),
    /// Dimensioni da dare all'encoder perché le rispetti (uguali alle originali se va bene così)
    pub finali: (u32, u32),
}

/// Dimensioni da provare, dalla più grande: le originali, poi ritagli ai multipli
/// di 8…128 di una o di entrambe le dimensioni.
pub fn candidati_ritaglio((w, h): (u32, u32)) -> Vec<(u32, u32)> {
    let multipli = [1u32, 8, 16, 32, 64, 128];
    let mut c: Vec<(u32, u32)> = multipli
        .iter()
        .flat_map(|aw| multipli.iter().map(move |ah| (w / aw * aw, h / ah * ah)))
        .filter(|(cw, ch)| *cw >= 16 && *ch >= 16 && cw % 2 == 0 && ch % 2 == 0)
        .collect();
    c.sort_by_key(|(cw, ch)| std::cmp::Reverse(cw * ch));
    c.dedup();
    c
}

/// Prova l'encoder con le dimensioni del video e, se le altera, cerca il ritaglio più piccolo
/// che rispetta. Serve per gli encoder su GPU, che con alcune dimensioni producono righe o
/// colonne in più (banda verde): es. 854×480 → 894×480 con l'HEVC AMD. I risultati restano
/// in memoria finché il programma è aperto, così in una serie di video uguali la prova si fa una volta.
pub fn verifica_dimensioni(ffmpeg: &str, b: &Backend, dim: (u32, u32), dieci_bit: bool) -> Option<Verifica> {
    use std::collections::HashMap;
    use std::sync::OnceLock;
    if b.encoder.famiglia == Famiglia::Software {
        return None; // gli encoder software rispettano sempre le dimensioni
    }
    static RICORDATE: OnceLock<Mutex<HashMap<String, Option<Verifica>>>> = OnceLock::new();
    let chiave =
        format!("{ffmpeg}|{}|{}|{}x{}|{dieci_bit}", b.encoder.nome, b.nodo.as_deref().unwrap_or("-"), dim.0, dim.1);
    let ricordate = RICORDATE.get_or_init(|| Mutex::new(HashMap::new()));
    if let Some(v) = ricordate.lock().unwrap().get(&chiave) {
        return *v;
    }
    let mut prodotte = None;
    let mut esito = None;
    for (i, c) in candidati_ritaglio(dim).into_iter().take(8).enumerate() {
        match crate::rileva::prova_dimensioni(ffmpeg, b.encoder, b.nodo.as_deref(), c, dieci_bit) {
            Some(d) if d == c => {
                esito = Some(Verifica { originali: dim, prodotte: prodotte.unwrap_or(d), finali: c });
                break;
            }
            Some(d) if i == 0 => prodotte = Some(d),
            Some(_) => {}
            // l'encoder non riesce nemmeno a fare la prova: si torna alla regola del rilevamento
            None if i == 0 => break,
            None => {}
        }
    }
    ricordate.lock().unwrap().insert(chiave, esito);
    esito
}

/// Come `pianifica`, ma prima prova l'encoder con le dimensioni esatte del video
/// (vedi `verifica_dimensioni`) e ritaglia solo se serve davvero.
///
/// Controlla anche i 10 bit (solo per i video HDR) e l'etichetta «hvc1» (solo HEVC su GPU).
pub fn pianifica_verificata(
    ff: &InfoFfmpeg,
    v: &InfoVideo,
    tagli: &[Taglio],
    o: &Opzioni,
    b: &Backend,
) -> Result<Piano, String> {
    let ffmpeg = ff.percorso.as_str();
    let mut b = b.clone();
    let mut piano = pianifica(v, tagli, o, &b)?;
    if v.hdr {
        // la conversione dei colori di «scale» è completa dalla versione 8
        b.capacita.sdr = crate::ffmpeg::versione_principale(&ff.versione).is_some_and(|n| n >= 8);
        if b.capacita.dieci_bit && !dieci_bit_funziona(ffmpeg, &b, piano.finali) {
            b.capacita.dieci_bit = false;
        }
        piano = pianifica(v, tagli, o, &b)?;
    }
    let dieci = v.hdr && b.capacita.dieci_bit;
    let verifica = verifica_dimensioni(ffmpeg, &b, piano.previste, dieci);
    if verifica.is_some() {
        piano = pianifica_con(v, tagli, o, &b, verifica)?;
    }
    let mp4 = piano.uscita.extension().is_some_and(|e| e == "mp4");
    if b.capacita.hvc1 && mp4 && !hvc1_funziona(ffmpeg, &b, piano.finali, dieci) {
        b.capacita.hvc1 = false;
        piano = pianifica_con(v, tagli, o, &b, verifica)?;
        piano.note.push(t("questo encoder non produce un HEVC adatto ad Apple: su iPhone e Mac il file potrebbe non aprirsi").into());
    }
    Ok(piano)
}

/// Esegue una prova una volta sola per chiave, finché il programma è aperto.
fn una_volta(chiave: String, prova: impl FnOnce() -> bool) -> bool {
    use std::collections::HashMap;
    use std::sync::OnceLock;
    static RICORDATE: OnceLock<Mutex<HashMap<String, bool>>> = OnceLock::new();
    let ricordate = RICORDATE.get_or_init(|| Mutex::new(HashMap::new()));
    if let Some(v) = ricordate.lock().unwrap().get(&chiave) {
        return *v;
    }
    let v = prova();
    ricordate.lock().unwrap().insert(chiave, v);
    v
}

fn dieci_bit_funziona(ffmpeg: &str, b: &Backend, dim: (u32, u32)) -> bool {
    let nodo = b.nodo.as_deref();
    una_volta(format!("10bit|{ffmpeg}|{}|{}", b.encoder.nome, nodo.unwrap_or("-")), || {
        crate::rileva::prova_dimensioni(ffmpeg, b.encoder, nodo, dim, true).is_some()
    })
}

fn hvc1_funziona(ffmpeg: &str, b: &Backend, dim: (u32, u32), dieci_bit: bool) -> bool {
    if b.encoder.famiglia == Famiglia::Software {
        return true; // con libx265 le due descrizioni sono la stessa
    }
    let nodo = b.nodo.as_deref();
    una_volta(
        format!("hvc1|{ffmpeg}|{}|{}|{dim:?}|{dieci_bit}", b.encoder.nome, nodo.unwrap_or("-")),
        || crate::rileva::prova_hvc1(ffmpeg, b.encoder, nodo, dim, dieci_bit),
    )
}

/// Da HDR (HDR10 o HLG) a SDR. «perceptual» comprime le alte luci invece di tagliarle.
const FILTRO_SDR: &str = "scale=out_transfer=bt709:out_primaries=bt709:out_color_matrix=bt709:out_range=tv:intent=perceptual";

/// Codec audio che si possono copiare così come sono in un file MP4.
fn audio_compatibile_mp4(codec: &str) -> bool {
    matches!(codec, "aac" | "mp3" | "ac3" | "eac3" | "opus" | "alac" | "flac" | "mp2")
}

/// Il nome scritto a mano: senza cartelle, senza spazi ai lati e senza un'estensione video
/// (l'estensione la decide l'app: .mp4, oppure .mkv con i sottotitoli a immagine).
pub fn pulisci_nome(n: &str) -> String {
    let n = n.trim().replace(['/', '\\', '\0'], "-");
    let senza = match n.rsplit_once('.') {
        Some((base, est)) if matches!(est.to_lowercase().as_str(), "mp4" | "mkv" | "mov" | "m4v" | "avi" | "webm") => base,
        _ => n.as_str(),
    };
    senza.trim().trim_start_matches('.').to_string()
}

pub fn nome_uscita(v: &InfoVideo, o: &Opzioni, b: &Backend, risoluzione: u32, estensione: &str) -> (PathBuf, PathBuf) {
    let base = v.percorso.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
    let cartella = o
        .cartella
        .clone()
        .unwrap_or_else(|| v.percorso.parent().map(Path::to_path_buf).unwrap_or_default());
    let sep = &o.separatore;
    let suffisso = [format!("{risoluzione}p"), b.encoder.codec.sigla().to_string(), b.sigla.clone()].join(sep);
    let nome = match o.nome.as_deref().map(pulisci_nome).filter(|n| !n.is_empty()) {
        Some(n) => format!("{n}.{estensione}"),
        None => format!("{}{base}{sep}{suffisso}.{estensione}", o.prefisso),
    };
    (cartella.join(&nome), cartella.join(format!("tmp_{nome}")))
}

pub fn pianifica(v: &InfoVideo, tagli: &[Taglio], o: &Opzioni, b: &Backend) -> Result<Piano, String> {
    pianifica_con(v, tagli, o, b, None)
}

/// `verifica`: esito della prova dell'encoder con le dimensioni del video; se c'è, decide lei
/// il ritaglio, altrimenti vale l'allineamento misurato nel rilevamento.
pub fn pianifica_con(
    v: &InfoVideo,
    tagli: &[Taglio],
    o: &Opzioni,
    b: &Backend,
    verifica: Option<Verifica>,
) -> Result<Piano, String> {
    let mut note = Vec::new();
    let mut filtri: Vec<String> = Vec::new();

    if let Some(lim) = o.fps_max {
        if v.fps > lim as f64 + 0.5 {
            filtri.push(format!("fps={lim}"));
            note.push(format!("{:.0} → {lim} fps", v.fps));
        }
    }
    let (mut risoluzione, mut lw, mut lh) = (v.lato_corto(), v.larghezza, v.altezza);
    if let Some(t) = o.risoluzione {
        if v.lato_corto() > t {
            // il ridimensionamento agisce sul lato corto, così anche i video verticali diventano «720p»
            let lungo = (v.larghezza.max(v.altezza) as f64 * t as f64 / v.lato_corto() as f64).round() as u32 / 2 * 2;
            if v.verticale() {
                filtri.push(format!("scale={t}:-2"));
                (lw, lh) = (t, lungo);
            } else {
                filtri.push(format!("scale=-2:{t}"));
                (lw, lh) = (lungo, t);
            }
            risoluzione = t;
        }
    }
    // Alcuni encoder su GPU (es. AMD con ffmpeg 6) arrotondano le dimensioni a un multiplo
    // (16, 32…) senza dire al lettore di togliere le righe in più, che appaiono come una banda
    // verde (es. 1920×1080 → 1920×1088). Il multiplo si misura nel rilevamento; qui si ritaglia
    // al centro a quel multiplo, così all'encoder non resta nulla da arrotondare.
    let naturali = (lw, lh);
    // HEVC e AV1 lavorano a blocchi di 8 pixel: con dimensioni non multiple di 8 il video viene
    // codificato più grande, con l'istruzione per il lettore di nascondere il superfluo. Molti
    // lettori (VLC, televisori) la applicano male con la decodifica su GPU: 854×480, codificato
    // a 856, appariva 894×480 con una banda verde. Con dimensioni multiple di 8 non serve
    // nessuna istruzione e nessun lettore può sbagliare. Per H.264 l'istruzione serve a ogni
    // video 1080p e tutti la gestiscono bene: lì si lascia tutto com'è.
    let base = if b.encoder.codec == Codec::H264 { naturali } else { (lw / 8 * 8, lh / 8 * 8) };
    let previste = base;
    let (aw, ah) = b.allineamento;
    let (finali, nota_encoder) = match verifica.filter(|vf| vf.originali == base) {
        Some(vf) => (
            vf.finali,
            (vf.prodotte != vf.originali).then(|| {
                tf(
                    "{}×{}: l'encoder lo trasformerebbe in {}×{} (banda verde); ritagliato a {}×{}",
                    &[&base.0, &base.1, &vf.prodotte.0, &vf.prodotte.1, &vf.finali.0, &vf.finali.1],
                )
            }),
        ),
        // nessuna prova con le dimensioni del video: vale l'allineamento misurato nel rilevamento
        None => {
            let f = (base.0 / aw * aw, base.1 / ah * ah);
            let multiplo = if aw == ah { aw.to_string() } else { format!("{aw}×{ah}") };
            (
                f,
                (f != base).then(|| {
                    tf(
                        "{}×{} ritagliato a {}×{}: questo encoder vuole dimensioni multiple di {}",
                        &[&base.0, &base.1, &f.0, &f.1, &multiplo],
                    )
                }),
            )
        }
    };
    if finali != naturali {
        let (cw, ch) = finali;
        // min(): se il ridimensionamento di ffmpeg desse un pixel in meno, il ritaglio non fallisce
        filtri.push(format!("crop='min(iw,{cw})':'min(ih,{ch})'"));
        if base != naturali {
            note.push(tf(
                "{}×{} ritagliato a {}×{}: con HEVC e AV1 le dimensioni multiple di 8 vengono mostrate bene da tutti i lettori",
                &[&lw, &lh, &base.0, &base.1],
            ));
        }
        note.extend(nota_encoder);
        risoluzione = cw.min(ch);
    }
    if o.capovolgi {
        // sui fotogrammi già ridotti, prima di passarli alla GPU: costa pochissimo
        filtri.push("hflip".into());
        note.push(t("↔ capovolto in orizzontale").into());
    }
    // HDR: a 8 bit le sfumature mostrano bande. Con HEVC e AV1 si tengono i 10 bit; con H.264,
    // o se la scheda non fa i 10 bit, si convertono i colori in SDR.
    let dieci_bit = v.hdr && b.capacita.dieci_bit;
    if dieci_bit {
        note.push(t("video HDR: mantenuto, a 10 bit").into());
    } else if v.hdr && b.capacita.sdr {
        filtri.push(FILTRO_SDR.into());
        note.push(t("video HDR: convertito in SDR").into());
    } else if v.hdr {
        note.push(t("video HDR ridotto a 8 bit: per convertirlo bene serve ffmpeg 8 o più recente").into());
    }
    filtri.push(b.encoder.filtro_finale(dieci_bit).into());
    let filtro = filtri.join(",");

    // ---- tracce da tenere
    let mut audio_scelte = o.tracce_audio.applica(&v.tracce_audio);
    if audio_scelte.is_empty() && !v.tracce_audio.is_empty() && o.tracce_audio != Regola::Nessuna {
        // nessuna traccia nelle lingue chieste: meglio la traccia principale che un video muto
        let principale = v.tracce_audio.iter().find(|t| t.predefinita).unwrap_or(&v.tracce_audio[0]);
        audio_scelte.push(principale.indice);
        note.push(tf("nessuna traccia audio nelle lingue scelte: tenuta la {}", &[&principale.descrizione()]));
    }
    let audio_scelte: Vec<&Traccia> = v.tracce_audio.iter().filter(|t| audio_scelte.contains(&t.indice)).collect();
    let sott_scelti = o.sottotitoli.applica(&v.sottotitoli);
    let mut sott_scelti: Vec<&Traccia> = v.sottotitoli.iter().filter(|t| sott_scelti.contains(&t.indice)).collect();
    if !tagli.is_empty() && !sott_scelti.is_empty() {
        sott_scelti.clear();
        note.push(t("con i tagli i sottotitoli non vengono inclusi (resterebbero fuori tempo)").into());
    }
    // i sottotitoli a immagine non entrano in un MP4: in quel caso si fa un MKV
    let mkv = sott_scelti.iter().any(|t| t.a_immagine());
    if mkv {
        note.push(t("sottotitoli a immagine (PGS/VobSub): il risultato è un file MKV").into());
    }

    let (uscita, temporaneo) = nome_uscita(v, o, b, risoluzione, if mkv { "mkv" } else { "mp4" });
    if uscita == v.percorso {
        return Err(t("il file in uscita avrebbe lo stesso nome dell'originale: scegli un altro nome").into());
    }

    let mut a: Vec<String> = ["-hide_banner", "-y", "-nostdin"].iter().map(|s| s.to_string()).collect();
    a.extend(b.encoder.argomenti_dispositivo(b.nodo.as_deref()));
    a.push("-i".into());
    a.push(v.percorso.to_string_lossy().into_owned());

    let mut durata = v.durata;
    // ricodifica[j]: la j-esima traccia audio del risultato va ricodificata in AAC
    let mut ricodifica: Vec<bool> = audio_scelte.iter().map(|_| o.audio == Audio::Aac).collect();
    if tagli.is_empty() {
        a.extend(["-map", "0:V:0"].iter().map(|s| s.to_string()));
        for t in &audio_scelte {
            a.push("-map".into());
            a.push(format!("0:a:{}", t.indice));
        }
        for t in &sott_scelti {
            a.push("-map".into());
            a.push(format!("0:s:{}", t.indice));
        }
        if mkv {
            // i font allegati all'MKV originale: senza, i sottotitoli ASS perdono il loro aspetto
            a.extend(["-map", "0:t?"].iter().map(|s| s.to_string()));
        }
        a.push("-vf".into());
        a.push(filtro);
        for (j, t) in audio_scelte.iter().enumerate() {
            if !ricodifica[j] && !mkv && !audio_compatibile_mp4(&t.codec) {
                ricodifica[j] = true;
                note.push(tf("audio {} non adatto a MP4: ricodificato in AAC", &[&t.codec]));
            }
        }
    } else {
        let tenute = tempo::parti_tenute(tagli, v.durata);
        if tenute.is_empty() {
            return Err(t("i tagli eliminano tutto il video").into());
        }
        durata = tempo::durata_dopo_tagli(tagli, v.durata);
        let n = tempo::unisci_tagli(tagli).len();
        note.push(tf(
            "✂ {} {} − {}, durata finale {}",
            &[
                &n,
                &if n == 1 { t("parte eliminata") } else { t("parti eliminate") },
                &tempo::fmt_t(tempo::durata_tagliata(tagli, v.durata)),
                &tempo::fmt_t(durata),
            ],
        ));
        let indici: Vec<usize> = audio_scelte.iter().map(|t| t.indice).collect();
        a.push("-filter_complex".into());
        a.push(tempo::filtro_con_tagli(&tenute, &indici, &filtro));
        a.extend(["-map", "[vo]"].iter().map(|s| s.to_string()));
        for j in 0..indici.len() {
            a.push("-map".into());
            a.push(format!("[ac{j}]"));
        }
        if !indici.is_empty() && ricodifica.iter().any(|r| !r) {
            note.push(t("con i tagli l'audio viene ricodificato in AAC").into());
        }
        ricodifica.iter_mut().for_each(|r| *r = true); // l'audio tagliato non si può copiare
    }

    a.push("-c:v".into());
    a.push(b.encoder.nome.into());
    a.extend(b.encoder.argomenti_qualita(o.qualita));
    if b.capacita.hvc1 && !mkv {
        a.extend(b.encoder.argomenti_hvc1());
    }
    if !ricodifica.is_empty() && ricodifica.iter().all(|r| *r) && audio_scelte.iter().all(|t| t.canali.unwrap_or(2) <= 2) {
        a.extend(["-c:a", "aac", "-b:a", "128k"].iter().map(|s| s.to_string()));
    } else if ricodifica.is_empty() {
        // nessuna traccia audio
    } else if ricodifica.iter().all(|r| !r) {
        a.extend(["-c:a", "copy"].iter().map(|s| s.to_string()));
    } else {
        for (j, (r, t)) in ricodifica.iter().zip(&audio_scelte).enumerate() {
            if *r {
                // 128k bastano per lo stereo; un 5.1 ne vuole di più
                let kbps = if t.canali.unwrap_or(2) > 2 { 384 } else { 128 };
                a.extend([format!("-c:a:{j}"), "aac".into(), format!("-b:a:{j}"), format!("{kbps}k")]);
            } else {
                a.extend([format!("-c:a:{j}"), "copy".into()]);
            }
        }
    }
    if audio_scelte.len() > 1 {
        // la prima traccia tenuta è quella che il lettore fa partire
        a.extend(["-disposition:a", "0", "-disposition:a:0", "default"].iter().map(|s| s.to_string()));
    }
    if !sott_scelti.is_empty() {
        // in MP4 i sottotitoli di testo diventano mov_text; in MKV restano come sono
        a.extend(["-c:s", if mkv { "copy" } else { "mov_text" }].iter().map(|s| s.to_string()));
    }
    // niente capitoli: ffmpeg li copia in una traccia a parte e, se nell'originale l'ultimo
    // capitolo ha una fine sbagliata (succede negli MKV), il file risulta lungo quanto lui
    // (es. 21 ore per un film di 2 h 25); con i tagli sarebbero comunque fuori posto
    a.extend(["-map_chapters", "-1"].iter().map(|s| s.to_string()));
    if let Some(r) = &v.ripreso {
        // ffmpeg copia gli altri dati (es. la posizione GPS) ma non la data di ripresa,
        // e gli archivi di foto e video metterebbero il file nel giorno della compressione
        a.extend(["-metadata".into(), format!("creation_time={r}")]);
        a.extend(["-metadata:s:v:0".into(), format!("creation_time={r}")]);
    }
    if !mkv {
        // faststart: il video parte subito anche in streaming e nelle anteprime dei telefoni
        a.extend(["-movflags", "+faststart"].iter().map(|s| s.to_string()));
    }
    a.extend(["-progress", "pipe:1", "-nostats"].iter().map(|s| s.to_string()));
    a.push(temporaneo.to_string_lossy().into_owned());

    Ok(Piano { argomenti: a, uscita, temporaneo, risoluzione, durata, note, previste, finali, data: v.modificato })
}

// ------------------------------------------------------------------ esecuzione

#[derive(Debug)]
pub enum Fine {
    Fatto { dimensione: u64 },
    Errore(Vec<String>),
    Annullato,
}

/// Avanzamento: frazione 0–1 e velocità riportata da ffmpeg (es. «3.2x»).
pub fn esegui(ffmpeg: &str, piano: &Piano, stop: &AtomicBool, mut avanzamento: impl FnMut(f64, &str)) -> Fine {
    if let Some(d) = piano.uscita.parent() {
        let _ = std::fs::create_dir_all(d);
    }
    let mut figlio = match Command::new(ffmpeg)
        .args(&piano.argomenti)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
    {
        Ok(f) => f,
        Err(e) => return Fine::Errore(vec![tf("impossibile avviare ffmpeg: {}", &[&e])]),
    };

    let ultime: Arc<Mutex<VecDeque<String>>> = Arc::new(Mutex::new(VecDeque::new()));
    let lettore = {
        let ultime = Arc::clone(&ultime);
        let err = figlio.stderr.take().expect("stderr");
        std::thread::spawn(move || {
            for riga in BufReader::new(err).lines().map_while(Result::ok) {
                let r = riga.trim().to_string();
                if r.is_empty() {
                    continue;
                }
                let mut u = ultime.lock().unwrap();
                u.push_back(r);
                if u.len() > 12 {
                    u.pop_front();
                }
            }
        })
    };

    let out = figlio.stdout.take().expect("stdout");
    // un guardiano ferma ffmpeg appena arriva lo stop, anche se in quel momento non scrive nulla
    let figlio = Arc::new(Mutex::new(figlio));
    let finito = Arc::new(AtomicBool::new(false));
    std::thread::scope(|s| {
        s.spawn(|| {
            while !finito.load(Ordering::Relaxed) {
                if stop.load(Ordering::Relaxed) {
                    let _ = figlio.lock().unwrap().kill();
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(100));
            }
        });

        let mut velocita = String::new();
        for riga in BufReader::new(out).lines().map_while(Result::ok) {
            let Some((k, v)) = riga.trim().split_once('=') else { continue };
            match k {
                "out_time_us" | "out_time_ms" => {
                    // nonostante il nome, anche out_time_ms è in microsecondi
                    if let Ok(us) = v.parse::<i64>() {
                        if piano.durata > 0.0 {
                            avanzamento((us as f64 / 1e6 / piano.durata).clamp(0.0, 1.0), &velocita);
                        }
                    }
                }
                "speed" => velocita = v.trim().to_string(),
                _ => {}
            }
        }
        finito.store(true, Ordering::Relaxed);
    });
    let stato = figlio.lock().unwrap().wait();
    let _ = lettore.join();

    if stop.load(Ordering::Relaxed) {
        let _ = std::fs::remove_file(&piano.temporaneo);
        return Fine::Annullato;
    }
    if let Some(d) = piano.data {
        // il risultato prende la data dell'originale; se il disco non lo permette pazienza
        if let Ok(f) = std::fs::File::options().write(true).open(&piano.temporaneo) {
            let _ = f.set_modified(d);
        }
    }
    match stato {
        Ok(s) if s.success() && piano.temporaneo.is_file() => match std::fs::rename(&piano.temporaneo, &piano.uscita) {
            Ok(()) => Fine::Fatto {
                dimensione: std::fs::metadata(&piano.uscita).map(|m| m.len()).unwrap_or(0),
            },
            Err(e) => Fine::Errore(vec![tf("impossibile rinominare il file: {}", &[&e])]),
        },
        _ => {
            let _ = std::fs::remove_file(&piano.temporaneo);
            let u = ultime.lock().unwrap();
            Fine::Errore(if u.is_empty() { vec![t("ffmpeg è terminato con un errore").into()] } else { u.iter().cloned().collect() })
        }
    }
}

/// Il risultato non è più piccolo dell'originale?
pub fn cresciuto(v: &InfoVideo, dimensione: u64) -> bool {
    v.dimensione > 0 && dimensione >= v.dimensione
}

/// Va buttato via? Solo se è stato chiesto e se il lavoro serviva soltanto a ridurre le
/// dimensioni: un video tagliato o capovolto serve anche se pesa di più.
pub fn da_scartare(v: &InfoVideo, tagli: &[Taglio], o: &Opzioni, dimensione: u64) -> bool {
    o.scarta_piu_grandi && tagli.is_empty() && !o.capovolgi && cresciuto(v, dimensione)
}

pub fn umano(n: u64) -> String {
    let mut v = n as f64;
    for unita in ["B", "KB", "MB", "GB", "TB"] {
        if v < 1024.0 {
            return if unita == "B" { format!("{v:.0} B") } else { num(format!("{v:.1} {unita}")) };
        }
        v /= 1024.0;
    }
    num(format!("{v:.1} PB"))
}

#[cfg(test)]
mod test {
    use super::*;
    use crate::encoder::cerca;

    fn video(w: u32, h: u32, audio: Option<&str>) -> InfoVideo {
        InfoVideo {
            percorso: PathBuf::from("/video/gara.mov"),
            larghezza: w,
            altezza: h,
            durata: 60.0,
            fps: 59.94,
            dimensione: 1000,
            tracce_audio: audio.map(|c| vec![traccia(0, c, "ita", 2)]).unwrap_or_default(),
            sottotitoli: vec![],
            hdr: false,
            ripreso: None,
            modificato: None,
        }
    }

    fn traccia(indice: usize, codec: &str, lingua: &str, canali: u32) -> Traccia {
        Traccia {
            indice,
            codec: codec.into(),
            lingua: Some(lingua.into()),
            titolo: None,
            canali: (canali > 0).then_some(canali),
            predefinita: indice == 0,
            forzata: false,
        }
    }

    /// Un film con tre tracce audio (ita AC3 5.1, eng DTS 5.1, ita AAC commento)
    /// e tre sottotitoli (ita SRT, eng SRT, ita PGS forzati).
    fn film() -> InfoVideo {
        let mut v = video(1920, 1080, None);
        v.percorso = PathBuf::from("/video/film.mkv");
        v.tracce_audio = vec![traccia(0, "ac3", "ita", 6), traccia(1, "dts", "eng", 6), traccia(2, "aac", "ita", 2)];
        v.sottotitoli = vec![traccia(0, "subrip", "ita", 0), traccia(1, "subrip", "eng", 0), traccia(2, "hdmv_pgs_subtitle", "ita", 0)];
        v
    }

    #[test]
    fn regole_tracce() {
        let v = film();
        assert_eq!(Regola::Tutte.applica(&v.tracce_audio), vec![0, 1, 2]);
        assert_eq!(Regola::Nessuna.applica(&v.tracce_audio), Vec::<usize>::new());
        assert_eq!(Regola::da_testo("it").applica(&v.tracce_audio), vec![0, 2]);
        assert_eq!(Regola::da_testo("ENG, ita").applica(&v.tracce_audio), vec![0, 1, 2]);
        assert_eq!(Regola::da_testo("prima").applica(&v.tracce_audio), vec![0]);
        assert_eq!(Regola::da_testo("all"), Regola::Tutte);
        assert_eq!(Regola::da_testo("nessuno"), Regola::Nessuna);
        assert_eq!(Regola::Indici(vec![1, 7]).applica(&v.sottotitoli), vec![1]);
        assert_eq!(Regola::da_testo("fre").applica(&[Traccia { lingua: Some("fra".into()), ..traccia(0, "aac", "x", 2) }]), vec![0]);
        assert_eq!(v.tracce_audio[1].descrizione(), "eng · DTS 5.1");
        assert!(v.sottotitoli[2].a_immagine() && !v.sottotitoli[0].a_immagine());
    }

    #[test]
    fn scelta_tracce() {
        let b = backend("hevc_vaapi", "AMD");
        // solo italiano, sottotitoli di testo italiani: MP4, AC3 copiato, SRT → mov_text
        let o = Opzioni {
            tracce_audio: Regola::da_testo("ita"),
            sottotitoli: Regola::Indici(vec![0]),
            ..Opzioni::default()
        };
        let p = pianifica(&film(), &[], &o, &b).unwrap();
        let c = cmd(&p);
        assert!(c.contains("-map 0:V:0 -map 0:a:0 -map 0:a:2 -map 0:s:0 -vf "), "{c}");
        assert!(c.contains("-c:a copy -disposition:a 0 -disposition:a:0 default -c:s mov_text"), "{c}");
        assert!(c.contains("-movflags +faststart"));
        assert_eq!(p.uscita, PathBuf::from("/video/Znew_film-720p-HEVC-AMD.mp4"));
        // DTS in MP4: si ricodifica solo lui (5.1 → 384k), l'AC3 resta copiato
        let o = Opzioni { tracce_audio: Regola::Tutte, ..Opzioni::default() };
        let c = cmd(&pianifica(&film(), &[], &o, &b).unwrap());
        assert!(c.contains("-c:a:0 copy -c:a:1 aac -b:a:1 384k -c:a:2 copy"), "{c}");
        assert!(!c.contains("-c:s") && !c.contains("0:s:"), "{c}");
        // sottotitoli a immagine: MKV, tutto copiato, niente faststart
        let o = Opzioni { sottotitoli: Regola::Tutte, ..Opzioni::default() };
        let p = pianifica(&film(), &[], &o, &b).unwrap();
        let c = cmd(&p);
        assert!(p.uscita.ends_with("Znew_film-720p-HEVC-AMD.mkv"), "{:?}", p.uscita);
        assert!(c.contains("-c:a copy") && c.contains("-c:s copy") && !c.contains("movflags"), "{c}");
        assert!(c.contains("-map 0:s:0 -map 0:s:1 -map 0:s:2 -map 0:t? -vf"), "{c}");
        // nessuna traccia nella lingua chiesta: resta la principale, mai un video muto
        let o = Opzioni { tracce_audio: Regola::da_testo("jpn"), ..Opzioni::default() };
        let p = pianifica(&film(), &[], &o, &b).unwrap();
        assert!(cmd(&p).contains("-map 0:a:0 -vf"), "{}", cmd(&p));
        assert!(p.note.iter().any(|n| n.contains("ita · AC3 5.1")), "{:?}", p.note);
        // audio escluso di proposito
        let o = Opzioni { tracce_audio: Regola::Nessuna, ..Opzioni::default() };
        let c = cmd(&pianifica(&film(), &[], &o, &b).unwrap());
        assert!(!c.contains("0:a") && !c.contains("-c:a"), "{c}");
    }

    #[test]
    fn tracce_con_tagli() {
        let o = Opzioni { tracce_audio: Regola::Indici(vec![0, 1]), sottotitoli: Regola::Tutte, ..Opzioni::default() };
        let p = pianifica(&film(), &[(10.0, 20.0)], &o, &backend("libx265", "CPU")).unwrap();
        let c = cmd(&p);
        assert!(c.contains("concat=n=2:v=1:a=2[vc][ac0][ac1]"), "{c}");
        assert!(c.contains("-map [vo] -map [ac0] -map [ac1]"), "{c}");
        assert!(c.contains("-c:a:0 aac -b:a:0 384k -c:a:1 aac -b:a:1 384k"), "{c}");
        // i sottotitoli si tolgono, quindi niente MKV
        assert!(!c.contains("0:s") && p.uscita.extension().unwrap() == "mp4", "{c}");
        assert!(p.note.iter().any(|n| n.contains("sottotitoli")));
    }

    #[test]
    fn nome_a_mano() {
        let b = backend("hevc_vaapi", "AMD");
        let o = Opzioni { nome: Some("  Gara finale.mp4 ".into()), ..Opzioni::default() };
        let p = pianifica(&video(1920, 1080, Some("aac")), &[], &o, &b).unwrap();
        assert_eq!(p.uscita, PathBuf::from("/video/Gara finale.mp4"));
        assert_eq!(p.temporaneo, PathBuf::from("/video/tmp_Gara finale.mp4"));
        // con i sottotitoli a immagine l'estensione diventa .mkv anche col nome scelto
        let o = Opzioni { nome: Some("film ita.mp4".into()), sottotitoli: Regola::Tutte, ..Opzioni::default() };
        assert!(pianifica(&film(), &[], &o, &b).unwrap().uscita.ends_with("film ita.mkv"));
        // …e se così coincide con l'originale (film.mkv) viene rifiutato
        let o = Opzioni { nome: Some("film.mp4".into()), sottotitoli: Regola::Tutte, ..Opzioni::default() };
        assert!(pianifica(&film(), &[], &o, &b).is_err());
        // stesso nome dell'originale nella stessa cartella: rifiutato
        let o = Opzioni { nome: Some("film".into()), ..Opzioni::default() };
        let mut v = film();
        v.percorso = PathBuf::from("/video/film.mp4");
        assert!(pianifica(&v, &[], &o, &b).is_err());
        // vuoto = automatico; niente cartelle nel nome
        let o = Opzioni { nome: Some("   ".into()), ..Opzioni::default() };
        assert!(pianifica(&film(), &[], &o, &b).unwrap().uscita.ends_with("Znew_film-720p-HEVC-AMD.mp4"));
        assert_eq!(pulisci_nome("../a/b.MKV"), "-a-b");
        assert_eq!(pulisci_nome("v1.2 finale"), "v1.2 finale");
    }

    #[test]
    fn capovolgi() {
        let o = Opzioni { capovolgi: true, ..Opzioni::default() };
        let p = pianifica(&video(1920, 1080, Some("aac")), &[], &o, &backend("hevc_vaapi", "AMD")).unwrap();
        assert!(cmd(&p).contains("-vf scale=-2:720,hflip,format=nv12,hwupload"), "{}", cmd(&p));
        let p = pianifica(&video(1920, 1080, Some("aac")), &[(1.0, 2.0)], &o, &backend("libx264", "CPU")).unwrap();
        assert!(cmd(&p).contains("[vc]scale=-2:720,hflip,format=yuv420p[vo]"), "{}", cmd(&p));
    }

    fn backend(enc: &str, sigla: &str) -> Backend {
        Backend {
            encoder: cerca(enc).unwrap(),
            nodo: enc.ends_with("_vaapi").then(|| "/dev/dri/renderD128".to_string()),
            sigla: sigla.into(),
            descrizione: String::new(),
            allineamento: Backend::allineamento_predefinito(cerca(enc).unwrap().famiglia),
            capacita: Capacita::teoriche(cerca(enc).unwrap()),
        }
    }

    fn cmd(p: &Piano) -> String {
        p.argomenti.join(" ")
    }

    #[test]
    fn vaapi_orizzontale() {
        let p = pianifica(&video(1920, 1080, Some("aac")), &[], &Opzioni::default(), &backend("hevc_vaapi", "AMD")).unwrap();
        let c = cmd(&p);
        assert!(c.starts_with("-hide_banner -y -nostdin -vaapi_device /dev/dri/renderD128 -i /video/gara.mov"), "{c}");
        assert!(c.contains("-map 0:V:0 -map 0:a:0 -vf scale=-2:720,format=nv12,hwupload -c:v hevc_vaapi -global_quality 32 -flags:v -global_header -bsf:v extract_extradata -tag:v hvc1 -c:a copy"), "{c}");
        assert_eq!(p.uscita, PathBuf::from("/video/Znew_gara-720p-HEVC-AMD.mp4"));
        assert_eq!(p.temporaneo, PathBuf::from("/video/tmp_Znew_gara-720p-HEVC-AMD.mp4"));
        assert_eq!(p.risoluzione, 720);
        assert!(c.contains("-map_chapters -1 -movflags +faststart"), "{c}");
    }

    #[test]
    fn verticale_e_fps() {
        let o = Opzioni { fps_max: Some(30), separatore: "_".into(), ..Opzioni::default() };
        let p = pianifica(&video(1080, 1920, None), &[], &o, &backend("libx265", "CPU")).unwrap();
        let c = cmd(&p);
        assert!(c.contains("-vf fps=30,scale=720:-2,format=yuv420p -c:v libx265"), "{c}");
        assert!(!c.contains("vaapi_device"));
        assert!(p.uscita.ends_with("Znew_gara_720p_HEVC_CPU.mp4"));
        assert!(p.note.iter().any(|n| n.contains("60 → 30 fps")));
    }

    #[test]
    fn ritaglio_ai_multipli() {
        let mut v = video(1920, 802, Some("aac"));
        let o = Opzioni { risoluzione: None, ..Opzioni::default() };
        // HEVC: 802 non è multiplo di 8 → 800 (e 800 va bene anche per l'allineamento a 16)
        let p = pianifica(&v, &[], &o, &backend("hevc_vaapi", "AMD")).unwrap();
        assert!(cmd(&p).contains("-vf crop='min(iw,1920)':'min(ih,800)',format=nv12,hwupload"), "{}", cmd(&p));
        assert_eq!((p.previste, p.risoluzione), ((1920, 800), 800));
        assert!(p.uscita.ends_with("Znew_gara-800p-HEVC-AMD.mp4"));
        assert_eq!(p.note.len(), 1, "{:?}", p.note);
        // ridotto a 720p la larghezza diventa 1724: multiplo di 8 → 1720, allineamento a 16 → 1712
        let p = pianifica(&v, &[], &Opzioni::default(), &backend("hevc_vaapi", "AMD")).unwrap();
        assert!(cmd(&p).contains("scale=-2:720,crop='min(iw,1712)':'min(ih,720)'"), "{}", cmd(&p));
        assert!(p.note.iter().any(|n| n.contains("1724×720 ritagliato a 1720×720")), "{:?}", p.note);
        assert!(p.note.iter().any(|n| n.contains("1720×720 ritagliato a 1712×720")), "{:?}", p.note);
        // già allineato: nessun ritaglio
        v = video(1920, 800, Some("aac"));
        let p = pianifica(&v, &[], &o, &backend("hevc_vaapi", "AMD")).unwrap();
        assert!(!cmd(&p).contains("crop"));
        // anche sulla CPU l'HEVC va a multipli di 8: il problema è dei lettori, non dell'encoder
        let p = pianifica(&video(1920, 802, None), &[], &o, &backend("libx265", "CPU")).unwrap();
        assert!(cmd(&p).contains("crop='min(iw,1920)':'min(ih,800)'"), "{}", cmd(&p));
        // H.264: nessun ritaglio, nemmeno con dimensioni non multiple di 8
        let p = pianifica(&video(854, 480, None), &[], &o, &backend("libx264", "CPU")).unwrap();
        assert!(!cmd(&p).contains("crop"), "{}", cmd(&p));
        assert_eq!(p.previste, (854, 480));
        // misurato: l'encoder rispetta le dimensioni → nessun ritaglio
        let mut b = backend("hevc_vaapi", "AMD");
        b.allineamento = (1, 1);
        let p = pianifica(&video(1920, 1080, None), &[], &o, &b).unwrap();
        assert!(!cmd(&p).contains("crop"));
        assert_eq!(p.risoluzione, 1080);
        // misurato: l'encoder arrotonda l'altezza a 32 → 1080 diventa 1056
        b.allineamento = (64, 32);
        let p = pianifica(&video(1920, 1080, None), &[], &o, &b).unwrap();
        assert!(cmd(&p).contains("crop='min(iw,1920)':'min(ih,1056)'"), "{}", cmd(&p));
        assert_eq!(p.risoluzione, 1056);
        assert!(p.note[0].contains("1920×1056") && p.note[0].contains("64×32"), "{:?}", p.note);
    }

    #[test]
    fn candidati() {
        let c = candidati_ritaglio((854, 480));
        assert_eq!(c[0], (854, 480));
        assert_eq!(c[1], (848, 480)); // multiplo di 8/16 in larghezza: si perde meno
        assert!(c.contains(&(832, 480)) && c.contains(&(768, 480)));
        assert!(c.windows(2).all(|w| w[0].0 * w[0].1 >= w[1].0 * w[1].1));
        // già allineato a 64: le prime due prove sono l'originale e il multiplo di 128 in altezza
        assert_eq!(candidati_ritaglio((1920, 1088))[..2], [(1920, 1088), (1920, 1024)]);
    }

    #[test]
    fn ritaglio_da_verifica() {
        let o = Opzioni { risoluzione: None, ..Opzioni::default() };
        let mut b = backend("hevc_vaapi", "AMD");
        b.allineamento = (1, 1); // il rilevamento non aveva visto problemi
        // il caso reale: 854×480 → prima 848 (multiplo di 8), che l'encoder poi rispetta
        let v = video(854, 480, Some("aac"));
        let ok = Verifica { originali: (848, 480), prodotte: (848, 480), finali: (848, 480) };
        let p = pianifica_con(&v, &[], &o, &b, Some(ok)).unwrap();
        assert!(cmd(&p).contains("-vf crop='min(iw,848)':'min(ih,480)',format=nv12,hwupload"), "{}", cmd(&p));
        assert_eq!((p.previste, p.risoluzione), ((848, 480), 480));
        assert_eq!(p.note.len(), 1, "{:?}", p.note);
        assert!(p.note[0].contains("854×480 ritagliato a 848×480"), "{:?}", p.note);
        // l'encoder altera anche 848: si usa il ritaglio trovato dalla prova
        let vf = Verifica { originali: (848, 480), prodotte: (894, 480), finali: (832, 480) };
        let p = pianifica_con(&v, &[], &o, &b, Some(vf)).unwrap();
        assert!(cmd(&p).contains("-vf crop='min(iw,832)':'min(ih,480)'"), "{}", cmd(&p));
        assert!(p.note.iter().any(|n| n.contains("894×480") && n.contains("832×480")), "{:?}", p.note);
        // la verifica dice che va bene così: nessun ritaglio, anche se il rilevamento ne chiedeva uno
        b.allineamento = (16, 16);
        let v = video(1288, 480, None);
        let ok = Verifica { originali: (1288, 480), prodotte: (1288, 480), finali: (1288, 480) };
        let p = pianifica_con(&v, &[], &o, &b, Some(ok)).unwrap();
        assert!(!cmd(&p).contains("crop"), "{}", cmd(&p));
        // verifica di altre dimensioni (non dovrebbe succedere): vale la regola del rilevamento
        let altra = Verifica { originali: (1280, 720), prodotte: (1280, 720), finali: (1280, 720) };
        let p = pianifica_con(&v, &[], &o, &b, Some(altra)).unwrap();
        assert!(cmd(&p).contains("crop='min(iw,1280)':'min(ih,480)'"), "{}", cmd(&p));
        // i software non si provano
        assert!(verifica_dimensioni("/inesistente", &backend("libx264", "CPU"), (854, 480), false).is_none());
    }

    #[test]
    fn niente_ingrandimenti() {
        let p = pianifica(&video(854, 480, None), &[], &Opzioni::default(), &backend("h264_nvenc", "NVENC")).unwrap();
        assert!(cmd(&p).contains("-vf format=yuv420p -c:v h264_nvenc -preset p5"));
        assert_eq!(p.risoluzione, 480);
        assert!(p.uscita.ends_with("Znew_gara-480p-H264-NVENC.mp4"));
    }

    #[test]
    fn audio_non_adatto() {
        let p = pianifica(&video(1280, 720, Some("pcm_s16le")), &[], &Opzioni::default(), &backend("libx264", "CPU")).unwrap();
        assert!(cmd(&p).contains("-c:a aac -b:a 128k"));
        assert!(p.note[0].contains("pcm_s16le"));
    }

    #[test]
    fn con_tagli() {
        let o = Opzioni { cartella: Some("/uscita".into()), ..Opzioni::default() };
        let p = pianifica(&video(1920, 1080, Some("aac")), &[(10.0, 20.0)], &o, &backend("hevc_vaapi", "AMD")).unwrap();
        let c = cmd(&p);
        assert!(c.contains("-filter_complex [0:V:0]split=2"), "{c}");
        assert!(c.contains("[vc]scale=-2:720,format=nv12,hwupload[vo] -map [vo] -map [ac0]"), "{c}");
        assert!(c.contains("-c:a aac"));
        assert!((p.durata - 50.0).abs() < 1e-9);
        assert!(p.uscita.starts_with("/uscita"));
        assert!(pianifica(&video(1920, 1080, None), &[(0.0, 60.0)], &o, &backend("libx264", "CPU")).is_err());
    }

    #[test]
    fn lettura_sonda() {
        let json = r#"{"streams":[
            {"codec_type":"video","codec_name":"mjpeg","width":300,"height":300,"disposition":{"attached_pic":1}},
            {"codec_type":"video","codec_name":"h264","width":1920,"height":1080,"avg_frame_rate":"30000/1001",
             "r_frame_rate":"30/1","disposition":{"attached_pic":0},"side_data_list":[{"rotation":-90}]},
            {"codec_type":"audio","codec_name":"aac","channels":2,"disposition":{"attached_pic":0,"default":1},
             "tags":{"language":"ita"}},
            {"codec_type":"subtitle","codec_name":"hdmv_pgs_subtitle","disposition":{"default":0,"forced":1},
             "tags":{"language":"und"}}],
            "format":{"duration":"12.500000"}}"#;
        let v = analizza_sonda(json, Path::new("/x.mp4"), 5).unwrap();
        assert_eq!((v.larghezza, v.altezza), (1080, 1920));
        assert!(v.verticale() && v.lato_corto() == 1080);
        assert!((v.fps - 29.97).abs() < 0.01);
        assert_eq!(v.durata, 12.5);
        assert_eq!(v.tracce_audio.len(), 1);
        assert_eq!(v.tracce_audio[0].codec, "aac");
        assert_eq!(v.tracce_audio[0].lingua.as_deref(), Some("ita"));
        assert!(v.tracce_audio[0].predefinita);
        assert_eq!(v.tracce_audio[0].canali, Some(2));
        assert_eq!(v.sottotitoli[0].codec, "hdmv_pgs_subtitle");
        assert!(v.sottotitoli[0].forzata && v.sottotitoli[0].lingua.is_none());
        assert!(analizza_sonda(r#"{"streams":[]}"#, Path::new("/x"), 0).is_err());
    }

    #[test]
    fn dimensioni() {
        assert_eq!(umano(512), "512 B");
        assert_eq!(umano(1536), "1,5 KB");
        assert_eq!(umano(3 * 1024 * 1024 * 1024), "3,0 GB");
    }

    #[test]
    fn hdr() {
        let mut v = video(3840, 2160, None);
        v.hdr = true;
        let o = Opzioni::default();
        let c = cmd(&pianifica(&v, &[], &o, &backend("hevc_vaapi", "AMD")).unwrap());
        assert!(c.contains("-vf scale=-2:720,format=p010,hwupload") && !c.contains("out_transfer"), "{c}");
        let c = cmd(&pianifica(&v, &[], &o, &backend("libsvtav1", "CPU")).unwrap());
        assert!(c.contains("format=yuv420p10le") && !c.contains("-tag:v"), "{c}");
        let c = cmd(&pianifica(&v, &[], &o, &backend("libx264", "CPU")).unwrap());
        assert!(c.contains("out_transfer=bt709") && c.contains(",format=yuv420p ") && !c.contains("-tag:v"), "{c}");
        // scheda senza 10 bit e ffmpeg vecchio: come prima, ma detto chiaramente
        let mut b = backend("hevc_vaapi", "AMD");
        b.capacita = Capacita { dieci_bit: false, sdr: false, hvc1: true };
        let p = pianifica(&v, &[], &o, &b).unwrap();
        assert!(cmd(&p).contains("-vf scale=-2:720,format=nv12,hwupload"), "{}", cmd(&p));
        assert!(p.note[0].contains("8 bit"), "{:?}", p.note);
    }

    #[test]
    fn data_di_ripresa() {
        let json = |quando: &str| {
            format!(
                r#"{{"streams":[{{"codec_type":"video","width":1920,"height":1080,"color_transfer":"arib-std-b67"}}],
                "format":{{"duration":"1","tags":{{"creation_time":"{quando}"}}}}}}"#
            )
        };
        let v = analizza_sonda(&json("2025-06-01T10:00:00.000000Z"), Path::new("/video/x.mov"), 5).unwrap();
        assert!(v.hdr);
        let c = cmd(&pianifica(&v, &[], &Opzioni::default(), &backend("libx265", "CPU")).unwrap());
        assert!(c.contains("-metadata creation_time=2025-06-01T10:00:00.000000Z"), "{c}");
        let v = analizza_sonda(&json("1904-01-01T00:00:00.000000Z"), Path::new("/video/x.mov"), 5).unwrap();
        assert_eq!(v.ripreso, None);
    }

    #[test]
    fn piu_grande() {
        let v = video(1280, 720, None); // 1000 byte
        let si = Opzioni { scarta_piu_grandi: true, ..Opzioni::default() };
        assert!(cresciuto(&v, 1000) && !cresciuto(&v, 999));
        assert!(da_scartare(&v, &[], &si, 1500) && !da_scartare(&v, &[], &si, 900));
        assert!(!da_scartare(&v, &[], &Opzioni::default(), 1500));
        assert!(!da_scartare(&v, &[(1.0, 2.0)], &si, 1500));
        assert!(!da_scartare(&v, &[], &Opzioni { capovolgi: true, ..si }, 1500));
    }

    #[test]
    fn numerazione() {
        let mut p = pianifica(&video(1920, 1080, None), &[], &Opzioni::default(), &backend("libx265", "CPU")).unwrap();
        p.numera(2);
        assert_eq!(p.uscita, PathBuf::from("/video/Znew_gara-720p-HEVC-CPU (2).mp4"));
        assert_eq!(p.argomenti.last().unwrap(), "/video/tmp_Znew_gara-720p-HEVC-CPU (2).mp4");
        // un punto nel nome non è un'estensione
        p.uscita = PathBuf::from("/video/v1.2 finale.mp4");
        p.numera(3);
        assert_eq!(p.uscita, PathBuf::from("/video/v1.2 finale (3).mp4"));
    }
}
