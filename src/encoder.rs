//! Gli encoder conosciuti e come vanno chiamati: dispositivo, filtro finale e qualità.
//! Questo modulo è lo «strato di traduzione» che userà anche il nucleo di compressione.

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Codec {
    H264,
    Hevc,
    Av1,
}

impl Codec {
    pub const TUTTI: [Codec; 3] = [Codec::H264, Codec::Hevc, Codec::Av1];

    pub fn nome(self) -> &'static str {
        match self {
            Codec::H264 => "H.264",
            Codec::Hevc => "HEVC",
            Codec::Av1 => "AV1",
        }
    }

    /// Nome nel suffisso dei file (come nella versione Python).
    pub fn sigla(self) -> &'static str {
        match self {
            Codec::H264 => "H264",
            Codec::Hevc => "HEVC",
            Codec::Av1 => "AV1",
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Hash)]
pub enum Famiglia {
    Nvenc,
    Vaapi,
    Software,
}

impl Famiglia {
    pub fn nome(self) -> &'static str {
        match self {
            Famiglia::Nvenc => "NVENC",
            Famiglia::Vaapi => "VAAPI",
            // tradotto da chi lo mostra
            Famiglia::Software => crate::i18n::da_tradurre("software (CPU)"),
        }
    }
}

#[derive(Debug)]
pub struct DefEncoder {
    /// Nome nell'app: come in ffmpeg, più «_lp» per la modalità a basso consumo
    pub nome: &'static str,
    pub codec: Codec,
    pub famiglia: Famiglia,
    /// A parità di famiglia e codec, il valore più basso è preferito.
    pub preferenza: u8,
}

pub const ENCODER: &[DefEncoder] = &[
    DefEncoder { nome: "h264_nvenc", codec: Codec::H264, famiglia: Famiglia::Nvenc, preferenza: 0 },
    DefEncoder { nome: "hevc_nvenc", codec: Codec::Hevc, famiglia: Famiglia::Nvenc, preferenza: 0 },
    DefEncoder { nome: "av1_nvenc", codec: Codec::Av1, famiglia: Famiglia::Nvenc, preferenza: 0 },
    DefEncoder { nome: "h264_vaapi", codec: Codec::H264, famiglia: Famiglia::Vaapi, preferenza: 0 },
    DefEncoder { nome: "hevc_vaapi", codec: Codec::Hevc, famiglia: Famiglia::Vaapi, preferenza: 0 },
    DefEncoder { nome: "av1_vaapi", codec: Codec::Av1, famiglia: Famiglia::Vaapi, preferenza: 0 },
    // Le schede Intel hanno due modi di codificare: quello normale usa anche programmi eseguiti
    // dalla scheda, che nel driver libero di Ubuntu e Debian spesso mancano; quello a basso
    // consumo è tutto in hardware. ffmpeg non passa da solo dal primo al secondo.
    DefEncoder { nome: "h264_vaapi_lp", codec: Codec::H264, famiglia: Famiglia::Vaapi, preferenza: 1 },
    DefEncoder { nome: "hevc_vaapi_lp", codec: Codec::Hevc, famiglia: Famiglia::Vaapi, preferenza: 1 },
    DefEncoder { nome: "av1_vaapi_lp", codec: Codec::Av1, famiglia: Famiglia::Vaapi, preferenza: 1 },
    DefEncoder { nome: "libx264", codec: Codec::H264, famiglia: Famiglia::Software, preferenza: 0 },
    DefEncoder { nome: "libx265", codec: Codec::Hevc, famiglia: Famiglia::Software, preferenza: 0 },
    DefEncoder { nome: "libsvtav1", codec: Codec::Av1, famiglia: Famiglia::Software, preferenza: 0 },
    // molto più lento di SVT-AV1: solo se quello manca
    DefEncoder { nome: "libaom-av1", codec: Codec::Av1, famiglia: Famiglia::Software, preferenza: 1 },
];

pub fn cerca(nome: &str) -> Option<&'static DefEncoder> {
    ENCODER.iter().find(|d| d.nome == nome)
}

fn scala(q: u8, massimo: u32) -> String {
    let v = (q as u32 * massimo + 25) / 51;
    v.clamp(1, massimo).to_string()
}

impl DefEncoder {
    /// Il nome dell'encoder in ffmpeg.
    pub fn nome_ffmpeg(&self) -> &'static str {
        self.nome.strip_suffix("_lp").unwrap_or(self.nome)
    }

    pub fn basso_consumo(&self) -> bool {
        self.nome.ends_with("_lp")
    }

    /// La variante a basso consumo di questo encoder, se esiste.
    pub fn variante_lp(&self) -> Option<&'static DefEncoder> {
        ENCODER.iter().find(|d| d.basso_consumo() && !self.basso_consumo() && d.nome_ffmpeg() == self.nome)
    }

    /// «-c:v …», con l'eventuale modalità a basso consumo.
    pub fn argomenti_encoder(&self) -> Vec<String> {
        let mut a = vec!["-c:v".to_string(), self.nome_ffmpeg().to_string()];
        if self.basso_consumo() {
            a.extend(["-low_power".to_string(), "1".to_string()]);
        }
        a
    }

    /// Opzioni da mettere PRIMA di `-i` (scelta del dispositivo).
    pub fn argomenti_dispositivo(&self, nodo: Option<&str>) -> Vec<String> {
        match (self.famiglia, nodo) {
            (Famiglia::Vaapi, Some(n)) => vec!["-vaapi_device".into(), n.into()],
            _ => vec![],
        }
    }

    /// Coda della catena di filtri video (va in fondo, dopo scale/fps).
    /// `dieci_bit`: solo per i video HDR, che a 8 bit mostrerebbero bande nelle sfumature.
    pub fn filtro_finale(&self, dieci_bit: bool) -> &'static str {
        match (self.famiglia, dieci_bit) {
            (Famiglia::Vaapi, false) => "format=nv12,hwupload",
            (Famiglia::Vaapi, true) => "format=p010,hwupload",
            (Famiglia::Nvenc, true) => "format=p010le",
            (Famiglia::Software, true) => "format=yuv420p10le",
            // 8 bit 4:2:0: il formato che tutti i lettori digeriscono
            _ => "format=yuv420p",
        }
    }

    /// Opzioni per l'etichetta «hvc1» negli MP4 (la predefinita di ffmpeg, «hev1», non viene
    /// aperta da iPhone, Mac e QuickTime).
    ///
    /// Con «hvc1» la descrizione del video sta solo nel contenitore. ffmpeg ci mette la propria,
    /// ma con VAAPI quella vera è scritta dal driver nei fotogrammi e può essere diversa (Mesa su
    /// RX 7600: max_transform_hierarchy_depth 4 invece di 0, video irriconoscibile). Senza
    /// «global_header» ffmpeg non scrive la sua e «extract_extradata» gli passa quella del driver.
    pub fn argomenti_hvc1(&self) -> Vec<String> {
        let v: &[&str] = match self.famiglia {
            Famiglia::Vaapi => &["-flags:v", "-global_header", "-bsf:v", "extract_extradata", "-tag:v", "hvc1"],
            _ => &["-tag:v", "hvc1"],
        };
        v.iter().map(|s| s.to_string()).collect()
    }

    /// Opzioni di qualità. `q` è il valore del cursore dell'app (scala 0–51,
    /// più basso = qualità migliore), tradotto nella scala dell'encoder.
    /// NB: l'equivalenza fra le scale va tarata con prove reali nella fase del nucleo.
    pub fn argomenti_qualita(&self, q: u8) -> Vec<String> {
        let q51 = q.min(51).to_string();
        let v: Vec<&str> = match (self.famiglia, self.nome_ffmpeg()) {
            (Famiglia::Vaapi, "av1_vaapi") => return vec!["-global_quality".into(), scala(q, 255)],
            (Famiglia::Vaapi, _) => return vec!["-global_quality".into(), q51],
            (Famiglia::Nvenc, _) => {
                return ["-preset", "p5", "-rc", "vbr", "-cq", &q51, "-b:v", "0"]
                    .iter()
                    .map(|s| s.to_string())
                    .collect()
            }
            (_, "libx264") => vec!["-preset", "medium", "-crf"],
            (_, "libx265") => vec!["-preset", "medium", "-x265-params", "log-level=error", "-crf"],
            (_, "libsvtav1") => return vec!["-preset".into(), "8".into(), "-crf".into(), scala(q, 63)],
            (_, "libaom-av1") => {
                return vec![
                    "-cpu-used".into(),
                    "6".into(),
                    "-row-mt".into(),
                    "1".into(),
                    "-b:v".into(),
                    "0".into(),
                    "-crf".into(),
                    scala(q, 63),
                ]
            }
            _ => vec![],
        };
        let mut out: Vec<String> = v.into_iter().map(String::from).collect();
        out.push(q51);
        out
    }
}

#[cfg(test)]
mod test {
    use super::*;

    #[test]
    fn qualita() {
        assert_eq!(cerca("hevc_vaapi").unwrap().argomenti_qualita(32), ["-global_quality", "32"]);
        assert_eq!(cerca("av1_vaapi").unwrap().argomenti_qualita(32), ["-global_quality", "160"]);
        assert_eq!(cerca("av1_vaapi").unwrap().argomenti_qualita(0), ["-global_quality", "1"]);
        assert_eq!(
            cerca("hevc_nvenc").unwrap().argomenti_qualita(30),
            ["-preset", "p5", "-rc", "vbr", "-cq", "30", "-b:v", "0"]
        );
        assert_eq!(cerca("libx264").unwrap().argomenti_qualita(23), ["-preset", "medium", "-crf", "23"]);
        assert_eq!(
            cerca("libsvtav1").unwrap().argomenti_qualita(51),
            ["-preset", "8", "-crf", "63"]
        );
    }

    #[test]
    fn basso_consumo() {
        let n = cerca("hevc_vaapi").unwrap();
        assert_eq!(n.argomenti_encoder(), ["-c:v", "hevc_vaapi"]);
        let lp = n.variante_lp().unwrap();
        assert_eq!(lp.argomenti_encoder(), ["-c:v", "hevc_vaapi", "-low_power", "1"]);
        assert!(lp.variante_lp().is_none() && cerca("libx264").unwrap().variante_lp().is_none());
        assert_eq!(cerca("av1_vaapi_lp").unwrap().argomenti_qualita(32), ["-global_quality", "160"]);
    }

    #[test]
    fn dispositivo_e_filtro() {
        let v = cerca("h264_vaapi").unwrap();
        assert_eq!(v.argomenti_dispositivo(Some("/dev/dri/renderD128")), ["-vaapi_device", "/dev/dri/renderD128"]);
        assert_eq!(v.filtro_finale(false), "format=nv12,hwupload");
        assert_eq!(cerca("hevc_vaapi").unwrap().filtro_finale(true), "format=p010,hwupload");
        let s = cerca("libx265").unwrap();
        assert!(s.argomenti_dispositivo(Some("/dev/dri/renderD128")).is_empty());
        assert_eq!(s.filtro_finale(false), "format=yuv420p");
        assert_eq!(s.filtro_finale(true), "format=yuv420p10le");
    }

    #[test]
    fn ogni_famiglia_copre_tutti_i_codec() {
        for f in [Famiglia::Nvenc, Famiglia::Vaapi, Famiglia::Software] {
            for c in Codec::TUTTI {
                assert!(ENCODER.iter().any(|d| d.famiglia == f && d.codec == c), "{f:?} {c:?}");
            }
        }
    }
}
