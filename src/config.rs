use std::path::{Path, PathBuf};

use anyhow::Result;
use serde::{Deserialize, Serialize};

/// Parâmetros do cancelador de ruído (FxLMS de realimentação, fase oposta).
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct AncParams {
    /// Passo de adaptação (maior = converge mais rápido, menos estável).
    pub mu: f32,
    /// Vazamento dos coeficientes por amostra (robustez).
    pub leak: f32,
    /// Amplitude máxima do anti-ruído (dBFS): protege ouvidos e alto-falantes.
    pub max_out_db: f32,
    /// Nível do chiado de calibração (dBFS).
    pub calib_level_db: f32,
    /// Coeficientes do modelo do caminho monitores→microfone (cobre a latência). Muda ao reiniciar.
    pub sec_taps: usize,
    /// Coeficientes do filtro de controle. Muda ao reiniciar.
    pub ctrl_taps: usize,
    /// Qualidade mínima do modelo do caminho para aceitar a calibração (dB). Abaixo disso o
    /// anti-ruído sai desalinhado e pode virar eco do microfone; baixe com cuidado.
    pub min_calib_db: f32,
    /// Frequência máxima que o cancelador trata (Hz). O ruído do ar-condicionado é grave;
    /// acima disso o caminho varia demais para o modelo. Mudar exige nova calibração.
    pub band_hz: f32,
    /// "tons": cancela só os tons detectados (ar-condicionado, motores; ignora voz e sons
    /// imprevisíveis). "banda": cancela tudo na faixa (FxLMS de banda larga).
    pub mode: String,
}

impl Default for AncParams {
    fn default() -> Self {
        Self { mu: 1e-4, leak: 1e-6, max_out_db: -12.0, calib_level_db: -20.0, sec_taps: 2048, ctrl_taps: 256, min_calib_db: 3.0, band_hz: 1000.0, mode: "tons".into() }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    /// Cancelamento ligado.
    pub enabled: bool,
    pub anc: AncParams,
    /// Quanto (dB) o som precisa subir acima do fundo para contar como latido (só informativo).
    pub bark_sensitivity_db: f32,
    /// Quanto (dB) a faixa da chuva precisa ficar acima do fundo lento (só informativo).
    pub rain_threshold_db: f32,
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
}

impl Default for Config {
    fn default() -> Self {
        Self {
            enabled: false,
            anc: AncParams::default(),
            bark_sensitivity_db: 12.0,
            rain_threshold_db: 6.0,
            recording: true,
            background_every_min: 20.0,
            max_storage_mb: 1000.0,
            input_device: None,
            output_device: None,
        }
    }
}

impl Config {
    pub fn sanitize(&mut self) {
        let fix = |v: f32, lo: f32, hi: f32, def: f32| if v.is_finite() { v.clamp(lo, hi) } else { def };
        let d = Config::default();
        let a = &mut self.anc;
        a.mu = fix(a.mu, 1e-6, 0.01, d.anc.mu);
        a.leak = fix(a.leak, 0.0, 1e-3, d.anc.leak);
        a.max_out_db = fix(a.max_out_db, -60.0, -3.0, d.anc.max_out_db);
        a.calib_level_db = fix(a.calib_level_db, -50.0, -6.0, d.anc.calib_level_db);
        a.min_calib_db = fix(a.min_calib_db, -10.0, 20.0, d.anc.min_calib_db);
        a.band_hz = fix(a.band_hz, 150.0, 6000.0, d.anc.band_hz);
        if a.mode != "tons" && a.mode != "banda" {
            a.mode = d.anc.mode.clone();
        }
        a.sec_taps = a.sec_taps.clamp(256, 8192);
        a.ctrl_taps = a.ctrl_taps.clamp(16, 2048);
        self.bark_sensitivity_db = fix(self.bark_sensitivity_db, 3.0, 40.0, d.bark_sensitivity_db);
        self.rain_threshold_db = fix(self.rain_threshold_db, 1.0, 40.0, d.rain_threshold_db);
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
    fn config_antiga_do_mascaramento_carrega() {
        // campos que deixaram de existir são ignorados; o cancelamento começa desligado
        let c: Config = serde_json::from_str(
            r#"{"enabled": true, "color": "rosa", "min_db": -60, "react": {"voz": true}, "calibration": null, "input_device": "x"}"#,
        )
        .unwrap();
        assert!(c.enabled);
        assert_eq!(c.anc, AncParams::default());
        assert_eq!(c.input_device.as_deref(), Some("x"));
    }

    #[test]
    fn sanitize_limita_o_cancelador() {
        let mut c = Config::default();
        c.anc.max_out_db = 10.0;
        c.anc.mu = f32::NAN;
        c.input_device = Some("  ".into());
        c.sanitize();
        assert_eq!(c.anc.max_out_db, -3.0);
        assert_eq!(c.anc.mu, AncParams::default().mu);
        assert_eq!(c.input_device, None);
    }
}
