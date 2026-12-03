//! Cancelador de ruído com fase oposta: FxLMS de realimentação com controle por
//! modelo interno (IMC), um único microfone (referência e erro ao mesmo tempo).
//!
//!   microfone  e(n) = d(n) + (s * y)(n)        s = caminho alto-falante → ar → microfone
//!   ruído      d̂(n) = e(n) − (ŝ * y)(n)        reconstrói o ruído sem o anti-ruído
//!   saída      y(n) = (w * d̂)(n)               anti-ruído (fase oposta, filtro adaptativo)
//!   adaptação  w ← w − μ·e(n)·x'(n) / ‖x'‖²     x' = d̂ filtrado por ŝ
//!
//! Calibração: toca ruído branco, grava o que saiu e o que o microfone ouviu e, numa
//! thread separada, (1) acha a latência pela correlação cruzada (até `MAX_LAG`) e
//! (2) identifica um FIR curto (`FIR_LEN`) em volta desse atraso. ŝ = (atraso, FIR).
//! Uma calibração que explica pouco do microfone é recusada.
//!
//! Proteções: o anti-ruído é limitado em `max_out`; divergência zera o filtro; se o
//! microfone ficar MAIS alto do que antes de ligar, o cancelamento pausa; perda de
//! amostras (underrun) muda o alinhamento e invalida a calibração.
//!
//! Roda no callback de saída: nada de alocação, lock bloqueante ou IO no caminho normal.

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};

use rustfft::num_complex::Complex;
use rustfft::FftPlanner;
use serde::Serialize;

use crate::config::AncParams;
use crate::dsp::{axpy, db_to_lin, dot, power_db, Delay, Lowpass4, Rng};

const CAL_SETTLE_S: f32 = 0.5;
const CAL_S: f32 = 10.0;
const BASELINE_S: f32 = 2.0;
/// Maior latência alto-falante→microfone aceita (s).
const MAX_LAG_S: f32 = 1.0;
/// Coeficientes do modelo em volta do atraso medido.
const FIR_LEN: usize = 4096;
/// Quantas amostras do FIR ficam antes do pico da correlação.
const FIR_PRE: usize = 32;
/// Pausa o cancelamento se ele piorar o microfone por mais que isto (dB) durante `WORSE_S`.
const WORSE_DB: f32 = 1.5;
const WORSE_S: f32 = 3.0;
/// Margem depois de ligar antes da proteção contra piora valer (convergência inicial).
const WORSE_GRACE_S: f32 = 10.0;
/// Quantos tons o modo "tons" cancela ao mesmo tempo.
pub const MAX_TONES: usize = 4;

/// Um tom sendo cancelado: oscilador interno + peso complexo (a, b) adaptado por LMS.
#[derive(Clone, Copy, Default)]
struct Tone {
    hz: f32,
    phase: f32,
    dphase: f32,
    a: f32,
    b: f32,
    /// Caminho alto-falante→microfone nesta frequência: ganho e atraso de fase.
    g: f32,
    theta: f32,
    /// Demodulação do tom no microfone (média móvel de e·cos, e·sin).
    dc: f32,
    ds: f32,
    /// Medição antes de ligar.
    base_c: f64,
    base_s: f64,
    base_pow: f32,
    /// Frequência detectada (o oscilador pode se afastar dela até `TRACK_MAX_HZ`).
    hz0: f32,
    last_ang: f32,
    track_n: u32,
    /// Proteção por tom: tempo piorando e até quando fica desligado (s de cancelamento).
    worse_s: f32,
    off_until: f32,
}

/// Acompanhamento de frequência: a cada `TRACK_N` amostras, corrige o oscilador pelo giro dos pesos.
const TRACK_N: u32 = 2000;
/// Demodulação dos tons (nível no microfone): constante de ~0,25 s, tolera ~1 Hz de erro.
const DEMOD_K: f32 = 4.0;
const TRACK_GAIN: f32 = 0.0;
const TRACK_MAX_HZ: f32 = 3.0;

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
    /// Qualidade mínima para aceitar a calibração (dB).
    min_calib: AtomicU32,
    band: AtomicU32,
    tonal: AtomicBool,
    /// Tons detectados pela análise (Hz; 0 = vazio) e versão da lista.
    tone_hz: [AtomicU32; MAX_TONES],
    tone_ver: AtomicU32,
    /// Medindo ou cancelando: a análise não troca os tons nessa hora.
    pub running: AtomicBool,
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
            min_calib: AtomicU32::new(0),
            band: AtomicU32::new(0),
            tonal: AtomicBool::new(true),
            tone_hz: Default::default(),
            tone_ver: AtomicU32::new(0),
            running: AtomicBool::new(false),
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
        store(&self.min_calib, p.min_calib_db);
        store(&self.band, p.band_hz);
        self.tonal.store(p.mode == "tons", Ordering::Relaxed);
    }

    pub fn out_db(&self) -> f32 {
        load(&self.out_db)
    }

    /// Publica os tons detectados (só troca a versão se mudarem de verdade).
    pub fn set_tones(&self, hz: &[f32]) {
        let mut changed = false;
        for i in 0..MAX_TONES {
            let new = hz.get(i).copied().unwrap_or(0.0);
            let old = load(&self.tone_hz[i]);
            if (new - old).abs() > 0.3 {
                store(&self.tone_hz[i], new);
                changed = true;
            }
        }
        if changed {
            self.tone_ver.fetch_add(1, Ordering::Relaxed);
        }
    }

    pub fn tones(&self) -> Vec<f32> {
        self.tone_hz.iter().map(load).filter(|&f| f > 0.0).collect()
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
    /// Latência medida alto-falante→microfone (ms).
    pub latency_ms: Option<f32>,
    pub mic_db: f32,
    pub out_db: f32,
    /// Redução do ruído no microfone vs. a medição antes de ligar (dB; positivo = reduziu).
    pub attenuation_db: Option<f32>,
    /// Quantas vezes o filtro divergiu e foi zerado.
    pub resets: u32,
    /// "tons" ou "banda".
    pub mode: String,
    /// Modo tons: (Hz, atenuação em dB) de cada tom.
    pub tones: Vec<(f32, Option<f32>)>,
    /// Aviso para o usuário (calibração recusada, pausa de segurança…), se houver um novo.
    #[serde(skip)]
    pub note: Option<String>,
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum Phase {
    Idle,
    CalSettle,
    Calibrate,
    /// Esperando a thread de calibração terminar as contas (saída muda).
    CalWait,
    Baseline,
    Run,
}

/// Gravação da calibração, enviada para a thread que calcula o modelo.
struct CalJob {
    out: Vec<f32>,
    mic: Vec<f32>,
    /// Potência do microfone no silêncio antes do chiado (para saber se ele ouviu o chiado).
    quiet_pow: f64,
    min_db: f32,
}

struct CalResult {
    job: CalJob,
    model: Option<(usize, Vec<f32>, f32, f32, usize)>, // (offset, fir, qualidade dB, latência ms, comprimento)
    note: Option<String>,
}

pub struct Anc {
    rate: u32,
    ctrl_taps: usize,
    phase: Phase,
    left: u64,
    phase_len: u64,

    /// Modelo do caminho: FIR de `FIR_LEN` coeficientes começando em `s_off` amostras de atraso.
    s_off: usize,
    s_fir: Vec<f32>,
    /// Coeficientes efetivamente usados de `s_fir`.
    s_len: usize,
    w: Vec<f32>,
    yhist: Delay,
    xhist: Delay,
    fxhist: Delay,
    calibrated: bool,

    enabled: bool,
    /// Reduz μ quando a latência é grande (FxLMS com atraso longo diverge com passo grande).
    mu_scale: f32,
    mu_cfg: f32,
    mu: f32,
    leak: f32,
    max_out: f32,
    calib_level: f32,
    min_calib: f32,
    /// Faixa tratada: o microfone e o chiado de calibração passam por um passa-baixa nela.
    band_hz: f32,
    lp_mic: Lowpass4,
    lp_cal: Lowpass4,
    tonal: bool,
    tones: [Tone; MAX_TONES],
    tone_ver: u32,
    rng: Rng,

    cal_out: Vec<f32>,
    cal_mic: Vec<f32>,
    cal_pos: usize,
    quiet_acc: f64,
    quiet_n: u64,
    cal_tx: Sender<CalJob>,
    cal_rx: Receiver<CalResult>,

    baseline_acc: f64,
    baseline_n: u64,
    baseline_power: Option<f64>,
    calib_db: Option<f32>,
    latency_ms: Option<f32>,
    worse_s: f32,
    run_s: f32,

    guard_n: u32,
    guard_clips: u32,
    resets: u32,

    meter_mic: f64,
    meter_band: f64,
    meter_out: f64,
    meter_n: u32,
    status: Option<AncStatus>,
    note: Option<String>,
}

impl Anc {
    pub fn new(rate: u32, p: &AncParams) -> Self {
        let max_lag = (MAX_LAG_S * rate as f32) as usize;
        let hist = max_lag + FIR_LEN;
        let cal_len = (CAL_S * rate as f32) as usize;
        let (cal_tx, job_rx) = mpsc::channel::<CalJob>();
        let (res_tx, cal_rx) = mpsc::channel::<CalResult>();
        std::thread::Builder::new()
            .name("calibracao".into())
            .spawn(move || {
                for job in job_rx {
                    let r = identify(job, max_lag);
                    if res_tx.send(r).is_err() {
                        break;
                    }
                }
            })
            .expect("thread de calibração");
        Self {
            rate,
            ctrl_taps: p.ctrl_taps,
            phase: Phase::Idle,
            left: u64::MAX,
            phase_len: u64::MAX,
            s_off: 0,
            s_fir: vec![0.0; FIR_LEN],
            s_len: FIR_LEN,
            w: vec![0.0; p.ctrl_taps],
            yhist: Delay::new(hist),
            xhist: Delay::new(hist.max(p.ctrl_taps)),
            fxhist: Delay::new(p.ctrl_taps),
            calibrated: false,
            enabled: false,
            mu_scale: 1.0,
            mu_cfg: p.mu,
            mu: p.mu,
            leak: p.leak,
            max_out: db_to_lin(p.max_out_db),
            calib_level: db_to_lin(p.calib_level_db),
            min_calib: p.min_calib_db,
            band_hz: p.band_hz,
            lp_mic: Lowpass4::new(rate as f32, p.band_hz),
            lp_cal: Lowpass4::new(rate as f32, p.band_hz),
            tonal: p.mode == "tons",
            tones: [Tone::default(); MAX_TONES],
            tone_ver: u32::MAX,
            rng: Rng::new(0x1234_5678),
            cal_out: vec![0.0; cal_len],
            cal_mic: vec![0.0; cal_len],
            cal_pos: 0,
            quiet_acc: 0.0,
            quiet_n: 0,
            cal_tx,
            cal_rx,
            baseline_acc: 0.0,
            baseline_n: 0,
            baseline_power: None,
            calib_db: None,
            latency_ms: None,
            worse_s: 0.0,
            run_s: 0.0,
            guard_n: 0,
            guard_clips: 0,
            resets: 0,
            meter_mic: 0.0,
            meter_band: 0.0,
            meter_out: 0.0,
            meter_n: 0,
            status: None,
            note: None,
        }
    }

    fn enter(&mut self, phase: Phase, secs: f32) {
        self.phase = phase;
        self.phase_len = match phase {
            Phase::Idle | Phase::Run | Phase::CalWait => u64::MAX,
            _ => ((secs * self.rate as f32) as u64).max(1),
        };
        self.left = self.phase_len;
    }

    fn reset_control(&mut self) {
        self.w.fill(0.0);
        self.xhist.clear();
        self.fxhist.clear();
        self.guard_n = 0;
        self.guard_clips = 0;
        self.worse_s = 0.0;
        for t in self.tones.iter_mut() {
            t.a = 0.0;
            t.b = 0.0;
            t.dc = 0.0;
            t.ds = 0.0;
        }
    }

    /// Ganho e fase do caminho (modelo ŝ) em cada frequência de tom.
    fn tone_paths(&mut self) {
        for i in 0..MAX_TONES {
            let t = &mut self.tones[i];
            if t.hz <= 0.0 {
                continue;
            }
            let w = std::f32::consts::TAU * t.hz / self.rate as f32;
            let (mut re, mut im) = (0f32, 0f32);
            for j in 0..self.s_len {
                let lag = (self.s_off + 1 + j) as f32;
                let (s, c) = (w * lag).sin_cos();
                re += self.s_fir[j] * c;
                im -= self.s_fir[j] * s;
            }
            // G = g·e^{−iθ}
            t.g = (re * re + im * im).sqrt();
            t.theta = -im.atan2(re);
        }
    }

    fn uncalibrate(&mut self, note: Option<&str>) {
        self.calibrated = false;
        self.calib_db = None;
        self.latency_ms = None;
        self.s_fir.fill(0.0);
        self.reset_control();
        self.enter(Phase::Idle, 0.0);
        if let Some(n) = note {
            self.note = Some(n.to_string());
        }
    }

    /// O microfone não entregou amostra a tempo: a latência mudou.
    pub fn on_underrun(&mut self) {
        if matches!(self.phase, Phase::Calibrate | Phase::Baseline | Phase::Run) || self.calibrated {
            self.uncalibrate(Some(
                "o áudio perdeu amostras e o alinhamento entre alto-falante e microfone mudou; calibre de novo",
            ));
        }
    }

    /// Lê os controles uma vez por bloco do callback.
    pub fn update_controls(&mut self, c: &AncControl) {
        if c.invalidate.swap(false, Ordering::Relaxed) {
            self.uncalibrate(None);
        }
        if c.calibrate.swap(false, Ordering::Relaxed) && self.phase != Phase::CalWait {
            self.uncalibrate(None);
            self.cal_pos = 0;
            self.quiet_acc = 0.0;
            self.quiet_n = 0;
            self.enter(Phase::CalSettle, CAL_SETTLE_S);
        }
        if self.phase == Phase::CalWait {
            if let Ok(r) = self.cal_rx.try_recv() {
                self.finish_calibration(r);
            }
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
        self.min_calib = load(&c.min_calib);
        let tonal = c.tonal.load(Ordering::Relaxed);
        if tonal != self.tonal {
            self.tonal = tonal;
            self.reset_control();
            if matches!(self.phase, Phase::Baseline | Phase::Run) {
                self.enter(Phase::Idle, 0.0); // remede antes de voltar
            }
        }
        let ver = c.tone_ver.load(Ordering::Relaxed);
        if ver != self.tone_ver {
            self.tone_ver = ver;
            for i in 0..MAX_TONES {
                let hz = load(&c.tone_hz[i]);
                let t = &mut self.tones[i];
                if (hz - t.hz).abs() > 0.3 {
                    *t = Tone { hz, hz0: hz, dphase: std::f32::consts::TAU * hz / self.rate as f32, ..Tone::default() };
                }
            }
            self.tone_paths();
        }
        let band = load(&c.band);
        if band > 0.0 && band != self.band_hz {
            self.band_hz = band;
            self.lp_mic = Lowpass4::new(self.rate as f32, band);
            self.lp_cal = Lowpass4::new(self.rate as f32, band);
            if self.calibrated || self.phase != Phase::Idle {
                self.uncalibrate(Some("a faixa do cancelador mudou: calibre de novo"));
            }
        }

        match self.phase {
            Phase::Idle if self.enabled && self.calibrated => {
                self.baseline_acc = 0.0;
                self.baseline_n = 0;
                for t in self.tones.iter_mut() {
                    t.base_c = 0.0;
                    t.base_s = 0.0;
                }
                self.reset_control();
                self.enter(Phase::Baseline, BASELINE_S);
            }
            Phase::Baseline | Phase::Run if !self.enabled => self.enter(Phase::Idle, 0.0),
            _ => {}
        }
        c.busy.store(matches!(self.phase, Phase::CalSettle | Phase::Calibrate | Phase::CalWait), Ordering::Relaxed);
        c.running.store(matches!(self.phase, Phase::Baseline | Phase::Run), Ordering::Relaxed);
    }

    fn finish_calibration(&mut self, r: CalResult) {
        // devolve os buffers (sem alocar de novo)
        self.cal_out = r.job.out;
        self.cal_mic = r.job.mic;
        match r.model {
            Some((off, fir, q, lat, len)) => {
                self.s_len = len;
                self.s_off = off;
                self.s_fir.copy_from_slice(&fir);
                self.calib_db = Some(q);
                self.latency_ms = Some(lat);
                self.mu_scale = (40.0 / lat.max(1.0)).min(1.0);
                self.calibrated = true;
                self.reset_control();
                self.yhist.clear();
                self.tone_paths();
                self.enter(Phase::Idle, 0.0); // liga sozinho no próximo bloco se `enabled`
            }
            None => self.uncalibrate(None),
        }
        if let Some(n) = r.note {
            self.note = Some(n);
        }
    }

    /// Recebe uma amostra do microfone e devolve a do alto-falante.
    #[inline]
    pub fn process(&mut self, mic: f32) -> f32 {
        let mic_full = if mic.is_finite() { mic } else { 0.0 };
        // tudo abaixo trabalha só na faixa grave (o modelo do caminho inclui este filtro)
        let mic = self.lp_mic.process(mic_full);
        let raw = match self.phase {
            Phase::CalSettle => {
                self.quiet_acc += (mic as f64).powi(2);
                self.quiet_n += 1;
                0.0
            }
            Phase::Idle | Phase::CalWait => 0.0,
            Phase::Calibrate => {
                // ruído branco filtrado na faixa, com RMS ≈ calib_level
                let gain = self.calib_level * 1.732 * (self.rate as f32 / 2.0 / self.band_hz).sqrt();
                let y = self.lp_cal.process(self.rng.next_f32() * gain);
                if self.cal_pos < self.cal_out.len() {
                    self.cal_out[self.cal_pos] = y;
                    self.cal_mic[self.cal_pos] = mic;
                    self.cal_pos += 1;
                }
                y
            }
            Phase::Baseline => {
                self.baseline_acc += (mic as f64).powi(2);
                self.baseline_n += 1;
                let k = DEMOD_K / self.rate as f32;
                for t in self.tones.iter_mut().filter(|t| t.hz > 0.0) {
                    let (s, c) = t.phase.sin_cos();
                    t.dc += (mic * c - t.dc) * k;
                    t.ds += (mic * s - t.ds) * k;
                    t.base_c += (t.dc * t.dc + t.ds * t.ds) as f64;
                }
                0.0
            }
            Phase::Run => {
                let y = if self.tonal { self.tone_step(mic) } else { self.anc_step(mic) };
                self.guard(y);
                y
            }
        };
        // o limite de saída vale para o anti-ruído; a calibração usa o próprio nível (cortá-la distorce o modelo)
        let lim = if self.phase == Phase::Calibrate { 0.99 } else { self.max_out };
        let y = if raw.is_finite() { raw.clamp(-lim, lim) } else { 0.0 };
        // na calibração o mic de cada amostra corresponde à saída de amostras anteriores:
        // a gravação acima já casa `out[n]` com `mic[n]`; a correlação acha o atraso
        self.yhist.push(y);
        for t in self.tones.iter_mut() {
            t.phase += t.dphase;
            if t.phase > std::f32::consts::PI {
                t.phase -= std::f32::consts::TAU;
            }
        }
        self.meter(mic_full, mic, y);

        self.left = self.left.saturating_sub(1);
        if self.left == 0 {
            self.next_phase();
        }
        y
    }

    fn next_phase(&mut self) {
        match self.phase {
            Phase::CalSettle => {
                self.cal_pos = 0;
                self.enter(Phase::Calibrate, CAL_S);
            }
            Phase::Calibrate => {
                let quiet_pow = self.quiet_acc / self.quiet_n.max(1) as f64;
                let job = CalJob { out: std::mem::take(&mut self.cal_out), mic: std::mem::take(&mut self.cal_mic), quiet_pow, min_db: self.min_calib };
                if self.cal_tx.send(job).is_ok() {
                    self.enter(Phase::CalWait, 0.0);
                } else {
                    self.uncalibrate(Some("falha interna na calibração"));
                }
            }
            Phase::Baseline => {
                if self.baseline_n > 0 {
                    self.baseline_power = Some(self.baseline_acc / self.baseline_n as f64);
                    let n = self.baseline_n as f64;
                    for t in self.tones.iter_mut() {
                        t.base_pow = (t.base_c / n) as f32;
                    }
                }
                self.reset_control();
                self.run_s = 0.0;
                self.enter(Phase::Run, 0.0);
            }
            Phase::Idle | Phase::Run | Phase::CalWait => {}
        }
    }

    #[inline]
    fn path(&self, hist: &Delay) -> f32 {
        dot(&self.s_fir[..self.s_len], &hist.window()[self.s_off..self.s_off + self.s_len])
    }

    fn anc_step(&mut self, mic: f32) -> f32 {
        // 1) reconstrói o ruído removendo o efeito estimado do anti-ruído
        let dhat = mic - self.path(&self.yhist);
        // 2) referência filtrada pelo modelo do caminho
        let fx = self.path(&self.xhist);
        self.fxhist.push(fx);
        // 3) NLMS com vazamento: o erro é o próprio microfone
        let fxw = self.fxhist.window();
        let p = dot(fxw, fxw) + 1e-9;
        if self.leak > 0.0 {
            let k = 1.0 - self.leak;
            self.w.iter_mut().for_each(|w| *w *= k);
        }
        axpy(&mut self.w, -self.mu * self.mu_scale * mic / p, fxw);
        // 4) anti-ruído
        self.xhist.push(dhat);
        dot(&self.w, &self.xhist.window()[..self.ctrl_taps])
    }

    /// Modo tons: para cada tom, y += a·cos + b·sin; (a, b) adaptados por LMS com a
    /// referência filtrada pelo caminho naquela frequência (g, θ). Sons fora dos tons não
    /// entram na referência, então não são amplificados.
    fn tone_step(&mut self, e: f32) -> f32 {
        // passo relativo ao knob de adaptação (1e-4 → constante de tempo ~2 s)
        // constante de tempo do LMS ≈ 2/μ amostras; com atraso longo ela precisa ficar bem acima
        // da latência (≥ 4×), senão o filtro corrige antes de ouvir o efeito e oscila
        let lat_samples = self.latency_ms.unwrap_or(40.0) * self.rate as f32 / 1000.0;
        let mu_t = (1e-4 * (self.mu / 1e-4)).min(0.5 / lat_samples.max(1.0));
        let k = DEMOD_K / self.rate as f32;
        let leak = 1.0 - self.leak;
        let mut y = 0.0;
        let run_s = self.run_s;
        let band = self.band_hz;
        for t in self.tones.iter_mut().filter(|t| t.hz > 0.0 && t.hz <= band && t.g > 1e-6) {
            let (s, c) = t.phase.sin_cos();
            t.dc += (e * c - t.dc) * k;
            t.ds += (e * s - t.ds) * k;
            if run_s < t.off_until {
                continue; // tom pausado pela proteção
            }
            y += t.a * c + t.b * s;
            let (s2, c2) = (t.phase - t.theta).sin_cos();
            let step = mu_t * e / t.g;
            t.a = t.a * leak - step * c2;
            t.b = t.b * leak - step * s2;
            // se o tom real está numa frequência um pouco diferente, os pesos giram:
            // y = Re{(a − ib)·e^{iφ}}, então o oscilador está lento quando atan2(b, a) diminui
            t.track_n += 1;
            if t.track_n >= TRACK_N {
                t.track_n = 0;
                let ang = t.b.atan2(t.a);
                if t.a * t.a + t.b * t.b > 1e-12 {
                    let mut d = ang - t.last_ang;
                    if d > std::f32::consts::PI {
                        d -= std::f32::consts::TAU;
                    } else if d < -std::f32::consts::PI {
                        d += std::f32::consts::TAU;
                    }
                    let tau = std::f32::consts::TAU;
                    let max = tau * (t.hz0 + TRACK_MAX_HZ) / self.rate as f32;
                    let min = tau * (t.hz0 - TRACK_MAX_HZ).max(1.0) / self.rate as f32;
                    t.dphase = (t.dphase - TRACK_GAIN * d / TRACK_N as f32).clamp(min, max);
                    t.hz = t.dphase * self.rate as f32 / tau;
                }
                t.last_ang = ang;
            }
        }
        y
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

    /// `mic_full` para o nível exibido; `mic_band` (faixa tratada) para a atenuação.
    fn meter(&mut self, mic_full: f32, mic_band: f32, y: f32) {
        self.meter_band += (mic_band as f64).powi(2);
        self.meter_mic += (mic_full as f64).powi(2);
        self.meter_out += (y as f64).powi(2);
        self.meter_n += 1;
        let window = self.rate / 4;
        if self.meter_n < window {
            return;
        }
        let n = self.meter_n as f64;
        let (pm, po, pb) = (self.meter_mic / n, self.meter_out / n, self.meter_band / n);
        self.meter_band = 0.0;
        self.meter_mic = 0.0;
        self.meter_out = 0.0;
        self.meter_n = 0;
        let tone_att = |t: &Tone| {
            let now = t.dc * t.dc + t.ds * t.ds;
            (t.base_pow > 0.0).then(|| power_db(t.base_pow) - power_db(now))
        };
        let band = self.band_hz;
        let active: Vec<&Tone> = self.tones.iter().filter(|t| t.hz > 0.0 && t.hz <= band).collect();
        let attenuation_db = match (self.phase, self.baseline_power) {
            (Phase::Run, _) if self.tonal => {
                let base: f32 = active.iter().map(|t| t.base_pow).sum();
                let now: f32 = active.iter().map(|t| t.dc * t.dc + t.ds * t.ds).sum();
                (base > 0.0).then(|| power_db(base) - power_db(now))
            }
            (Phase::Run, Some(b)) => Some(power_db(b as f32) - power_db(pb as f32)),
            _ => None,
        };
        let tones: Vec<(f32, Option<f32>)> = self
            .tones
            .iter()
            .filter(|t| t.hz > 0.0)
            .map(|t| (t.hz, if self.phase == Phase::Run && t.hz <= band { tone_att(t) } else { None }))
            .collect();
        // segurança: se está piorando o microfone, pausa e pede nova calibração
        if self.phase == Phase::Run {
            self.run_s += window as f32 / self.rate as f32;
        }
        if self.tonal && self.phase == Phase::Run && self.run_s > WORSE_GRACE_S {
            let dt = window as f32 / self.rate as f32;
            let run_s = self.run_s;
            for t in self.tones.iter_mut().filter(|t| t.hz > 0.0 && t.hz <= band && t.base_pow > 0.0 && run_s >= t.off_until) {
                let att = power_db(t.base_pow) - power_db(t.dc * t.dc + t.ds * t.ds);
                t.worse_s = if att < -WORSE_DB { t.worse_s + dt } else { 0.0 };
                if t.worse_s >= WORSE_S {
                    // só este tom: zera e deixa quieto por 15 s, depois tenta de novo
                    t.a = 0.0;
                    t.b = 0.0;
                    t.worse_s = 0.0;
                    t.off_until = run_s + 15.0;
                }
            }
        }
        let total_limit = if self.tonal { -6.0 } else { -WORSE_DB };
        // piora grande: pausa na hora, sem esperar a margem de convergência
        let big = attenuation_db.is_some_and(|a| a < -10.0) && self.run_s > 2.0;
        if let Some(a) = attenuation_db.filter(|_| self.run_s > WORSE_GRACE_S || big) {
            if a < total_limit {
                self.worse_s += window as f32 / self.rate as f32;
                if self.worse_s >= WORSE_S || (big && self.worse_s >= 0.5) {
                    let msg = format!(
                        "o cancelamento estava aumentando o ruído no microfone ({:.1} dB) e foi pausado; \
                         confira a posição do microfone e calibre de novo",
                        a
                    );
                    self.uncalibrate(Some(&msg));
                }
            } else {
                self.worse_s = 0.0;
            }
        }
        let elapsed = |s: &Self| 1.0 - s.left as f32 / s.phase_len as f32;
        let (state, progress) = match self.phase {
            Phase::Idle if self.enabled && !self.calibrated => ("sem_calibracao", None),
            Phase::Idle => ("desligado", None),
            Phase::CalSettle => ("calibrando", Some(0.0)),
            Phase::Calibrate => ("calibrando", Some(0.05 + 0.85 * elapsed(self))),
            Phase::CalWait => ("calibrando", Some(0.95)),
            Phase::Baseline => ("medindo", Some(elapsed(self))),
            Phase::Run => ("cancelando", None),
        };
        self.status = Some(AncStatus {
            state: state.to_string(),
            progress,
            calibrated: self.calibrated,
            calib_quality_db: self.calib_db,
            latency_ms: self.latency_ms,
            mic_db: power_db(pm as f32),
            out_db: power_db(po as f32),
            attenuation_db: if self.phase == Phase::Run { attenuation_db } else { None },
            resets: self.resets,
            mode: if self.tonal { "tons" } else { "banda" }.to_string(),
            tones,
            note: self.note.take(),
        });
    }

    pub fn take_status(&mut self) -> Option<AncStatus> {
        self.status.take()
    }
}

/// Calcula o modelo do caminho a partir da gravação (roda fora do callback).
fn identify(job: CalJob, max_lag: usize) -> CalResult {
    let n = job.out.len().min(job.mic.len());
    let (out, mic) = (&job.out[..n], &job.mic[..n]);
    let mic_pow = mic.iter().map(|&x| (x as f64).powi(2)).sum::<f64>() / n.max(1) as f64;
    let out_pow = out.iter().map(|&x| (x as f64).powi(2)).sum::<f64>() / n.max(1) as f64;
    let fail = |job, note: String| CalResult { job, model: None, note: Some(note) };
    if n < max_lag * 2 || out_pow <= 0.0 {
        return fail(job, "calibração curta demais".into());
    }
    if mic_pow < 1e-10 {
        return fail(job, "calibração recusada: o microfone não captou nada (está mutado?)".into());
    }

    // 1) correlação cruzada por FFT: r[k] = Σ mic[i]·out[i−k], k = 0..max_lag
    let size = (n + max_lag).next_power_of_two();
    let mut planner = FftPlanner::<f32>::new();
    let fwd = planner.plan_fft_forward(size);
    let inv = planner.plan_fft_inverse(size);
    let mut a: Vec<Complex<f32>> = (0..size).map(|i| Complex::new(if i < n { mic[i] } else { 0.0 }, 0.0)).collect();
    let mut b: Vec<Complex<f32>> = (0..size).map(|i| Complex::new(if i < n { out[i] } else { 0.0 }, 0.0)).collect();
    fwd.process(&mut a);
    fwd.process(&mut b);
    for (x, y) in a.iter_mut().zip(&b) {
        *x *= y.conj();
    }
    inv.process(&mut a);
    let (lag, peak) = (1..=max_lag).fold((1, 0f32), |(bk, bv), k| {
        let v = a[k].re.abs();
        if v > bv {
            (k, v)
        } else {
            (bk, bv)
        }
    });
    // nitidez do pico: pico / mediana de |r| (um caminho real dá um pico bem destacado)
    let mut mags: Vec<f32> = (1..=max_lag).map(|k| a[k].re.abs()).collect();
    mags.sort_by(|x, y| x.total_cmp(y));
    let sharp_db = 20.0 * (peak / mags[mags.len() / 2].max(1e-20)).log10();
    let diag = format!(
        "microfone: {:.0} dBFS antes do chiado, {:.0} dBFS durante; pico do atraso {:.0} dB acima do resto",
        10.0 * job.quiet_pow.max(1e-12).log10(),
        10.0 * mic_pow.max(1e-12).log10(),
        sharp_db
    );

    // 2) FIR curto em volta do atraso, por estimativa espectral (Welch): H = Sxy / Sxx.
    //    Não adapta, então não "persegue" o ruído de fundo; mede o caminho.
    //    Convenção do callback: janela[j] = out[i−1−j]; o pico em `lag` fica em j = lag−1.
    let off = (lag - 1).saturating_sub(FIR_PRE);
    let start = off + 1;
    // u[i] = out[i−1−off]: com isso mic[i] ≈ Σ fir[j]·u[i−j]
    let u: Vec<f32> = (0..n).map(|i| if i >= start { out[i - 1 - off] } else { 0.0 }).collect();
    // estima nos primeiros 2/3 e mede a qualidade no último 1/3 (dados que o ajuste não viu)
    let split = start + (n - start) * 2 / 3;
    let seg = FIR_LEN * 4;
    let win: Vec<f32> = (0..seg).map(|i| 0.5 - 0.5 * (std::f32::consts::TAU * i as f32 / seg as f32).cos()).collect();
    let fwd_s = planner.plan_fft_forward(seg);
    let inv_s = planner.plan_fft_inverse(seg);
    let mut sxx = vec![0f32; seg];
    let mut sxy = vec![Complex::new(0f32, 0f32); seg];
    let mut i0 = start;
    while i0 + seg <= split {
        let mut xu: Vec<Complex<f32>> = (0..seg).map(|k| Complex::new(u[i0 + k] * win[k], 0.0)).collect();
        let mut xm: Vec<Complex<f32>> = (0..seg).map(|k| Complex::new(mic[i0 + k] * win[k], 0.0)).collect();
        fwd_s.process(&mut xu);
        fwd_s.process(&mut xm);
        for k in 0..seg {
            sxx[k] += xu[k].norm_sqr();
            sxy[k] += xm[k] * xu[k].conj();
        }
        i0 += seg / 2;
    }
    let reg = sxx.iter().cloned().fold(0f32, f32::max) * 1e-3;
    let mut h: Vec<Complex<f32>> = (0..seg).map(|k| sxy[k] / (sxx[k] + reg)).collect();
    inv_s.process(&mut h);
    let fir: Vec<f32> = (0..FIR_LEN).map(|j| h[j].re / seg as f32).collect();

    // qualidade em dados não vistos, com o modelo truncado em 32, 128 e 256 ms (diagnóstico de reverberação)
    let eval = |len: usize| -> f32 {
        let (mut err_pow, mut ref_pow) = (0f64, 0f64);
        for i in split.max(start + FIR_LEN)..n {
            let est = dot(&fir[..len], &u[i + 1 - len..=i].iter().rev().copied().collect::<Vec<f32>>());
            let e = mic[i] - est;
            err_pow += (e as f64).powi(2);
            ref_pow += (mic[i] as f64).powi(2);
        }
        (10.0 * (ref_pow / err_pow.max(1e-20)).log10()) as f32
    };
    let q_by_len: Vec<(usize, f32)> = [FIR_LEN / 8, FIR_LEN / 2, FIR_LEN].iter().map(|&l| (l, eval(l))).collect();
    // deriva: atraso medido no primeiro e no último terço da gravação
    let mut lag_in = |a0: usize, a1: usize| -> usize {
        let len = a1 - a0;
        let size = (len + max_lag).next_power_of_two();
        let f = planner.plan_fft_forward(size);
        let iv = planner.plan_fft_inverse(size);
        let mut p: Vec<Complex<f32>> = (0..size).map(|i| Complex::new(if i < len { mic[a0 + i] } else { 0.0 }, 0.0)).collect();
        let mut q: Vec<Complex<f32>> = (0..size).map(|i| Complex::new(if i < len { out[a0 + i] } else { 0.0 }, 0.0)).collect();
        f.process(&mut p);
        f.process(&mut q);
        for (x, y) in p.iter_mut().zip(&q) {
            *x *= y.conj();
        }
        iv.process(&mut p);
        (1..=max_lag.min(len - 1)).max_by(|&a, &b| p[a].re.abs().total_cmp(&p[b].re.abs())).unwrap_or(1)
    };
    let third = n / 3;
    let drift = lag_in(2 * third, n) as i64 - lag_in(0, third) as i64;
    let rate_hz = (max_lag as f32) / MAX_LAG_S;
    let diag2 = format!(
        "modelo com {}: {}; atraso mudou {} amostras ({:.1} ms) entre o início e o fim",
        q_by_len.iter().map(|(l, _)| format!("{:.0} ms", *l as f32 * 1000.0 / rate_hz)).collect::<Vec<_>>().join("/"),
        q_by_len.iter().map(|(_, q)| format!("{q:.1} dB")).collect::<Vec<_>>().join("/"),
        drift,
        drift as f32 * 1000.0 / rate_hz
    );
    // o mais curto que fique a menos de 0,5 dB do melhor
    let best = q_by_len.iter().map(|x| x.1).fold(f32::MIN, f32::max);
    let (s_len, quality) = *q_by_len.iter().find(|x| x.1 >= best - 0.5).unwrap();
    let mut fir = fir;
    fir[s_len..].fill(0.0);
    let latency_ms = lag as f32 * 1000.0 / rate_hz;
    let diag = format!("{diag}; {diag2}");
    let min_db = job.min_db;
    let rise_db = 10.0 * (mic_pow / job.quiet_pow.max(1e-20)).log10() as f32;
    if rise_db < 3.0 {
        let note = format!(
            "calibração recusada: o microfone não ouviu o chiado (subiu só {rise_db:.1} dB). \
             Confira se a saída escolhida é a dos alto-falantes perto do microfone e se o volume deles não está no mínimo"
        );
        return fail(job, note);
    }
    if !quality.is_finite() || quality < min_db {
        let note = format!(
            "calibração recusada: o modelo explicou só {quality:.1} dB do microfone, abaixo do mínimo de {min_db:.1} dB \
             (latência estimada {latency_ms:.0} ms; {diag}). Aumente o volume da calibração ou dos alto-falantes, aproxime o microfone e evite barulho durante a medição"
        );
        return fail(job, note);
    }
    CalResult {
        job,
        model: Some((off, fir, quality, latency_ms, s_len)),
        note: Some(format!("calibrado: latência {latency_ms:.0} ms, modelo do caminho {quality:.1} dB ({diag})")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Simula sala com zumbido e o caminho com `delay_ms`; calibra, liga e mede.
    /// `tons`: modo tons (com rajadas de "voz" por cima); senão, modo banda.
    fn simula_modo(delay_ms: f32, tons: bool) -> AncStatus {
        simula_tons(delay_ms, tons, &[60.0, 120.0, 180.0])
    }

    /// `detectados`: frequências informadas ao cancelador (os tons reais são 60/120/180 Hz).
    fn simula_tons(delay_ms: f32, tons: bool, detectados: &[f32]) -> AncStatus {
        let rate = 16_000u32;
        let p = AncParams { mode: if tons { "tons" } else { "banda" }.into(), ..AncParams::default() };
        let ctl = AncControl::new(&p, true);
        if tons {
            ctl.set_tones(detectados);
        }
        let mut anc = Anc::new(rate, &p);
        let delay = (delay_ms / 1000.0 * rate as f32) as usize;
        let mut s_true = vec![0.0f32; delay + 8];
        for (k, v) in [0.7, 0.35, -0.2, 0.0, 0.0, 0.1].iter().enumerate() {
            s_true[delay + k] = *v;
        }
        let mut ytrue = Delay::new(s_true.len());
        let mut rng = Rng::new(42);
        ctl.calibrate.store(true, Ordering::Relaxed);
        let tau = std::f32::consts::TAU;
        let mut last = None;
        for n in 0..rate as usize * 60 {
            if n % 256 == 0 {
                anc.update_controls(&ctl);
                if anc.phase == Phase::CalWait {
                    // nos testes, espera a thread de calibração (no programa o áudio segue mudo)
                    let r = anc.cal_rx.recv().unwrap();
                    anc.finish_calibration(r);
                }
            }
            let t = n as f32 / rate as f32;
            // rajadas de "voz": 0,3 s de ruído forte a cada 4 s, só no modo tons
            let voz = if tons && (t % 4.0) < 0.3 { 0.05 * rng.next_f32() } else { 0.0 };
            let d = 0.05 * (tau * 60.0 * t).sin()
                + 0.03 * (tau * 120.0 * t + 1.0).sin()
                + 0.02 * (tau * 180.0 * t + 2.0).sin()
                + 0.005 * rng.next_f32()
                + voz;
            let mic = d + dot(&s_true, ytrue.window());
            let y = anc.process(mic);
            ytrue.push(y);
            if let Some(s) = anc.take_status() {
                if let Some(n) = &s.note {
                    println!("nota: {n}");
                }
                last = Some(s);
            }
        }
        last.unwrap()
    }

    fn simula(delay_ms: f32) -> AncStatus {
        simula_modo(delay_ms, false)
    }

    #[test]
    fn modo_tons_estavel_com_adaptacao_no_maximo() {
        // o usuário colocou Adaptação em 0,001 (10×) e Saída máx. em -3 dB: não pode oscilar
        let rate = 16_000u32;
        let p = AncParams { mode: "tons".into(), mu: 0.001, max_out_db: -3.0, ..AncParams::default() };
        let ctl = AncControl::new(&p, true);
        ctl.set_tones(&[60.0, 120.0, 180.0]);
        let mut anc = Anc::new(rate, &p);
        let delay = (0.270 * rate as f32) as usize;
        let mut s_true = vec![0.0f32; delay + 8];
        s_true[delay] = 0.7;
        s_true[delay + 1] = 0.35;
        let mut ytrue = Delay::new(s_true.len());
        let mut rng = Rng::new(9);
        ctl.calibrate.store(true, Ordering::Relaxed);
        let tau = std::f32::consts::TAU;
        let mut last = None;
        for n in 0..rate as usize * 60 {
            if n % 256 == 0 {
                anc.update_controls(&ctl);
                if anc.phase == Phase::CalWait {
                    let r = anc.cal_rx.recv().unwrap();
                    anc.finish_calibration(r);
                }
            }
            let t = n as f32 / rate as f32;
            let d = 0.05 * (tau * 60.0 * t).sin() + 0.03 * (tau * 120.0 * t).sin() + 0.02 * (tau * 180.0 * t).sin() + 0.005 * rng.next_f32();
            let y = anc.process(d + dot(&s_true, ytrue.window()));
            ytrue.push(y);
            if let Some(s) = anc.take_status() {
                last = Some(s);
            }
        }
        let s = last.unwrap();
        println!("{s:?}");
        assert_eq!(s.state, "cancelando");
        assert!(s.attenuation_db.unwrap() > 10.0, "{:?}", s.attenuation_db);
    }

    #[test]
    fn modo_tons_acompanha_frequencia_errada() {
        // detecção errou um pouco (resolução, deriva do compressor)
        // com a FFT de 4 s, o erro de detecção medido no ar-condicionado real foi de ~±0,05 Hz
        let s = simula_tons(250.0, true, &[60.05, 120.05, 179.95]);
        println!("{s:?}");
        assert!(s.attenuation_db.unwrap() > 5.0, "{:?}", s.attenuation_db);
    }

    #[test]
    fn modo_tons_cancela_com_latencia_grande_e_voz() {
        let s = simula_modo(250.0, true);
        println!("{s:?}");
        assert_eq!(s.state, "cancelando");
        assert_eq!(s.resets, 0);
        assert!(s.attenuation_db.unwrap() > 15.0, "{:?}", s.attenuation_db);
    }

    #[test]
    fn cancela_zumbido_com_40ms() {
        let s = simula(40.0);
        println!("{s:?}");
        assert_eq!(s.state, "cancelando");
        assert!((s.latency_ms.unwrap() - 40.0).abs() < 2.0, "{:?}", s.latency_ms);
        assert!(s.attenuation_db.unwrap() > 6.0, "{:?}", s.attenuation_db);
    }

    #[test]
    fn mede_latencia_grande_como_hdmi() {
        // 180 ms: acima dos 128 ms que a versão anterior conseguia modelar
        let s = simula(180.0);
        println!("{s:?}");
        assert!((s.latency_ms.unwrap() - 180.0).abs() < 2.0, "{:?}", s.latency_ms);
        assert!(s.calib_quality_db.unwrap() > AncParams::default().min_calib_db);
    }

    #[test]
    fn recusa_calibracao_sem_caminho() {
        // o microfone não ouve o alto-falante: só ruído independente
        let rate = 16_000u32;
        let p = AncParams::default();
        let ctl = AncControl::new(&p, true);
        let mut anc = Anc::new(rate, &p);
        let mut rng = Rng::new(7);
        ctl.calibrate.store(true, Ordering::Relaxed);
        let mut note = None;
        for n in 0..rate as usize * 14 {
            if n % 256 == 0 {
                anc.update_controls(&ctl);
                if anc.phase == Phase::CalWait {
                    let r = anc.cal_rx.recv().unwrap();
                    anc.finish_calibration(r);
                }
            }
            assert!(anc.process(0.01 * rng.next_f32()).is_finite());
            if let Some(s) = anc.take_status() {
                if s.note.is_some() {
                    println!("nota: {:?}", s.note);
                    note = s.note.clone();
                }
                if n > rate as usize * 12 {
                    assert!(!s.calibrated);
                }
            }
        }
        assert!(note.unwrap().contains("recusada"));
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
