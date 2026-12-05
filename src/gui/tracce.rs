//! Opzioni di un singolo video: nome del file in uscita, tracce audio, sottotitoli e capovolgimento.

use super::Voce;
use crate::i18n::{t, tf};
use crate::lavoro::{Opzioni, Regola, Traccia};
use adw::prelude::*;
use std::rc::Rc;

/// Le scelte fatte a mano su un file. None = vale l'impostazione generale.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct SceltaFile {
    pub audio: Option<Vec<usize>>,
    pub sottotitoli: Option<Vec<usize>>,
    pub capovolgi: bool,
    /// Nome del file in uscita, senza estensione; None = automatico
    pub nome: Option<String>,
}

impl SceltaFile {
    /// Le opzioni generali con le scelte di questo file al posto delle regole.
    pub fn applica(&self, o: &Opzioni) -> Opzioni {
        let mut o = o.clone();
        if let Some(v) = &self.audio {
            o.tracce_audio = if v.is_empty() { Regola::Nessuna } else { Regola::Indici(v.clone()) };
        }
        if let Some(v) = &self.sottotitoli {
            o.sottotitoli = if v.is_empty() { Regola::Nessuna } else { Regola::Indici(v.clone()) };
        }
        o.capovolgi = self.capovolgi;
        o.nome = self.nome.clone();
        o
    }

    /// Breve riassunto per la riga del file (vuoto se non c'è nulla di particolare).
    pub fn riassunto(&self) -> String {
        let mut p = Vec::new();
        if let Some(n) = &self.nome {
            p.push(format!("→ {n}"));
        }
        if let Some(v) = &self.audio {
            p.push(tf("🔊 {} audio", &[&v.len()]));
        }
        if let Some(v) = &self.sottotitoli {
            p.push(tf("💬 {} sott.", &[&v.len()]));
        }
        if self.capovolgi {
            p.push("↔".to_string());
        }
        p.join(" · ")
    }
}

fn riga_traccia(tr: &Traccia, attiva: bool, sottotitolo: bool) -> adw::SwitchRow {
    let mut dettagli = Vec::new();
    if tr.predefinita {
        dettagli.push(t("predefinita"));
    }
    if tr.forzata {
        dettagli.push(t("forzata"));
    }
    if sottotitolo && tr.a_immagine() && tr.codec != "?" {
        dettagli.push(t("a immagine: il risultato sarà un MKV"));
    }
    let r = adw::SwitchRow::builder()
        .title(glib_escape(&format!("#{} · {}", tr.indice + 1, tr.descrizione())))
        .active(attiva)
        .build();
    if !dettagli.is_empty() {
        r.set_subtitle(&dettagli.join(" · "));
    }
    r
}

fn glib_escape(s: &str) -> String {
    gtk::glib::markup_escape_text(s).to_string()
}

/// `generali`: le opzioni della finestra principale, per partire dalle tracce che terrebbero.
pub fn apri(padre: &impl IsA<gtk::Widget>, voce: Rc<Voce>, generali: Opzioni, al_cambio: Rc<dyn Fn()>) {
    let nome = voce.info.percorso.file_name().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
    let d = adw::Dialog::builder()
        .title(nome.clone())
        .content_width(560)
        .content_height(620)
        .build();
    let vista = adw::ToolbarView::new();
    let testata = adw::HeaderBar::new();
    let btn_ripristina = gtk::Button::builder()
        .label(t("Ripristina"))
        .tooltip_text(t("Torna alle impostazioni generali per questo file"))
        .build();
    testata.pack_start(&btn_ripristina);
    vista.add_top_bar(&testata);
    let pagina = adw::PreferencesPage::new();
    vista.set_content(Some(&pagina));
    d.set_child(Some(&vista));

    let attuale = voce.scelta.borrow().clone();
    let audio_ora = match &attuale.audio {
        Some(v) => v.clone(),
        None => generali.tracce_audio.applica(&voce.info.tracce_audio),
    };
    let sott_ora = match &attuale.sottotitoli {
        Some(v) => v.clone(),
        None => generali.sottotitoli.applica(&voce.info.sottotitoli),
    };

    let g_nome = adw::PreferencesGroup::builder()
        .title(t("File in uscita"))
        .description(t("Vuoto = nome automatico (prefisso + nome originale + suffisso). L'estensione la aggiunge l'app."))
        .build();
    let row_nome = adw::EntryRow::builder().title(t("Nome del file")).build();
    row_nome.set_text(attuale.nome.as_deref().unwrap_or(""));
    let btn_base = gtk::Button::builder()
        .icon_name("edit-paste-symbolic")
        .tooltip_text(t("Parti dal nome dell'originale"))
        .valign(gtk::Align::Center)
        .build();
    btn_base.add_css_class("flat");
    {
        let row_nome = row_nome.clone();
        let base = voce.info.percorso.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
        btn_base.connect_clicked(move |_| {
            row_nome.set_text(&base);
            row_nome.grab_focus();
            row_nome.set_position(-1);
        });
    }
    row_nome.add_suffix(&btn_base);
    g_nome.add(&row_nome);
    pagina.add(&g_nome);

    let g_audio = adw::PreferencesGroup::builder().title("Audio").build();
    let righe_audio: Vec<(usize, adw::SwitchRow)> = voce
        .info
        .tracce_audio
        .iter()
        .map(|tr| (tr.indice, riga_traccia(tr, audio_ora.contains(&tr.indice), false)))
        .collect();
    if righe_audio.is_empty() {
        g_audio.set_description(Some(t("Nessuna traccia audio")));
    }
    for (_, r) in &righe_audio {
        g_audio.add(r);
    }
    pagina.add(&g_audio);

    let g_sott = adw::PreferencesGroup::builder().title(t("Sottotitoli")).build();
    let righe_sott: Vec<(usize, adw::SwitchRow)> = voce
        .info
        .sottotitoli
        .iter()
        .map(|tr| (tr.indice, riga_traccia(tr, sott_ora.contains(&tr.indice), true)))
        .collect();
    if righe_sott.is_empty() {
        g_sott.set_description(Some(t("Nessun sottotitolo")));
    } else {
        g_sott.set_description(Some(t("Con i tagli i sottotitoli non vengono inclusi")));
    }
    for (_, r) in &righe_sott {
        g_sott.add(r);
    }
    pagina.add(&g_sott);

    let g_video = adw::PreferencesGroup::builder().title("Video").build();
    let row_capovolgi = adw::SwitchRow::builder()
        .title(t("Capovolgi in orizzontale"))
        .subtitle(t("Immagine specchiata: la sinistra diventa la destra"))
        .active(attuale.capovolgi)
        .build();
    g_video.add(&row_capovolgi);
    pagina.add(&g_video);

    let accese = |righe: &[(usize, adw::SwitchRow)]| -> Vec<usize> {
        righe.iter().filter(|(_, r)| r.is_active()).map(|(i, _)| *i).collect()
    };

    let ripristina = Rc::new(std::cell::Cell::new(false));
    {
        let ripristina = ripristina.clone();
        let d2 = d.clone();
        btn_ripristina.connect_clicked(move |_| {
            ripristina.set(true);
            d2.close();
        });
    }

    let v = voce.clone();
    d.connect_closed(move |_| {
        let nuova = if ripristina.get() {
            SceltaFile::default()
        } else {
            let a = accese(&righe_audio);
            let s = accese(&righe_sott);
            // si ricorda una scelta solo se è diversa da quella che darebbero le regole generali
            SceltaFile {
                audio: (a != generali.tracce_audio.applica(&v.info.tracce_audio)).then_some(a),
                sottotitoli: (s != generali.sottotitoli.applica(&v.info.sottotitoli)).then_some(s),
                capovolgi: row_capovolgi.is_active(),
                nome: Some(crate::lavoro::pulisci_nome(&row_nome.text())).filter(|n| !n.is_empty()),
            }
        };
        *v.scelta.borrow_mut() = nuova;
        al_cambio();
    });
    d.present(Some(padre));
}
