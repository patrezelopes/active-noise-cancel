//! Estado compartilhado entre o áudio, a análise e o servidor web.

use std::path::PathBuf;
use std::sync::mpsc::Sender;
use std::sync::Mutex;

use serde::Serialize;

use crate::anc::{AncControl, AncStatus};
use crate::classifier::ClassifierStatus;
use crate::config::Config;

pub enum Command {
    RecordNow,
}

/// Quantos eventos o painel mostra.
pub const MAX_EVENTS: usize = 20;

/// Uma detecção, para o registro de eventos do painel.
#[derive(Clone, Debug, Serialize)]
pub struct Event {
    /// Quando (ms desde 1970).
    pub t_ms: u64,
    /// "latido", "chuva", "voz", "porta", "transito" ou "calmo".
    pub kind: String,
    /// "energia": valor do detector em dB; "yamnet": probabilidade 0..1.
    pub score: f32,
    /// "energia" ou "yamnet".
    pub source: String,
    /// Sempre "detectado" (a detecção é informativa; o cancelador não depende dela).
    pub action: String,
    /// Mantido por compatibilidade com o painel; sempre None.
    pub level_db: Option<f32>,
}

#[derive(Clone, Debug, Serialize, Default)]
pub struct Status {
    pub input_device: String,
    pub output_device: String,
    pub sample_rate: u32,
    pub input_db: f32,
    pub band_freqs: Vec<f32>,
    pub bands_db: Vec<f32>,
    pub bark_score_db: f32,
    pub bark_active: bool,
    pub bark_count: u32,
    pub rain_excess_db: Option<f32>,
    pub rain_active: bool,
    pub recording_clip: bool,
    pub clips_saved: u32,
    pub last_error: Option<String>,
    /// Últimas detecções, a mais nova primeiro.
    pub events: Vec<Event>,
    /// Última inferência do YAMNet (`null` antes da primeira).
    pub classifier: Option<ClassifierStatus>,
    /// Estado do cancelador (fase oposta).
    pub anc: AncStatus,
    /// Vezes em que o cancelador ficou sem amostra do microfone (quebra o alinhamento; recalibre se crescer).
    pub audio_underruns: u64,
    /// Tons estáveis detectados no microfone (Hz), usados pelo modo "tons".
    pub tones_hz: Vec<f32>,
}

/// Espectro fino dos graves (GET /api/spectrum), atualizado a cada ~2 s.
#[derive(Clone, Debug, Serialize, Default)]
pub struct FineSpectrum {
    pub updated_ms: u64,
    /// Centro de cada ponto (Hz, escala log de 30 Hz a 1,5 kHz).
    pub freqs: Vec<f32>,
    /// Nível de cada ponto (dB, média de ~4 s; máximo dos bins do trecho).
    pub db: Vec<f32>,
    pub tones_hz: Vec<f32>,
    pub band_hz: f32,
}

pub struct Shared {
    pub config: Mutex<Config>,
    pub config_path: PathBuf,
    pub clips_dir: PathBuf,
    pub status: Mutex<Status>,
    pub spectrum: Mutex<FineSpectrum>,
    /// Controles do cancelador, lidos sem locks pelo callback de saída.
    pub anc: AncControl,
    pub cmd_tx: Mutex<Sender<Command>>,
}

impl Shared {
    pub fn config(&self) -> Config {
        self.config.lock().unwrap().clone()
    }

    pub fn save_config(&self, cfg: Config) {
        if let Err(e) = cfg.save(&self.config_path) {
            self.status.lock().unwrap().last_error = Some(format!("falha ao salvar config: {e}"));
        }
        *self.config.lock().unwrap() = cfg;
    }

    /// Registra uma detecção no topo da lista de eventos.
    pub fn push_event(&self, ev: Event) {
        let mut st = self.status.lock().unwrap();
        st.events.insert(0, ev);
        st.events.truncate(MAX_EVENTS);
    }

    pub fn send(&self, cmd: Command) {
        let _ = self.cmd_tx.lock().unwrap().send(cmd);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    #[test]
    fn eventos_mais_novos_primeiro_e_limitados() {
        let (tx, _rx) = mpsc::channel();
        let s = Shared {
            config: Mutex::new(Config::default()),
            config_path: PathBuf::new(),
            clips_dir: PathBuf::new(),
            status: Mutex::new(Status::default()),
            spectrum: Mutex::new(FineSpectrum::default()),
            anc: AncControl::new(&Default::default(), false),
            cmd_tx: Mutex::new(tx),
        };
        for i in 0..25 {
            s.push_event(Event {
                t_ms: i,
                kind: "latido".into(),
                score: 15.0,
                source: "energia".into(),
                action: "detectado".into(),
                level_db: None,
            });
        }
        let ev = s.status.lock().unwrap().events.clone();
        assert_eq!(ev.len(), MAX_EVENTS);
        assert_eq!(ev[0].t_ms, 24);
        assert_eq!(ev[MAX_EVENTS - 1].t_ms, 5);
    }
}
