//! Escolha do microfone e da saída pelo servidor de som (PipeWire/PulseAudio).
//!
//! Os streams do cpal são abertos no dispositivo ALSA `default`, que passa pelo
//! PipeWire. Em vez de recriá-los, movemos os nós deste processo (sink-input e
//! source-output com `application.process.id` == nosso PID) com o `pactl`.
//! Sem `pactl` tudo continua funcionando no dispositivo padrão.

use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Result};
use serde::Serialize;
use serde_json::Value;

use crate::shared::Shared;

/// Quanto tempo esperar os streams aparecerem no servidor de som ao iniciar.
const STARTUP_WAIT: Duration = Duration::from_secs(5);
const STARTUP_POLL: Duration = Duration::from_millis(250);

/// Evita duas trocas simultâneas (início + painel).
static APPLY_LOCK: Mutex<()> = Mutex::new(());

#[derive(Clone, Debug, Serialize, PartialEq)]
pub struct DeviceInfo {
    pub name: String,
    pub description: String,
}

/// Resposta de `GET /api/devices`.
#[derive(Clone, Debug, Serialize, Default)]
pub struct DevicesReport {
    pub available: bool,
    pub inputs: Vec<DeviceInfo>,
    pub outputs: Vec<DeviceInfo>,
    pub default_input: Option<String>,
    pub default_output: Option<String>,
    /// Onde os streams deste processo estão agora (None se não encontrados).
    pub current_input: Option<String>,
    pub current_output: Option<String>,
}

/// Dispositivo como listado pelo `pactl` (sink ou source).
#[derive(Clone, Debug, PartialEq)]
struct Node {
    index: u64,
    name: String,
    description: String,
    monitor: bool,
}

/// Stream de um programa (sink-input ou source-output).
#[derive(Clone, Debug, PartialEq)]
struct StreamNode {
    index: u64,
    /// Índice do sink/source onde está conectado.
    target: Option<u64>,
    pid: Option<u32>,
}

#[derive(Clone, Copy)]
enum Dir {
    Input,
    Output,
}

impl Dir {
    fn devices(self) -> &'static str {
        match self {
            Dir::Input => "sources",
            Dir::Output => "sinks",
        }
    }
    fn streams(self) -> &'static str {
        match self {
            Dir::Input => "source-outputs",
            Dir::Output => "sink-inputs",
        }
    }
    fn target_key(self) -> &'static str {
        match self {
            Dir::Input => "source",
            Dir::Output => "sink",
        }
    }
    fn move_cmd(self) -> &'static str {
        match self {
            Dir::Input => "move-source-output",
            Dir::Output => "move-sink-input",
        }
    }
    fn get_default(self) -> &'static str {
        match self {
            Dir::Input => "get-default-source",
            Dir::Output => "get-default-sink",
        }
    }
    fn label(self) -> &'static str {
        match self {
            Dir::Input => "microfone",
            Dir::Output => "saída",
        }
    }
}

// ------------------------------------------------------------ pactl

/// Roda o `pactl` e devolve a saída padrão. `None` se não existir ou falhar.
/// `LC_ALL=C`: o modo JSON do pactl 16 não codifica textos traduzidos com acento.
fn pactl(args: &[&str]) -> Option<String> {
    let out = Command::new("pactl")
        .args(args)
        .env("LC_ALL", "C")
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    out.status.success().then(|| String::from_utf8_lossy(&out.stdout).into_owned())
}

fn pactl_json(what: &str) -> Option<String> {
    pactl(&["-f", "json", "list", what])
}

pub fn available() -> bool {
    pactl(&["info"]).is_some()
}

// ------------------------------------------------------------ parsing

/// Texto útil: o pactl escreve "(null)" quando não consegue codificar o valor.
fn clean(v: Option<&Value>) -> Option<String> {
    let s = v?.as_str()?.trim();
    (!s.is_empty() && s != "(null)").then(|| s.to_string())
}

/// Número que pode vir como número ou como texto ("3688622").
fn as_u64(v: Option<&Value>) -> Option<u64> {
    match v? {
        Value::Number(n) => n.as_u64(),
        Value::String(s) => s.trim().parse().ok(),
        _ => None,
    }
}

/// Nome legível de um sink/source. O `description` do topo às vezes vem nulo,
/// então caímos para as propriedades; o apelido do nó (ex.: o nome do monitor
/// HDMI) entra entre parênteses quando acrescenta informação.
fn readable_name(dev: &Value, name: &str) -> String {
    let props = dev.get("properties");
    let prop = |k: &str| clean(props.and_then(|p| p.get(k)));
    if let Some(d) = clean(dev.get("description")) {
        return d;
    }
    let nick = prop("node.nick");
    let base = ["node.description", "device.description"].iter().find_map(|k| prop(k));
    match (base, nick) {
        (Some(b), Some(n)) if !b.to_lowercase().contains(&n.to_lowercase()) => format!("{b} ({n})"),
        (Some(b), _) => b,
        (None, Some(n)) => n,
        (None, None) => prop("alsa.card_name").unwrap_or_else(|| name.to_string()),
    }
}

fn parse_nodes(json: &str) -> Result<Vec<Node>> {
    let v: Value = serde_json::from_str(json)?;
    let arr = v.as_array().ok_or_else(|| anyhow!("pactl: esperava uma lista"))?;
    Ok(arr
        .iter()
        .filter_map(|d| {
            let name = clean(d.get("name"))?;
            let index = as_u64(d.get("index"))?;
            let class = d.get("properties").and_then(|p| p.get("device.class")).and_then(Value::as_str);
            Some(Node {
                index,
                description: readable_name(d, &name),
                monitor: name.ends_with(".monitor") || class == Some("monitor"),
                name,
            })
        })
        .collect())
}

fn parse_streams(json: &str, target_key: &str) -> Result<Vec<StreamNode>> {
    let v: Value = serde_json::from_str(json)?;
    let arr = v.as_array().ok_or_else(|| anyhow!("pactl: esperava uma lista"))?;
    Ok(arr
        .iter()
        .filter_map(|s| {
            Some(StreamNode {
                index: as_u64(s.get("index"))?,
                target: as_u64(s.get(target_key)),
                pid: as_u64(s.get("properties").and_then(|p| p.get("application.process.id"))).map(|p| p as u32),
            })
        })
        .collect())
}

/// Dispositivos para o painel (sem os ".monitor").
fn visible(nodes: &[Node]) -> Vec<DeviceInfo> {
    nodes
        .iter()
        .filter(|n| !n.monitor)
        .map(|n| DeviceInfo { name: n.name.clone(), description: n.description.clone() })
        .collect()
}

/// Streams deste processo e o nome do dispositivo onde cada um está.
fn own_streams(streams: &[StreamNode], nodes: &[Node], pid: u32) -> Vec<(u64, Option<String>)> {
    streams
        .iter()
        .filter(|s| s.pid == Some(pid))
        .map(|s| (s.index, s.target.and_then(|t| nodes.iter().find(|n| n.index == t)).map(|n| n.name.clone())))
        .collect()
}

// ------------------------------------------------------------ consultas

fn list_nodes(dir: Dir) -> Option<Vec<Node>> {
    parse_nodes(&pactl_json(dir.devices())?).ok()
}

fn list_streams(dir: Dir) -> Option<Vec<StreamNode>> {
    parse_streams(&pactl_json(dir.streams())?, dir.target_key()).ok()
}

fn default_of(dir: Dir) -> Option<String> {
    pactl(&[dir.get_default()]).map(|s| s.trim().to_string()).filter(|s| !s.is_empty())
}

/// Onde estão os streams deste processo (primeiro encontrado).
fn current_of(dir: Dir, nodes: &[Node], pid: u32) -> Option<String> {
    own_streams(&list_streams(dir)?, nodes, pid).into_iter().find_map(|(_, t)| t)
}

pub fn report() -> DevicesReport {
    let pid = std::process::id();
    let (Some(sources), Some(sinks)) = (list_nodes(Dir::Input), list_nodes(Dir::Output)) else {
        return DevicesReport::default();
    };
    DevicesReport {
        available: true,
        inputs: visible(&sources),
        outputs: visible(&sinks),
        default_input: default_of(Dir::Input),
        default_output: default_of(Dir::Output),
        current_input: current_of(Dir::Input, &sources, pid),
        current_output: current_of(Dir::Output, &sinks, pid),
    }
}

// ------------------------------------------------------------ troca

/// Resultado de mover os streams de um sentido.
#[derive(Debug, PartialEq)]
enum Moved {
    /// Nenhum stream deste processo encontrado (ainda).
    NotFound,
    /// Todos os streams estão no destino.
    Done,
}

/// Move os streams deste processo para `wanted` (None = padrão do sistema).
fn move_dir(dir: Dir, wanted: Option<&str>, pid: u32) -> Result<Moved> {
    let nodes = list_nodes(dir).ok_or_else(|| anyhow!("pactl indisponível"))?;
    let target = match wanted {
        Some(w) => {
            if !nodes.iter().any(|n| !n.monitor && n.name == w) {
                bail!("{} '{w}' não encontrado", dir.label());
            }
            w.to_string()
        }
        None => default_of(dir).ok_or_else(|| anyhow!("sem {} padrão no sistema", dir.label()))?,
    };
    let streams = list_streams(dir).ok_or_else(|| anyhow!("pactl indisponível"))?;
    let own = own_streams(&streams, &nodes, pid);
    if own.is_empty() {
        return Ok(Moved::NotFound);
    }
    for (idx, cur) in own {
        if cur.as_deref() == Some(target.as_str()) {
            continue;
        }
        let idx = idx.to_string();
        if pactl(&[dir.move_cmd(), &idx, &target]).is_none() {
            bail!("falha ao mover o {} para '{target}'", dir.label());
        }
    }
    Ok(Moved::Done)
}

/// Aplica a escolha de dispositivos uma vez. Devolve se os dois sentidos
/// encontraram seus streams.
fn apply_once(input: Option<&str>, output: Option<&str>) -> Result<bool> {
    let _guard = APPLY_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let pid = std::process::id();
    let a = move_dir(Dir::Input, input, pid)?;
    let b = move_dir(Dir::Output, output, pid)?;
    Ok(a == Moved::Done && b == Moved::Done)
}

/// Aplica a configuração atual de dispositivos (usado quando ela muda).
pub fn apply(shared: &Shared) {
    if !available() {
        return;
    }
    let cfg = shared.config();
    match apply_once(cfg.input_device.as_deref(), cfg.output_device.as_deref()) {
        Ok(true) => {}
        Ok(false) => set_error(shared, "streams do programa não encontrados no servidor de som".into()),
        Err(e) => set_error(shared, format!("troca de dispositivo: {e}")),
    }
}

/// Ao iniciar: os nós aparecem de forma assíncrona, então tenta por alguns segundos.
pub fn spawn_initial_apply(shared: Arc<Shared>) {
    std::thread::Builder::new()
        .name("dispositivos".into())
        .spawn(move || {
            if !available() {
                return;
            }
            let start = Instant::now();
            loop {
                let cfg = shared.config();
                match apply_once(cfg.input_device.as_deref(), cfg.output_device.as_deref()) {
                    Ok(true) => return,
                    Ok(false) if start.elapsed() < STARTUP_WAIT => std::thread::sleep(STARTUP_POLL),
                    Ok(false) => {
                        set_error(&shared, "streams do programa não encontrados no servidor de som".into());
                        return;
                    }
                    Err(e) => {
                        set_error(&shared, format!("troca de dispositivo: {e}"));
                        return;
                    }
                }
            }
        })
        .expect("thread de dispositivos");
}

fn set_error(shared: &Shared, msg: String) {
    eprintln!("{msg}");
    shared.status.lock().unwrap().last_error = Some(msg);
}

#[cfg(test)]
mod tests {
    use super::*;

    const SINKS: &str = include_str!("../tests/fixtures/pactl_sinks.json");
    const SOURCES: &str = include_str!("../tests/fixtures/pactl_sources.json");
    const SINK_INPUTS: &str = include_str!("../tests/fixtures/pactl_sink_inputs.json");
    const SOURCE_OUTPUTS: &str = include_str!("../tests/fixtures/pactl_source_outputs.json");
    const PID: u32 = 3688622;

    #[test]
    fn saidas_com_nome_legivel() {
        let sinks = parse_nodes(SINKS).unwrap();
        let out = visible(&sinks);
        let names: Vec<&str> = out.iter().map(|d| d.name.as_str()).collect();
        assert_eq!(
            names,
            [
                "alsa_output.pci-0000_05_00.6.analog-stereo",
                "alsa_output.usb-JieLi_Technology_USB_Audio_2023.06.20-00.analog-stereo",
                "alsa_output.pci-0000_05_00.1.hdmi-stereo",
            ]
        );
        // description "(null)": vem das propriedades, com o apelido do monitor HDMI
        let hdmi = &out[2];
        assert_eq!(hdmi.description, "Renoir Radeon High Definition Audio Controller (34GL750)");
        assert_eq!(out[1].description, "USB Audio");
        assert!(out.iter().all(|d| d.description != "(null)"));
    }

    #[test]
    fn entradas_sem_monitores() {
        let sources = parse_nodes(SOURCES).unwrap();
        assert!(sources.iter().any(|n| n.monitor));
        let inp = visible(&sources);
        assert!(inp.iter().all(|d| !d.name.ends_with(".monitor")));
        let solo = inp.iter().find(|d| d.name == "alsa_input.usb-HP__Inc_HyperX_SoloCast-00.analog-stereo").unwrap();
        assert_eq!(solo.description, "HyperX SoloCast");
        // quando o pactl consegue dar o description, ele é usado como está
        let cam = inp.iter().find(|d| d.name.contains("C270")).unwrap();
        assert_eq!(cam.description, "Webcam C270 Mono");
    }

    #[test]
    fn description_nulo_e_sem_propriedades() {
        let j = r#"[{"index":7,"name":"x.sink","description":null,"properties":{}},
                    {"index":8,"name":"y.sink","description":null,"properties":{"alsa.card_name":"Placa Y"}}]"#;
        let n = parse_nodes(j).unwrap();
        assert_eq!(n[0].description, "x.sink");
        assert_eq!(n[1].description, "Placa Y");
    }

    #[test]
    fn streams_do_proprio_processo() {
        let sinks = parse_nodes(SINKS).unwrap();
        let sources = parse_nodes(SOURCES).unwrap();
        let si = parse_streams(SINK_INPUTS, "sink").unwrap();
        let so = parse_streams(SOURCE_OUTPUTS, "source").unwrap();
        assert_eq!(si.len(), 2);
        assert_eq!(
            own_streams(&si, &sinks, PID),
            vec![(5703, Some("alsa_output.pci-0000_05_00.1.hdmi-stereo".to_string()))]
        );
        assert_eq!(
            own_streams(&so, &sources, PID),
            vec![(5691, Some("alsa_input.usb-HP__Inc_HyperX_SoloCast-00.analog-stereo".to_string()))]
        );
        // outro processo nunca é tocado
        assert!(own_streams(&si, &sinks, 1).is_empty());
    }

    #[test]
    fn json_invalido_nao_entra_em_panico() {
        assert!(parse_nodes("Invalid non-ASCII character").is_err());
        assert!(parse_streams("{}", "sink").is_err());
    }
}
