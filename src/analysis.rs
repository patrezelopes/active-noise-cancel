//! Análise do microfone (informativa): espectro, detector de latido/chuva,
//! classificador YAMNet, registro de eventos e gravação de amostras para treino.
//! O cancelamento em si roda no callback de saída (`anc.rs`) e não depende daqui.

use std::collections::VecDeque;
use std::sync::atomic::Ordering;
use std::sync::mpsc::{Receiver, Sender, TrySendError};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use ringbuf::traits::Consumer;
use ringbuf::HeapCons;
use rustfft::num_complex::Complex;
use rustfft::{Fft, FftPlanner};

use crate::classifier::{self, Block, ScoreRecord};
use crate::clips::{ClipJob, ClipMeta};
use crate::config::Config;
use crate::dsp::power_db;
use crate::shared::{Command, Event, FineSpectrum, Shared};
use crate::yamnet::Resampler;

const N: usize = 1024;
const HOP: usize = 512;
const N_BANDS: usize = 24;
/// Segundos de áudio mantidos em memória para recortar amostras.
const HISTORY_S: usize = 30;
const BARK_HZ: (f32, f32) = (400.0, 4000.0);
const RAIN_HZ: (f32, f32) = (2000.0, 8000.0);
/// Por quanto tempo uma série de latidos fica "ativa" depois do último (s).
const BARK_HOLD_S: f32 = 8.0;

/// Categorias do classificador, na ordem de `classifier::CATEGORIES`.
const YAM_KEYS: [&str; 6] = ["latido", "chuva", "voz", "porta", "transito", "calmo"];
/// Score a partir do qual o YAMNet considera o som presente.
const YAM_ON: f32 = 0.5;
/// Inferências mais velhas que isto (s) não geram eventos.
const YAM_FRESH_S: f32 = 2.0;
/// Uma categoria do YAMNet conta como o mesmo evento enquanto reaparecer dentro disto (s).
const YAM_HOLD_S: f32 = 8.0;
/// Detecção de tons (para o modo "tons" do cancelador): FFT de ~4 s (0,24 Hz) a cada 2 s.
const TONE_N: usize = 65536;
const TONE_EVERY_S: f32 = 2.0;
/// Quanto o pico precisa se destacar da vizinhança (dB).
const TONE_PROMINENCE_DB: f32 = 12.0;
const TONE_MIN_HZ: f32 = 50.0;

/// Acha até `MAX_TONES` tons estáveis em `spec` (potência média, dB), abaixo de `max_hz`.
fn find_tones(spec: &[f32], bin_hz: f32, max_hz: f32) -> Vec<f32> {
    let lo = (TONE_MIN_HZ / bin_hz) as usize;
    let hi = ((max_hz / bin_hz) as usize).min(spec.len() - 30);
    let mut peaks: Vec<(f32, f32)> = Vec::new(); // (proeminência, Hz)
    for i in lo.max(30)..hi {
        let v = spec[i];
        if !(v > spec[i - 1] && v >= spec[i + 1] && v > spec[i - 2] && v >= spec[i + 2]) {
            continue;
        }
        let mut around: Vec<f32> = (i - 25..i - 3).chain(i + 4..i + 26).map(|k| spec[k]).collect();
        around.sort_by(|a, b| a.total_cmp(b));
        let prom = v - around[around.len() / 2];
        if prom < TONE_PROMINENCE_DB {
            continue;
        }
        // interpolação parabólica para precisão abaixo de 1 bin
        let (a, b, c) = (spec[i - 1], v, spec[i + 1]);
        let d = 0.5 * (a - c) / (a - 2.0 * b + c);
        peaks.push((prom, (i as f32 + d.clamp(-0.5, 0.5)) * bin_hz));
    }
    peaks.sort_by(|a, b| b.0.total_cmp(&a.0));
    let mut out: Vec<f32> = peaks.into_iter().take(crate::anc::MAX_TONES).map(|p| p.1).collect();
    out.sort_by(|a, b| a.total_cmp(b));
    out
}

pub fn now_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0)
}

#[derive(Clone, Copy)]
struct FrameInfo {
    at: u64,
    /// Nível do anti-ruído tocando (dBFS).
    gain_db: f32,
    bark_score: f32,
    rain_excess: Option<f32>,
}

struct PendingClip {
    start: u64,
    end: u64,
    hard_end: u64,
    triggers: Vec<String>,
}

/// Ligação com a thread do classificador: reamostra para 16 kHz, envia blocos
/// e guarda os resultados recentes (para os metadados das amostras).
struct YamLink {
    resampler: Resampler,
    out: Vec<f32>,
    tx: Option<std::sync::mpsc::SyncSender<Block>>,
    results: Receiver<ScoreRecord>,
    history: VecDeque<ScoreRecord>,
}

impl YamLink {
    fn new(link: classifier::Link, rate: u32) -> Self {
        Self {
            resampler: Resampler::new(rate),
            out: Vec::with_capacity(classifier::BLOCK_LEN * 2),
            tx: Some(link.tx),
            results: link.results,
            history: VecDeque::new(),
        }
    }

    #[inline]
    fn push(&mut self, s: f32, n_total: u64) {
        let Some(tx) = &self.tx else { return };
        self.resampler.push(s, &mut self.out);
        if self.out.len() >= classifier::BLOCK_LEN {
            let block = Block { end_at: n_total, samples: std::mem::take(&mut self.out) };
            self.out.reserve(classifier::BLOCK_LEN * 2);
            match tx.try_send(block) {
                Ok(()) | Err(TrySendError::Full(_)) => {} // atrasado: descarta o bloco
                Err(TrySendError::Disconnected(_)) => self.tx = None, // sem modelo
            }
        }
    }

    /// Recolhe os resultados novos e esquece os mais antigos que `oldest`.
    fn collect(&mut self, oldest: u64) {
        while let Ok(r) = self.results.try_recv() {
            self.history.push_back(r);
        }
        while self.history.front().is_some_and(|r| r.end_at < oldest) {
            self.history.pop_front();
        }
    }
}

pub fn spawn(
    shared: Arc<Shared>,
    cons: HeapCons<f32>,
    rate: u32,
    cmd_rx: Receiver<Command>,
    clip_tx: Sender<ClipJob>,
    yam: classifier::Link,
) {
    std::thread::Builder::new()
        .name("analise".into())
        .spawn(move || Analyzer::new(shared, rate, clip_tx, YamLink::new(yam, rate)).run(cons, cmd_rx))
        .expect("thread de análise");
}

struct Analyzer {
    shared: Arc<Shared>,
    rate: u32,
    dt: f32,
    clip_tx: Sender<ClipJob>,
    yam: YamLink,

    fft: Arc<dyn Fft<f32>>,
    window: Vec<f32>,
    norm: f32,
    frame: Vec<f32>,
    fill: usize,
    buf: Vec<Complex<f32>>,
    scratch: Vec<Complex<f32>>,
    band_bins: Vec<(usize, usize)>,
    band_freqs: Vec<f32>,
    bark_bins: (usize, usize),
    rain_bins: (usize, usize),

    hist: Vec<f32>,
    n_total: u64,
    frames: VecDeque<FrameInfo>,

    t: f32,
    bark_fast: f32,
    bark_floor: f32,
    bark_until: f32,
    bark_active: bool,
    bark_count: u32,
    rain_slow: Option<f32>,
    /// Fundo lento da faixa da chuva (desce rápido, sobe em ~10 min).
    rain_floor: Option<f32>,
    rain_active: bool,

    yam_until: [f32; 6],
    last_yam_end: u64,

    tone_fft: Arc<dyn Fft<f32>>,
    tone_win: Vec<f32>,
    tone_spec: Vec<f32>,
    tone_t: f32,
    /// Últimas listas detectadas (um tom só vale se aparecer em 3 das 4).
    tone_hist: VecDeque<Vec<f32>>,

    pending: Option<PendingClip>,
    last_background: f32,
    last_rain_clip: f32,
    status_tick: u32,
}

impl Analyzer {
    fn new(shared: Arc<Shared>, rate: u32, clip_tx: Sender<ClipJob>, yam: YamLink) -> Self {
        let fft = FftPlanner::new().plan_fft_forward(N);
        let window: Vec<f32> = (0..N)
            .map(|i| 0.5 - 0.5 * (std::f32::consts::TAU * i as f32 / N as f32).cos())
            .collect();
        let wsum: f32 = window.iter().sum();
        let bin_hz = rate as f32 / N as f32;
        let to_bin = |hz: f32| ((hz / bin_hz).round() as usize).clamp(1, N / 2);
        let top = (rate as f32 / 2.0).min(12_000.0);
        let (lo, hi) = (60f32, top);
        let mut band_bins = Vec::new();
        let mut band_freqs = Vec::new();
        for b in 0..N_BANDS {
            let f0 = lo * (hi / lo).powf(b as f32 / N_BANDS as f32);
            let f1 = lo * (hi / lo).powf((b + 1) as f32 / N_BANDS as f32);
            let (a, z) = (to_bin(f0), to_bin(f1).max(to_bin(f0) + 1));
            band_bins.push((a, z.min(N / 2 + 1)));
            band_freqs.push((f0 * f1).sqrt());
        }
        let scratch_len = fft.get_inplace_scratch_len();
        Self {
            dt: HOP as f32 / rate as f32,
            fft,
            norm: 2.0 / (wsum * wsum),
            window,
            frame: vec![0.0; N],
            fill: 0,
            buf: vec![Complex::default(); N],
            scratch: vec![Complex::default(); scratch_len],
            band_bins,
            band_freqs,
            bark_bins: (to_bin(BARK_HZ.0), to_bin(BARK_HZ.1)),
            rain_bins: (to_bin(RAIN_HZ.0), to_bin(RAIN_HZ.1.min(rate as f32 / 2.0 - bin_hz))),
            hist: vec![0.0; rate as usize * HISTORY_S],
            n_total: 0,
            frames: VecDeque::new(),
            t: 0.0,
            bark_fast: -100.0,
            bark_floor: -100.0,
            bark_until: 0.0,
            bark_active: false,
            bark_count: 0,
            rain_slow: None,
            rain_floor: None,
            rain_active: false,
            yam_until: [0.0; 6],
            last_yam_end: 0,
            tone_fft: FftPlanner::new().plan_fft_forward(TONE_N),
            tone_win: (0..TONE_N).map(|i| 0.5 - 0.5 * (std::f32::consts::TAU * i as f32 / TONE_N as f32).cos()).collect(),
            tone_spec: Vec::new(),
            tone_t: 0.0,
            tone_hist: VecDeque::new(),
            pending: None,
            last_background: 0.0,
            last_rain_clip: -1e9,
            status_tick: 0,
            shared,
            rate,
            clip_tx,
            yam,
        }
    }

    fn run(mut self, mut cons: HeapCons<f32>, cmd_rx: Receiver<Command>) {
        let hop_keep = N - HOP;
        loop {
            while let Ok(cmd) = cmd_rx.try_recv() {
                match cmd {
                    Command::RecordNow => self.immediate_clip("manual", 10.0),
                }
            }
            let mut got = false;
            while let Some(s) = cons.try_pop() {
                got = true;
                let h = self.hist.len();
                self.hist[(self.n_total % h as u64) as usize] = s;
                self.n_total += 1;
                self.yam.push(s, self.n_total);
                self.frame[hop_keep + self.fill] = s;
                self.fill += 1;
                if self.fill == HOP {
                    self.process_frame();
                    self.frame.copy_within(HOP.., 0);
                    self.fill = 0;
                }
            }
            self.yam.collect(self.n_total.saturating_sub(self.hist.len() as u64));
            if !got {
                std::thread::sleep(Duration::from_millis(5));
            }
        }
    }

    fn process_frame(&mut self) {
        self.t += self.dt;
        let cfg = self.shared.config();
        // durante a calibração do cancelador o microfone ouve o chiado de teste:
        // nada de detecção nem gravação
        let busy = self.shared.anc.busy.load(Ordering::Relaxed);

        // --- espectro ---
        for (i, c) in self.buf.iter_mut().enumerate() {
            *c = Complex::new(self.frame[i] * self.window[i], 0.0);
        }
        self.fft.process_with_scratch(&mut self.buf, &mut self.scratch);
        let norm = self.norm;
        let sum = |(a, z): (usize, usize), buf: &[Complex<f32>]| (a..z).map(|k| buf[k].norm_sqr()).sum::<f32>() * norm;
        let total = sum((1, N / 2), &self.buf);
        let bands_db: Vec<f32> = self
            .band_bins
            .iter()
            .map(|&(a, z)| power_db(sum((a, z), &self.buf) / (z - a) as f32))
            .collect();
        let bark_db = power_db(sum(self.bark_bins, &self.buf));
        let rain_db = power_db(sum(self.rain_bins, &self.buf));

        // --- latido: subida rápida acima do fundo ---
        let dt = self.dt;
        let a = move |tau: f32| 1.0 - (-dt / tau).exp();
        let warm = self.t > 3.0;
        if self.bark_floor <= -100.0 {
            self.bark_fast = bark_db;
            self.bark_floor = bark_db;
        }
        self.bark_fast += a(0.03) * (bark_db - self.bark_fast);
        let floor_tau = if !warm { 0.3 } else if self.bark_fast < self.bark_floor { 0.5 } else { 8.0 };
        self.bark_floor += a(floor_tau) * (self.bark_fast - self.bark_floor);
        let bark_score = self.bark_fast - self.bark_floor;
        if warm && !busy && bark_score > cfg.bark_sensitivity_db {
            if !self.bark_active {
                self.bark_count += 1;
                self.push_event("latido", bark_score, "energia");
            }
            self.bark_until = self.t + BARK_HOLD_S;
            if cfg.recording {
                self.trigger("latido", 2.0, 3.0, 20.0);
            }
        }
        self.bark_active = self.t < self.bark_until;

        // --- chuva: média lenta na faixa aguda vs. um fundo que se adapta sozinho ---
        if !self.bark_active && !busy {
            let s = *self.rain_slow.get_or_insert(rain_db);
            let s = s + a(4.0) * (rain_db - s);
            self.rain_slow = Some(s);
            let f = self.rain_floor.get_or_insert(s);
            *f += a(if s < *f { 5.0 } else { 600.0 }) * (s - *f);
        }
        let rain_excess = match (self.rain_slow, self.rain_floor) {
            (Some(s), Some(f)) if self.t > 10.0 => Some(s - f),
            _ => None,
        };
        let was_raining = self.rain_active;
        if let Some(x) = rain_excess {
            if x > cfg.rain_threshold_db {
                self.rain_active = true;
            } else if x < cfg.rain_threshold_db - 2.0 {
                self.rain_active = false;
            }
        }
        if self.rain_active && !was_raining {
            self.push_event("chuva", rain_excess.unwrap_or(0.0), "energia");
        }
        if cfg.recording && warm && !busy && self.rain_active && (!was_raining || self.t - self.last_rain_clip > 600.0) {
            self.last_rain_clip = self.t;
            self.trigger("chuva", 2.0, 8.0, 20.0);
        }

        // --- tons estáveis (modo "tons" do cancelador); não mexe enquanto ele mede/cancela ---
        if busy {
            // o chiado da calibração contamina o espectro: recomeça do zero depois dela
            self.tone_spec.clear();
            self.tone_hist.clear();
            self.tone_t = self.t + 2.0;
        } else if self.t - self.tone_t >= TONE_EVERY_S && self.n_total as usize > TONE_N {
            self.tone_t = self.t;
            let running = self.shared.anc.running.load(Ordering::Relaxed);
            self.detect_tones(cfg.anc.band_hz, !running);
        }

        // --- YAMNet: eventos informativos ---
        if !busy {
            self.yamnet_frame();
        }

        // --- histórico para as amostras ---
        let out_db = self.shared.anc.out_db();
        self.frames.push_back(FrameInfo { at: self.n_total, gain_db: out_db, bark_score, rain_excess });
        let oldest = self.n_total.saturating_sub(self.hist.len() as u64);
        while self.frames.front().is_some_and(|f| f.at < oldest) {
            self.frames.pop_front();
        }

        // amostra de "fundo" periódica (exemplos negativos para o modelo)
        if cfg.recording
            && !busy
            && cfg.background_every_min > 0.0
            && self.t > 30.0
            && self.pending.is_none()
            && !self.bark_active
            && !self.rain_active
            && self.t - self.last_background > cfg.background_every_min * 60.0
        {
            self.last_background = self.t;
            self.immediate_clip("fundo", 5.0);
        }
        self.finish_pending();
        self.publish_status(total, bands_db, rain_excess, &cfg);
    }

    /// Atualiza o espectro fino (sempre) e a lista de tons (`choose`: só com o cancelador parado,
    /// porque cancelando os tons enfraquecem e sumiriam da detecção).
    fn detect_tones(&mut self, band_hz: f32, choose: bool) {
        let h = self.hist.len() as u64;
        let start = self.n_total - TONE_N as u64;
        let mut buf: Vec<Complex<f32>> =
            (0..TONE_N).map(|k| Complex::new(self.hist[((start + k as u64) % h) as usize] * self.tone_win[k], 0.0)).collect();
        self.tone_fft.process(&mut buf);
        let spec: Vec<f32> = buf[..TONE_N / 2].iter().map(|c| power_db(c.norm_sqr())).collect();
        if self.tone_spec.len() != spec.len() {
            self.tone_spec = spec;
        } else {
            // média em dB com as medições anteriores: tons estáveis se destacam, sons passageiros somem
            for (a, b) in self.tone_spec.iter_mut().zip(&spec) {
                *a = 0.6 * *a + 0.4 * b;
            }
        }
        let bin_hz = self.rate as f32 / TONE_N as f32;
        // publica a média (mais limpa que uma medição só)
        let avg = std::mem::take(&mut self.tone_spec);
        self.publish_spectrum(&avg, bin_hz, band_hz);
        self.tone_spec = avg;
        if !choose {
            return;
        }
        // detecta até 1,5 kHz; o cancelador só trata os que estão abaixo da faixa
        let found = find_tones(&self.tone_spec, bin_hz, 1500.0);
        self.tone_hist.push_back(found.clone());
        while self.tone_hist.len() > 4 {
            self.tone_hist.pop_front();
        }
        if self.tone_hist.len() < 3 {
            return;
        }
        let stable: Vec<f32> = found
            .into_iter()
            .filter(|f| self.tone_hist.iter().filter(|l| l.iter().any(|g| (g - f).abs() < 1.0)).count() >= 3)
            .collect();
        self.shared.anc.set_tones(&stable);
    }

    /// Espectro fino para o painel: `SPEC_POINTS` pontos em escala log de 30 Hz a 1,5 kHz,
    /// cada um com o MÁXIMO dos bins do seu trecho (para os tons não sumirem na redução).
    fn publish_spectrum(&self, spec: &[f32], bin_hz: f32, band_hz: f32) {
        const SPEC_POINTS: usize = 480;
        let (lo, hi) = (30f32, 1500f32);
        let mut freqs = Vec::with_capacity(SPEC_POINTS);
        let mut db = Vec::with_capacity(SPEC_POINTS);
        for i in 0..SPEC_POINTS {
            let f0 = lo * (hi / lo).powf(i as f32 / SPEC_POINTS as f32);
            let f1 = lo * (hi / lo).powf((i + 1) as f32 / SPEC_POINTS as f32);
            let a = (f0 / bin_hz) as usize;
            let z = ((f1 / bin_hz) as usize).max(a + 1).min(spec.len());
            freqs.push((f0 * f1).sqrt());
            db.push(spec[a..z].iter().copied().fold(f32::MIN, f32::max));
        }
        *self.shared.spectrum.lock().unwrap() = FineSpectrum {
            updated_ms: now_ms(),
            freqs,
            db,
            tones_hz: self.shared.anc.tones(),
            band_hz,
        };
    }

    /// Registra no painel cada categoria que o YAMNet passa a ouvir (score ≥ 0,5).
    fn yamnet_frame(&mut self) {
        let Some(rec) = self.yam.history.back() else { return };
        if rec.end_at <= self.last_yam_end {
            return;
        }
        self.last_yam_end = rec.end_at;
        let age_s = self.n_total.saturating_sub(rec.end_at) as f32 / self.rate as f32;
        if age_s > YAM_FRESH_S {
            return;
        }
        let cats = classifier::categories(&rec.scores, &rec.cat_idx);
        for (i, k) in YAM_KEYS.iter().enumerate() {
            let s = cats.iter().find(|c| c.key == *k).map_or(0.0, |c| c.score);
            if *k == "calmo" || s < YAM_ON {
                continue;
            }
            if self.t >= self.yam_until[i] {
                self.push_event(k, s, "yamnet");
            }
            self.yam_until[i] = self.t + YAM_HOLD_S;
        }
    }

    fn push_event(&self, kind: &str, score: f32, source: &str) {
        self.shared.push_event(Event {
            t_ms: now_ms(),
            kind: kind.to_string(),
            score,
            source: source.to_string(),
            action: "detectado".to_string(),
            level_db: None,
        });
    }

    // ------------------------------------------------------------ amostras

    fn trigger(&mut self, kind: &str, pre_s: f32, post_s: f32, max_s: f32) {
        let now = self.n_total;
        let r = self.rate as f32;
        if let Some(p) = &mut self.pending {
            if !p.triggers.iter().any(|t| t == kind) {
                p.triggers.push(kind.to_string());
            }
            p.end = p.end.max((now + (post_s * r) as u64).min(p.hard_end));
            return;
        }
        let oldest = now.saturating_sub(self.hist.len() as u64 - self.rate as u64);
        let start = now.saturating_sub((pre_s * r) as u64).max(oldest);
        self.pending = Some(PendingClip {
            start,
            end: now + (post_s * r) as u64,
            hard_end: start + (max_s * r) as u64,
            triggers: vec![kind.to_string()],
        });
    }

    fn finish_pending(&mut self) {
        if self.pending.as_ref().is_some_and(|p| p.end <= self.n_total) {
            let p = self.pending.take().unwrap();
            self.emit(p.start, p.end, p.triggers);
        }
    }

    fn immediate_clip(&mut self, kind: &str, secs: f32) {
        let end = self.n_total;
        let start = end.saturating_sub((secs * self.rate as f32) as u64);
        if end - start < self.rate as u64 {
            return;
        }
        self.emit(start, end, vec![kind.to_string()]);
    }

    fn emit(&mut self, start: u64, end: u64, triggers: Vec<String>) {
        let h = self.hist.len() as u64;
        let samples: Vec<f32> = (start..end).map(|i| self.hist[(i % h) as usize]).collect();
        let step = ((0.1 / self.dt).round() as usize).max(1);
        let tl: Vec<FrameInfo> = self.frames.iter().filter(|f| f.at >= start && f.at < end).step_by(step).copied().collect();
        let created_ms = now_ms();
        let mut suggested = match triggers[0].as_str() {
            "latido" => Some("latido".to_string()),
            "chuva" => Some("chuva".to_string()),
            "fundo" => Some("normal".to_string()),
            _ => None,
        };
        self.yam.collect(self.n_total.saturating_sub(self.hist.len() as u64));
        let yamnet = classifier::clip_summary(self.yam.history.iter(), start, end).map(|(top, sug)| {
            if suggested.is_none() {
                suggested = sug;
            }
            top
        });
        let meta = ClipMeta {
            id: format!("{created_ms}_{}", triggers[0]),
            created_ms,
            duration_s: samples.len() as f32 / self.rate as f32,
            sample_rate: self.rate,
            triggers,
            suggested,
            label: None,
            bark_peak_db: tl.iter().map(|f| f.bark_score).fold(0.0, f32::max),
            rain_excess_peak_db: tl.iter().filter_map(|f| f.rain_excess).reduce(f32::max),
            masking_color: None,
            timeline_step_s: step as f32 * self.dt,
            gain_db: tl.iter().map(|f| f.gain_db.max(-100.0)).collect(),
            bark_score_db: tl.iter().map(|f| f.bark_score).collect(),
            rain_excess_db: tl.iter().map(|f| f.rain_excess).collect(),
            yamnet,
        };
        let _ = self.clip_tx.send(ClipJob { meta, samples });
    }

    // ------------------------------------------------------------ status

    fn publish_status(&mut self, total: f32, bands_db: Vec<f32>, rain_excess: Option<f32>, _cfg: &Config) {
        self.status_tick += 1;
        if (self.status_tick as f32) * self.dt < 0.1 {
            return;
        }
        self.status_tick = 0;
        let mut st = self.shared.status.lock().unwrap();
        st.sample_rate = self.rate;
        st.input_db = power_db(total);
        st.band_freqs = self.band_freqs.clone();
        st.bands_db = bands_db;
        st.bark_score_db = self.bark_fast - self.bark_floor;
        st.bark_active = self.bark_active;
        st.bark_count = self.bark_count;
        st.rain_excess_db = rain_excess;
        st.rain_active = self.rain_active;
        st.recording_clip = self.pending.is_some();
        st.tones_hz = self.shared.anc.tones();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn acha_tons_do_ar_condicionado() {
        // 133 e 203 Hz sobre ruído
        let rate = 16_000.0;
        let mut rng = crate::dsp::Rng::new(3);
        let x: Vec<f32> = (0..TONE_N)
            .map(|n| {
                let t = n as f32 / rate;
                0.02 * (std::f32::consts::TAU * 133.0 * t).sin() + 0.03 * (std::f32::consts::TAU * 203.4 * t).sin() + 0.01 * rng.next_f32()
            })
            .collect();
        let fft = FftPlanner::new().plan_fft_forward(TONE_N);
        let mut buf: Vec<Complex<f32>> = x
            .iter()
            .enumerate()
            .map(|(i, v)| Complex::new(v * (0.5 - 0.5 * (std::f32::consts::TAU * i as f32 / TONE_N as f32).cos()), 0.0))
            .collect();
        fft.process(&mut buf);
        let spec: Vec<f32> = buf[..TONE_N / 2].iter().map(|c| power_db(c.norm_sqr())).collect();
        let tones = find_tones(&spec, rate / TONE_N as f32, 1000.0);
        println!("{tones:?}");
        assert_eq!(tones.len(), 2);
        assert!((tones[0] - 133.0).abs() < 0.2 && (tones[1] - 203.4).abs() < 0.2);
    }

    #[test]
    fn yam_keys_na_ordem_do_classificador() {
        let keys: Vec<&str> = classifier::CATEGORIES.iter().map(|c| c.key).collect();
        assert_eq!(keys, YAM_KEYS);
    }
}
