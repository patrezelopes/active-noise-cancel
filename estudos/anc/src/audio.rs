//! E/S de áudio em tempo real com cpal (ALSA / PipeWire / PulseAudio no Linux).
//!
//! O callback de entrada só empurra amostras do microfone num ring buffer; todo
//! o DSP roda no callback de saída. Assim a latência mic→alto-falante fica
//! constante (é parte do caminho secundário medido na calibração).

use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{anyhow, Context, Result};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{BufferSize, Device, SampleRate, StreamConfig};
use ringbuf::traits::{Consumer, Observer, Producer, Split};
use ringbuf::HeapRb;

use crate::anc::{Processor, Report};

pub struct AudioOpts {
    pub input: Option<String>,
    pub output: Option<String>,
    pub rate: u32,
    pub buffer: Option<u32>,
    pub prefill: usize,
    pub duration: Option<f32>,
}

pub fn list_devices() -> Result<()> {
    let host = cpal::default_host();
    println!("Host: {}", host.id().name());
    let def_in = host.default_input_device().and_then(|d| d.name().ok());
    let def_out = host.default_output_device().and_then(|d| d.name().ok());
    println!("\nEntradas (microfones):");
    for d in host.input_devices()? {
        let name = d.name().unwrap_or_default();
        let mark = if Some(&name) == def_in.as_ref() { " (padrão)" } else { "" };
        println!("  - {name}{mark}");
    }
    println!("\nSaídas (alto-falantes):");
    for d in host.output_devices()? {
        let name = d.name().unwrap_or_default();
        let mark = if Some(&name) == def_out.as_ref() { " (padrão)" } else { "" };
        println!("  - {name}{mark}");
    }
    Ok(())
}

fn pick(devs: impl Iterator<Item = Device>, wanted: &str) -> Option<Device> {
    let wanted = wanted.to_lowercase();
    devs.into_iter()
        .find(|d| d.name().map(|n| n.to_lowercase().contains(&wanted)).unwrap_or(false))
}

pub fn run(mut proc: Box<dyn Processor>, opts: AudioOpts) -> Result<()> {
    let host = cpal::default_host();
    let in_dev = match &opts.input {
        Some(n) => pick(host.input_devices()?, n).ok_or_else(|| anyhow!("entrada '{n}' não encontrada"))?,
        None => host.default_input_device().context("nenhum microfone padrão")?,
    };
    let out_dev = match &opts.output {
        Some(n) => pick(host.output_devices()?, n).ok_or_else(|| anyhow!("saída '{n}' não encontrada"))?,
        None => host.default_output_device().context("nenhum alto-falante padrão")?,
    };

    let buffer_size = opts.buffer.map(BufferSize::Fixed).unwrap_or(BufferSize::Default);
    let in_cfg = StreamConfig {
        channels: in_dev.default_input_config()?.channels(),
        sample_rate: SampleRate(opts.rate),
        buffer_size: buffer_size.clone(),
    };
    let out_cfg = StreamConfig {
        channels: out_dev.default_output_config()?.channels(),
        sample_rate: SampleRate(opts.rate),
        buffer_size,
    };
    println!("Microfone:    {} ({} canal(is))", in_dev.name()?, in_cfg.channels);
    println!("Alto-falante: {} ({} canal(is))", out_dev.name()?, out_cfg.channels);
    println!("Taxa: {} Hz | pré-buffer: {} amostras\n", opts.rate, opts.prefill);

    let rb = HeapRb::<f32>::new((opts.rate as usize).max(opts.prefill * 2));
    let (mut prod, mut cons) = rb.split();
    for _ in 0..opts.prefill {
        let _ = prod.try_push(0.0);
    }

    let overflows = Arc::new(AtomicU64::new(0));
    let underruns = Arc::new(AtomicU64::new(0));
    let fill = Arc::new(AtomicUsize::new(opts.prefill));
    let report: Arc<Mutex<Option<Report>>> = Arc::new(Mutex::new(None));

    let in_ch = in_cfg.channels as usize;
    let ov = overflows.clone();
    let input = in_dev.build_input_stream(
        &in_cfg,
        move |data: &[f32], _: &cpal::InputCallbackInfo| {
            for frame in data.chunks(in_ch) {
                if prod.try_push(frame[0]).is_err() {
                    ov.fetch_add(1, Ordering::Relaxed);
                }
            }
        },
        |e| eprintln!("erro na entrada: {e}"),
        None,
    )?;

    let out_ch = out_cfg.channels as usize;
    let (un, fl, rep) = (underruns.clone(), fill.clone(), report.clone());
    let output = out_dev.build_output_stream(
        &out_cfg,
        move |data: &mut [f32], _: &cpal::OutputCallbackInfo| {
            for frame in data.chunks_mut(out_ch) {
                let mic = cons.try_pop().unwrap_or_else(|| {
                    un.fetch_add(1, Ordering::Relaxed);
                    0.0
                });
                let y = proc.process(mic);
                frame.fill(y);
            }
            fl.store(cons.occupied_len(), Ordering::Relaxed);
            if let Some(r) = proc.take_report() {
                if let Ok(mut g) = rep.try_lock() {
                    *g = Some(r);
                }
            }
        },
        |e| eprintln!("erro na saída: {e}"),
        None,
    )?;

    input.play()?;
    output.play()?;
    println!("Rodando — Ctrl+C para parar.\n");

    let start = Instant::now();
    loop {
        std::thread::sleep(Duration::from_millis(100));
        if let Some(r) = report.lock().unwrap().take() {
            print_report(&r);
            println!(
                "      buffer {:>5} | underruns {} | overflows {}",
                fill.load(Ordering::Relaxed),
                underruns.load(Ordering::Relaxed),
                overflows.load(Ordering::Relaxed)
            );
        }
        if let Some(d) = opts.duration {
            if start.elapsed().as_secs_f32() >= d {
                break;
            }
        }
    }
    Ok(())
}

pub fn print_report(r: &Report) {
    let mut line = format!(
        "[{:<13}] mic {:>6.1} dBFS | saída {:>6.1} dBFS",
        r.phase, r.mic_db, r.out_db
    );
    if let Some(a) = r.attenuation_db {
        line += &format!(" | atenuação {a:>5.1} dB");
    }
    if let Some(c) = r.calib_db {
        line += &format!(" | calib {c:>4.1} dB");
    }
    if r.resets > 0 {
        line += &format!(" | resets {}", r.resets);
    }
    println!("{line}");
}
