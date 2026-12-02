use anyhow::{Context, Result};
use serde::Deserialize;
use std::fs;

use crate::paths::{Paths, paths};

/// Top-level configuration structure loaded from `config.toml`.
///
/// The file defines how plugins are managed by rat-zsh.
/// Currently, only the `plugins` section is supported.
///
/// Example TOML:
/// ```toml
/// [[plugins]]
/// source = "github"
/// repo   = "zsh-users/zsh-autosuggestions"
/// type   = "source"
/// file   = "zsh-autosuggestions.zsh"
/// ```
#[derive(Debug, Deserialize)]
pub struct Config {
    #[serde(default)]
    pub plugins: Vec<Plugin>,
}

/// Representation of a single plugin entry in `config.toml`.
///
/// Each field corresponds to keys typically found under `[[plugins]]`.
/// All fields are optional (default empty or `None`) to allow flexible configs.
#[derive(Debug, Deserialize, Clone)]
pub struct Plugin {
    #[serde(default)]
    pub source: String,
    #[serde(default)]
    pub repo: String,
    #[serde(default)]
    pub rev: Option<String>,
    #[serde(default)]
    pub file: Option<String>,
    #[serde(default)]
    pub r#type: Option<String>,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub fpath_dirs: Vec<String>,
    #[serde(default)]
    pub requires: Vec<String>,
}

/// Load and parse a configuration file from the given path.
///
/// This is a lower-level helper used by [`load_config`], which resolves
/// the path via [`paths()`] (`$RZ_CONFIG` if set, otherwise `$(rz home)/config.toml`).
///
/// # Arguments
/// - `path`: Path to a TOML file containing plugin configuration.
///
/// # Returns
/// A [`Config`] struct with parsed plugin definitions.
///
/// # Errors
/// - Returns an error if the file does not exist or cannot be read.
/// - Returns an error if the TOML content is invalid.
pub fn load_config_from(path: &std::path::Path) -> Result<Config> {
    let txt = fs::read_to_string(path)
        .with_context(|| format!("config not found: {}", path.display()))?;
    let cfg: Config = toml::from_str(&txt)
        .with_context(|| format!("failed to parse config: {}", path.display()))?;
    Ok(cfg)
}

/// Load and parse `config.toml` into a [`Config`] structure.
///
/// # Errors
/// - Returns an error if `config.toml` cannot be read.
/// - Returns an error if parsing the TOML fails.
///
/// # Notes
/// - This always resolves the path using [`paths()`].
/// - If the file is missing, the error message includes the resolved path.
pub fn load_config() -> Result<Config> {
    let p: Paths = paths()?;
    load_config_from(&p.config)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serial_test::serial;
    use std::ffi::OsString;
    use std::io::Write;
    use tempfile::tempdir;

    struct RzConfigGuard(Option<OsString>);

    impl RzConfigGuard {
        fn set(path: &std::path::Path) -> Self {
            let prev = std::env::var_os("RZ_CONFIG");
            // SAFETY: Tests using this guard are serialized with `#[serial]`.
            unsafe {
                std::env::set_var("RZ_CONFIG", path);
            }
            Self(prev)
        }
    }

    impl Drop for RzConfigGuard {
        fn drop(&mut self) {
            // SAFETY: Tests using this guard are serialized with `#[serial]`.
            unsafe {
                match &self.0 {
                    Some(v) => std::env::set_var("RZ_CONFIG", v),
                    None => std::env::remove_var("RZ_CONFIG"),
                }
            }
        }
    }

    #[test]
    fn load_config_from_reads_valid_toml() {
        let tmp = tempdir().unwrap();
        let cfg_path = tmp.path().join("config.toml");
        let toml = r#"
            [[plugins]]
            source = "github"
            repo   = "zsh-users/zsh-autosuggestions"
            type   = "source"
            file   = "zsh-autosuggestions.zsh"
        "#;
        std::fs::File::create(&cfg_path)
            .unwrap()
            .write_all(toml.as_bytes())
            .unwrap();

        let cfg = load_config_from(&cfg_path).unwrap();
        assert_eq!(cfg.plugins.len(), 1);
        assert_eq!(cfg.plugins[0].repo, "zsh-users/zsh-autosuggestions");
    }

    #[test]
    fn load_config_from_errors_when_missing() {
        let tmp = tempdir().unwrap();
        let cfg_path = tmp.path().join("nope.toml");
        let err = load_config_from(&cfg_path).unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("config not found"));
        assert!(msg.contains("nope.toml"));
    }

    #[test]
    fn load_config_from_errors_with_path_on_invalid_toml() {
        let tmp = tempdir().unwrap();
        let cfg_path = tmp.path().join("broken.toml");
        std::fs::write(&cfg_path, "[[plugins]\n").unwrap();

        let err = load_config_from(&cfg_path).unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("failed to parse config"));
        assert!(msg.contains("broken.toml"));
    }

    #[test]
    #[serial]
    fn load_config_uses_rz_config_env_var() {
        let tmp = tempdir().unwrap();
        let cfg_path = tmp.path().join("dotfiles-rz.toml");
        let toml = r#"
            [[plugins]]
            source = "github"
            repo   = "olets/zsh-abbr"
        "#;
        std::fs::write(&cfg_path, toml).unwrap();

        let _guard = RzConfigGuard::set(&cfg_path);
        let cfg = load_config().unwrap();
        assert_eq!(cfg.plugins.len(), 1);
        assert_eq!(cfg.plugins[0].repo, "olets/zsh-abbr");
    }
}
