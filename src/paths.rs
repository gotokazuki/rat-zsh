use anyhow::Result;
use std::{
    env,
    ffi::OsString,
    path::{Path, PathBuf},
};

/// Holds important directory paths used by rat-zsh.
///
/// - `bin`: directory where the `rz` binary is placed
/// - `plugins`: directory where plugin files are stored
/// - `repos`: directory where plugin repositories are cloned
/// - `config`: path to the `config.toml` configuration file
#[derive(Clone)]
pub struct Paths {
    pub bin: PathBuf,
    pub plugins: PathBuf,
    pub repos: PathBuf,
    pub config: PathBuf,
}

/// Compute the rat-zsh home directory from the given environment variables.
///
/// Behavior:
/// - If `xdg` is set, base is `<xdg>`.
/// - Otherwise, base is `<home>`.
///
/// In both cases, `".rz"` is appended at the end.
fn rz_home_from_env(xdg: Option<OsString>, home: Option<OsString>) -> PathBuf {
    let base = xdg
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(home.unwrap_or_default()));
    base.join(".rz")
}

/// Compute the configuration file path from `RZ_CONFIG` and the rat-zsh home directory.
///
/// Behavior:
/// - If `rz_config` is set and non-empty (not whitespace-only), use it directly.
/// - Otherwise, fall back to `<rz_home>/config.toml`.
fn config_path_from_env(rz_config: Option<OsString>, rz_home: &Path) -> PathBuf {
    match rz_config {
        Some(raw) if !raw.is_empty() && !raw.to_string_lossy().trim().is_empty() => {
            PathBuf::from(raw)
        }
        _ => rz_home.join("config.toml"),
    }
}

/// Compute all rat-zsh paths from the given environment variable values.
fn paths_from_env(
    xdg: Option<OsString>,
    home: Option<OsString>,
    rz_config: Option<OsString>,
) -> Paths {
    let rz_home = rz_home_from_env(xdg, home);
    Paths {
        bin: rz_home.join("bin"),
        plugins: rz_home.join("plugins"),
        repos: rz_home.join("repos"),
        config: config_path_from_env(rz_config, &rz_home),
    }
}

/// Return the rat-zsh home directory based on the current process environment.
///
/// Resolution order:
/// 1. If `$XDG_CONFIG_HOME` is set, use `$XDG_CONFIG_HOME/.rz`.
/// 2. Otherwise, use `$HOME/.rz`.
pub fn rz_home() -> Result<PathBuf> {
    Ok(rz_home_from_env(
        env::var_os("XDG_CONFIG_HOME"),
        env::var_os("HOME"),
    ))
}

/// Returns a `Paths` struct with the resolved directories used by rat-zsh.
///
/// This includes:
/// - `bin` (`rz_home()/bin`)
/// - `plugins` (`rz_home()/plugins`)
/// - `repos` (`rz_home()/repos`)
/// - `config` (`$RZ_CONFIG` if set and non-empty, otherwise `rz_home()/config.toml`)
pub fn paths() -> Result<Paths> {
    Ok(paths_from_env(
        env::var_os("XDG_CONFIG_HOME"),
        env::var_os("HOME"),
        env::var_os("RZ_CONFIG"),
    ))
}

#[cfg(test)]
mod tests {
    use std::env;
    use std::ffi::OsString;
    use std::path::Path;

    use serial_test::serial;
    use tempfile::tempdir;

    use crate::paths::Paths;

    struct EnvVarGuard {
        key: &'static str,
        prev: Option<OsString>,
    }

    impl EnvVarGuard {
        fn set(key: &'static str, val: Option<&Path>) -> Self {
            let prev = env::var_os(key);
            // SAFETY: Tests using this guard are serialized with `#[serial]`.
            unsafe {
                match val {
                    Some(v) => env::set_var(key, v),
                    None => env::remove_var(key),
                }
            }
            Self { key, prev }
        }
    }

    impl Drop for EnvVarGuard {
        fn drop(&mut self) {
            // SAFETY: Tests using this guard are serialized with `#[serial]`.
            unsafe {
                match &self.prev {
                    Some(v) => env::set_var(self.key, v),
                    None => env::remove_var(self.key),
                }
            }
        }
    }

    fn paths_under(home: &Path) -> Paths {
        Paths {
            bin: home.join("bin"),
            plugins: home.join("plugins"),
            repos: home.join("repos"),
            config: home.join("config.toml"),
        }
    }

    #[test]
    fn rz_home_prefers_xdg_when_present() {
        let xdg = tempdir().unwrap();
        let home = tempdir().unwrap();

        let got = super::rz_home_from_env(Some(xdg.path().into()), Some(home.path().into()));
        assert_eq!(got, xdg.path().join(".rz"));
    }

    #[test]
    fn rz_home_falls_back_to_home() {
        let home = tempdir().unwrap();
        let got = super::rz_home_from_env(None, Some(home.path().into()));
        assert_eq!(got, home.path().join(".rz"));
    }

    #[test]
    fn paths_under_builds_expected() {
        let base = tempdir().unwrap();
        let p = paths_under(&base.path().join(".rz"));
        assert_eq!(p.bin, base.path().join(".rz/bin"));
        assert_eq!(p.plugins, base.path().join(".rz/plugins"));
        assert_eq!(p.repos, base.path().join(".rz/repos"));
        assert_eq!(p.config, base.path().join(".rz/config.toml"));
    }

    #[test]
    fn config_path_uses_rz_config_when_set() {
        let rz_home = tempdir().unwrap();
        let custom = tempdir().unwrap().path().join("dotfiles/rz/config.toml");

        let got = super::config_path_from_env(Some(custom.as_os_str().into()), rz_home.path());
        assert_eq!(got, custom);
    }

    #[test]
    fn config_path_falls_back_when_unset_or_blank() {
        let rz_home = tempdir().unwrap();
        let expected = rz_home.path().join("config.toml");

        assert_eq!(super::config_path_from_env(None, rz_home.path()), expected);
        assert_eq!(
            super::config_path_from_env(Some(OsString::from("")), rz_home.path()),
            expected
        );
        assert_eq!(
            super::config_path_from_env(Some(OsString::from("   ")), rz_home.path()),
            expected
        );
    }

    #[test]
    fn paths_from_env_overrides_only_config() {
        let xdg = tempdir().unwrap();
        let home = tempdir().unwrap();
        let custom = home.path().join("dotfiles/rz.toml");

        let p = super::paths_from_env(
            Some(xdg.path().into()),
            Some(home.path().into()),
            Some(custom.as_os_str().into()),
        );

        assert_eq!(p.bin, xdg.path().join(".rz/bin"));
        assert_eq!(p.plugins, xdg.path().join(".rz/plugins"));
        assert_eq!(p.repos, xdg.path().join(".rz/repos"));
        assert_eq!(p.config, custom);
    }

    #[test]
    #[serial]
    fn paths_respects_rz_config_env_var() {
        let tmp = tempdir().unwrap();
        let custom = tmp.path().join("custom.toml");

        let _guard = EnvVarGuard::set("RZ_CONFIG", Some(&custom));
        let p = super::paths().unwrap();
        assert_eq!(p.config, custom);
    }

    #[test]
    #[serial]
    fn paths_falls_back_when_rz_config_unset() {
        let _guard = EnvVarGuard::set("RZ_CONFIG", None);
        let home = super::rz_home().unwrap();
        let p = super::paths().unwrap();
        assert_eq!(p.config, home.join("config.toml"));
    }
}
