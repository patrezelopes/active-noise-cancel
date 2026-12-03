//! Cancelador de ruído com fase oposta: FxLMS de realimentação com controle por
//! modelo interno (IMC), um único microfone (referência e erro ao mesmo tempo).
//!
//!   microfone  e(n) = d(n) + (s * y)(n)        s = caminho monitores → ar → microfone
//!   ruído      d̂(n) = e(n) − (ŝ * y)(n)        reconstrói o ruído sem o anti-ruído
//!   saída      y(n) = (w * d̂)(n)               anti-ruído (fase oposta, filtro adaptativo)
//!   adaptação  w ← w − μ·e(n)·x'(n) / ‖x'‖²     x' = d̂ filtrado por ŝ
//!
//! ŝ (inclui TODA a latência do sistema de áudio) é medido na calibração tocando
//! ruído branco baixo. Como a latência só é constante dentro de uma sessão, a
//! calibração vale até o programa reiniciar ou os dispositivos mudarem.
//! Roda inteiro no callback de saída: nada de alocação, lock bloqueante ou IO aqui.
//! Validado em simulação em `estudos/anc` (`cargo run --release -- sim`).

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};

use serde::Serialize;

use crate::config::AncParams;
use crate::dsp::{axpy, db_to_lin, dot, power_db, Delay, Rng};

/// Duração das etapas (s).
const CAL_SETTLE_S: f32 = 0.5;
const CAL_S: f32 = 8.0;
const BASELINE_S: f32 = 2.0;

/// Controles escritos pelo servidor/análise e lidos pelo callback de saída (sem locks).
pub struct AncControl {
    pub enabled: AtomicBool,
    /// Pedido de calibração (o callback consome).
    pub calibrate: AtomicBool,
    /// Dispositivos mudaram: descarta o modelo do caminho.
    pub invalidate: AtomicBool,
    /// Calibrando: a análise ignora detecções e não grava amostras.
    pub busy: AtomicBool,
    mu: AtomicU32,
    leak: AtomicU32,
    max_out: AtomicU32,
    calib_level: AtomicU32,
    /// Nível atual do anti-ruído (dBFS), para a linha do tempo das amostras.
    pub out_db: AtomicU32,
}

fn load(a: &AtomicU32) -> f32 {
    f32::from_bits(a.load(Ordering::Relaxed))
}
fn store(a: &AtomicU32, v: f32) {
    a.store(v.to_bits(), Ordering::Relaxed);
}

impl AncControl {
    pub fn new(p: &AncParams, enabled: bool) -> Self {
        let c = Self {
            enabled: AtomicBool::new(enabled),
            calibrate: AtomicBool::new(false),
            invalidate: AtomicBool::new(false),
            busy: AtomicBool::new(false),
            mu: AtomicU32::new(0),
            leak: AtomicU32::new(0),
            max_out: AtomicU32::new(0),
            calib_level: AtomicU32::new(0),
            out_db: AtomicU32::new((-120f32).to_bits()),
        };
        c.apply(p, enabled);
        c
    }

    pub fn apply(&self, p: &AncParams, enabled: bool) {
        self.enabled.store(enabled, Ordering::Relaxed);
        store(&self.mu, p.mu);
        store(&self.leak, p.leak);
        store(&self.max_out, db_to_lin(p.max_out_db));
        store(&self.calib_level, db_to_lin(p.calib_level_db));
    }

    pub fn out_db(&self) -> f32 {
        load(&self.out_db)
    }
}

#[derive(Clone, Debug, Serialize, Default)]
pub struct AncStatus {
    /// "desligado", "sem_calibracao", "calibrando", "medindo" ou "cancelando".
    pub state: String,
    /// 0..1 durante a calibração/medição.
    pub progress: Option<f32>,
    pub calibrated: bool,
    /// Quanto do sinal do microfone o modelo do caminho explica (dB; maior = melhor).
    pub calib_quality_db: Option<f32>,
    /// Latência medida monitores→microfone (ms).
    pub latency_ms: Option<f32>,
    pub mic_db: f32,
    pub out_db: f32,
    /// Redução do ruído no microfone vs. a medição antes de ligar (dB; positivo = reduziu).
    pub attenuation_db: Option<f32>,
    /// Quantas vezes o filtro divergiu e foi zerado.
    pub resets: u32,
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum Phase {
    Idle,
    CalSettle,
    Calibrate,
    Baseline,
    Run,
}

pub struct Anc {
    rate: u32,
    sec_taps: usize,
    ctrl_taps: usize,
    phase: Phase,
    left: u64,
    phase_len: u64,

    s_hat: Vec<f32>,
    w: Vec<f32>,
    yhist: Delay,
    xhist: Delay,
    fxhist: Delay,
    calibrated: bool,

    enabled: bool,
    mu_cfg: f32,
    mu: f32,
    leak: f32,
    max_out: f32,
    calib_level: f32,
    rng: Rng,

    baseline_acc: f64,
    baseline_n: u64,
    baseline_power: Option<f64>,
    calib_err: f64,
    calib_mic: f64,
    calib_db: Option<f32>,
    latency_ms: Option<f32>,

    guard_n: u32,
    guard_clips: u32,
    resets: u32,

    meter_mic: f64,
    meter_out: f64,
    meter_n: u32,
    status: Option<AncStatus>,
}

impl Anc {
    pub fn new(rate: u32, p: &AncParams) -> Self {
        Self {
            rate,
            sec_taps: p.sec_taps,
            ctrl_taps: p.ctrl_taps,
            phase: Phase::Idle,
            left: 0,
            phase_len: 1,
            s_hat: vec![0.0; p.sec_taps],
            w: vec![0.0; p.ctrl_taps],
            yhist: Delay::new(p.sec_taps),
            xhist: Delay::new(p.sec_taps.max(p.ctrl_taps)),
            fxhist: Delay::new(p.ctrl_taps),
            calibrated: false,
            enabled: false,
            mu_cfg: p.mu,
            mu: p.mu,
            leak: p.leak,
            max_out: db_to_lin(p.max_out_db),
            calib_level: db_to_lin(p.calib_level_db),
            rng: Rng::new(0x1234_5678),
            baseline_acc: 0.0,
            baseline_n: 0,
            baseline_power: None,
            calib_err: 0.0,
            calib_mic: 0.0,
            calib_db: None,
            latency_ms: None,
            guard_n: 0,
            guard_clips: 0,
            resets: 0,
            meter_mic: 0.0,
            meter_out: 0.0,
            meter_n: 0,
            status: None,
        }
    }

    fn secs(&self, s: f32) -> u64 {
        ((s * self.rate as f32) as u64).max(1)
    }

    fn enter(&mut self, phase: Phase, secs: f32) {
        self.phase = phase;
        self.phase_len = if phase == Phase::Idle || phase == Phase::Run { u64::MAX } else { self.secs(secs) };
        self.left = self.phase_len;
    }

    fn reset_control(&mut self) {
        self.w.fill(0.0);
        self.xhist.clear();
        self.fxhist.clear();
        self.guard_n = 0;
        self.guard_clips = 0;
    }

    /// Lê os controles uma vez por bloco do callback.
    pub fn update_controls(&mut self, c: &AncControl) {
        if c.invalidate.swap(false, Ordering::Relaxed) {
            self.calibrated = false;
            self.calib_db = None;
            self.latency_ms = None;
            self.s_hat.fill(0.0);
            self.reset_control();
            self.enter(Phase::Idle, 0.0);
        }
        if c.calibrate.swap(false, Ordering::Relaxed) {
            self.s_hat.fill(0.0);
            self.calibrated = false;
            self.calib_err = 0.0;
            self.calib_mic = 0.0;
            self.reset_control();
            self.enter(Phase::CalSettle, CAL_SETTLE_S);
        }
        self.enabled = c.enabled.load(Ordering::Relaxed);
        let mu = load(&c.mu);
        if mu != self.mu_cfg {
            self.mu_cfg = mu;
            self.mu = mu; // valor novo do usuário desfaz as reduções do guard
        }
        self.leak = load(&c.leak);
        self.max_out = load(&c.max_out);
        self.calib_level = load(&c.calib_level);

        match self.phase {
            Phase::Idle if self.enabled && self.calibrated => {
                self.baseline_acc = 0.0;
                self.baseline_n = 0;
                self.reset_control();
                self.enter(Phase::Baseline, BASELINE_S);
            }
            Phase::Baseline | Phase::Run if !self.enabled => self.enter(Phase::Idle, 0.0),
            _ => {}
        }
        c.busy.store(matches!(self.phase, Phase::CalSettle | Phase::Calibrate), Ordering::Relaxed);
    }

    /// Recebe uma amostra do microfone e devolve a do alto-falante.
    #[inline]
    pub fn process(&mut self, mic: f32) -> f32 {
        let mic = if mic.is_finite() { mic } else { 0.0 };
        let raw = match self.phase {
            Phase::Idle | Phase::CalSettle => 0.0,
            Phase::Calibrate => self.calibrate_step(mic),
            Phase::Baseline => {
                self.baseline_acc += (mic as f64).powi(2);
                self.baseline_n += 1;
                0.0
            }
            Phase::Run => {
                let y = self.anc_step(mic);
                self.guard(y);
                y
            }
        };
        let y = if raw.is_finite() { raw.clamp(-self.max_out, self.max_out) } else { 0.0 };
        self.yhist.push(y);
        self.meter(mic, y);

        self.left = self.left.saturating_sub(1);
        if self.left == 0 {
            self.next_phase();
        }
        y
    }

    fn next_phase(&mut self) {
        match self.phase {
            Phase::CalSettle => {
                self.yhist.clear();
                self.enter(Phase::Calibrate, CAL_S);
            }
            Phase::Calibrate => {
                if self.calib_mic > 0.0 {
                    self.calib_db = Some(power_db((self.calib_mic / self.calib_err.max(1e-20)) as f32));
                }
                let (peak, _) = self
                    .s_hat
                    .iter()
                    .enumerate()
                    .fold((0, 0f32), |(bi, bv), (i, v)| if v.abs() > bv { (i, v.abs()) } else { (bi, bv) });
                self.latency_ms = Some((peak + 1) as f32 * 1000.0 / self.rate as f32);
                self.calibrated = true;
                self.reset_control();
                self.enter(Phase::Idle, 0.0); // liga sozinho no próximo bloco se `enabled`
            }
            Phase::Baseline => {
                if self.baseline_n > 0 {
                    self.baseline_power = Some(self.baseline_acc / self.baseline_n as f64);
                }
                self.reset_control();
                self.enter(Phase::Run, 0.0);
            }
            Phase::Idle | Phase::Run => {}
        }
    }

    fn calibrate_step(&mut self, mic: f32) -> f32 {
        let win = self.yhist.window();
        let err = mic - dot(&self.s_hat, win);
        // ruído uniforme com RMS = calib_level: amplitude A = level·√3; potência na janela = N·level²
        let lvl = self.calib_level;
        let norm = self.sec_taps as f32 * lvl * lvl + 1e-9;
        axpy(&mut self.s_hat, 0.02 * err / norm, win);
        if self.left < self.phase_len / 4 {
            self.calib_err += (err as f64).powi(2);
            self.calib_mic += (mic as f64).powi(2);
        }
        self.rng.next_f32() * lvl * 1.732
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
        if self.leak > 0.0 {
            let k = 1.0 - self.leak;
            self.w.iter_mut().for_each(|w| *w *= k);
        }
        axpy(&mut self.w, -self.mu * mic / p, fxw);
        // 4) anti-ruído
        self.xhist.push(dhat);
        dot(&self.w, &self.xhist.window()[..self.ctrl_taps])
    }

    /// Divergência (saturação frequente ou NaN): zera o filtro e reduz μ.
    fn guard(&mut self, raw: f32) {
        self.guard_n += 1;
        if !raw.is_finite() || raw.abs() >= self.max_out {
            self.guard_clips += 1;
        }
        let blown = !raw.is_finite();
        if blown || self.guard_n >= self.rate / 4 {
            if blown || self.guard_clips * 20 > self.guard_n {
                self.reset_control();
                self.mu *= 0.5;
                self.resets += 1;
            }
            self.guard_n = 0;
            self.guard_clips = 0;
        }
    }

    fn meter(&mut self, mic: f32, y: f32) {
        self.meter_mic += (mic as f64).powi(2);
        self.meter_out += (y as f64).powi(2);
        self.meter_n += 1;
        if self.meter_n < self.rate / 4 {
            return;
        }
        let n = self.meter_n as f64;
        let (pm, po) = (self.meter_mic / n, self.meter_out / n);
        self.meter_mic = 0.0;
        self.meter_out = 0.0;
        self.meter_n = 0;
        let elapsed = |s: &Self| 1.0 - s.left as f32 / s.phase_len as f32;
        let (state, progress) = match self.phase {
            Phase::Idle if self.enabled && !self.calibrated => ("sem_calibracao", None),
            Phase::Idle => ("desligado", None),
            Phase::CalSettle => ("calibrando", Some(0.0)),
            Phase::Calibrate => ("calibrando", Some((CAL_SETTLE_S + elapsed(self) * CAL_S) / (CAL_SETTLE_S + CAL_S))),
            Phase::Baseline => ("medindo", Some(elapsed(self))),
            Phase::Run => ("cancelando", None),
        };
        let attenuation_db = match (self.phase, self.baseline_power) {
            (Phase::Run, Some(b)) => Some(power_db(b as f32) - power_db(pm as f32)),
            _ => None,
        };
        self.status = Some(AncStatus {
            state: state.to_string(),
            progress,
            calibrated: self.calibrated,
            calib_quality_db: self.calib_db,
            latency_ms: self.latency_ms,
            mic_db: power_db(pm as f32),
            out_db: power_db(po as f32),
            attenuation_db,
            resets: self.resets,
        });
    }

    pub fn take_status(&mut self) -> Option<AncStatus> {
        self.status.take()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Mesmo cenário do estudo: zumbido + tom com 40 ms de latência; o cancelador
    /// tem que calibrar, medir e reduzir o ruído no microfone.
    #[test]
    fn cancela_zumbido_simulado() {
        let rate = 16_000u32;
        let p = AncParams::default();
        let ctl = AncControl::new(&p, true);
        let mut anc = Anc::new(rate, &p);
        let delay = (0.040 * rate as f32) as usize;
        let mut s_true = vec![0.0f32; delay + 8];
        for (k, v) in [0.7, 0.35, -0.2, 0.0, 0.0, 0.1].iter().enumerate() {
            s_true[delay + k] = *v;
        }
        let mut ytrue = Delay::new(s_true.len());
        let mut rng = Rng::new(42);
        ctl.calibrate.store(true, Ordering::Relaxed);
        let tau = std::f32::consts::TAU;
        let total = rate as usize * 60;
        let mut last = None;
        for n in 0..total {
            if n % 256 == 0 {
                anc.update_controls(&ctl);
            }
            let t = n as f32 / rate as f32;
            let d = 0.05 * (tau * 60.0 * t).sin()
                + 0.03 * (tau * 120.0 * t + 1.0).sin()
                + 0.02 * (tau * 180.0 * t + 2.0).sin()
                + 0.005 * rng.next_f32();
            let mic = d + dot(&s_true, ytrue.window());
            let y = anc.process(mic);
            ytrue.push(y);
            if let Some(s) = anc.take_status() {
                last = Some(s);
            }
        }
        let s = last.unwrap();
        println!("{s:?}");
        assert_eq!(s.state, "cancelando");
        let lat = s.latency_ms.unwrap();
        assert!((lat - 40.0).abs() < 2.0, "latência {lat}");
        assert!(s.attenuation_db.unwrap() > 6.0, "atenuação {:?}", s.attenuation_db);
    }

    #[test]
    fn desligado_nao_emite_nada() {
        let p = AncParams::default();
        let ctl = AncControl::new(&p, false);
        let mut anc = Anc::new(16_000, &p);
        anc.update_controls(&ctl);
        for i in 0..16_000 {
            assert_eq!(anc.process((i as f32 * 0.1).sin() * 0.3), 0.0);
        }
    }
}
