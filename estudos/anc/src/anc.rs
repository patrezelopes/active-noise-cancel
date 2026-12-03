//! Processadores de cancelamento.
//!
//! `Anc` implementa FxLMS de realimentação com controle por modelo interno (IMC),
//! usando um único microfone (que é ao mesmo tempo referência e erro):
//!
//!   microfone  e(n) = d(n) + (s * y)(n)          s = caminho secundário real
//!   ruído      d̂(n) = e(n) − (ŝ * y)(n)          reconstrói o ruído sem o anti-ruído
//!   saída      y(n) = (w * d̂)(n)                 filtro adaptativo (preditor)
//!   adaptação  w  ← w − μ·e(n)·x'(n) / ‖x'‖²      x' = d̂ filtrado por ŝ
//!
//! O caminho secundário ŝ (alto-falante → ar → microfone, incluindo toda a
//! latência do sistema de áudio) é medido na calibração tocando ruído branco.

use crate::dsp::{axpy, dot, power_db, Delay, Rng};

pub trait Processor: Send {
    /// Recebe uma amostra do microfone e devolve a amostra para o alto-falante.
    fn process(&mut self, mic: f32) -> f32;
    /// Relatório periódico (a cada ~0,5 s), se houver um novo.
    fn take_report(&mut self) -> Option<Report>;
}

#[derive(Clone, Debug)]
pub struct Report {
    pub phase: &'static str,
    pub mic_db: f32,
    pub out_db: f32,
    pub attenuation_db: Option<f32>,
    pub calib_db: Option<f32>,
    pub resets: u32,
}

/// Mede potência média do microfone e da saída em janelas fixas.
struct Meter {
    mic: f64,
    out: f64,
    n: u32,
    window: u32,
}

impl Meter {
    fn new(window: u32) -> Self {
        Self { mic: 0.0, out: 0.0, n: 0, window: window.max(1) }
    }

    /// Devolve (potência mic, potência saída) ao completar uma janela.
    fn add(&mut self, mic: f32, out: f32) -> Option<(f64, f64)> {
        self.mic += (mic as f64).powi(2);
        self.out += (out as f64).powi(2);
        self.n += 1;
        if self.n < self.window {
            return None;
        }
        let n = self.n as f64;
        let r = (self.mic / n, self.out / n);
        *self = Self::new(self.window);
        Some(r)
    }
}

#[derive(Clone, Debug)]
pub struct AncConfig {
    pub rate: u32,
    pub settle_s: f32,
    pub baseline_s: f32,
    pub calib_s: f32,
    pub sec_taps: usize,
    pub ctrl_taps: usize,
    pub mu_sec: f32,
    pub mu: f32,
    pub leak: f32,
    pub calib_level: f32,
    pub max_out: f32,
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum Phase {
    Settle,
    Baseline,
    Calibrate,
    Run,
}

impl Phase {
    fn name(self) -> &'static str {
        match self {
            Phase::Settle => "estabilizando",
            Phase::Baseline => "medindo ruído",
            Phase::Calibrate => "calibrando",
            Phase::Run => "cancelando",
        }
    }
}

pub struct Anc {
    cfg: AncConfig,
    phase: Phase,
    left: u64,
    phase_len: u64,

    s_hat: Vec<f32>,
    w: Vec<f32>,
    yhist: Delay,
    xhist: Delay,
    fxhist: Delay,
    mu: f32,

    rng: Rng,
    meter: Meter,
    pending: Option<Report>,

    baseline_acc: f64,
    baseline_n: u64,
    baseline_power: Option<f64>,
    calib_err: f64,
    calib_mic: f64,
    calib_db: Option<f32>,

    guard_n: u32,
    guard_clips: u32,
    resets: u32,
}

impl Anc {
    pub fn new(cfg: AncConfig) -> Self {
        let secs = |s: f32| (s.max(0.0) * cfg.rate as f32) as u64;
        let settle = secs(cfg.settle_s).max(1);
        Self {
            phase: Phase::Settle,
            left: settle,
            phase_len: settle,
            s_hat: vec![0.0; cfg.sec_taps],
            w: vec![0.0; cfg.ctrl_taps],
            yhist: Delay::new(cfg.sec_taps),
            xhist: Delay::new(cfg.sec_taps.max(cfg.ctrl_taps)),
            fxhist: Delay::new(cfg.ctrl_taps),
            mu: cfg.mu,
            rng: Rng::new(0x1234_5678),
            meter: Meter::new(cfg.rate / 2),
            pending: None,
            baseline_acc: 0.0,
            baseline_n: 0,
            baseline_power: None,
            calib_err: 0.0,
            calib_mic: 0.0,
            calib_db: None,
            guard_n: 0,
            guard_clips: 0,
            resets: 0,
            cfg,
        }
    }

    fn next_phase(&mut self) {
        let secs = |s: f32, rate: u32| ((s.max(0.0) * rate as f32) as u64).max(1);
        let rate = self.cfg.rate;
        match self.phase {
            Phase::Settle => {
                self.phase = Phase::Baseline;
                self.phase_len = secs(self.cfg.baseline_s, rate);
            }
            Phase::Baseline => {
                if self.baseline_n > 0 {
                    self.baseline_power = Some(self.baseline_acc / self.baseline_n as f64);
                }
                self.phase = Phase::Calibrate;
                self.phase_len = secs(self.cfg.calib_s, rate);
            }
            Phase::Calibrate => {
                if self.calib_mic > 0.0 {
                    // Quanto do sinal do microfone o modelo ŝ explica (maior = melhor).
                    self.calib_db = Some(power_db(self.calib_mic / self.calib_err.max(1e-20)));
                }
                self.xhist.clear();
                self.fxhist.clear();
                self.phase = Phase::Run;
                self.phase_len = u64::MAX;
            }
            Phase::Run => {}
        }
        self.left = self.phase_len;
    }

    fn calibrate_step(&mut self, mic: f32) -> f32 {
        let win = self.yhist.window();
        let err = mic - dot(&self.s_hat, win);
        // NLMS com potência teórica do ruído uniforme: N·A²/3
        let level = self.cfg.calib_level;
        let norm = self.cfg.sec_taps as f32 * level * level / 3.0 + 1e-9;
        axpy(&mut self.s_hat, self.cfg.mu_sec * err / norm, win);
        if self.left < self.phase_len / 4 {
            self.calib_err += (err as f64).powi(2);
            self.calib_mic += (mic as f64).powi(2);
        }
        self.rng.next_f32() * level
    }

    fn anc_step(&mut self, mic: f32) -> f32 {
        // 1) reconstrói o ruído removendo o efeito estimado do anti-ruído
        let dhat = mic - dot(&self.s_hat, self.yhist.window());

        // 2) referência filtrada x'(n) = Σ ŝ_k x(n−1−k)
        let fx = dot(&self.s_hat, self.xhist.window());
        self.fxhist.push(fx);

        // 3) NLMS com vazamento: o erro é o próprio microfone
        let fxw = self.fxhist.window();
        let p = dot(fxw, fxw) + 1e-9;
        if self.cfg.leak > 0.0 {
            let k = 1.0 - self.cfg.leak;
            self.w.iter_mut().for_each(|w| *w *= k);
        }
        axpy(&mut self.w, -self.mu * mic / p, fxw);

        // 4) nova saída
        self.xhist.push(dhat);
        let ctrl = self.cfg.ctrl_taps;
        dot(&self.w, &self.xhist.window()[..ctrl])
    }

    /// Se o filtro divergir (saturação frequente ou NaN), zera e reduz μ.
    fn guard(&mut self, raw: f32) {
        self.guard_n += 1;
        if !raw.is_finite() || raw.abs() >= self.cfg.max_out {
            self.guard_clips += 1;
        }
        let window = self.cfg.rate / 4;
        let blown = !raw.is_finite();
        if blown || self.guard_n >= window {
            if blown || self.guard_clips * 20 > self.guard_n {
                self.w.fill(0.0);
                self.xhist.clear();
                self.fxhist.clear();
                self.mu *= 0.5;
                self.resets += 1;
            }
            self.guard_n = 0;
            self.guard_clips = 0;
        }
    }
}

impl Processor for Anc {
    fn process(&mut self, mic: f32) -> f32 {
        let mic = if mic.is_finite() { mic } else { 0.0 };
        let raw = match self.phase {
            Phase::Settle => 0.0,
            Phase::Baseline => {
                self.baseline_acc += (mic as f64).powi(2);
                self.baseline_n += 1;
                0.0
            }
            Phase::Calibrate => self.calibrate_step(mic),
            Phase::Run => {
                let y = self.anc_step(mic);
                self.guard(y);
                y
            }
        };
        let max = self.cfg.max_out;
        let y = if raw.is_finite() { raw.clamp(-max, max) } else { 0.0 };
        self.yhist.push(y);

        if let Some((pm, po)) = self.meter.add(mic, y) {
            let attenuation_db = match (self.phase, self.baseline_power) {
                (Phase::Run, Some(b)) => Some(power_db(b) - power_db(pm)),
                _ => None,
            };
            self.pending = Some(Report {
                phase: self.phase.name(),
                mic_db: power_db(pm),
                out_db: power_db(po),
                attenuation_db,
                calib_db: self.calib_db,
                resets: self.resets,
            });
        }

        self.left = self.left.saturating_sub(1);
        if self.left == 0 {
            self.next_phase();
        }
        y
    }

    fn take_report(&mut self) -> Option<Report> {
        self.pending.take()
    }
}

/// Modo ingênuo: inverte a polaridade do microfone com ganho e atraso fixos.
/// Serve para demonstrar por que a latência impede o cancelamento direto.
pub struct Invert {
    gain: f32,
    delay: Delay,
    delay_len: usize,
    max_out: f32,
    meter: Meter,
    pending: Option<Report>,
}

impl Invert {
    pub fn new(rate: u32, gain: f32, delay_samples: usize, max_out: f32) -> Self {
        Self {
            gain,
            delay: Delay::new(delay_samples + 1),
            delay_len: delay_samples,
            max_out,
            meter: Meter::new(rate / 2),
            pending: None,
        }
    }
}

impl Processor for Invert {
    fn process(&mut self, mic: f32) -> f32 {
        let mic = if mic.is_finite() { mic } else { 0.0 };
        self.delay.push(mic);
        let y = (-self.gain * self.delay.window()[self.delay_len]).clamp(-self.max_out, self.max_out);
        if let Some((pm, po)) = self.meter.add(mic, y) {
            self.pending = Some(Report {
                phase: "invertendo",
                mic_db: power_db(pm),
                out_db: power_db(po),
                attenuation_db: None,
                calib_db: None,
                resets: 0,
            });
        }
        y
    }

    fn take_report(&mut self) -> Option<Report> {
        self.pending.take()
    }
}
