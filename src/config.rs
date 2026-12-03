use std::path::{Path, PathBuf};

use anyhow::Result;
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "lowercase")]
pub enum NoiseColor {
    Branco,
    #[default]
    Rosa,
    Marrom,
}

impl NoiseColor {
    pub const ALL: [NoiseColor; 3] = [NoiseColor::Branco, NoiseColor::Rosa, NoiseColor::Marrom];

    pub fn index(self) -> usize {
        match self {
            NoiseColor::Branco => 0,
            NoiseColor::Rosa => 1,
            NoiseColor::Marrom => 2,
        }
    }

    pub fn from_index(i: u8) -> Self {
        match i {
            0 => NoiseColor::Branco,
            2 => NoiseColor::Marrom,
            _ => NoiseColor::Rosa,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            NoiseColor::Branco => "branco",
            NoiseColor::Rosa => "rosa",
            NoiseColor::Marrom => "marrom",
        }
    }
}

/// Resultado da calibração: quanto do ruído tocado pelos monitores volta para o
/// microfone. Sem isso o programa "ouviria" o próprio mascaramento e subiria o
/// volume sozinho.
#[derive(Clone, Debug, Serialize, Deserialize, Default)]
pub struct Calibration {
    /// Nível do ambiente calmo na faixa da chuva (dB).
    pub ambient_rain_db: f32,
    /// Nível do ambiente calmo na faixa do latido (dB).
    pub ambient_bark_db: f32,
    /// Acoplamento potência-no-mic / potência-de-saída, por cor: [latido, chuva].
    pub coupling: [[f32; 2]; 3],
    /// Data da calibração (ms desde 1970).
    pub created_ms: u64,
}

/// Quais sons disparam o mascaramento. O detector por energia só usa `latido` e
/// `chuva`; as demais chaves são do classificador.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct React {
    pub latido: bool,
    pub chuva: bool,
    pub voz: bool,
    pub porta: bool,
    pub transito: bool,
    pub calmo: bool,
}

impl Default for React {
    fn default() -> Self {
        Self { latido: true, chuva: true, voz: false, porta: false, transito: true, calmo: false }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    /// Mascaramento ligado.
    pub enabled: bool,
    pub color: NoiseColor,
    /// Volume de fundo permanente (dBFS). ≤ -60 = desligado.
    pub min_db: f32,
    /// Teto absoluto de volume (dBFS).
    pub max_db: f32,
    /// Quanto (dB) o som precisa subir acima do fundo para contar como latido.
    pub bark_sensitivity_db: f32,
    /// Volume do mascaramento durante latidos (dBFS).
    pub bark_level_db: f32,
    /// Por quanto tempo manter o volume após o último latido (s).
    pub bark_hold_s: f32,
    /// Quanto (dB) acima do ambiente calibrado a faixa da chuva precisa estar.
    pub rain_threshold_db: f32,
    /// Volume do mascaramento quando a chuva começa (dBFS).
    pub rain_level_db: f32,
    /// dB de mascaramento a mais para cada dB de chuva acima do limiar.
    pub rain_follow: f32,
    /// Tempo de subida do volume (s).
    pub attack_s: f32,
    /// Tempo de descida do volume (s).
    pub release_s: f32,
    /// Gravar amostras automaticamente para treino.
    pub recording: bool,
    /// Gravar um trecho de "fundo" (sem eventos) a cada N minutos. 0 = nunca.
    pub background_every_min: f32,
    /// Espaço máximo das amostras (MB). Remove as mais antigas sem rótulo.
    pub max_storage_mb: f32,
    /// Microfone (nome do source no PipeWire/PulseAudio). None = padrão do sistema.
    pub input_device: Option<String>,
    /// Saída (nome do sink no PipeWire/PulseAudio). None = padrão do sistema.
    pub output_device: Option<String>,
    /// Quais sons sobem o volume do mascaramento.
    pub react: React,
    pub calibration: Option<Calibration>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            enabled: true,
            color: NoiseColor::Rosa,
            min_db: -60.0,
            max_db: -20.0,
            bark_sensitivity_db: 12.0,
            bark_level_db: -30.0,
            bark_hold_s: 8.0,
            rain_threshold_db: 6.0,
            rain_level_db: -40.0,
            rain_follow: 1.0,
            attack_s: 0.15,
            release_s: 6.0,
            recording: true,
            background_every_min: 20.0,
            max_storage_mb: 1000.0,
            input_device: None,
            output_device: None,
            react: React::default(),
            calibration: None,
        }
    }
}

impl Config {
    pub fn sanitize(&mut self) {
        let fix = |v: f32, lo: f32, hi: f32, def: f32| if v.is_finite() { v.clamp(lo, hi) } else { def };
        let d = Config::default();
        self.max_db = fix(self.max_db, -80.0, -3.0, d.max_db);
        self.min_db = fix(self.min_db, -60.0, self.max_db, d.min_db);
        self.bark_sensitivity_db = fix(self.bark_sensitivity_db, 3.0, 40.0, d.bark_sensitivity_db);
        self.bark_level_db = fix(self.bark_level_db, -80.0, self.max_db, d.bark_level_db);
        self.bark_hold_s = fix(self.bark_hold_s, 0.5, 120.0, d.bark_hold_s);
        self.rain_threshold_db = fix(self.rain_threshold_db, 1.0, 40.0, d.rain_threshold_db);
        self.rain_level_db = fix(self.rain_level_db, -80.0, self.max_db, d.rain_level_db);
        self.rain_follow = fix(self.rain_follow, 0.0, 3.0, d.rain_follow);
        self.attack_s = fix(self.attack_s, 0.02, 5.0, d.attack_s);
        self.release_s = fix(self.release_s, 0.2, 120.0, d.release_s);
        self.background_every_min = fix(self.background_every_min, 0.0, 1440.0, d.background_every_min);
        self.max_storage_mb = fix(self.max_storage_mb, 10.0, 100_000.0, d.max_storage_mb);
        let dev = |v: &mut Option<String>| {
            *v = v.take().map(|s| s.trim().to_string()).filter(|s| !s.is_empty());
        };
        dev(&mut self.input_device);
        dev(&mut self.output_device);
    }

    pub fn load(path: &Path) -> Self {
        let mut cfg = std::fs::read_to_string(path)
            .ok()
            .and_then(|s| match serde_json::from_str::<Config>(&s) {
                Ok(c) => Some(c),
                Err(e) => {
                    eprintln!("config inválida em {}: {e} — usando padrões", path.display());
                    None
                }
            })
            .unwrap_or_default();
        cfg.sanitize();
        cfg
    }

    pub fn save(&self, path: &Path) -> Result<()> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let tmp = path.with_extension("json.tmp");
        std::fs::write(&tmp, serde_json::to_string_pretty(self)?)?;
        std::fs::rename(tmp, path)?;
        Ok(())
    }
}

fn home() -> PathBuf {
    std::env::var_os("HOME").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("."))
}

pub fn default_config_path() -> PathBuf {
    std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| home().join(".config"))
        .join("mascarador")
        .join("config.json")
}

pub fn default_data_dir() -> PathBuf {
    std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| home().join(".local/share"))
        .join("mascarador")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_antiga_ganha_padroes() {
        let c: Config = serde_json::from_str(r#"{"enabled": false, "react": {"voz": true}}"#).unwrap();
        assert!(!c.enabled);
        assert_eq!(c.input_device, None);
        assert_eq!(c.output_device, None);
        assert!(c.react.voz && c.react.latido && c.react.chuva && c.react.transito);
        assert!(!c.react.porta && !c.react.calmo);
        let d: Config = serde_json::from_str("{}").unwrap();
        assert_eq!(d.react, React::default());
    }

    #[test]
    fn dispositivo_vazio_vira_padrao() {
        let mut c = Config { input_device: Some("  ".into()), output_device: Some(" x ".into()), ..Config::default() };
        c.sanitize();
        assert_eq!(c.input_device, None);
        assert_eq!(c.output_device.as_deref(), Some("x"));
    }
}
