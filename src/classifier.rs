//! Thread do classificador YAMNet.
//!
//! A análise reamostra o microfone para 16 kHz e manda blocos por canal. Esta
//! thread calcula o log-mel, roda a inferência a cada 0,48 s sobre o último
//! 0,96 s, publica o resultado em `Status::classifier` e devolve os scores com
//! carimbo de tempo para a análise (usados nos metadados das amostras).
//! A inferência nunca roda no thread de áudio nem bloqueia a análise: se esta
//! thread atrasar, os blocos excedentes são descartados.

use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, Sender, SyncSender};
use std::sync::Arc;

use serde::{Deserialize, Serialize};

use crate::analysis::now_ms;
use crate::shared::Shared;
use crate::yamnet::{self, Frontend, Model};

pub const MODEL_NAME: &str = "YAMNet";
/// Classes brutas guardadas no status e nas amostras.
pub const TOP_N: usize = 5;
/// Blocos de 16 kHz enviados pela análise (0,1 s cada).
pub const BLOCK_LEN: usize = 1600;
/// Até 5 s de blocos na fila antes de começar a descartar.
const QUEUE_BLOCKS: usize = 50;

pub struct Category {
    pub key: &'static str,
    pub label: &'static str,
    /// Nomes exatos do `labels.txt`.
    pub classes: &'static [&'static str],
}

/// Categorias publicadas, sempre nesta ordem. Score = máximo das classes.
pub const CATEGORIES: [Category; 6] = [
    Category {
        key: "latido",
        label: "Latido",
        classes: &["Dog", "Bark", "Yip", "Howl", "Bow-wow", "Growling", "Whimper (dog)"],
    },
    Category { key: "chuva", label: "Chuva", classes: &["Rain", "Raindrop", "Rain on surface", "Thunderstorm"] },
    Category {
        key: "voz",
        label: "Voz",
        classes: &[
            "Speech",
            "Child speech, kid speaking",
            "Conversation",
            "Narration, monologue",
            "Babbling",
            "Shout",
            "Yell",
            "Whispering",
            "Laughter",
            "Singing",
        ],
    },
    Category {
        key: "porta",
        label: "Porta / batida",
        classes: &["Door", "Doorbell", "Slam", "Knock", "Tap", "Bang", "Thump, thud", "Sliding door", "Cupboard open or close"],
    },
    Category {
        key: "transito",
        label: "Trânsito",
        classes: &[
            "Vehicle",
            "Car",
            "Traffic noise, roadway noise",
            "Truck",
            "Bus",
            "Motorcycle",
            "Vehicle horn, car horn, honking",
            "Car passing by",
            "Engine",
        ],
    },
    Category { key: "calmo", label: "Ambiente calmo", classes: &["Silence"] },
];

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct LabelScore {
    pub label: String,
    pub score: f32,
}

#[derive(Clone, Debug, Serialize)]
pub struct CategoryScore {
    pub key: String,
    pub label: String,
    pub score: f32,
}

/// Campo `classifier` de `GET /api/status`.
#[derive(Clone, Debug, Serialize)]
pub struct ClassifierStatus {
    pub model: String,
    pub ready: bool,
    pub error: Option<String>,
    pub updated_ms: u64,
    pub categories: Vec<CategoryScore>,
    pub top: Vec<LabelScore>,
}

/// Áudio de 16 kHz; `end_at` é a posição (em amostras do microfone, contadas
/// pela análise) logo depois da última amostra do bloco.
pub struct Block {
    pub end_at: u64,
    pub samples: Vec<f32>,
}

/// Resultado de uma inferência, carimbado com o trecho do microfone que ela
/// cobre (posições em amostras, a mesma escala do histórico da análise).
pub struct ScoreRecord {
    pub start_at: u64,
    pub end_at: u64,
    pub scores: Vec<f32>,
    pub labels: Arc<Vec<String>>,
    /// Índices das classes de cada categoria (ver `category_indices`).
    pub cat_idx: Arc<Vec<Vec<usize>>>,
}

/// Lado da análise: envia os blocos e recebe os resultados.
pub struct Link {
    pub tx: SyncSender<Block>,
    pub results: Receiver<ScoreRecord>,
}

/// Índices das classes de cada categoria (na ordem de `CATEGORIES`).
pub fn category_indices(labels: &[String]) -> Vec<Vec<usize>> {
    CATEGORIES
        .iter()
        .map(|c| {
            c.classes
                .iter()
                .filter_map(|name| {
                    let i = labels.iter().position(|l| l == name);
                    if i.is_none() {
                        eprintln!("YAMNet: classe \"{name}\" não existe em labels.txt");
                    }
                    i
                })
                .collect()
        })
        .collect()
}

pub fn categories(scores: &[f32], idx: &[Vec<usize>]) -> Vec<CategoryScore> {
    CATEGORIES
        .iter()
        .zip(idx)
        .map(|(c, ix)| CategoryScore {
            key: c.key.into(),
            label: c.label.into(),
            score: ix.iter().map(|&i| scores[i]).fold(0.0, f32::max),
        })
        .collect()
}

pub fn top(scores: &[f32], labels: &[String], n: usize) -> Vec<LabelScore> {
    Model::top(scores, n).into_iter().map(|i| LabelScore { label: labels[i].clone(), score: scores[i] }).collect()
}

/// Resumo do YAMNet para uma amostra gravada: maior score de cada classe entre
/// as inferências cujo centro cai no trecho, top 5 e a categoria sugerida
/// (rótulo válido do painel, se alguma passar de 0,5).
pub fn clip_summary<'a>(
    records: impl Iterator<Item = &'a ScoreRecord>,
    start: u64,
    end: u64,
) -> Option<(Vec<LabelScore>, Option<String>)> {
    let mut max: Option<Vec<f32>> = None;
    let mut last = None;
    for r in records {
        let mid = r.start_at / 2 + r.end_at / 2;
        if mid < start || mid >= end {
            continue;
        }
        let m = max.get_or_insert_with(|| vec![0.0; r.scores.len()]);
        m.iter_mut().zip(&r.scores).for_each(|(a, &b)| *a = a.max(b));
        last = Some(r);
    }
    let (max, r) = (max?, last?);
    let suggested = categories(&max, &r.cat_idx)
        .into_iter()
        .filter(|c| c.score > 0.5)
        .max_by(|a, b| a.score.total_cmp(&b.score))
        .map(|c| category_to_clip_label(&c.key).to_string());
    Some((top(&max, &r.labels, TOP_N), suggested))
}

/// Converte a categoria do classificador num rótulo aceito pelo painel
/// (`clips::LABELS`).
fn category_to_clip_label(key: &str) -> &'static str {
    match key {
        "latido" => "latido",
        "chuva" => "chuva",
        "voz" => "voz",
        "calmo" => "normal",
        _ => "outro",
    }
}

fn not_ready(error: String) -> ClassifierStatus {
    ClassifierStatus {
        model: MODEL_NAME.into(),
        ready: false,
        error: Some(error),
        updated_ms: now_ms(),
        categories: CATEGORIES
            .iter()
            .map(|c| CategoryScore { key: c.key.into(), label: c.label.into(), score: 0.0 })
            .collect(),
        top: Vec::new(),
    }
}

/// Inicia a thread. `in_rate` é a taxa do microfone (para converter posições).
pub fn spawn(shared: Arc<Shared>, model_dir: Option<PathBuf>, in_rate: u32) -> Link {
    let (tx, rx) = mpsc::sync_channel::<Block>(QUEUE_BLOCKS);
    let (res_tx, results) = mpsc::channel();
    std::thread::Builder::new()
        .name("classificador".into())
        .spawn(move || {
            let model = yamnet::find_model_dir(model_dir.as_deref()).and_then(|d| Model::load(&d).map(|m| (d, m)));
            let (dir, model) = match model {
                Ok(m) => m,
                Err(e) => {
                    let msg = format!("classificador desligado: {e:#}");
                    eprintln!("{msg}");
                    shared.status.lock().unwrap().classifier = Some(not_ready(msg));
                    return; // o canal fecha e a análise para de reamostrar
                }
            };
            let saida = if model.output_is_logits() { "logits + sigmoide" } else { "probabilidades" };
            println!("Modelo:    {} ({}; saída: {saida})", MODEL_NAME, dir.display());
            run(shared, model, in_rate, rx, res_tx);
        })
        .expect("thread do classificador");
    Link { tx, results }
}

fn run(shared: Arc<Shared>, model: Model, in_rate: u32, rx: Receiver<Block>, res_tx: Sender<ScoreRecord>) {
    let labels = Arc::new(model.labels.clone());
    let idx = Arc::new(category_indices(&labels));
    let ratio = in_rate as f64 / yamnet::SAMPLE_RATE as f64;
    let patch_len = ((yamnet::WIN + (yamnet::PATCH_FRAMES - 1) * yamnet::HOP) as f64 * ratio) as u64;
    let mut fe = Frontend::new();
    for block in rx {
        let n = block.samples.len();
        for (k, &s) in block.samples.iter().enumerate() {
            let Some(patch) = fe.push(s) else { continue };
            let end_at = block.end_at.saturating_sub(((n - 1 - k) as f64 * ratio) as u64);
            let scores = match model.infer(&patch) {
                Ok(s) => s,
                Err(e) => {
                    shared.status.lock().unwrap().classifier = Some(not_ready(format!("falha na inferência: {e:#}")));
                    continue;
                }
            };
            let at_ms = now_ms();
            let st = ClassifierStatus {
                model: MODEL_NAME.into(),
                ready: true,
                error: None,
                updated_ms: at_ms,
                categories: categories(&scores, &idx),
                top: top(&scores, &labels, TOP_N),
            };
            shared.status.lock().unwrap().classifier = Some(st);
            let rec = ScoreRecord { start_at: end_at.saturating_sub(patch_len), end_at, scores, labels: labels.clone(), cat_idx: idx.clone() };
            if res_tx.send(rec).is_err() {
                return;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn todas_as_classes_existem() {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("models/yamnet/labels.txt");
        let labels: Vec<String> = std::fs::read_to_string(path).unwrap().lines().map(String::from).collect();
        let idx = category_indices(&labels);
        for (c, ix) in CATEGORIES.iter().zip(&idx) {
            assert_eq!(ix.len(), c.classes.len(), "categoria {}", c.key);
        }
    }

    #[test]
    fn resumo_da_amostra() {
        let mut labels: Vec<String> = (0..yamnet::N_CLASSES).map(|i| format!("c{i}")).collect();
        labels[70] = "Bark".into();
        let labels = Arc::new(labels);
        let mut cat_idx = vec![Vec::new(); CATEGORIES.len()];
        cat_idx[0] = vec![70];
        let cat_idx = Arc::new(cat_idx);
        let rec = |start_at, score: f32| {
            let mut scores = vec![0.01; yamnet::N_CLASSES];
            scores[70] = score;
            ScoreRecord { start_at, end_at: start_at + 100, scores, labels: labels.clone(), cat_idx: cat_idx.clone() }
        };
        let recs = [rec(0, 0.3), rec(50, 0.9), rec(1000, 0.95)];
        let (top, sug) = clip_summary(recs.iter(), 0, 200).unwrap();
        assert_eq!(top[0], LabelScore { label: "Bark".into(), score: 0.9 });
        assert_eq!(top.len(), TOP_N);
        assert_eq!(sug.as_deref(), Some("latido"));
        assert!(clip_summary(recs.iter(), 5000, 6000).is_none());
    }
}
