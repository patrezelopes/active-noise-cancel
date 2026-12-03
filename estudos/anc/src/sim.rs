//! Simulação offline: valida o algoritmo sem microfone nem alto-falante.
//!
//! Ruído = zumbido de rede (60/120/180 Hz) + tom de ventoinha + ruído branco.
//! O caminho secundário simulado é um atraso puro (latência do sistema) seguido
//! de uma resposta curta (alto-falante + sala).

use std::f32::consts::TAU;

use crate::anc::{Anc, AncConfig, Processor};
use crate::audio::print_report;
use crate::dsp::{dot, Delay, Rng};

pub fn run(cfg: AncConfig, secs: f32, delay_ms: f32, broadband: f32) {
    let rate = cfg.rate as f32;
    let delay = (delay_ms / 1000.0 * rate) as usize;
    let mut s_true = vec![0.0f32; delay + 16];
    for (k, v) in [0.7, 0.35, -0.2, 0.0, 0.0, 0.1].iter().enumerate() {
        s_true[delay + k] = *v;
    }
    assert!(
        s_true.len() <= cfg.sec_taps,
        "--sec-taps ({}) precisa cobrir a latência simulada ({} amostras)",
        cfg.sec_taps,
        s_true.len()
    );

    println!(
        "Simulação: {secs} s a {} Hz, latência {delay_ms} ms ({delay} amostras), ruído branco {broadband}\n",
        cfg.rate
    );

    let mut anc = Anc::new(cfg);
    let mut ytrue = Delay::new(s_true.len());
    let mut rng = Rng::new(42);
    let total = (secs * rate) as u64;
    let mut reports = 0u32;

    for n in 0..total {
        let t = n as f32 / rate;
        let d = 0.05 * (TAU * 60.0 * t).sin()
            + 0.03 * (TAU * 120.0 * t + 1.0).sin()
            + 0.02 * (TAU * 180.0 * t + 2.0).sin()
            + 0.02 * (TAU * 237.0 * t).sin()
            + broadband * rng.next_f32();
        let mic = d + dot(&s_true, ytrue.window()) + 0.0005 * rng.next_f32();
        let y = anc.process(mic);
        ytrue.push(y);
        if let Some(r) = anc.take_report() {
            reports += 1;
            if reports % 2 == 0 {
                print_report(&r);
            }
        }
    }
}
