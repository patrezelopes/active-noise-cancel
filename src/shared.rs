//! Estado compartilhado entre o áudio, a análise e o servidor web.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, AtomicU8};
use std::sync::mpsc::Sender;
use std::sync::Mutex;

use serde::Serialize;

use crate::classifier::ClassifierStatus;
use crate::config::Config;

pub enum Command {
    Calibrate,
    RecordNow,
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
    pub target_db: f32,
    pub gain_db: f32,
    pub calibrating: Option<String>,
    pub calibrated: bool,
    pub recording_clip: bool,
    pub clips_saved: u32,
    pub last_error: Option<String>,
    /// Última inferência do YAMNet (`null` antes da primeira).
    pub classifier: Option<ClassifierStatus>,
}

pub struct Shared {
    pub config: Mutex<Config>,
    pub config_path: PathBuf,
    pub clips_dir: PathBuf,
    pub status: Mutex<Status>,
    /// Ganho linear atual do mascaramento (bits de f32), lido pelo callback de saída.
    pub gain_bits: AtomicU32,
    /// Cor do ruído atual (índice de `NoiseColor`).
    pub color: AtomicU8,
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

    pub fn send(&self, cmd: Command) {
        let _ = self.cmd_tx.lock().unwrap().send(cmd);
    }
}
