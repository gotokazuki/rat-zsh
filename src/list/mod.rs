use crate::git::{
    UpdateStatus, attached_update_status_cached, fetch_repos_parallel, is_dirty_repo_root,
};
use crate::paths::paths;
use crate::settings::{Plugin, load_config};
use anyhow::Result;
use colored::Colorize;
use order::{PluginEntry, resolve_order};
use rayon::prelude::*;
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

mod fs_scan;
mod order;

#[derive(Clone, Debug, PartialEq, Eq)]
struct Meta {
    source: String,
    ty: String,
    name: Option<String>,
    fpath_dirs: Vec<String>,
    rev: Option<String>,
}

/// Lookup table for plugin metadata that supports multiple plugins from the same repository.
///
/// Primary key is the plugin's effective link name (`Plugin.name` or repo slug).
/// Falls back to `slug` only when a single plugin in config uses that repo slug.
struct MetaLookup {
    by_link_name: HashMap<String, Meta>,
    by_unique_slug: HashMap<String, Option<Meta>>,
}

impl MetaLookup {
    fn from_plugins(plugins: &[Plugin]) -> Self {
        let mut by_link_name = HashMap::new();
        let mut by_unique_slug: HashMap<String, Option<Meta>> = HashMap::new();

        for pl in plugins {
            let slug = pl.repo.replace('/', "__");
            let link_name = pl.name.clone().unwrap_or_else(|| slug.clone());
            let meta = Meta {
                source: pl.source.clone(),
                ty: pl.r#type.as_deref().unwrap_or("source").to_string(),
                name: pl.name.clone(),
                fpath_dirs: pl.fpath_dirs.clone(),
                rev: pl.rev.clone(),
            };

            by_link_name.insert(link_name, meta.clone());
            by_unique_slug
                .entry(slug)
                .and_modify(|slot| *slot = None)
                .or_insert(Some(meta));
        }

        Self {
            by_link_name,
            by_unique_slug,
        }
    }

    fn get(&self, entry: &PluginEntry) -> Option<&Meta> {
        if let Some(m) = self.by_link_name.get(&entry.link_name) {
            return Some(m);
        }
        self.by_unique_slug
            .get(&entry.slug)
            .and_then(|opt| opt.as_ref())
    }
}

#[derive(Debug, Clone)]
struct GitRev {
    head_short: String,
    head_ref: Option<String>,
}

#[derive(Debug, Clone)]
pub enum RevKind {
    Branch { name: String },
    Tag { name: String },
    Detached,
}

#[derive(Debug, Clone, Default)]
pub struct RevParts {
    pub role_label: &'static str,
    pub kind: Option<RevKind>,
    pub commit_short: Option<String>,
    pub fpath_dirs: Vec<String>,
}

fn resolve_git_dir(repo_root: &Path) -> Option<PathBuf> {
    let dotgit = repo_root.join(".git");
    if dotgit.is_dir() {
        return Some(dotgit);
    }
    if dotgit.is_file()
        && let Ok(s) = fs::read_to_string(&dotgit)
        && let Some(rest) = s.strip_prefix("gitdir:")
    {
        let raw = rest.trim();
        let p = Path::new(raw);
        let abs = if p.is_absolute() {
            p.to_path_buf()
        } else {
            repo_root.join(p)
        };
        return Some(abs);
    }
    None
}

fn read_to_string_lossy(p: &Path) -> Option<String> {
    fs::read_to_string(p).ok().map(|mut s| {
        if let Some(pos) = s.find('\n') {
            s.truncate(pos);
        }
        s.trim().to_string()
    })
}

fn resolve_ref_sha(git_dir: &Path, refname: &str) -> Option<String> {
    let ref_path = git_dir.join(refname);
    if let Some(s) = read_to_string_lossy(&ref_path)
        && s.len() >= 40
    {
        return Some(s);
    }
    let packed = git_dir.join("packed-refs");
    if let Ok(content) = fs::read_to_string(packed) {
        for line in content.lines() {
            if line.starts_with('#') || line.is_empty() {
                continue;
            }
            if let Some((sha, name)) = line.split_once(' ')
                && name.trim() == refname
                && sha.len() >= 40
            {
                return Some(sha.trim().to_string());
            }
        }
    }
    None
}

fn short7(sha: &str) -> String {
    sha.chars().take(7).collect()
}

fn git_rev_for_repo(repo_root: &Path) -> Option<GitRev> {
    let git_dir = resolve_git_dir(repo_root)?;
    let head = read_to_string_lossy(&git_dir.join("HEAD"))?;

    if let Some(refname) = head.strip_prefix("ref: ").map(|s| s.to_string())
        && let Some(sha) = resolve_ref_sha(&git_dir, &refname)
    {
        return Some(GitRev {
            head_short: short7(&sha),
            head_ref: Some(refname),
        });
    }

    if head.len() >= 7 {
        let sha = head;
        return Some(GitRev {
            head_short: short7(&sha),
            head_ref: None,
        });
    }

    None
}

fn is_hex_sha(s: &str) -> bool {
    let s = s.trim();
    (7..=40).contains(&s.len()) && s.chars().all(|c| c.is_ascii_hexdigit())
}

fn rev_parts_for_repo(role: &'static str, cfg_rev: Option<&String>, repo_root: &Path) -> RevParts {
    if let Some(info) = git_rev_for_repo(repo_root) {
        if let Some(r) = cfg_rev {
            if is_hex_sha(r) {
                return RevParts {
                    role_label: role,
                    kind: Some(RevKind::Detached),
                    commit_short: Some(short7(r)),
                    ..Default::default()
                };
            }
            return RevParts {
                role_label: role,
                kind: Some(RevKind::Branch { name: r.clone() }),
                commit_short: Some(info.head_short),
                ..Default::default()
            };
        }
        if let Some(rf) = info.head_ref {
            if let Some(name) = rf.strip_prefix("refs/heads/") {
                return RevParts {
                    role_label: role,
                    kind: Some(RevKind::Branch {
                        name: name.to_string(),
                    }),
                    commit_short: Some(info.head_short),
                    ..Default::default()
                };
            }
            if let Some(name) = rf.strip_prefix("refs/tags/") {
                return RevParts {
                    role_label: role,
                    kind: Some(RevKind::Tag {
                        name: name.to_string(),
                    }),
                    commit_short: Some(info.head_short),
                    ..Default::default()
                };
            }
            return RevParts {
                role_label: role,
                kind: Some(RevKind::Detached),
                commit_short: Some(info.head_short),
                ..Default::default()
            };
        }
        return RevParts {
            role_label: role,
            kind: Some(RevKind::Detached),
            commit_short: Some(info.head_short),
            ..Default::default()
        };
    }

    RevParts {
        role_label: role,
        kind: cfg_rev.cloned().map(|r| RevKind::Branch { name: r }),
        commit_short: None,
        ..Default::default()
    }
}

fn fmt_kind(kind: &Option<RevKind>) -> String {
    match kind {
        Some(RevKind::Branch { name }) => format!("@{}", name).green().to_string(),
        Some(RevKind::Tag { name }) => format!("@{}", name).yellow().to_string(),
        Some(RevKind::Detached) => "@detached".red().to_string(),
        None => "".to_string(),
    }
}

fn fmt_commit(commit_short: &Option<String>) -> String {
    commit_short
        .as_ref()
        .map(|s| format!("({})", s).bright_black().to_string())
        .unwrap_or_default()
}

fn fmt_role(role: &str) -> String {
    format!("[{}]", role).bright_black().to_string()
}

/// Print plugins in their effective load order, split by **source** and **fpath** roles.
///
/// This command merges information from:
/// - The on-disk `plugins/` directory (actual load order and presence)
/// - `config.toml` (metadata: `name`, `source`, `type`)
///
/// ### Output format
/// The output is split into two sections:
///
/// 1. **`Source order`**
///    - Shows plugins whose `type` is **not** `fpath`.
///    - Order is computed from the `plugins/` directory:
///      - “Normal” plugins sorted alphabetically by display name
///      - “Tail” plugins (e.g. `zsh-autosuggestions`, `zsh-syntax-highlighting`) appended last in a fixed order
///    - Each line includes the display name (or configured `name`), the `source` (e.g. `github`), and the literal tag `[source]`.
///
/// 2. **`fpath`**
///    - Shows plugins whose `type` **is** `fpath`.
///    - For each plugin, candidate completion directories under its repository are discovered
///      (ignoring dot-directories like `.git`, `.github`, etc. and obvious non-completion folders).
///    - If one directory is found, it is shown after `fpath:` as an absolute path.
///      If multiple are found, they are shown as `{dir1, dir2, ...}` to indicate search order.
///      If none are found, only `[fpath]` is printed without a path.
///
/// ### Example
/// ```text
/// Source order
/// - olets/zsh-abbr (github) [source]
/// - zsh-users/zsh-history-substring-search (github) [source]
/// - zsh-users/zsh-autosuggestions (github) [source]
/// - zsh-users/zsh-syntax-highlighting (github) [source]
///
/// fpath
/// - zsh-users/zsh-completions (github) [fpath: /home/user/.rz/plugins/zsh-users__zsh-completions/src]
/// ```
///
/// Notes:
/// - Entries lacking config metadata are still listed but without extra fields.
/// - “Tail” membership is determined by a fixed list and ensures those plugins load last.
///
/// # Errors
/// Returns an error if configuration loading fails or if plugin directory scanning fails.
enum SourceRow {
    Managed {
        shown: String,
        source: String,
        repo_root: PathBuf,
        parts: RevParts,
    },
    Unmanaged {
        display: String,
    },
}

struct FpathRow {
    shown: String,
    source: String,
    dir_part: String,
    repo_root: PathBuf,
    parts: RevParts,
}

fn compute_git_status_suffix(
    repo_root: &Path,
    kind: Option<&RevKind>,
    fetch_results: &HashMap<PathBuf, bool>,
) -> String {
    match kind {
        Some(RevKind::Branch { name }) => {
            let fetch_ok = fetch_results.get(repo_root).copied().unwrap_or(false);
            let st = attached_update_status_cached(repo_root, name, fetch_ok);
            fmt_update_suffix_from_status(&st)
        }
        Some(RevKind::Detached) | Some(RevKind::Tag { .. }) => {
            if is_dirty_repo_root(repo_root) {
                format!(" {}", "*".red().bold())
            } else {
                String::new()
            }
        }
        _ => String::new(),
    }
}

pub fn cmd_list(check_update: bool) -> Result<()> {
    let cfg = load_config()?;
    let meta = MetaLookup::from_plugins(&cfg.plugins);

    let p = paths()?;
    let ordered: Vec<PluginEntry> = resolve_order()?;

    let mut source_rows: Vec<SourceRow> = Vec::new();
    let mut fpath_rows: Vec<FpathRow> = Vec::new();
    let mut branch_repos: Vec<PathBuf> = Vec::new();

    for e in &ordered {
        if let Some(m) = meta.get(e).cloned() {
            if m.ty == "fpath" {
                continue;
            }
            let shown = m.name.unwrap_or_else(|| e.display.clone());
            let repo_root = p.repos.join(&e.slug);
            let parts = rev_parts_for_repo("source", m.rev.as_ref(), &repo_root);
            if check_update && matches!(parts.kind, Some(RevKind::Branch { .. })) {
                branch_repos.push(repo_root.clone());
            }
            source_rows.push(SourceRow::Managed {
                shown,
                source: m.source,
                repo_root,
                parts,
            });
        } else {
            source_rows.push(SourceRow::Unmanaged {
                display: e.display.clone(),
            });
        }
    }

    for e in &ordered {
        if e.slug.is_empty() {
            continue;
        }
        if let Some(m) = meta.get(e).cloned() {
            if m.ty != "fpath" {
                continue;
            }
            let shown = m.name.unwrap_or_else(|| e.display.clone());
            let dirs = fs_scan::fpath_dirs_from_config(&p.plugins, &e.slug, &m.fpath_dirs)?;
            let dir_suffix = fs_scan::format_fpath_dirs(&dirs);
            let dir_part = if dir_suffix.is_empty() {
                String::new()
            } else {
                format!("{} ", format!("[fpath: {}]", dir_suffix).bright_black())
            };

            let repo_root = p.repos.join(&e.slug);
            let mut parts = rev_parts_for_repo("fpath", m.rev.as_ref(), &repo_root);
            parts.fpath_dirs = dirs;
            if check_update && matches!(parts.kind, Some(RevKind::Branch { .. })) {
                branch_repos.push(repo_root.clone());
            }
            fpath_rows.push(FpathRow {
                shown,
                source: m.source,
                dir_part,
                repo_root,
                parts,
            });
        }
    }

    // Perform deduplicated parallel Git fetches across all source & fpath repos
    let fetch_results = if check_update {
        fetch_repos_parallel(&branch_repos)
    } else {
        HashMap::new()
    };

    // Compute git status suffixes in parallel while preserving original row order
    let source_statuses: Vec<String> = if check_update {
        source_rows
            .par_iter()
            .map(|row| match row {
                SourceRow::Managed {
                    repo_root, parts, ..
                } => compute_git_status_suffix(repo_root, parts.kind.as_ref(), &fetch_results),
                SourceRow::Unmanaged { .. } => String::new(),
            })
            .collect()
    } else {
        vec![String::new(); source_rows.len()]
    };

    let fpath_statuses: Vec<String> = if check_update {
        fpath_rows
            .par_iter()
            .map(|row| {
                compute_git_status_suffix(&row.repo_root, row.parts.kind.as_ref(), &fetch_results)
            })
            .collect()
    } else {
        vec![String::new(); fpath_rows.len()]
    };

    println!("{}", "Source order".bold());
    for (row, git_status) in source_rows.iter().zip(source_statuses.iter()) {
        match row {
            SourceRow::Managed {
                shown,
                source,
                parts,
                ..
            } => {
                let kind = fmt_kind(&parts.kind);
                let commit = fmt_commit(&parts.commit_short);
                let role = fmt_role(parts.role_label);

                println!(
                    "{} {} ({}) {}{}{}{}",
                    "-".dimmed(),
                    shown.bold().white(),
                    source.cyan(),
                    role,
                    if kind.is_empty() {
                        "".to_string()
                    } else {
                        format!(" {}", kind)
                    },
                    if commit.is_empty() {
                        "".to_string()
                    } else {
                        format!(" {}", commit)
                    },
                    git_status,
                );
            }
            SourceRow::Unmanaged { display } => {
                println!("- {}", display);
            }
        }
    }

    println!("\n{}", "fpath".bold());
    for (row, git_status) in fpath_rows.iter().zip(fpath_statuses.iter()) {
        let kind = fmt_kind(&row.parts.kind);
        let commit = fmt_commit(&row.parts.commit_short);

        println!(
            "{} {} ({}) {}{}{}{}",
            "-".dimmed(),
            row.shown.bold().white(),
            row.source.cyan(),
            row.dir_part,
            if kind.is_empty() {
                "".to_string()
            } else {
                kind.to_string()
            },
            if commit.is_empty() {
                "".to_string()
            } else {
                format!(" {}", commit)
            },
            git_status,
        );
    }

    Ok(())
}

fn fmt_update_suffix_from_status(st: &UpdateStatus) -> String {
    if st.unknown {
        let mut parts: Vec<String> = vec![];
        if st.dirty {
            parts.push("*".red().bold().to_string());
        }
        parts.push("?".red().bold().to_string());
        return format!(" {}", parts.join(" "));
    }

    let plus = if st.behind == 0 {
        "↓".blue().to_string()
    } else {
        format!("↓{}", st.behind).blue().to_string()
    };

    let slash = "/".white().to_string();

    let minus = if st.ahead == 0 {
        "↑".red().bold().to_string()
    } else {
        format!("↑{}", st.ahead).red().bold().to_string()
    };

    let mut parts: Vec<String> = vec![format!("{}{}{}", plus, slash, minus)];

    if st.dirty {
        parts.push("*".red().bold().to_string());
    }

    format!(" {}", parts.join(" "))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_plugin(
        repo: &str,
        name: Option<&str>,
        ty: Option<&str>,
        fpath_dirs: Vec<&str>,
    ) -> Plugin {
        Plugin {
            source: "github".into(),
            repo: repo.into(),
            rev: None,
            file: None,
            r#type: ty.map(str::to_string),
            name: name.map(str::to_string),
            fpath_dirs: fpath_dirs.into_iter().map(str::to_string).collect(),
            requires: Vec::new(),
        }
    }

    #[test]
    fn meta_lookup_distinguishes_multiple_plugins_from_same_repo() {
        let plugins = vec![
            make_plugin("ohmyzsh/ohmyzsh", Some("clipboard"), Some("source"), vec![]),
            make_plugin("ohmyzsh/ohmyzsh", Some("copypath"), Some("source"), vec![]),
            make_plugin(
                "ohmyzsh/ohmyzsh",
                Some("omz-comps"),
                Some("fpath"),
                vec!["completions"],
            ),
        ];

        let lookup = MetaLookup::from_plugins(&plugins);

        let e_clip = PluginEntry {
            link_name: "clipboard".into(),
            slug: "ohmyzsh__ohmyzsh".into(),
            display: "ohmyzsh/ohmyzsh".into(),
        };
        let e_copy = PluginEntry {
            link_name: "copypath".into(),
            slug: "ohmyzsh__ohmyzsh".into(),
            display: "ohmyzsh/ohmyzsh".into(),
        };
        let e_comp = PluginEntry {
            link_name: "omz-comps".into(),
            slug: "ohmyzsh__ohmyzsh".into(),
            display: "ohmyzsh/ohmyzsh".into(),
        };
        let e_unknown = PluginEntry {
            link_name: "manual-link".into(),
            slug: "ohmyzsh__ohmyzsh".into(),
            display: "ohmyzsh/ohmyzsh".into(),
        };

        let m_clip = lookup.get(&e_clip).expect("clipboard meta");
        assert_eq!(m_clip.name.as_deref(), Some("clipboard"));
        assert_eq!(m_clip.ty, "source");

        let m_copy = lookup.get(&e_copy).expect("copypath meta");
        assert_eq!(m_copy.name.as_deref(), Some("copypath"));
        assert_eq!(m_copy.ty, "source");

        let m_comp = lookup.get(&e_comp).expect("omz-comps meta");
        assert_eq!(m_comp.name.as_deref(), Some("omz-comps"));
        assert_eq!(m_comp.ty, "fpath");
        assert_eq!(m_comp.fpath_dirs, vec!["completions"]);

        // Ambiguous slug without matching link_name must not misattribute another plugin's metadata
        assert!(lookup.get(&e_unknown).is_none());
    }

    #[test]
    fn meta_lookup_falls_back_to_unique_slug_when_single_plugin_uses_repo() {
        let plugins = vec![make_plugin(
            "zsh-users/zsh-autosuggestions",
            None,
            None,
            vec![],
        )];
        let lookup = MetaLookup::from_plugins(&plugins);

        let entry = PluginEntry {
            link_name: "custom-manual-link".into(),
            slug: "zsh-users__zsh-autosuggestions".into(),
            display: "zsh-users/zsh-autosuggestions".into(),
        };
        let meta = lookup.get(&entry).expect("unique slug fallback");
        assert_eq!(meta.ty, "source");
    }
}
