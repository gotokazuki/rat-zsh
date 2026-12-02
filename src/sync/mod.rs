mod cleanup;
mod jobs;
mod resolve;

use crate::git::{SyncOutcome, ensure_repo};
use crate::paths::paths;
use crate::progress::{err_style, ok_style, spinner_style, warn_style};
use crate::settings::load_config;
use crate::sync::cleanup::{cleanup_stale_plugins, cleanup_stale_repos};

use anyhow::{Context, Result};
use indicatif::{MultiProgress, ProgressBar, ProgressDrawTarget};
use jobs::SyncJob;
use rayon::prelude::*;
use resolve::{resolve_source_file, symlink};
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

#[derive(Clone, Debug, PartialEq, Eq)]
struct RepoSyncTask {
    url: String,
    repo_dir: PathBuf,
    rev: Option<String>,
}

/// Group synchronization jobs by repository directory while preserving first-seen order.
///
/// Deduplicating by `repo_dir` prevents concurrent Git operations on the same
/// repository when multiple plugins reference the same repo (e.g. `ohmyzsh/ohmyzsh`).
fn group_jobs_by_repo(jobs: &[SyncJob]) -> Vec<(RepoSyncTask, Vec<usize>)> {
    let mut index_by_dir: HashMap<PathBuf, usize> = HashMap::new();
    let mut groups: Vec<(RepoSyncTask, Vec<usize>)> = Vec::new();

    for (idx, job) in jobs.iter().enumerate() {
        if let Some(&group_idx) = index_by_dir.get(&job.repo_dir) {
            let existing = &groups[group_idx].0;
            if existing.rev != job.rev {
                eprintln!(
                    "\x1b[33mwarning: conflicting `rev` for {}: using {:?} instead of {:?}\x1b[0m",
                    job.repo_dir.display(),
                    existing.rev,
                    job.rev
                );
            }
            groups[group_idx].1.push(idx);
        } else {
            let group_idx = groups.len();
            index_by_dir.insert(job.repo_dir.clone(), group_idx);
            groups.push((
                RepoSyncTask {
                    url: job.url.clone(),
                    repo_dir: job.repo_dir.clone(),
                    rev: job.rev.clone(),
                },
                vec![idx],
            ));
        }
    }

    groups
}

/// Replace an existing file, directory, or symlink (including dangling symlinks)
/// at `dst` with a new symbolic link pointing to `src`.
fn replace_symlink(src: &Path, dst: &Path) -> Result<()> {
    if let Ok(md) = fs::symlink_metadata(dst) {
        if md.file_type().is_dir() {
            fs::remove_dir_all(dst)?;
        } else {
            fs::remove_file(dst)?;
        }
    }
    symlink(src, dst)
}

fn link_plugin(job: &SyncJob) -> Result<()> {
    if job.kind_fpath {
        replace_symlink(&job.repo_dir, &job.link_path)?;
    } else {
        let src = resolve_source_file(&job.repo_dir, job.file_hint.as_deref())
            .with_context(|| format!("no source file found in {}", job.repo_dir.display()))?;
        replace_symlink(&src, &job.link_path)?;
    }
    Ok(())
}

/// Synchronize plugins defined in `config.toml`.
///
/// High-level flow:
/// 1. Ensure directory layout under `~/.rz` (`bin/`, `plugins/`, `repos/`).
/// 2. Load configuration and build a list of jobs to run (see [`jobs::build_jobs`]).
/// 3. Deduplicate repositories and run clone/fetch/checkout in parallel per unique repo.
/// 4. Create symlinks for each plugin entry associated with each synchronized repo:
///    - For `source`-type plugins: resolve the source file inside the repo (or use `file` hint) and symlink it.
///    - For `fpath`-type plugins: symlink the **directory** so it is appended to `fpath`.
/// 5. Clean up stale plugin links and repositories that are no longer referenced (see [`cleanup`]).
///
/// Progress reporting uses `indicatif::MultiProgress`; each job gets its own spinner.
/// Errors in individual jobs are captured and shown on the job’s line; processing continues for the rest.
pub fn cmd_sync() -> Result<()> {
    let p = paths()?;
    fs::create_dir_all(&p.bin)?;
    fs::create_dir_all(&p.plugins)?;
    fs::create_dir_all(&p.repos)?;

    let cfg = load_config()?;
    if cfg.plugins.is_empty() {
        eprintln!("no plugins in {}", p.config.display());
        return Ok(());
    }

    let (jobs, expect_plugin_names, expect_repo_slugs) = jobs::build_jobs(&cfg, &p);
    let repo_groups = group_jobs_by_repo(&jobs);

    let mp = MultiProgress::new();
    mp.set_draw_target(ProgressDrawTarget::stderr_with_hz(10));

    let run_style = spinner_style();
    let done_style = ok_style();
    let warn_style = warn_style();
    let fail_style = err_style();

    let mut bars: Vec<ProgressBar> = Vec::with_capacity(jobs.len());
    for j in &jobs {
        let pb = mp.add(ProgressBar::new_spinner());
        pb.set_style(run_style.clone());
        pb.set_message(format!("syncing {}", j.display));
        pb.enable_steady_tick(Duration::from_millis(200));
        bars.push(pb);
    }

    // Phase 1: Deduplicated parallel repository sync
    let repo_results: Vec<Result<SyncOutcome>> = repo_groups
        .par_iter()
        .map(|(task, _)| ensure_repo(&task.url, &task.repo_dir, task.rev.as_deref()))
        .collect();

    // Phase 2: Symlink creation for each plugin job
    for ((_, job_indices), repo_res) in repo_groups.iter().zip(repo_results.iter()) {
        for &idx in job_indices {
            let job = &jobs[idx];
            let pb = &bars[idx];
            match repo_res {
                Err(e) => {
                    pb.set_style(fail_style.clone());
                    pb.finish_with_message(format!("syncing {} (error: {})", job.display, e));
                }
                Ok(outcome) => match (outcome, link_plugin(job)) {
                    (SyncOutcome::Updated, Ok(())) => {
                        pb.set_style(done_style.clone());
                        pb.finish_with_message(format!("synced {}", job.display));
                    }
                    (SyncOutcome::SkippedDirty, Ok(())) => {
                        pb.set_style(warn_style.clone());
                        pb.finish_with_message(format!(
                            "skipped update for {} (uncommitted changes)",
                            job.display
                        ));
                    }
                    (_, Err(e)) => {
                        pb.set_style(fail_style.clone());
                        pb.finish_with_message(format!("syncing {} (error: {})", job.display, e));
                    }
                },
            }
        }
    }

    cleanup_stale_plugins(&mp, &p.plugins, &expect_plugin_names)?;
    cleanup_stale_repos(&mp, &p.repos, &expect_repo_slugs, &p.plugins)?;

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    fn make_job(display: &str, repo_dir: PathBuf, link_path: PathBuf) -> SyncJob {
        SyncJob {
            display: display.to_string(),
            url: "https://github.com/ohmyzsh/ohmyzsh.git".to_string(),
            repo_dir,
            link_path,
            kind_fpath: false,
            file_hint: Some("plugin.zsh".to_string()),
            rev: None,
        }
    }

    #[test]
    fn group_jobs_by_repo_deduplicates_shared_repos_preserving_order() {
        let tmp = tempdir().unwrap();
        let repo_a = tmp.path().join("repos/ohmyzsh__ohmyzsh");
        let repo_b = tmp.path().join("repos/zsh-users__zsh-autosuggestions");

        let jobs = vec![
            make_job(
                "clipboard",
                repo_a.clone(),
                tmp.path().join("plugins/clipboard"),
            ),
            make_job(
                "autosuggestions",
                repo_b.clone(),
                tmp.path().join("plugins/auto"),
            ),
            make_job(
                "copypath",
                repo_a.clone(),
                tmp.path().join("plugins/copypath"),
            ),
        ];

        let groups = group_jobs_by_repo(&jobs);
        assert_eq!(groups.len(), 2);
        assert_eq!(groups[0].0.repo_dir, repo_a);
        assert_eq!(groups[0].1, vec![0, 2]);
        assert_eq!(groups[1].0.repo_dir, repo_b);
        assert_eq!(groups[1].1, vec![1]);
    }

    #[cfg(unix)]
    #[test]
    fn replace_symlink_replaces_dangling_symlink() {
        let tmp = tempdir().unwrap();
        let old_target = tmp.path().join("old.zsh");
        let new_target = tmp.path().join("new.zsh");
        let link_path = tmp.path().join("my-plugin");

        fs::write(&old_target, "echo old\n").unwrap();
        fs::write(&new_target, "echo new\n").unwrap();

        symlink(&old_target, &link_path).unwrap();
        fs::remove_file(&old_target).unwrap();

        // Confirm link is dangling (`exists()` is false, `symlink_metadata()` is ok)
        assert!(!link_path.exists());
        assert!(fs::symlink_metadata(&link_path).is_ok());

        // Replacing the dangling symlink must succeed without AlreadyExists
        replace_symlink(&new_target, &link_path).unwrap();
        assert_eq!(fs::read_link(&link_path).unwrap(), new_target);
        assert_eq!(fs::read_to_string(&link_path).unwrap(), "echo new\n");
    }
}
