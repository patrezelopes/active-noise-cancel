//! Amostras gravadas para a fase de ML.
//!
//! Cada amostra é um par `clips/<id>.wav` (mono, 16 bits, taxa do microfone) +
//! `clips/<id>.json` (metadados, rótulo e linha do tempo do detector). O áudio
//! inclui o ruído de mascaramento que estava tocando; o volume dele está em
//! `gain_db` para que o modelo possa levar isso em conta.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::mpsc::Receiver;
use std::sync::Arc;

use anyhow::{bail, Result};
use serde::{Deserialize, Serialize};

use crate::classifier::LabelScore;
use crate::shared::Shared;

pub const LABELS: [&str; 5] = ["latido", "chuva", "normal", "voz", "outro"];

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ClipMeta {
    pub id: String,
    pub created_ms: u64,
    pub duration_s: f32,
    pub sample_rate: u32,
    /// O que disparou a gravação: latido, chuva, fundo, manual.
    pub triggers: Vec<String>,
    /// Rótulo sugerido pelo detector simples.
    pub suggested: Option<String>,
    /// Rótulo confirmado por você no painel.
    pub label: Option<String>,
    pub bark_peak_db: f32,
    pub rain_excess_peak_db: Option<f32>,
    /// Só em amostras antigas (da época do mascaramento).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub masking_color: Option<String>,
    /// Passo da linha do tempo abaixo (s).
    pub timeline_step_s: f32,
    /// Nível do anti-ruído tocando no momento (dBFS); nas amostras antigas, do mascaramento.
    pub gain_db: Vec<f32>,
    pub bark_score_db: Vec<f32>,
    pub rain_excess_db: Vec<Option<f32>>,
    /// Top 5 classes do AudioSet (YAMNet) com o maior score visto na amostra.
    #[serde(default)]
    pub yamnet: Option<Vec<LabelScore>>,
}

/// Versão resumida para a listagem no painel.
#[derive(Clone, Debug, Serialize)]
pub struct ClipSummary {
    pub id: String,
    pub created_ms: u64,
    pub duration_s: f32,
    pub triggers: Vec<String>,
    pub suggested: Option<String>,
    pub label: Option<String>,
    pub bark_peak_db: f32,
    pub rain_excess_peak_db: Option<f32>,
}

impl From<&ClipMeta> for ClipSummary {
    fn from(m: &ClipMeta) -> Self {
        Self {
            id: m.id.clone(),
            created_ms: m.created_ms,
            duration_s: m.duration_s,
            triggers: m.triggers.clone(),
            suggested: m.suggested.clone(),
            label: m.label.clone(),
            bark_peak_db: m.bark_peak_db,
            rain_excess_peak_db: m.rain_excess_peak_db,
        }
    }
}

pub struct ClipJob {
    pub meta: ClipMeta,
    pub samples: Vec<f32>,
}

pub fn valid_id(id: &str) -> bool {
    !id.is_empty() && id.len() < 80 && id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

fn paths(dir: &Path, id: &str) -> (PathBuf, PathBuf) {
    (dir.join(format!("{id}.wav")), dir.join(format!("{id}.json")))
}

pub fn spawn_writer(shared: Arc<Shared>, rx: Receiver<ClipJob>) {
    std::thread::Builder::new()
        .name("gravador".into())
        .spawn(move || {
            for job in rx {
                let dir = &shared.clips_dir;
                if let Err(e) = write(dir, &job) {
                    shared.status.lock().unwrap().last_error = Some(format!("falha ao gravar amostra: {e}"));
                    continue;
                }
                shared.status.lock().unwrap().clips_saved += 1;
                let max = (shared.config().max_storage_mb * 1024.0 * 1024.0) as u64;
                if let Err(e) = prune(dir, max) {
                    eprintln!("falha ao limpar amostras: {e}");
                }
            }
        })
        .expect("thread do gravador");
}

fn write(dir: &Path, job: &ClipJob) -> Result<()> {
    std::fs::create_dir_all(dir)?;
    let (wav, json) = paths(dir, &job.meta.id);
    let spec = hound::WavSpec {
        channels: 1,
        sample_rate: job.meta.sample_rate,
        bits_per_sample: 16,
        sample_format: hound::SampleFormat::Int,
    };
    let mut w = hound::WavWriter::create(&wav, spec)?;
    for &s in &job.samples {
        w.write_sample((s.clamp(-1.0, 1.0) * i16::MAX as f32) as i16)?;
    }
    w.finalize()?;
    std::fs::write(json, serde_json::to_string(&job.meta)?)?;
    Ok(())
}

pub fn read_meta(dir: &Path, id: &str) -> Result<ClipMeta> {
    let (_, json) = paths(dir, id);
    Ok(serde_json::from_str(&std::fs::read_to_string(json)?)?)
}

/// Todas as amostras, da mais nova para a mais antiga.
pub fn list(dir: &Path) -> Vec<ClipMeta> {
    let mut out: Vec<ClipMeta> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.path().extension().is_some_and(|x| x == "json"))
        .filter_map(|e| serde_json::from_str(&std::fs::read_to_string(e.path()).ok()?).ok())
        .collect();
    out.sort_by(|a, b| b.created_ms.cmp(&a.created_ms));
    out
}

pub fn counts(clips: &[ClipMeta]) -> BTreeMap<String, usize> {
    let mut m = BTreeMap::new();
    for c in clips {
        *m.entry(c.label.clone().unwrap_or_else(|| "sem rótulo".into())).or_insert(0) += 1;
    }
    m
}

pub fn storage_bytes(dir: &Path) -> u64 {
    std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| e.metadata().ok())
        .map(|m| m.len())
        .sum()
}

pub fn set_label(dir: &Path, id: &str, label: Option<String>) -> Result<()> {
    if let Some(l) = &label {
        if !LABELS.contains(&l.as_str()) {
            bail!("rótulo inválido: {l}");
        }
    }
    let mut meta = read_meta(dir, id)?;
    meta.label = label;
    let (_, json) = paths(dir, id);
    std::fs::write(json, serde_json::to_string(&meta)?)?;
    Ok(())
}

pub fn delete(dir: &Path, id: &str) -> Result<()> {
    let (wav, json) = paths(dir, id);
    let _ = std::fs::remove_file(wav);
    std::fs::remove_file(json)?;
    Ok(())
}

/// Remove as amostras sem rótulo mais antigas até caber no limite.
fn prune(dir: &Path, max_bytes: u64) -> Result<()> {
    let mut total = storage_bytes(dir);
    if total <= max_bytes {
        return Ok(());
    }
    let mut clips = list(dir);
    clips.reverse(); // mais antigas primeiro
    for c in clips.iter().filter(|c| c.label.is_none()) {
        if total <= max_bytes {
            break;
        }
        let (wav, json) = paths(dir, &c.id);
        let size = [&wav, &json].iter().filter_map(|p| p.metadata().ok()).map(|m| m.len()).sum::<u64>();
        delete(dir, &c.id)?;
        total = total.saturating_sub(size);
    }
    Ok(())
}
