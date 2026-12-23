//! Quale originale ha prodotto quale file, in ~/.cache/comprimi-video/prodotti.json.
//!
//! Serve quando il nome del risultato è già occupato: se il file viene dallo stesso video il
//! lavoro è già stato fatto e si salta; se viene da un altro con lo stesso nome (due DSC_0001.MOV
//! di schede o cartelle diverse) il nuovo prende un numero, «nome (2).mp4». Senza questo elenco
//! i due casi non si distinguono. Se manca o si perde, i file già esistenti vengono saltati.

use crate::lavoro::{InfoVideo, Piano};
use serde_json::{Map, Value};
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

pub struct Registro {
    file: Option<PathBuf>,
    voci: Map<String, Value>,
}

/// Riconosce un originale anche se è stato spostato: nome, dimensione e data di modifica.
fn identita(v: &InfoVideo) -> String {
    let nome = v.percorso.file_name().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
    let data = v.modificato.and_then(|m| m.duration_since(UNIX_EPOCH).ok()).map_or(0, |d| d.as_secs());
    format!("{nome}|{}|{data}", v.dimensione)
}

/// La stessa cartella scritta in due modi diversi (relativa, con un collegamento) è una sola.
fn chiave(uscita: &Path) -> String {
    let cartella = uscita.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));
    let cartella = std::fs::canonicalize(cartella).unwrap_or_else(|_| cartella.to_path_buf());
    cartella.join(uscita.file_name().unwrap_or_default()).to_string_lossy().into_owned()
}

impl Registro {
    pub fn carica() -> Registro {
        Registro::da(crate::cache::cartella().map(|d| d.join("prodotti.json")))
    }

    fn da(file: Option<PathBuf>) -> Registro {
        let voci = file
            .as_ref()
            .and_then(|f| std::fs::read_to_string(f).ok())
            .and_then(|t| serde_json::from_str::<Value>(&t).ok())
            .and_then(|v| v.as_object().cloned())
            .unwrap_or_default();
        Registro { file, voci }
    }

    /// Sceglie il nome definitivo. Falso = il risultato di questo video c'è già (`piano.uscita`).
    pub fn scegli_nome(&mut self, piano: &mut Piano, v: &InfoVideo, rifai: bool) -> bool {
        let io = identita(v);
        let base = piano.clone();
        let mut n = 1;
        loop {
            if n > 1 {
                *piano = base.clone();
                piano.numera(n);
            }
            let k = chiave(&piano.uscita);
            let originale = piano.uscita == v.percorso;
            if !piano.uscita.exists() {
                return true;
            }
            match self.voci.get(&k).and_then(|x| x.as_str()) {
                _ if originale || rifai => {}
                Some(altro) if altro != io => {}
                Some(_) => return false,
                // file di una versione precedente dell'app (o messo lì da altri): si salta, e da qui
                // in poi il nome è di questo video, così un omonimo non viene saltato anche lui
                None if n == 1 => {
                    self.voci.insert(k, io.into());
                    return false;
                }
                None => {}
            }
            n += 1;
        }
    }

    /// Da chiamare quando il risultato è stato scritto.
    pub fn fatto(&mut self, uscita: &Path, v: &InfoVideo) {
        self.voci.insert(chiave(uscita), identita(v).into());
        if self.voci.len() > 2000 {
            self.voci.retain(|k, _| Path::new(k).exists());
        }
        let Some(f) = &self.file else { return };
        if let Some(d) = f.parent() {
            let _ = std::fs::create_dir_all(d);
        }
        if let Ok(t) = serde_json::to_string_pretty(&self.voci) {
            let tmp = f.with_extension("json.tmp");
            if std::fs::write(&tmp, t).is_ok() {
                let _ = std::fs::rename(&tmp, f);
            }
        }
    }
}

#[cfg(test)]
mod test {
    use super::*;
    use crate::lavoro::{analizza_sonda, Piano};

    #[test]
    fn omonimi() {
        let d = std::env::temp_dir().join(format!("comprimi-video-registro-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        let video = |cartella: &str, dim: u64| {
            let j = r#"{"streams":[{"codec_type":"video","width":1280,"height":720}],"format":{"duration":"1"}}"#;
            analizza_sonda(j, &d.join(cartella).join("DSC_0001.MOV"), dim).unwrap()
        };
        let piano = || Piano {
            argomenti: vec!["x".into()],
            uscita: d.join("Znew_DSC_0001.mp4"),
            temporaneo: d.join("tmp_Znew_DSC_0001.mp4"),
            risoluzione: 720,
            durata: 1.0,
            note: vec![],
            previste: (1280, 720),
            finali: (1280, 720),
            data: None,
        };
        let (a, b) = (video("A", 10), video("B", 20));
        let file = d.join("prodotti.json");
        let mut r = Registro::da(Some(file.clone()));
        let fai = |r: &mut Registro, v: &InfoVideo, rifai: bool| -> Option<String> {
            let mut p = piano();
            r.scegli_nome(&mut p, v, rifai).then(|| {
                std::fs::write(&p.uscita, "x").unwrap();
                r.fatto(&p.uscita, v);
                p.uscita.file_name().unwrap().to_string_lossy().into_owned()
            })
        };
        assert_eq!(fai(&mut r, &a, false).as_deref(), Some("Znew_DSC_0001.mp4"));
        assert_eq!(fai(&mut r, &b, false).as_deref(), Some("Znew_DSC_0001 (2).mp4"));
        // a un nuovo avvio sono riconosciuti tutti e due come già fatti
        let mut r = Registro::da(Some(file));
        assert_eq!(fai(&mut r, &a, false), None);
        assert_eq!(fai(&mut r, &b, false), None);
        // ricompressione chiesta apposta: numero nuovo, niente viene sovrascritto
        assert_eq!(fai(&mut r, &a, true).as_deref(), Some("Znew_DSC_0001 (3).mp4"));
        // senza elenco (file di una versione vecchia) il primo si salta, l'omonimo no
        let mut r = Registro::da(None);
        assert_eq!(fai(&mut r, &a, false), None);
        assert_eq!(fai(&mut r, &b, false).as_deref(), Some("Znew_DSC_0001 (4).mp4"));
        std::fs::remove_dir_all(&d).unwrap();
    }
}
