use std::fs;
use std::path::{Path, PathBuf};

use directories::ProjectDirs;
use serde::{Deserialize, Serialize};
use thiserror::Error;

pub const APP_QUALIFIER: &str = "";
pub const APP_ORG: &str = "pico-programmer";
pub const APP_NAME: &str = "pico-programmer";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum BackendKind {
    #[default]
    Flashprog,
    Flashrom,
}

impl BackendKind {
    pub fn binary_stem(self) -> &'static str {
        match self {
            BackendKind::Flashprog => "flashprog",
            BackendKind::Flashrom => "flashrom",
        }
    }

    pub fn display_name(self) -> &'static str {
        match self {
            BackendKind::Flashprog => "flashprog",
            BackendKind::Flashrom => "flashrom",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    /// Explicit language code (e.g. "en", "ru"). `None` means auto-detect from OS locale.
    pub language: Option<String>,
    /// Preferred flashing backend (`flashprog` by default).
    pub backend: BackendKind,
    /// When true, do not show the 3-button install dialog when `flashprog` is missing.
    pub suppress_flashprog_prompt: bool,
    /// Optional explicit path to `flashprog` binary.
    pub custom_flashprog_path: Option<PathBuf>,
    /// Optional explicit path to `flashrom` binary.
    pub custom_flashrom_path: Option<PathBuf>,
    /// Default SPI clock for read/write/erase operations.
    pub spi_speed: String,
    /// Conservative SPI clock used during `detect`.
    pub probe_speed: String,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            language: None,
            backend: BackendKind::Flashprog,
            suppress_flashprog_prompt: false,
            custom_flashprog_path: None,
            custom_flashrom_path: None,
            spi_speed: "10M".to_string(),
            probe_speed: "4M".to_string(),
        }
    }
}

#[derive(Debug, Error)]
pub enum ConfigError {
    #[error("failed to determine OS configuration directory")]
    NoConfigDir,
    #[error("I/O error for {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("failed to parse config {path}: {source}")]
    Parse {
        path: PathBuf,
        #[source]
        source: toml::de::Error,
    },
    #[error("failed to serialize config: {0}")]
    Serialize(#[from] toml::ser::Error),
}

impl Config {
    pub fn custom_path_for(&self, kind: BackendKind) -> Option<&Path> {
        match kind {
            BackendKind::Flashprog => self.custom_flashprog_path.as_deref(),
            BackendKind::Flashrom => self.custom_flashrom_path.as_deref(),
        }
    }

    pub fn set_custom_path(&mut self, kind: BackendKind, path: Option<PathBuf>) {
        match kind {
            BackendKind::Flashprog => self.custom_flashprog_path = path,
            BackendKind::Flashrom => self.custom_flashrom_path = path,
        }
    }

    pub fn reset_prompts(&mut self) {
        self.suppress_flashprog_prompt = false;
    }

    pub fn default_path() -> Result<PathBuf, ConfigError> {
        let dirs = ProjectDirs::from(APP_QUALIFIER, APP_ORG, APP_NAME)
            .ok_or(ConfigError::NoConfigDir)?;
        Ok(dirs.config_dir().join("config.toml"))
    }

    pub fn local_bin_dir() -> Option<PathBuf> {
        let dirs = ProjectDirs::from(APP_QUALIFIER, APP_ORG, APP_NAME)?;
        Some(dirs.data_local_dir().join("bin"))
    }

    pub fn load() -> Result<Self, ConfigError> {
        let path = Self::default_path()?;
        Self::load_from(&path)
    }

    pub fn load_from(path: &Path) -> Result<Self, ConfigError> {
        if !path.exists() {
            return Ok(Self::default());
        }
        let raw = fs::read_to_string(path).map_err(|source| ConfigError::Io {
            path: path.to_path_buf(),
            source,
        })?;
        toml::from_str(&raw).map_err(|source| ConfigError::Parse {
            path: path.to_path_buf(),
            source,
        })
    }

    pub fn save(&self) -> Result<PathBuf, ConfigError> {
        let path = Self::default_path()?;
        self.save_to(&path)?;
        Ok(path)
    }

    pub fn save_to(&self, path: &Path) -> Result<(), ConfigError> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).map_err(|source| ConfigError::Io {
                path: parent.to_path_buf(),
                source,
            })?;
        }
        let body = toml::to_string_pretty(self)?;
        fs::write(path, body).map_err(|source| ConfigError::Io {
            path: path.to_path_buf(),
            source,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_config_uses_flashprog_and_prompts_enabled() {
        let cfg = Config::default();
        assert_eq!(cfg.backend, BackendKind::Flashprog);
        assert!(!cfg.suppress_flashprog_prompt);
        assert_eq!(cfg.spi_speed, "10M");
        assert_eq!(cfg.probe_speed, "4M");
    }

    #[test]
    fn config_round_trip_and_reset_prompts() {
        let dir = std::env::temp_dir().join(format!(
            "pico-programmer-cfg-test-{}",
            std::process::id()
        ));
        let path = dir.join("config.toml");
        let _ = fs::remove_dir_all(&dir);

        let mut cfg = Config {
            language: Some("ru".to_string()),
            backend: BackendKind::Flashrom,
            suppress_flashprog_prompt: true,
            custom_flashprog_path: Some(PathBuf::from("/opt/bin/flashprog")),
            custom_flashrom_path: None,
            spi_speed: "16M".to_string(),
            probe_speed: "2M".to_string(),
        };

        cfg.save_to(&path).expect("save config");
        let loaded = Config::load_from(&path).expect("load config");
        assert_eq!(loaded, cfg);

        cfg.reset_prompts();
        assert!(!cfg.suppress_flashprog_prompt);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn missing_config_returns_default() {
        let path = std::env::temp_dir().join("pico-programmer-does-not-exist-12345.toml");
        let cfg = Config::load_from(&path).expect("missing file should return default");
        assert_eq!(cfg, Config::default());
    }
}
