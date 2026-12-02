use anyhow::{Context, Result, bail};
use serde::Deserialize;
use std::fs;
use std::path::{Component, Path};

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

/// Check whether `s` consists of exactly one normal path component
/// (no separators, no `.` or `..`, no NUL or backslashes).
fn is_single_normal_component(s: &str) -> bool {
    if s.is_empty() || s.contains('/') || s.contains('\\') || s.contains('\0') {
        return false;
    }
    let mut comps = Path::new(s).components();
    matches!(comps.next(), Some(Component::Normal(_))) && comps.next().is_none()
}

/// Check whether `raw` is a safe relative path without `..`, root/prefix components,
/// backslashes, or NUL bytes.
pub(crate) fn is_safe_relative_path(raw: &str, allow_cur_dir_only: bool) -> bool {
    if raw.trim().is_empty() || raw.contains('\\') || raw.contains('\0') {
        return false;
    }
    let p = Path::new(raw);
    if p.is_absolute() {
        return false;
    }

    let mut has_normal = false;
    let mut has_cur = false;
    for comp in p.components() {
        match comp {
            Component::Normal(_) => has_normal = true,
            Component::CurDir => has_cur = true,
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => return false,
        }
    }

    has_normal || (allow_cur_dir_only && has_cur)
}

fn validate_repo(source: &str, repo: &str) -> Result<()> {
    if repo.trim().is_empty() {
        bail!("plugin `repo` must not be empty");
    }
    if repo != repo.trim()
        || repo.contains('\\')
        || repo.contains('\0')
        || repo.chars().any(|c| c.is_control() || c.is_whitespace())
    {
        bail!("invalid plugin `repo`: {:?}", repo);
    }
    if repo.starts_with('/') || repo.ends_with('/') {
        bail!(
            "invalid plugin `repo`: {:?} (must not start or end with '/')",
            repo
        );
    }

    let segments: Vec<&str> = repo.split('/').collect();
    if (source.is_empty() || source == "github") && segments.len() != 2 {
        bail!(
            "invalid plugin `repo` for github source: {:?} (expected 'owner/repo')",
            repo
        );
    }

    for seg in &segments {
        if !is_single_normal_component(seg) {
            bail!(
                "invalid plugin `repo`: {:?} (contains unsafe path segment {:?})",
                repo,
                seg
            );
        }
    }

    let slug = repo.replace('/', "__");
    if !is_single_normal_component(&slug) {
        bail!("invalid plugin `repo`: {:?} (unsafe derived slug)", repo);
    }

    Ok(())
}

impl Plugin {
    /// Validate plugin configuration fields against path traversal and malformed identifiers.
    pub fn validate(&self) -> Result<()> {
        validate_repo(&self.source, &self.repo)?;

        if let Some(name) = &self.name
            && (name.trim().is_empty()
                || name.chars().any(char::is_control)
                || !is_single_normal_component(name))
        {
            bail!(
                "invalid plugin `name` for {}: {:?} (must be a single safe path component)",
                self.repo,
                name
            );
        }

        if let Some(file) = &self.file
            && !is_safe_relative_path(file, false)
        {
            bail!(
                "invalid plugin `file` for {}: {:?} (must be a relative path within the repository)",
                self.repo,
                file
            );
        }

        for dir in &self.fpath_dirs {
            if !is_safe_relative_path(dir, true) {
                bail!(
                    "invalid `fpath_dirs` entry for {}: {:?} (must be a relative path within the repository)",
                    self.repo,
                    dir
                );
            }
        }

        Ok(())
    }
}

impl Config {
    /// Validate all plugin entries in the configuration.
    pub fn validate(&self) -> Result<()> {
        for (idx, pl) in self.plugins.iter().enumerate() {
            pl.validate()
                .with_context(|| format!("invalid plugin configuration at plugins[{}]", idx))?;
        }
        Ok(())
    }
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
/// - Returns an error if any plugin entry fails validation.
pub fn load_config_from(path: &std::path::Path) -> Result<Config> {
    let txt = fs::read_to_string(path)
        .with_context(|| format!("config not found: {}", path.display()))?;
    let cfg: Config = toml::from_str(&txt)
        .with_context(|| format!("failed to parse config: {}", path.display()))?;
    cfg.validate()
        .with_context(|| format!("invalid config: {}", path.display()))?;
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

    fn base_plugin() -> Plugin {
        Plugin {
            source: "github".into(),
            repo: "owner/repo".into(),
            rev: None,
            file: None,
            r#type: None,
            name: None,
            fpath_dirs: Vec::new(),
            requires: Vec::new(),
        }
    }

    #[test]
    fn validate_accepts_valid_plugin_fields() {
        let mut pl = base_plugin();
        pl.name = Some("my-plugin.zsh".into());
        pl.file = Some("plugins/foo/bar.plugin.zsh".into());
        pl.fpath_dirs = vec![".".into(), "src".into(), "contrib/completions/zsh".into()];
        assert!(pl.validate().is_ok());

        // Custom URL source with multi-segment repo slug
        let mut custom = base_plugin();
        custom.source = "https://example.com/group/sub/repo.git".into();
        custom.repo = "group/sub/repo".into();
        assert!(custom.validate().is_ok());
    }

    #[test]
    fn validate_rejects_unsafe_repo() {
        for bad in [
            "",
            "   ",
            ".",
            "..",
            "../evil",
            "owner/..",
            "owner/.",
            "/owner/repo",
            "owner/repo/",
            "owner//repo",
            "owner/repo/extra",
            "owner\\repo",
            "just-one",
            "owner/repo with space",
        ] {
            let mut pl = base_plugin();
            pl.repo = bad.into();
            assert!(
                pl.validate().is_err(),
                "expected repo={bad:?} to be rejected"
            );
        }
    }

    #[test]
    fn validate_rejects_unsafe_name() {
        for bad in [
            "",
            "   ",
            ".",
            "..",
            "../evil",
            "a/b",
            "/abs",
            "a\\b",
            "bad\nname",
        ] {
            let mut pl = base_plugin();
            pl.name = Some(bad.into());
            assert!(
                pl.validate().is_err(),
                "expected name={bad:?} to be rejected"
            );
        }
    }

    #[test]
    fn validate_rejects_unsafe_file() {
        for bad in [
            "",
            "   ",
            ".",
            "..",
            "../secret.zsh",
            "sub/../../secret.zsh",
            "/etc/passwd",
            "sub\\file.zsh",
        ] {
            let mut pl = base_plugin();
            pl.file = Some(bad.into());
            assert!(
                pl.validate().is_err(),
                "expected file={bad:?} to be rejected"
            );
        }
    }

    #[test]
    fn validate_rejects_unsafe_fpath_dirs() {
        for bad in [
            "",
            "   ",
            "..",
            "../outside",
            "src/../../outside",
            "/etc",
            "/tmp/evil",
            "src\\sub",
        ] {
            let mut pl = base_plugin();
            pl.fpath_dirs = vec![bad.into()];
            assert!(
                pl.validate().is_err(),
                "expected fpath_dirs=[{bad:?}] to be rejected"
            );
        }
    }

    #[test]
    fn load_config_from_rejects_path_traversal_entries() {
        let tmp = tempdir().unwrap();
        let cfg_path = tmp.path().join("bad.toml");
        let toml = r#"
            [[plugins]]
            source = "github"
            repo = "owner/repo"
            name = "../../.zshrc"
        "#;
        std::fs::write(&cfg_path, toml).unwrap();

        let err = load_config_from(&cfg_path).unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("invalid config"));
        assert!(msg.contains("invalid plugin `name`"));
    }
}
