//! E/S de áudio em tempo real (cpal): microfone → cancelador → alto-falantes.
//!
//! Os dois streams abrem na MESMA taxa (`RATE`; o PipeWire reamostra se precisar).
//! O callback de entrada copia o canal 0 para dois ring buffers: um para a thread
//! de análise e outro para o cancelador. Todo o cancelamento roda no callback de
//! saída, que consome o microfone com um atraso fixo (o pré-buffer); assim a
//! latência mic→alto-falante fica constante e faz parte do caminho medido na calibração.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use anyhow::{anyhow, bail, Context, Result};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{Device, FromSample, SampleFormat, SampleRate, SizedSample, Stream, StreamConfig};
use ringbuf::traits::{Consumer, Producer, Split};
use ringbuf::{HeapCons, HeapProd, HeapRb};

use crate::anc::Anc;
use crate::shared::Shared;

/// Taxa de amostragem dos dois streams. 16 kHz basta: cancelamento só funciona
/// em graves, e o YAMNet trabalha a 16 kHz.
pub const RATE: u32 = 16_000;
/// Folga entre o microfone e o cancelador (amostras), contra underruns.
const PREFILL: usize = 1024;

pub struct Streams {
    _input: Stream,
    _output: Stream,
    pub input_name: String,
    pub output_name: String,
    pub rate: u32,
}

pub fn list_devices() -> Result<()> {
    let host = cpal::default_host();
    let def_in = host.default_input_device().and_then(|d| d.name().ok());
    let def_out = host.default_output_device().and_then(|d| d.name().ok());
    println!("Entradas (microfones):");
    for d in host.input_devices()? {
        let n = d.name().unwrap_or_default();
        println!("  - {n}{}", if Some(&n) == def_in.as_ref() { "  (padrão)" } else { "" });
    }
    println!("\nSaídas (alto-falantes):");
    for d in host.output_devices()? {
        let n = d.name().unwrap_or_default();
        println!("  - {n}{}", if Some(&n) == def_out.as_ref() { "  (padrão)" } else { "" });
    }
    Ok(())
}

fn pick(devs: impl Iterator<Item = Device>, wanted: &str) -> Option<Device> {
    let w = wanted.to_lowercase();
    devs.into_iter()
        .find(|d| d.name().map(|n| n.to_lowercase().contains(&w)).unwrap_or(false))
}

/// Abre os streams e devolve o consumidor do microfone para a thread de análise.
pub fn start(shared: &Arc<Shared>, input: Option<&str>, output: Option<&str>, anc: Anc) -> Result<(Streams, HeapCons<f32>)> {
    let host = cpal::default_host();
    let in_dev = match input {
        Some(n) => pick(host.input_devices()?, n).ok_or_else(|| anyhow!("microfone '{n}' não encontrado"))?,
        None => host.default_input_device().context("nenhum microfone padrão")?,
    };
    let out_dev = match output {
        Some(n) => pick(host.output_devices()?, n).ok_or_else(|| anyhow!("saída '{n}' não encontrada"))?,
        None => host.default_output_device().context("nenhuma saída de áudio padrão")?,
    };

    let in_def = in_dev.default_input_config()?;
    let out_def = out_dev.default_output_config()?;
    let in_cfg = StreamConfig { channels: in_def.channels(), sample_rate: SampleRate(RATE), buffer_size: cpal::BufferSize::Default };
    let out_cfg = StreamConfig { channels: out_def.channels(), sample_rate: SampleRate(RATE), buffer_size: cpal::BufferSize::Default };

    // análise: 10 s de folga; cancelador: 1 s, com o pré-buffer de atraso fixo
    let (an_prod, an_cons) = HeapRb::<f32>::new(RATE as usize * 10).split();
    let (mut anc_prod, anc_cons) = HeapRb::<f32>::new(RATE as usize).split();
    for _ in 0..PREFILL {
        let _ = anc_prod.try_push(0.0);
    }

    let input_stream = match in_def.sample_format() {
        SampleFormat::F32 => build_input::<f32>(&in_dev, &in_cfg, an_prod, anc_prod)?,
        SampleFormat::I16 => build_input::<i16>(&in_dev, &in_cfg, an_prod, anc_prod)?,
        SampleFormat::I32 => build_input::<i32>(&in_dev, &in_cfg, an_prod, anc_prod)?,
        SampleFormat::U16 => build_input::<u16>(&in_dev, &in_cfg, an_prod, anc_prod)?,
        f => bail!("formato de entrada não suportado: {f:?}"),
    };
    let underruns = Arc::new(AtomicU64::new(0));
    let (sh, un) = (shared.clone(), underruns.clone());
    let output_stream = match out_def.sample_format() {
        SampleFormat::F32 => build_output::<f32>(&out_dev, &out_cfg, sh, anc, anc_cons, un)?,
        SampleFormat::I16 => build_output::<i16>(&out_dev, &out_cfg, sh, anc, anc_cons, un)?,
        SampleFormat::I32 => build_output::<i32>(&out_dev, &out_cfg, sh, anc, anc_cons, un)?,
        SampleFormat::U16 => build_output::<u16>(&out_dev, &out_cfg, sh, anc, anc_cons, un)?,
        f => bail!("formato de saída não suportado: {f:?}"),
    };
    input_stream.play()?;
    output_stream.play()?;

    Ok((
        Streams {
            _input: input_stream,
            _output: output_stream,
            input_name: in_dev.name().unwrap_or_default(),
            output_name: out_dev.name().unwrap_or_default(),
            rate: RATE,
        },
        an_cons,
    ))
}

fn build_input<T>(dev: &Device, cfg: &StreamConfig, mut an: HeapProd<f32>, mut anc: HeapProd<f32>) -> Result<Stream>
where
    T: SizedSample,
    f32: FromSample<T>,
{
    let ch = cfg.channels as usize;
    Ok(dev.build_input_stream(
        cfg,
        move |data: &[T], _: &cpal::InputCallbackInfo| {
            for frame in data.chunks(ch) {
                let s = frame[0].to_sample::<f32>();
                let _ = an.try_push(s);
                let _ = anc.try_push(s);
            }
        },
        |e| eprintln!("erro no microfone: {e}"),
        None,
    )?)
}

fn build_output<T>(
    dev: &Device,
    cfg: &StreamConfig,
    shared: Arc<Shared>,
    mut anc: Anc,
    mut mic: HeapCons<f32>,
    underruns: Arc<AtomicU64>,
) -> Result<Stream>
where
    T: SizedSample + FromSample<f32>,
{
    let ch = cfg.channels as usize;
    Ok(dev.build_output_stream(
        cfg,
        move |data: &mut [T], _: &cpal::OutputCallbackInfo| {
            anc.update_controls(&shared.anc);
            for frame in data.chunks_mut(ch) {
                let m = match mic.try_pop() {
                    Some(m) => m,
                    None => {
                        underruns.fetch_add(1, Ordering::Relaxed);
                        anc.on_underrun();
                        0.0
                    }
                };
                frame.fill(T::from_sample(anc.process(m)));
            }
            if let Some(st) = anc.take_status() {
                shared.anc.out_db.store(st.out_db.to_bits(), Ordering::Relaxed);
                if let Ok(mut g) = shared.status.try_lock() {
                    if st.note.is_some() {
                        g.last_error = st.note.clone();
                    }
                    g.anc = st;
                    g.audio_underruns = underruns.load(Ordering::Relaxed);
                }
            }
        },
        |e| eprintln!("erro na saída: {e}"),
        None,
    )?)
}
