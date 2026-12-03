//! Captura do microfone e saída do ruído de mascaramento (cpal).
//!
//! O callback de entrada só copia o canal 0 para um ring buffer lido pelo thread
//! de análise. O callback de saída só gera ruído com o ganho publicado pela análise.

use std::sync::atomic::Ordering;
use std::sync::Arc;

use anyhow::{anyhow, bail, Context, Result};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{Device, FromSample, SampleFormat, SizedSample, Stream, StreamConfig};
use ringbuf::traits::{Producer, Split};
use ringbuf::{HeapCons, HeapProd, HeapRb};

use crate::config::NoiseColor;
use crate::dsp::NoiseGen;
use crate::shared::Shared;

pub struct Streams {
    _input: Stream,
    _output: Stream,
    pub input_name: String,
    pub output_name: String,
    pub in_rate: u32,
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

pub fn start(shared: &Arc<Shared>, input: Option<&str>, output: Option<&str>) -> Result<(Streams, HeapCons<f32>)> {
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
    let in_rate = in_def.sample_rate().0;
    let in_cfg: StreamConfig = in_def.config();
    let out_cfg: StreamConfig = out_def.config();

    // 10 s de folga: a análise nunca deveria atrasar tanto.
    let (prod, cons) = HeapRb::<f32>::new(in_rate as usize * 10).split();

    let input_stream = match in_def.sample_format() {
        SampleFormat::F32 => build_input::<f32>(&in_dev, &in_cfg, prod)?,
        SampleFormat::I16 => build_input::<i16>(&in_dev, &in_cfg, prod)?,
        SampleFormat::I32 => build_input::<i32>(&in_dev, &in_cfg, prod)?,
        SampleFormat::U16 => build_input::<u16>(&in_dev, &in_cfg, prod)?,
        f => bail!("formato de entrada não suportado: {f:?}"),
    };
    let sh = shared.clone();
    let output_stream = match out_def.sample_format() {
        SampleFormat::F32 => build_output::<f32>(&out_dev, &out_cfg, sh)?,
        SampleFormat::I16 => build_output::<i16>(&out_dev, &out_cfg, sh)?,
        SampleFormat::I32 => build_output::<i32>(&out_dev, &out_cfg, sh)?,
        SampleFormat::U16 => build_output::<u16>(&out_dev, &out_cfg, sh)?,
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
            in_rate,
        },
        cons,
    ))
}

fn build_input<T>(dev: &Device, cfg: &StreamConfig, mut prod: HeapProd<f32>) -> Result<Stream>
where
    T: SizedSample,
    f32: FromSample<T>,
{
    let ch = cfg.channels as usize;
    Ok(dev.build_input_stream(
        cfg,
        move |data: &[T], _: &cpal::InputCallbackInfo| {
            for frame in data.chunks(ch) {
                let _ = prod.try_push(frame[0].to_sample::<f32>());
            }
        },
        |e| eprintln!("erro no microfone: {e}"),
        None,
    )?)
}

fn build_output<T>(dev: &Device, cfg: &StreamConfig, shared: Arc<Shared>) -> Result<Stream>
where
    T: SizedSample + FromSample<f32>,
{
    let ch = cfg.channels as usize;
    let mut gen = NoiseGen::new(0x9E37_79B9, cfg.sample_rate.0);
    Ok(dev.build_output_stream(
        cfg,
        move |data: &mut [T], _: &cpal::OutputCallbackInfo| {
            let gain = f32::from_bits(shared.gain_bits.load(Ordering::Relaxed));
            let color = NoiseColor::from_index(shared.color.load(Ordering::Relaxed));
            for frame in data.chunks_mut(ch) {
                frame.fill(T::from_sample(gen.next(color, gain)));
            }
        },
        |e| eprintln!("erro na saída: {e}"),
        None,
    )?)
}
