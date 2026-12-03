mod anc;
mod audio;
mod dsp;
mod sim;

use anyhow::Result;
use clap::{Args, Parser, Subcommand};

use crate::anc::{Anc, AncConfig, Invert};
use crate::audio::AudioOpts;

/// Cancelador ativo de ruído (ANC) por realimentação adaptativa (FxLMS).
#[derive(Parser)]
#[command(version, about)]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Lista microfones e alto-falantes disponíveis.
    Devices,
    /// ANC adaptativo em tempo real: mede o ruído, calibra o caminho alto-falante→mic e cancela.
    Run {
        #[command(flatten)]
        audio: AudioArgs,
        #[command(flatten)]
        anc: AncArgs,
    },
    /// Modo ingênuo: só inverte a polaridade do microfone (demonstração; não cancela na prática).
    Invert {
        #[command(flatten)]
        audio: AudioArgs,
        /// Ganho do sinal invertido.
        #[arg(long, default_value_t = 1.0)]
        gain: f32,
        /// Atraso extra em amostras.
        #[arg(long, default_value_t = 0)]
        delay: usize,
        /// Amplitude máxima de saída (0..1).
        #[arg(long, default_value_t = 0.5)]
        max_out: f32,
    },
    /// Simula o algoritmo offline (sem hardware) e mostra a atenuação obtida.
    Sim {
        /// Taxa de amostragem simulada.
        #[arg(long, default_value_t = 16000)]
        rate: u32,
        /// Duração da simulação em segundos.
        #[arg(long, default_value_t = 40.0)]
        secs: f32,
        /// Latência do caminho alto-falante→microfone em ms.
        #[arg(long, default_value_t = 40.0)]
        delay_ms: f32,
        /// Amplitude do ruído branco (imprevisível, não cancelável).
        #[arg(long, default_value_t = 0.005)]
        broadband: f32,
        #[command(flatten)]
        anc: AncArgs,
    },
}

#[derive(Args)]
struct AudioArgs {
    /// Parte do nome do microfone (veja `devices`). Padrão: o do sistema.
    #[arg(long)]
    input: Option<String>,
    /// Parte do nome do alto-falante. Padrão: o do sistema.
    #[arg(long)]
    output: Option<String>,
    /// Taxa de amostragem. 16 kHz basta: ANC só é eficaz abaixo de ~1 kHz.
    #[arg(long, default_value_t = 16000)]
    rate: u32,
    /// Tamanho fixo do buffer do driver, em amostras (menor = menos latência).
    #[arg(long)]
    buffer: Option<u32>,
    /// Amostras de folga entre entrada e saída (evita underruns).
    #[arg(long, default_value_t = 512)]
    prefill: usize,
    /// Encerrar após N segundos.
    #[arg(long)]
    duration: Option<f32>,
}

#[derive(Args)]
struct AncArgs {
    /// Coeficientes do modelo do caminho secundário (deve cobrir toda a latência).
    #[arg(long, default_value_t = 2048)]
    sec_taps: usize,
    /// Coeficientes do filtro de controle.
    #[arg(long, default_value_t = 256)]
    ctrl_taps: usize,
    /// Passo de adaptação do controle (maior = converge rápido, menos estável).
    #[arg(long, default_value_t = 0.0001)]
    mu: f32,
    /// Passo de adaptação da calibração.
    #[arg(long, default_value_t = 0.02)]
    mu_sec: f32,
    /// Vazamento dos coeficientes (robustez).
    #[arg(long, default_value_t = 1e-6)]
    leak: f32,
    /// Amplitude do ruído branco de calibração (0..1).
    #[arg(long, default_value_t = 0.3)]
    calib_level: f32,
    /// Duração da calibração em segundos.
    #[arg(long, default_value_t = 8.0)]
    calib_secs: f32,
    /// Duração da medição do ruído de referência em segundos.
    #[arg(long, default_value_t = 3.0)]
    baseline_secs: f32,
    /// Amplitude máxima de saída (0..1) — protege ouvidos e alto-falante.
    #[arg(long, default_value_t = 0.5)]
    max_out: f32,
}

impl AncArgs {
    fn config(&self, rate: u32) -> AncConfig {
        AncConfig {
            rate,
            settle_s: 1.0,
            baseline_s: self.baseline_secs,
            calib_s: self.calib_secs,
            sec_taps: self.sec_taps,
            ctrl_taps: self.ctrl_taps,
            mu_sec: self.mu_sec,
            mu: self.mu,
            leak: self.leak,
            calib_level: self.calib_level,
            max_out: self.max_out,
        }
    }
}

impl AudioArgs {
    fn opts(&self) -> AudioOpts {
        AudioOpts {
            input: self.input.clone(),
            output: self.output.clone(),
            rate: self.rate,
            buffer: self.buffer,
            prefill: self.prefill,
            duration: self.duration,
        }
    }
}

fn main() -> Result<()> {
    match Cli::parse().cmd {
        Cmd::Devices => audio::list_devices(),
        Cmd::Run { audio, anc } => {
            println!("ATENÇÃO: comece com o volume baixo. A calibração toca um chiado por alguns segundos.\n");
            let proc = Box::new(Anc::new(anc.config(audio.rate)));
            audio::run(proc, audio.opts())
        }
        Cmd::Invert { audio, gain, delay, max_out } => {
            let proc = Box::new(Invert::new(audio.rate, gain, delay, max_out));
            audio::run(proc, audio.opts())
        }
        Cmd::Sim { rate, secs, delay_ms, broadband, anc } => {
            sim::run(anc.config(rate), secs, delay_ms, broadband);
            Ok(())
        }
    }
}
