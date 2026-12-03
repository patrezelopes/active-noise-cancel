mod analysis;
mod anc;
mod audio;
mod classifier;
mod clips;
mod config;
mod devices;
mod dsp;
mod server;
mod shared;
mod yamnet;

use std::path::PathBuf;
use std::sync::{mpsc, Arc, Mutex};

use anyhow::Result;
use clap::Parser;

use crate::anc::{Anc, AncControl};
use crate::config::Config;
use crate::shared::{Shared, Status};

/// Mascaramento adaptativo de ruído (chuva, latidos) com painel web local.
#[derive(Parser)]
#[command(version, about)]
struct Cli {
    /// Porta do painel (http://127.0.0.1:PORTA).
    #[arg(long, default_value_t = 8080)]
    port: u16,
    /// Parte do nome do microfone (veja --list-devices).
    #[arg(long)]
    input: Option<String>,
    /// Parte do nome da saída de áudio (ex.: "edifier").
    #[arg(long)]
    output: Option<String>,
    /// Pasta de dados (amostras gravadas).
    #[arg(long)]
    data_dir: Option<PathBuf>,
    /// Arquivo de configuração.
    #[arg(long)]
    config: Option<PathBuf>,
    /// Pasta do modelo YAMNet (yamnet.onnx, yamnet.data, labels.txt).
    #[arg(long)]
    model_dir: Option<PathBuf>,
    /// Lista os dispositivos de áudio e sai.
    #[arg(long)]
    list_devices: bool,
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    if cli.list_devices {
        return audio::list_devices();
    }

    let config_path = cli.config.unwrap_or_else(config::default_config_path);
    let clips_dir = cli.data_dir.unwrap_or_else(config::default_data_dir).join("clips");
    std::fs::create_dir_all(&clips_dir)?;
    let cfg = Config::load(&config_path);
    cfg.save(&config_path)?;
    let (cfg_anc, cfg_enabled) = (cfg.anc.clone(), cfg.enabled);

    let (cmd_tx, cmd_rx) = mpsc::channel();
    let shared = Arc::new(Shared {
        config: Mutex::new(cfg),
        config_path: config_path.clone(),
        clips_dir: clips_dir.clone(),
        status: Mutex::new(Status::default()),
        spectrum: Mutex::new(Default::default()),
        anc: AncControl::new(&cfg_anc, cfg_enabled),
        cmd_tx: Mutex::new(cmd_tx),
    });

    let anc = Anc::new(audio::RATE, &cfg_anc);
    let (streams, cons) = audio::start(&shared, cli.input.as_deref(), cli.output.as_deref(), anc)?;
    {
        let mut st = shared.status.lock().unwrap();
        st.input_device = streams.input_name.clone();
        st.output_device = streams.output_name.clone();
    }
    let (clip_tx, clip_rx) = mpsc::channel();
    clips::spawn_writer(shared.clone(), clip_rx);
    let yam = classifier::spawn(shared.clone(), cli.model_dir.clone(), streams.rate);
    analysis::spawn(shared.clone(), cons, streams.rate, cmd_rx, clip_tx, yam);
    devices::spawn_initial_apply(shared.clone());

    println!("Microfone: {}", streams.input_name);
    println!("Saída:     {}", streams.output_name);
    println!("Config:    {}", config_path.display());
    println!("Amostras:  {}", clips_dir.display());
    println!("\nPainel:    http://127.0.0.1:{}\n", cli.port);

    let rt = tokio::runtime::Runtime::new()?;
    rt.block_on(server::serve(shared, cli.port))?;
    drop(streams);
    Ok(())
}
