//! Análise do microfone: espectro, detector de latido/chuva, controle do volume
//! do mascaramento, calibração e disparo das gravações de amostras.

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
use crate::config::{Calibration, Config, NoiseColor};
use crate::dsp::{db_to_lin, db_to_pow, power_db};
use crate::shared::{Command, Event, Shared};
use crate::yamnet::Resampler;

const N: usize = 1024;
const HOP: usize = 512;
const N_BANDS: usize = 24;
const OFF_DB: f32 = -120.0;
/// Segundos de áudio mantidos em memória para recortar amostras.
const HISTORY_S: usize = 30;
const BARK_HZ: (f32, f32) = (400.0, 4000.0);
const RAIN_HZ: (f32, f32) = (2000.0, 8000.0);

pub fn now_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0)
}

#[derive(Clone, Copy)]
struct FrameInfo {
    at: u64,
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

/// Etapas da calibração: 0 = silêncio (ambiente), 1..=3 = cada cor de ruído.
struct CalibRun {
    step: usize,
    frames: u32,
    acc: [f64; 2],
    n: u32,
    ambient: [f32; 2],
    coupling: [[f32; 2]; 3],
}

const CAL_SETTLE_S: f32 = 0.7;
const CAL_STEP_S: f32 = 3.0;

/// Categorias do classificador, na ordem de `classifier::CATEGORIES`.
const YAM_KEYS: [&str; 6] = ["latido", "chuva", "voz", "porta", "transito", "calmo"];
/// Score a partir do qual o YAMNet considera o som presente.
const YAM_ON: f32 = 0.5;
/// Para vetar um latido do detector por energia, o YAMNet precisa achar latido abaixo disto.
const YAM_VETO_MAX: f32 = 0.3;
/// Inferências mais velhas que isto (s) não decidem nada.
const YAM_FRESH_S: f32 = 2.0;

fn react_of(r: &crate::config::React, key: &str) -> bool {
    match key {
        "latido" => r.latido,
        "chuva" => r.chuva,
        "voz" => r.voz,
        "porta" => r.porta,
        "transito" => r.transito,
        "calmo" => r.calmo,
        _ => false,
    }
}

/// Volume do mascaramento para um som reconhecido pelo YAMNet (None = não mascara).
fn yam_level(cfg: &Config, key: &str, rain_excess: Option<f32>) -> Option<f32> {
    match key {
        "latido" | "porta" | "voz" => Some(cfg.bark_level_db),
        "chuva" => Some(rain_level(cfg, rain_excess.unwrap_or(cfg.rain_threshold_db))),
        "transito" => Some(cfg.rain_level_db.min(cfg.max_db)),
        _ => None,
    }
}

/// Volume do mascaramento para a chuva `excess` dB acima do ambiente calibrado.
fn rain_level(cfg: &Config, excess: f32) -> f32 {
    let x = excess - cfg.rain_threshold_db;
    (cfg.rain_level_db + x.max(0.0) * cfg.rain_follow).min(cfg.max_db)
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
    gain_recent: VecDeque<f32>,

    t: f32,
    bark_fast: f32,
    bark_floor: f32,
    bark_until: f32,
    bark_active: bool,
    bark_count: u32,
    rain_slow: Option<f32>,
    rain_active: bool,
    cur_db: f32,
    target_db: f32,

    /// YAMNet: até quando cada categoria (ordem de `YAM_KEYS`) segue ativa.
    yam_until: [f32; 6],
    yam_active: [bool; 6],
    /// Fim (em amostras) da última inferência já usada nas decisões.
    last_yam_end: u64,
    /// Início (em amostras) da série de latidos atual do detector por energia.
    bark_series_start: u64,
    bark_vetoed: bool,
    /// Depois de um veto, o detector por energia fica quieto um pouco (evita re-disparar com a mesma voz).
    bark_suppress_until: f32,

    calib: Option<CalibRun>,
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
            gain_recent: VecDeque::new(),
            t: 0.0,
            bark_fast: -100.0,
            bark_floor: -100.0,
            bark_until: 0.0,
            bark_active: false,
            bark_count: 0,
            rain_slow: None,
            rain_active: false,
            cur_db: OFF_DB,
            target_db: OFF_DB,
            yam_until: [0.0; 6],
            yam_active: [false; 6],
            last_yam_end: 0,
            bark_series_start: 0,
            bark_vetoed: false,
            bark_suppress_until: 0.0,
            calib: None,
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
                    Command::Calibrate => self.start_calibration(),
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

        // --- espectro ---
        for (i, c) in self.buf.iter_mut().enumerate() {
            *c = Complex::new(self.frame[i] * self.window[i], 0.0);
        }
        self.fft.process_with_scratch(&mut self.buf, &mut self.scratch);
        let p = |k: usize, buf: &[Complex<f32>]| buf[k].norm_sqr();
        let norm = self.norm;
        let sum = |(a, z): (usize, usize), buf: &[Complex<f32>]| (a..z).map(|k| p(k, buf)).sum::<f32>() * norm;
        let total = sum((1, N / 2), &self.buf);
        let bands_db: Vec<f32> = self
            .band_bins
            .iter()
            .map(|&(a, z)| power_db(sum((a, z), &self.buf) / (z - a) as f32))
            .collect();
        let bark_raw = sum(self.bark_bins, &self.buf);
        let rain_raw = sum(self.rain_bins, &self.buf);

        // --- calibração tem prioridade sobre tudo ---
        if self.calib.is_some() {
            self.calibration_frame(bark_raw, rain_raw, &cfg);
            self.publish_status(total, bands_db, &cfg);
            return;
        }

        // --- remove a parcela do próprio mascaramento captada pelo mic ---
        let (bark_ext, rain_ext) = match &cfg.calibration {
            Some(c) => {
                let g_db = self.gain_recent.iter().copied().fold(self.cur_db, f32::max);
                let g2 = if g_db <= OFF_DB + 1.0 { 0.0 } else { db_to_pow(g_db) };
                let k = c.coupling[cfg.color.index()];
                ((bark_raw - k[0] * g2).max(0.1 * bark_raw), (rain_raw - k[1] * g2).max(0.1 * rain_raw))
            }
            None => (bark_raw, rain_raw),
        };

        // --- detector de latido: subida rápida acima do fundo ---
        let dt = self.dt;
        let a = move |tau: f32| 1.0 - (-dt / tau).exp();
        let bark_db = power_db(bark_ext);
        let warm = self.t > 3.0;
        if self.bark_floor <= -100.0 {
            // primeiro quadro: parte do nível real da sala
            self.bark_fast = bark_db;
            self.bark_floor = bark_db;
        }
        self.bark_fast += a(0.03) * (bark_db - self.bark_fast);
        let floor_tau = if !warm {
            0.3 // aquecimento: acompanha rápido nos dois sentidos
        } else if self.bark_fast < self.bark_floor {
            0.5
        } else {
            8.0
        };
        self.bark_floor += a(floor_tau) * (self.bark_fast - self.bark_floor);
        let bark_score = self.bark_fast - self.bark_floor;
        if warm && bark_score > cfg.bark_sensitivity_db && self.t >= self.bark_suppress_until {
            if !self.bark_active {
                // início de uma série de latidos
                self.bark_count += 1;
                self.bark_series_start = self.n_total;
                self.bark_vetoed = false;
                let level = (cfg.enabled && cfg.react.latido).then(|| cfg.bark_level_db.min(cfg.max_db));
                self.energy_event("latido", bark_score, level);
            }
            self.bark_until = self.t + cfg.bark_hold_s;
            if cfg.recording {
                self.trigger("latido", 2.0, 3.0, 20.0);
            }
        }
        self.bark_active = self.t < self.bark_until;

        // --- detector de chuva: nível médio lento na faixa aguda ---
        if !self.bark_active {
            let rain_db = power_db(rain_ext);
            let s = self.rain_slow.get_or_insert(rain_db);
            *s += a(4.0) * (rain_db - *s);
        }
        let rain_excess = match (&cfg.calibration, self.rain_slow) {
            (Some(c), Some(s)) => Some(s - c.ambient_rain_db),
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
            let x = rain_excess.unwrap_or(0.0);
            let level = (cfg.enabled && cfg.react.chuva).then(|| rain_level(&cfg, x));
            self.energy_event("chuva", x, level);
        }
        if cfg.recording && warm && self.rain_active && (!was_raining || self.t - self.last_rain_clip > 600.0) {
            self.last_rain_clip = self.t;
            self.trigger("chuva", 2.0, 8.0, 20.0);
        }

        // --- YAMNet: confirma, veta ou dispara por tipo de som ---
        self.yamnet_frame(&cfg, rain_excess);

        // --- volume alvo ---
        let mut target = if cfg.min_db <= -60.0 { OFF_DB } else { cfg.min_db };
        for (i, k) in YAM_KEYS.iter().enumerate() {
            if self.yam_active[i] && react_of(&cfg.react, k) {
                if let Some(level) = yam_level(&cfg, k, rain_excess) {
                    target = target.max(level);
                }
            }
        }
        if self.rain_active && cfg.react.chuva {
            target = target.max(rain_level(&cfg, rain_excess.unwrap_or(0.0)));
        }
        if self.bark_active && cfg.react.latido {
            target = target.max(cfg.bark_level_db);
        }
        target = target.min(cfg.max_db);
        if !cfg.enabled {
            target = OFF_DB;
        }
        self.target_db = target;
        let tau = if target > self.cur_db { cfg.attack_s } else { cfg.release_s };
        // suaviza em escala dB, mas parte de um piso audível para não demorar a "ligar"
        if self.cur_db < -70.0 && target > self.cur_db {
            self.cur_db = -70.0;
        }
        self.cur_db += a(tau) * (target - self.cur_db);
        if target <= OFF_DB && self.cur_db < -75.0 {
            self.cur_db = OFF_DB;
        }
        self.publish_gain(self.cur_db, cfg.color);

        // --- histórico para as amostras ---
        self.frames.push_back(FrameInfo { at: self.n_total, gain_db: self.cur_db, bark_score, rain_excess });
        let oldest = self.n_total.saturating_sub(self.hist.len() as u64);
        while self.frames.front().is_some_and(|f| f.at < oldest) {
            self.frames.pop_front();
        }

        // amostra de "fundo" periódica (exemplos negativos para o modelo)
        if cfg.recording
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
        self.finish_pending(&cfg);
        self.publish_status(total, bands_db, &cfg);
    }

    /// Decisões com o YAMNet. Sons impulsivos (latido, porta, voz) podem disparar sozinhos;
    /// sons contínuos (chuva, trânsito) só disparam com o mascaramento baixo, porque o próprio
    /// ruído rosa/branco pode ser confundido com chuva ("Rain", "Waterfall") e se manter no alto.
    /// Também veta latidos do detector por energia que o YAMNet reconhece como voz/porta ignoradas.
    fn yamnet_frame(&mut self, cfg: &Config, rain_excess: Option<f32>) {
        for i in 0..YAM_KEYS.len() {
            self.yam_active[i] = self.t < self.yam_until[i];
        }
        let Some(rec) = self.yam.history.back() else { return };
        if rec.end_at <= self.last_yam_end {
            return;
        }
        self.last_yam_end = rec.end_at;
        let age_s = self.n_total.saturating_sub(rec.end_at) as f32 / self.rate as f32;
        if age_s > YAM_FRESH_S {
            return;
        }
        let rec_end = rec.end_at;
        let cats = classifier::categories(&rec.scores, &rec.cat_idx);
        let score = |k: &str| cats.iter().find(|c| c.key == k).map_or(0.0, |c| c.score);
        let quiet = self.cur_db <= -55.0;

        for (i, k) in YAM_KEYS.iter().enumerate() {
            let s = score(k);
            if *k == "calmo" || s < YAM_ON {
                continue;
            }
            let continuous = matches!(*k, "chuva" | "transito");
            let confirmed = *k == "chuva" && self.rain_active;
            if continuous && !quiet && !confirmed {
                continue;
            }
            let hold = if continuous { 15.0 } else { cfg.bark_hold_s };
            self.yam_until[i] = self.t + hold;
            if !self.yam_active[i] {
                self.yam_active[i] = true;
                let level = (cfg.enabled && react_of(&cfg.react, k))
                    .then(|| yam_level(cfg, k, rain_excess))
                    .flatten()
                    .map(|l| l.min(cfg.max_db));
                self.push_event(k, s, "yamnet", level);
            }
        }

        // veto: o "latido" do detector por energia era voz ou porta que o usuário mandou ignorar
        if self.bark_active && !self.bark_vetoed && rec_end > self.bark_series_start && score("latido") < YAM_VETO_MAX {
            let culprit = ["voz", "porta"]
                .into_iter()
                .filter(|k| !react_of(&cfg.react, k))
                .map(|k| (k, score(k)))
                .filter(|&(_, s)| s >= YAM_ON)
                .max_by(|a, b| a.1.total_cmp(&b.1));
            if let Some((k, s)) = culprit {
                self.bark_until = self.t;
                self.bark_active = false;
                self.bark_vetoed = true;
                self.bark_suppress_until = self.t + 3.0;
                self.push_event(k, s, "yamnet", None);
            }
        }
    }

    fn push_event(&self, kind: &str, score: f32, source: &str, level: Option<f32>) {
        self.shared.push_event(Event {
            t_ms: now_ms(),
            kind: kind.to_string(),
            score,
            source: source.to_string(),
            action: if level.is_some() { "mascarou" } else { "ignorado" }.to_string(),
            level_db: level,
        });
    }

    /// Registra uma detecção do detector por energia. `level` = volume aplicado,
    /// ou None quando o tipo de som está desligado em `react`.
    fn energy_event(&self, kind: &str, score: f32, level: Option<f32>) {
        self.shared.push_event(Event {
            t_ms: now_ms(),
            kind: kind.to_string(),
            score,
            source: "energia".to_string(),
            action: if level.is_some() { "mascarou" } else { "ignorado" }.to_string(),
            level_db: level,
        });
    }

    fn publish_gain(&mut self, db: f32, color: NoiseColor) {
        let lin = if db <= OFF_DB + 1.0 { 0.0 } else { db_to_lin(db) };
        self.shared.gain_bits.store(lin.to_bits(), Ordering::Relaxed);
        self.shared.color.store(color.index() as u8, Ordering::Relaxed);
        self.gain_recent.push_back(db);
        // ~200 ms: cobre a latência saída→microfone
        while self.gain_recent.len() as f32 * self.dt > 0.2 {
            self.gain_recent.pop_front();
        }
    }

    // ------------------------------------------------------------ calibração

    fn start_calibration(&mut self) {
        self.calib = Some(CalibRun { step: 0, frames: 0, acc: [0.0; 2], n: 0, ambient: [0.0; 2], coupling: [[0.0; 2]; 3] });
        self.pending = None;
    }

    fn calibration_frame(&mut self, bark: f32, rain: f32, cfg: &Config) {
        let settle = (CAL_SETTLE_S / self.dt) as u32;
        let step_frames = (CAL_STEP_S / self.dt) as u32;
        let cal_db = cfg.max_db;
        let run = self.calib.as_mut().unwrap();
        let (gain_db, color) = match run.step {
            0 => (OFF_DB, cfg.color),
            s => (cal_db, NoiseColor::ALL[s - 1]),
        };
        run.frames += 1;
        if run.frames > settle {
            run.acc[0] += bark as f64;
            run.acc[1] += rain as f64;
            run.n += 1;
        }
        let step = run.step;
        if run.frames >= step_frames {
            let mean = [(run.acc[0] / run.n.max(1) as f64) as f32, (run.acc[1] / run.n.max(1) as f64) as f32];
            if step == 0 {
                run.ambient = mean;
            } else {
                let g2 = db_to_pow(cal_db);
                for i in 0..2 {
                    run.coupling[step - 1][i] = (mean[i] - run.ambient[i]).max(0.0) / g2;
                }
            }
            run.step += 1;
            run.frames = 0;
            run.acc = [0.0; 2];
            run.n = 0;
        }
        if run.step > 3 {
            let run = self.calib.take().unwrap();
            let cal = Calibration {
                ambient_bark_db: power_db(run.ambient[0]),
                ambient_rain_db: power_db(run.ambient[1]),
                coupling: run.coupling,
                created_ms: now_ms(),
            };
            let mut new_cfg = self.shared.config();
            new_cfg.calibration = Some(cal);
            self.shared.save_config(new_cfg);
            self.rain_slow = None;
            self.rain_active = false;
            self.bark_floor = power_db(run.ambient[0]);
            self.cur_db = OFF_DB;
            self.publish_gain(OFF_DB, cfg.color);
            return;
        }
        self.cur_db = gain_db;
        self.publish_gain(gain_db, color);
        let left = (step_frames.saturating_sub(self.calib.as_ref().unwrap().frames)) as f32 * self.dt;
        let msg = match step {
            0 => format!("medindo o ambiente em silêncio… {left:.0} s"),
            s => format!("tocando ruído {} ({}/3)… {left:.0} s", NoiseColor::ALL[s - 1].name(), s),
        };
        self.shared.status.lock().unwrap().calibrating = Some(msg);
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

    fn finish_pending(&mut self, cfg: &Config) {
        if self.pending.as_ref().is_some_and(|p| p.end <= self.n_total) {
            let p = self.pending.take().unwrap();
            self.emit(p.start, p.end, p.triggers, cfg);
        }
    }

    fn immediate_clip(&mut self, kind: &str, secs: f32) {
        let end = self.n_total;
        let start = end.saturating_sub((secs * self.rate as f32) as u64);
        if end - start < self.rate as u64 {
            return;
        }
        let cfg = self.shared.config();
        self.emit(start, end, vec![kind.to_string()], &cfg);
    }

    fn emit(&mut self, start: u64, end: u64, triggers: Vec<String>, cfg: &Config) {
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
            masking_color: cfg.color.name().to_string(),
            timeline_step_s: step as f32 * self.dt,
            gain_db: tl.iter().map(|f| f.gain_db.max(-100.0)).collect(),
            bark_score_db: tl.iter().map(|f| f.bark_score).collect(),
            rain_excess_db: tl.iter().map(|f| f.rain_excess).collect(),
            yamnet,
        };
        let _ = self.clip_tx.send(ClipJob { meta, samples });
    }

    // ------------------------------------------------------------ status

    fn publish_status(&mut self, total: f32, bands_db: Vec<f32>, cfg: &Config) {
        self.status_tick += 1;
        if (self.status_tick as f32) * self.dt < 0.1 {
            return;
        }
        self.status_tick = 0;
        let rain_excess = match (&cfg.calibration, self.rain_slow) {
            (Some(c), Some(s)) => Some(s - c.ambient_rain_db),
            _ => None,
        };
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
        st.target_db = self.target_db.max(-100.0);
        st.gain_db = self.cur_db.max(-100.0);
        st.calibrated = cfg.calibration.is_some();
        st.recording_clip = self.pending.is_some();
        if self.calib.is_none() {
            st.calibrating = None;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn yam_keys_na_ordem_do_classificador() {
        let keys: Vec<&str> = classifier::CATEGORIES.iter().map(|c| c.key).collect();
        assert_eq!(keys, YAM_KEYS);
    }

    #[test]
    fn so_sons_conhecidos_tem_volume() {
        let cfg = Config::default();
        for k in ["latido", "chuva", "voz", "porta", "transito"] {
            assert!(yam_level(&cfg, k, None).is_some(), "{k}");
        }
        assert!(yam_level(&cfg, "calmo", None).is_none());
    }
}
