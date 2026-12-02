use anyhow::Result;
use std::io::{self, Write};
use std::path::Path;

use crate::paths::paths;
use crate::settings::{Config, is_safe_relative_path, load_config};

/// Quote a path safely as a Zsh single-quoted string.
///
/// Single quotes prevent variable expansion (`$...`), command substitution
/// (`` `...` ``, `$(...)`), globbing, and backslash interpretation.
/// Embedded single quotes are escaped as `'\''`, which works regardless of
/// the `RC_QUOTES` option.
fn zsh_quote_path(p: &str) -> String {
    format!("'{}'", p.replace('\'', "'\\''"))
}

fn build_fpath_snippet(fpath_dirs: &[String]) -> String {
    if fpath_dirs.is_empty() {
        // No fpath entries — emit only a comment (harmless)
        String::from("  # no fpath entries from config.toml\n")
    } else {
        let quoted: Vec<String> = fpath_dirs.iter().map(|s| zsh_quote_path(s)).collect();
        format!(
            "  # fpath entries from config.toml\n  fpath=({} $fpath)\n",
            quoted.join(" ")
        )
    }
}

/// Resolve configured `fpath_dirs` safely within a plugin repository root.
///
/// Absolute paths, `..` traversal, and symlinks resolving outside `root` are ignored.
fn resolve_plugin_fpath_dirs(root: &Path, configured: &[String]) -> Vec<String> {
    if !root.is_dir() {
        return Vec::new();
    }
    let Ok(canon_root) = std::fs::canonicalize(root) else {
        return Vec::new();
    };

    let mut out = Vec::new();
    for d in configured {
        if !is_safe_relative_path(d, true) {
            continue;
        }
        let cand = root.join(d);
        if cand.is_dir()
            && let Ok(canon) = std::fs::canonicalize(&cand)
            && canon.starts_with(&canon_root)
        {
            out.push(canon.to_string_lossy().into_owned());
        }
    }
    out
}

fn render_init_script(cfg: &Config, repos_dir: &Path) -> String {
    // Collect absolute fpath dirs from config-driven plugins (type = "fpath")
    let mut fpath_dirs: Vec<String> = Vec::new();

    for pl in &cfg.plugins {
        let ty = pl.r#type.as_deref().unwrap_or("source");
        if ty != "fpath" {
            continue;
        }
        // slug = owner/repo -> owner__repo
        let slug = pl.repo.replace('/', "__");
        let root = repos_dir.join(&slug);
        fpath_dirs.extend(resolve_plugin_fpath_dirs(&root, &pl.fpath_dirs));
    }

    // Sort + dedup to stabilize output
    fpath_dirs.sort();
    fpath_dirs.dedup();

    // Build Zsh snippet that prepends fpath entries (if any)
    let fpath_snippet = build_fpath_snippet(&fpath_dirs);

    // Render final init.zsh (template with {fpath_snippet} placeholder)
    INIT_ZSH_TEMPLATE.replace("{fpath_snippet}", &fpath_snippet)
}

pub fn cmd_init() -> Result<()> {
    let cfg = load_config()?;
    let p = paths()?; // has .repos, .plugins, .bin, etc.
    let script = render_init_script(&cfg, &p.repos);
    io::stdout().write_all(script.as_bytes())?;
    Ok(())
}

/// Static init.zsh template.
/// NOTE:
/// - {fpath_snippet} will be replaced at runtime with computed fpath lines.
/// - Avoid `local` in this script (it is eval'ed into user's interactive shell).
const INIT_ZSH_TEMPLATE: &str = r#"# rat-zsh init
if [[ -z "${_RZ_INIT:-}" ]]; then
  typeset -g _RZ_INIT=1
  typeset -g RZ_HOME="${XDG_CONFIG_HOME:-$HOME}/.rz"
  typeset -g RZ_BIN="$RZ_HOME/bin"
  typeset -g RZ_PLUGINS="$RZ_HOME/plugins"

  # Prepend rz bin to PATH
  export PATH="$RZ_BIN:$PATH"

{fpath_snippet}
  # Initialize completion system (must be after fpath is set)
  autoload -Uz compinit
  if [[ -z "${_RZ_COMPINIT_DONE:-}" ]]; then
    typeset -g _RZ_COMPINIT_DONE=1
    compinit -u
  fi

  # update check (non-blocking, cached 24h)
  if [[ -z "${RZ_NO_UPDATE_CHECK:-}" ]]; then
    {
      typeset cache="$RZ_HOME/.last_version_check"
      typeset now last
      now="$(date +%s 2>/dev/null)"
      if [[ -f "$cache" ]]; then
        last="$(<"$cache")"
      else
        last=0
      fi
      # Only check once per 24 hours
      if (( ${now:-0} - ${last:-0} >= 86400 )); then
        print -r -- "${now:-0}" >| "$cache"
        typeset current latest api
        current="$("$RZ_BIN/rz" --version 2>/dev/null | awk '{print $2}')"
        api="https://api.github.com/repos/gotokazuki/rat-zsh/releases/latest"
        latest="$(curl -fsSL --connect-timeout 3 --max-time 5 "$api" 2>/dev/null | grep -oE '"tag_name": *"[^"]+"' | sed -E 's/.*"([^"]+)".*/\1/')"

        # Normalize
        current_n="${current#v}"
        latest_n="${latest#v}"

        if [[ -n "$latest_n" && -n "$current_n" && "$latest_n" != "$current_n" ]]; then
          print -P "%F{yellow}rat-zsh update available%f %F{blue}(v$current_n → v$latest_n)%f"
          print -P "  Run %F{green}rz upgrade%f to update."
        fi
      fi
    } &!
  fi

  # Source-order management (tail plugins last)
  typeset -a _rz_tail_slugs=(
    zsh-users__zsh-autosuggestions
    zsh-users__zsh-syntax-highlighting
  )

  typeset -a _rz_normal _rz_tail
  _rz_normal=()
  _rz_tail=()

  # Classify plugin entries under $RZ_PLUGINS
  typeset p target slug s
  for p in "$RZ_PLUGINS"/*(N@-); do
    target="${p:A}"
    slug=""
    if [[ $target == */repos/* ]]; then
      slug="${${target##*/repos/}%%/*}"
    fi
    typeset -i is_tail=0
    for s in $_rz_tail_slugs; do
      if [[ $slug == $s ]]; then is_tail=1; break; fi
    done
    if (( is_tail )); then _rz_tail+=("$p"); else _rz_normal+=("$p"); fi
  done

  # Source normal plugins
  for p in $_rz_normal; do
    if [[ -L "$p" && -f "$p" ]]; then source "$p"; continue; fi
    case "$p" in
      *.zsh|*.plugin.zsh|*.zsh-theme) source "$p" ;;
    esac
  done

  # Source tail plugins in fixed order
  typeset q
  for s in $_rz_tail_slugs; do
    for q in $_rz_tail; do
      target="${q:A}"
      slug=""
      [[ $target == */repos/* ]] && slug="${${target##*/repos/}%%/*}"
      if [[ $slug == $s ]]; then
        if [[ -L "$q" && -f "$q" ]]; then source "$q"; continue; fi
        case "$q" in
          *.zsh|*.plugin.zsh|*.zsh-theme) source "$q" ;;
        esac
      fi
    done
  done
fi
"#;

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::tempdir;

    #[test]
    fn zsh_quote_path_uses_single_quotes_and_escapes_embedded_quotes() {
        assert_eq!(zsh_quote_path("/Users/foo/bar"), "'/Users/foo/bar'");
        assert_eq!(
            zsh_quote_path("/Users/o'reilly/zsh"),
            "'/Users/o'\\''reilly/zsh'"
        );
        assert_eq!(
            zsh_quote_path("/tmp/$(touch /tmp/pwn)/$HOME/`id`/a\"b\\c"),
            "'/tmp/$(touch /tmp/pwn)/$HOME/`id`/a\"b\\c'"
        );
    }

    #[test]
    fn build_fpath_snippet_formats_empty_and_non_empty_entries() {
        assert!(build_fpath_snippet(&[]).contains("no fpath entries"));

        let snippet = build_fpath_snippet(&["/a/b".to_string(), "/c/d'e/$HOME".to_string()]);
        assert!(snippet.contains("fpath=('/a/b' '/c/d'\\''e/$HOME' $fpath)"));
    }

    #[test]
    fn resolve_plugin_fpath_dirs_allows_safe_relative_and_blocks_escape() {
        let tmp = tempdir().unwrap();
        let root = tmp.path().join("repo");
        let outside = tmp.path().join("outside");
        let src = root.join("src");
        fs::create_dir_all(&src).unwrap();
        fs::create_dir_all(&outside).unwrap();

        #[cfg(unix)]
        std::os::unix::fs::symlink(&outside, root.join("escape")).unwrap();

        let configured = vec![
            "src".to_string(),
            outside.to_string_lossy().into_owned(),
            "../outside".to_string(),
            "escape".to_string(),
            "missing".to_string(),
        ];

        let got = resolve_plugin_fpath_dirs(&root, &configured);
        let expected = fs::canonicalize(&src)
            .unwrap()
            .to_string_lossy()
            .into_owned();
        assert_eq!(got, vec![expected]);
    }

    #[test]
    fn init_template_sets_curl_timeouts_for_update_check() {
        assert!(INIT_ZSH_TEMPLATE.contains("curl -fsSL --connect-timeout 3 --max-time 5"));
    }

    #[test]
    fn resolve_plugin_fpath_dirs_returns_empty_when_root_missing() {
        let tmp = tempdir().unwrap();
        let missing = tmp.path().join("does-not-exist");
        assert!(resolve_plugin_fpath_dirs(&missing, &["src".to_string()]).is_empty());
    }

    #[test]
    fn render_init_script_handles_empty_config_and_contains_core_sections() {
        let tmp = tempdir().unwrap();
        let cfg = Config {
            plugins: Vec::new(),
        };
        let script = render_init_script(&cfg, tmp.path());
        assert!(script.contains("# no fpath entries from config.toml"));
        assert!(script.contains("_RZ_INIT"));
        assert!(script.contains("compinit"));
        assert!(script.contains("_rz_tail_slugs"));
    }

    #[test]
    fn render_init_script_collects_sorts_and_dedups_fpath_dirs() {
        use crate::settings::Plugin;

        let tmp = tempdir().unwrap();
        let repos = tmp.path();

        let dir_b = repos.join("owner__b").join("z-comp");
        let dir_a = repos.join("owner__a").join("a-comp");
        let dir_src = repos.join("owner__src").join("src");
        fs::create_dir_all(&dir_b).unwrap();
        fs::create_dir_all(&dir_a).unwrap();
        fs::create_dir_all(&dir_src).unwrap();

        let cfg = Config {
            plugins: vec![
                Plugin {
                    source: "github".into(),
                    repo: "owner/b".into(),
                    rev: None,
                    file: None,
                    r#type: Some("fpath".into()),
                    name: None,
                    fpath_dirs: vec!["z-comp".into(), "z-comp".into()],
                    requires: Vec::new(),
                },
                Plugin {
                    source: "github".into(),
                    repo: "owner/a".into(),
                    rev: None,
                    file: None,
                    r#type: Some("fpath".into()),
                    name: None,
                    fpath_dirs: vec!["a-comp".into()],
                    requires: Vec::new(),
                },
                Plugin {
                    source: "github".into(),
                    repo: "owner/src".into(),
                    rev: None,
                    file: None,
                    r#type: Some("source".into()),
                    name: None,
                    fpath_dirs: vec!["src".into()],
                    requires: Vec::new(),
                },
                Plugin {
                    source: "github".into(),
                    repo: "owner/not-cloned".into(),
                    rev: None,
                    file: None,
                    r#type: Some("fpath".into()),
                    name: None,
                    fpath_dirs: vec!["src".into()],
                    requires: Vec::new(),
                },
            ],
        };

        let script = render_init_script(&cfg, repos);
        let canon_a = fs::canonicalize(&dir_a).unwrap();
        let canon_b = fs::canonicalize(&dir_b).unwrap();
        let expected_line = format!(
            "  fpath=('{}' '{}' $fpath)\n",
            canon_a.display(),
            canon_b.display()
        );
        assert!(
            script.contains(&expected_line),
            "expected fpath line not found:\n{script}"
        );
        assert!(!script.contains("owner__src"));
    }
}
