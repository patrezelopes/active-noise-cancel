//! YAMNet: classificador de sons do AudioSet (521 classes).
//!
//! O modelo (`models/yamnet/yamnet.onnx` + `yamnet.data`) é a conversão da
//! Qualcomm AI Hub do port PyTorch `torch_audioset`. Ele recebe um patch log-mel
//! [1, 1, 96, 64] e devolve [1, 521]. O frontend abaixo reproduz o do YAMNet
//! original (tensorflow/models, research/audioset/yamnet, `features.py` e
//! `params.py`):
//!
//! - áudio mono 16 kHz;
//! - STFT com janela Hann periódica de 400 amostras (25 ms), salto 160 (10 ms),
//!   FFT de 512, sem preenchimento no fim; espectrograma de magnitude;
//! - matriz mel igual a `tf.signal.linear_to_mel_weight_matrix` (64 bandas,
//!   125–7500 Hz, mel HTK);
//! - `log(mel + 0.001)`;
//! - patches de 96 quadros (0,96 s) avançando 48 quadros (0,48 s).

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{bail, Context, Result};
use rustfft::num_complex::Complex;
use rustfft::{Fft, FftPlanner};
use tract_onnx::prelude::*;

pub const SAMPLE_RATE: u32 = 16_000;
pub const WIN: usize = 400;
pub const HOP: usize = 160;
pub const FFT_LEN: usize = 512;
pub const N_BINS: usize = FFT_LEN / 2 + 1;
pub const N_MELS: usize = 64;
pub const MEL_LO_HZ: f64 = 125.0;
pub const MEL_HI_HZ: f64 = 7500.0;
pub const LOG_OFFSET: f32 = 0.001;
pub const PATCH_FRAMES: usize = 96;
pub const PATCH_HOP: usize = 48;
pub const N_CLASSES: usize = 521;

/// Patch log-mel: 96 quadros × 64 bandas, quadro a quadro.
pub type Patch = Vec<f32>;

// ------------------------------------------------------------ frontend

fn hz_to_mel(hz: f64) -> f64 {
    1127.0 * (1.0 + hz / 700.0).ln()
}

/// Mesma conta de `tf.signal.linear_to_mel_weight_matrix`: os triângulos são
/// calculados no domínio mel e o bin DC fica zerado. Resultado [N_BINS][N_MELS].
pub fn mel_matrix() -> Vec<[f32; N_MELS]> {
    let nyquist = SAMPLE_RATE as f64 / 2.0;
    let lo = hz_to_mel(MEL_LO_HZ);
    let hi = hz_to_mel(MEL_HI_HZ);
    let edges: Vec<f64> = (0..N_MELS + 2).map(|i| lo + (hi - lo) * i as f64 / (N_MELS + 1) as f64).collect();
    let mut m = vec![[0f32; N_MELS]; N_BINS];
    for (k, row) in m.iter_mut().enumerate().skip(1) {
        let mel = hz_to_mel(nyquist * k as f64 / (N_BINS - 1) as f64);
        for (b, w) in row.iter_mut().enumerate() {
            let (l, c, u) = (edges[b], edges[b + 1], edges[b + 2]);
            let down = (mel - l) / (c - l);
            let up = (u - mel) / (u - c);
            *w = down.min(up).max(0.0) as f32;
        }
    }
    m
}

/// Frontend em streaming: recebe áudio de 16 kHz e entrega um patch a cada
/// 48 quadros novos (depois dos 96 iniciais).
pub struct Frontend {
    fft: Arc<dyn Fft<f32>>,
    window: Vec<f32>,
    mel: Vec<[f32; N_MELS]>,
    buf: Vec<Complex<f32>>,
    scratch: Vec<Complex<f32>>,
    pending: Vec<f32>,
    frames: VecDeque<[f32; N_MELS]>,
    frames_total: u64,
}

impl Default for Frontend {
    fn default() -> Self {
        Self::new()
    }
}

impl Frontend {
    pub fn new() -> Self {
        let fft = FftPlanner::new().plan_fft_forward(FFT_LEN);
        // Hann periódica (padrão de tf.signal.hann_window).
        let window = (0..WIN)
            .map(|i| (0.5 - 0.5 * (std::f64::consts::TAU * i as f64 / WIN as f64).cos()) as f32)
            .collect();
        let scratch_len = fft.get_inplace_scratch_len();
        Self {
            fft,
            window,
            mel: mel_matrix(),
            buf: vec![Complex::default(); FFT_LEN],
            scratch: vec![Complex::default(); scratch_len],
            pending: Vec::with_capacity(WIN + HOP),
            frames: VecDeque::with_capacity(PATCH_FRAMES + 1),
            frames_total: 0,
        }
    }

    /// Adiciona uma amostra; devolve um patch quando completar um.
    pub fn push(&mut self, s: f32) -> Option<Patch> {
        self.pending.push(s);
        if self.pending.len() < WIN {
            return None;
        }
        self.compute_frame();
        self.pending.drain(..HOP);
        let n = self.frames_total;
        let p = PATCH_FRAMES as u64;
        if n >= p && (n - p) % PATCH_HOP as u64 == 0 {
            Some(self.frames.iter().flat_map(|f| f.iter().copied()).collect())
        } else {
            None
        }
    }

    fn compute_frame(&mut self) {
        for (i, c) in self.buf.iter_mut().enumerate() {
            *c = if i < WIN { Complex::new(self.pending[i] * self.window[i], 0.0) } else { Complex::default() };
        }
        self.fft.process_with_scratch(&mut self.buf, &mut self.scratch);
        let mut frame = [0f32; N_MELS];
        for (k, row) in self.mel.iter().enumerate().skip(1) {
            let mag = self.buf[k].norm();
            for (f, w) in frame.iter_mut().zip(row) {
                *f += mag * w;
            }
        }
        for f in frame.iter_mut() {
            *f = (*f + LOG_OFFSET).ln();
        }
        if self.frames.len() == PATCH_FRAMES {
            self.frames.pop_front();
        }
        self.frames.push_back(frame);
        self.frames_total += 1;
    }
}

/// Todos os patches de uma forma de onda de 16 kHz (como no YAMNet original).
#[cfg(test)]
pub fn patches(wave: &[f32]) -> Vec<Patch> {
    let mut fe = Frontend::new();
    wave.iter().filter_map(|&s| fe.push(s)).collect()
}

// ------------------------------------------------------------ reamostrador

/// Reamostrador em streaming para 16 kHz: FIR passa-baixa janelado (Blackman,
/// 64 coeficientes, corte ~7,6 kHz) na taxa de entrada, seguido de interpolação
/// linear fracionária.
pub struct Resampler {
    taps: Vec<f32>,
    ring: Vec<f32>,
    pos: usize,
    /// Amostras de entrada por amostra de saída.
    step: f64,
    /// Posição da próxima saída, medida a partir da amostra filtrada anterior.
    frac: f64,
    prev: f32,
}

const N_TAPS: usize = 64;

impl Resampler {
    pub fn new(in_rate: u32) -> Self {
        let cutoff = 7600f64.min(0.475 * in_rate as f64) / in_rate as f64; // ciclos/amostra
        let mid = (N_TAPS - 1) as f64 / 2.0;
        let mut taps: Vec<f64> = (0..N_TAPS)
            .map(|i| {
                let x = i as f64 - mid;
                let sinc = if x == 0.0 {
                    2.0 * cutoff
                } else {
                    (std::f64::consts::TAU * cutoff * x).sin() / (std::f64::consts::PI * x)
                };
                let t = std::f64::consts::TAU * i as f64 / (N_TAPS - 1) as f64;
                let blackman = 0.42 - 0.5 * t.cos() + 0.08 * (2.0 * t).cos();
                sinc * blackman
            })
            .collect();
        let sum: f64 = taps.iter().sum();
        taps.iter_mut().for_each(|t| *t /= sum);
        Self {
            taps: taps.into_iter().map(|t| t as f32).collect(),
            ring: vec![0.0; N_TAPS],
            pos: 0,
            step: in_rate as f64 / SAMPLE_RATE as f64,
            frac: 0.0,
            prev: 0.0,
        }
    }

    /// Recebe uma amostra na taxa de entrada; acrescenta a `out` as saídas de
    /// 16 kHz que ficaram prontas (zero, uma ou mais).
    #[inline]
    pub fn push(&mut self, s: f32, out: &mut Vec<f32>) {
        self.ring[self.pos] = s;
        self.pos = (self.pos + 1) % N_TAPS;
        // o anel, a partir de `pos`, vai da amostra mais antiga à mais nova
        let (old, new) = self.ring.split_at(self.pos);
        let y: f32 = new.iter().chain(old).zip(&self.taps).map(|(a, b)| a * b).sum();
        while self.frac <= 1.0 {
            out.push(self.prev + (y - self.prev) * self.frac as f32);
            self.frac += self.step;
        }
        self.frac -= 1.0;
        self.prev = y;
    }
}

// ------------------------------------------------------------ modelo

pub struct Model {
    plan: Arc<TypedRunnableModel>,
    pub labels: Vec<String>,
    /// A saída do modelo é logit (precisa de sigmoide)?
    logits: bool,
}

impl Model {
    /// Carrega `yamnet.onnx` (com os pesos externos em `yamnet.data`, na mesma
    /// pasta) e `labels.txt`.
    pub fn load(dir: &Path) -> Result<Self> {
        let onnx = dir.join("yamnet.onnx");
        let labels: Vec<String> = std::fs::read_to_string(dir.join("labels.txt"))
            .with_context(|| format!("não consegui ler {}", dir.join("labels.txt").display()))?
            .lines()
            .map(|l| l.trim().to_string())
            .filter(|l| !l.is_empty())
            .collect();
        if labels.len() != N_CLASSES {
            bail!("labels.txt tem {} classes, esperava {N_CLASSES}", labels.len());
        }
        let plan = tract_onnx::onnx()
            .model_for_path(&onnx)
            .with_context(|| format!("não consegui ler o modelo {}", onnx.display()))?
            .with_input_fact(0, f32::fact([1, 1, PATCH_FRAMES, N_MELS]).into())?
            .into_optimized()?
            .into_runnable()?;
        let mut model = Self { plan, labels, logits: false };
        // Detecta se a saída já é probabilidade: com silêncio e ruído, alguma
        // saída fora de [0, 1] indica logits.
        let silence = vec![LOG_OFFSET.ln(); PATCH_FRAMES * N_MELS];
        let raw = model.run_raw(&silence)?;
        model.logits = raw.iter().any(|&v| !(0.0..=1.0).contains(&v));
        Ok(model)
    }

    fn run_raw(&self, patch: &[f32]) -> Result<Vec<f32>> {
        if patch.len() != PATCH_FRAMES * N_MELS {
            bail!("patch com tamanho errado: {}", patch.len());
        }
        let input = tract_ndarray::Array4::from_shape_vec((1, 1, PATCH_FRAMES, N_MELS), patch.to_vec())?;
        let out = self.plan.run(tvec!(Tensor::from(input).into()))?;
        let scores: Vec<f32> = out[0].to_plain_array_view::<f32>()?.iter().copied().collect();
        if scores.len() != N_CLASSES {
            bail!("saída do modelo com {} valores, esperava {N_CLASSES}", scores.len());
        }
        Ok(scores)
    }

    /// Scores (0..1) das 521 classes para um patch.
    pub fn infer(&self, patch: &[f32]) -> Result<Vec<f32>> {
        let mut s = self.run_raw(patch)?;
        if self.logits {
            s.iter_mut().for_each(|v| *v = 1.0 / (1.0 + (-*v).exp()));
        }
        Ok(s)
    }

    pub fn output_is_logits(&self) -> bool {
        self.logits
    }

    /// Índices das `n` classes de maior score.
    pub fn top(scores: &[f32], n: usize) -> Vec<usize> {
        let mut idx: Vec<usize> = (0..scores.len()).collect();
        idx.sort_by(|&a, &b| scores[b].total_cmp(&scores[a]));
        idx.truncate(n);
        idx
    }
}

/// Procura a pasta do modelo: `--model-dir`, depois
/// `$XDG_DATA_HOME/mascarador/models/yamnet`, `<executável>/../../models/yamnet`
/// e `./models/yamnet`.
pub fn find_model_dir(cli: Option<&Path>) -> Result<PathBuf> {
    let ok = |d: &Path| d.join("yamnet.onnx").is_file();
    if let Some(d) = cli {
        if ok(d) {
            return Ok(d.to_path_buf());
        }
        bail!("modelo YAMNet não encontrado em {} (falta yamnet.onnx)", d.display());
    }
    let mut cands = vec![crate::config::default_data_dir().join("models").join("yamnet")];
    if let Some(exe_dir) = std::env::current_exe().ok().and_then(|p| p.parent().map(Path::to_path_buf)) {
        cands.push(exe_dir.join("../../models/yamnet"));
    }
    cands.push(PathBuf::from("models/yamnet"));
    match cands.iter().find(|d| ok(d)) {
        Some(d) => Ok(d.clone()),
        None => bail!(
            "modelo YAMNet não encontrado (procurei em {})",
            cands.iter().map(|d| d.display().to_string()).collect::<Vec<_>>().join(", ")
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    fn model() -> Model {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("models/yamnet");
        let m = Model::load(&dir).expect("carregar modelo");
        println!("saída do modelo é logit: {}", m.output_is_logits());
        m
    }

    /// Classifica e devolve os nomes do top 3 (média dos patches).
    fn top3(m: &Model, wave: &[f32], caso: &str) -> Vec<String> {
        let ps = patches(wave);
        assert!(!ps.is_empty());
        let mut acc = vec![0f32; N_CLASSES];
        let mut total = 0.0;
        for p in &ps {
            let t0 = Instant::now();
            let s = m.infer(p).unwrap();
            total += t0.elapsed().as_secs_f64();
            acc.iter_mut().zip(&s).for_each(|(a, b)| *a += b / ps.len() as f32);
        }
        let top: Vec<String> = Model::top(&acc, 3).into_iter().map(|i| m.labels[i].clone()).collect();
        let shown: Vec<String> = Model::top(&acc, 3).into_iter().map(|i| format!("{} {:.3}", m.labels[i], acc[i])).collect();
        println!("{caso}: {} patch(es), {:.1} ms/patch, top 3: {}", ps.len(), total * 1000.0 / ps.len() as f64, shown.join(" | "));
        top
    }

    fn sine(rate: u32, hz: f32, secs: f32, amp: f32) -> Vec<f32> {
        (0..(rate as f32 * secs) as usize)
            .map(|i| amp * (std::f32::consts::TAU * hz * i as f32 / rate as f32).sin())
            .collect()
    }

    #[test]
    fn mel_matrix_como_tf() {
        let m = mel_matrix();
        assert_eq!(m.len(), N_BINS);
        assert!(m[0].iter().all(|&w| w == 0.0));
        // nenhum peso abaixo de 125 Hz ou acima de 7500 Hz
        let hz = |k: usize| 8000.0 * k as f64 / 256.0;
        for (k, row) in m.iter().enumerate() {
            if hz(k) <= MEL_LO_HZ || hz(k) >= MEL_HI_HZ {
                assert!(row.iter().all(|&w| w == 0.0), "bin {k}");
            }
            assert!(row.iter().all(|&w| (0.0..=1.0).contains(&w)));
        }
        // todas as bandas recebem algum bin
        for b in 0..N_MELS {
            assert!(m.iter().any(|r| r[b] > 0.0), "banda {b} vazia");
        }
    }

    #[test]
    fn frontend_quadros_e_patches() {
        // 1 s = 98 quadros → 1 patch; 1,5 s = 148 quadros → 2 patches
        assert_eq!(patches(&vec![0.0; 16_000]).len(), 1);
        assert_eq!(patches(&vec![0.0; 24_000]).len(), 2);
        let p = &patches(&vec![0.0; 16_000])[0];
        assert!(p.iter().all(|&v| (v - LOG_OFFSET.ln()).abs() < 1e-6));
    }

    #[test]
    fn seno_1khz() {
        let m = model();
        let top = top3(&m, &sine(16_000, 1000.0, 1.0, 0.5), "seno 1 kHz");
        assert!(top.iter().any(|l| l == "Sine wave"), "{top:?}");
    }

    #[test]
    fn ruido_branco() {
        let m = model();
        let mut rng = crate::dsp::Rng::new(12345);
        let wave: Vec<f32> = (0..16_000).map(|_| 0.1 * rng.next_f32()).collect();
        let top = top3(&m, &wave, "ruído branco");
        assert!(top.iter().any(|l| l == "White noise" || l == "Static" || l == "Pink noise"), "{top:?}");
    }

    #[test]
    fn silencio() {
        let m = model();
        let top = top3(&m, &vec![0.0; 16_000], "silêncio");
        assert_eq!(top[0], "Silence", "{top:?}");
    }

    #[test]
    fn reamostrador_mantem_frequencia() {
        for rate in [44_100, 48_000] {
            let input = sine(rate, 1000.0, 2.0, 0.5);
            let mut r = Resampler::new(rate);
            let mut out = Vec::new();
            input.iter().for_each(|&s| r.push(s, &mut out));
            let expected = 2.0 * SAMPLE_RATE as f32;
            assert!((out.len() as f32 - expected).abs() <= 2.0, "{} amostras", out.len());
            // conta cruzamentos por zero (subindo) depois do transitório do FIR
            let tail = &out[1600..];
            let ups = tail.windows(2).filter(|w| w[0] < 0.0 && w[1] >= 0.0).count();
            let hz = ups as f32 / (tail.len() as f32 / SAMPLE_RATE as f32);
            println!("reamostrador {rate} → 16000: {} amostras, {hz:.1} Hz", out.len());
            assert!((hz - 1000.0).abs() < 5.0, "{hz} Hz");
            // amplitude preservada (passa-faixa)
            let peak = tail.iter().fold(0f32, |a, &b| a.max(b.abs()));
            assert!((peak - 0.5).abs() < 0.03, "pico {peak}");
        }
        // acima de 8 kHz é atenuado
        let mut r = Resampler::new(48_000);
        let mut out = Vec::new();
        sine(48_000, 12_000.0, 1.0, 0.5).iter().for_each(|&s| r.push(s, &mut out));
        let peak = out[800..].iter().fold(0f32, |a, &b| a.max(b.abs()));
        assert!(peak < 0.01, "12 kHz vazou: {peak}");
    }
}

