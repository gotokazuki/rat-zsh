use anyhow::{Context, Result, anyhow};
use git2::{
    BranchType, Commit, Cred, FetchOptions, ObjectType, RemoteCallbacks, Repository, StatusOptions,
    SubmoduleUpdateOptions,
    build::{CheckoutBuilder, RepoBuilder},
};
use rayon::prelude::*;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SyncOutcome {
    Updated,
    SkippedDirty,
}

#[derive(Debug, Clone)]
pub struct UpdateStatus {
    pub unknown: bool,
    pub dirty: bool,
    pub ahead: usize,
    pub behind: usize,
}

/// Build a `FetchOptions` with SSH-agent credentials enabled.
///
/// This allows Git operations to authenticate using the user's SSH agent.
/// If no SSH key is found, it falls back to default credentials.
fn fetch_opts_with_creds() -> FetchOptions<'static> {
    let mut cb = RemoteCallbacks::new();
    cb.credentials(|_url, username_from_url, _allowed| {
        Cred::ssh_key_from_agent(username_from_url.unwrap_or("git")).or_else(|_| Cred::default())
    });

    let mut fo = FetchOptions::new();
    fo.remote_callbacks(cb);
    fo
}

/// Initialize and update all submodules for the given repository.
///
/// This ensures that nested submodules (e.g. plugins that depend on other repos)
/// are cloned and checked out at the correct revision.
///
/// # Errors
/// Returns an error if any submodule fails to initialize or update.
fn update_submodules(repo: &Repository) -> Result<()> {
    let mut subs = repo.submodules().unwrap_or_default();
    for sm in subs.iter_mut() {
        sm.init(true)?;
        let mut opt = SubmoduleUpdateOptions::new();
        sm.update(true, Some(&mut opt))?;
    }
    Ok(())
}

/// Safely check out `commit` into the working tree without overwriting uncommitted changes.
fn checkout_commit_safe(repo: &Repository, commit: &Commit) -> Result<()> {
    let mut co = CheckoutBuilder::new();
    co.safe();
    repo.checkout_tree(commit.as_object(), Some(&mut co))?;
    Ok(())
}

/// Update (or create) local branch `branch_name` to point at `target_commit`,
/// optionally ensuring its upstream is set, safely update the worktree, and attach HEAD.
fn sync_local_branch_to_commit(
    repo: &Repository,
    branch_name: &str,
    target_commit: &Commit,
    upstream: Option<&str>,
) -> Result<()> {
    checkout_commit_safe(repo, target_commit)?;

    let ref_name = format!("refs/heads/{}", branch_name);
    match repo.find_branch(branch_name, BranchType::Local) {
        Ok(mut branch) => {
            if branch.get().target() != Some(target_commit.id()) {
                branch
                    .get_mut()
                    .set_target(target_commit.id(), "rat-zsh: sync branch to upstream")?;
            }
            if let Some(up) = upstream
                && branch.upstream().is_err()
            {
                let _ = branch.set_upstream(Some(up));
            }
        }
        Err(_) => {
            let mut branch = repo.branch(branch_name, target_commit, false)?;
            if let Some(up) = upstream {
                branch.set_upstream(Some(up))?;
            }
        }
    }

    repo.set_head(&ref_name)?;
    Ok(())
}

/// Attach to the remote's default branch (`origin/HEAD`), creating or updating
/// a local tracking branch to the fetched remote tip.
///
/// If the working tree has uncommitted changes, this skips the update and
/// returns [`SyncOutcome::SkippedDirty`] instead of discarding local work.
///
/// Fallbacks are tried in order if `origin/HEAD` is missing:
/// `refs/remotes/origin/main` → `refs/remotes/origin/master`.
///
/// # Errors
/// Returns an error if no suitable default branch can be found or checkout fails.
fn attach_default_branch(repo: &Repository) -> Result<SyncOutcome> {
    if is_dirty(repo) {
        return Ok(SyncOutcome::SkippedDirty);
    }

    let target_remote_ref = if let Ok(origin_head) = repo.find_reference("refs/remotes/origin/HEAD")
    {
        origin_head
            .symbolic_target()
            .map(|s| s.to_string())
            .ok_or_else(|| anyhow!("origin/HEAD has no symbolic target"))?
    } else if repo.find_reference("refs/remotes/origin/main").is_ok() {
        "refs/remotes/origin/main".to_string()
    } else if repo.find_reference("refs/remotes/origin/master").is_ok() {
        "refs/remotes/origin/master".to_string()
    } else {
        return Err(anyhow!(
            "could not determine default branch (missing origin/HEAD, origin/main, origin/master)"
        ));
    };

    let branch_name = target_remote_ref
        .strip_prefix("refs/remotes/origin/")
        .ok_or_else(|| anyhow!("unexpected remote ref: {}", target_remote_ref))?;

    let remote_tip = repo.find_reference(&target_remote_ref)?.peel_to_commit()?;
    let upstream = format!("origin/{}", branch_name);
    sync_local_branch_to_commit(repo, branch_name, &remote_tip, Some(&upstream))?;
    Ok(SyncOutcome::Updated)
}

/// Ensure that a repository exists at the given path.
///
/// - If the repository already exists:
///   - If the working tree has uncommitted changes, returns [`SyncOutcome::SkippedDirty`]
///     without modifying the repository.
///   - Otherwise performs `git fetch origin`, checks out `rev` (or the remote default branch),
///     and updates submodules.
///
/// - If the repository does not exist:
///   - Clones it from the given URL
///   - If `rev` is Some: checkout that revision
///   - If `rev` is None: **attach to the remote's default branch**
///   - Updates submodules
///
/// # Errors
/// Returns an error if cloning, fetching, or checkout fails.
pub fn ensure_repo(url: &str, dest: &Path, rev: Option<&str>) -> Result<SyncOutcome> {
    if dest.join(".git").exists() {
        let repo = Repository::open(dest)?;
        if is_dirty(&repo) {
            return Ok(SyncOutcome::SkippedDirty);
        }
        fetch_origin(&repo)?;
        let outcome = if let Some(r) = rev {
            checkout_rev(&repo, r)?
        } else {
            attach_default_branch(&repo)?
        };
        if outcome == SyncOutcome::Updated {
            update_submodules(&repo)?;
        }
        Ok(outcome)
    } else {
        let mut builder = RepoBuilder::new();
        builder.fetch_options(fetch_opts_with_creds());

        let repo = builder
            .clone(url, dest)
            .with_context(|| format!("git clone {}", url))?;

        let outcome = if let Some(r) = rev {
            checkout_rev(&repo, r)?
        } else {
            fetch_origin(&repo)?;
            attach_default_branch(&repo)?
        };
        if outcome == SyncOutcome::Updated {
            update_submodules(&repo)?;
        }
        Ok(outcome)
    }
}

/// Perform `git fetch origin` to update remote refs.
///
/// This fetches both branches and tags from `origin` into the local repository.
///
/// # Errors
/// Returns an error if the fetch operation fails.
pub fn fetch_origin(repo: &Repository) -> Result<()> {
    let mut fo = fetch_opts_with_creds();

    let mut remote = repo.find_remote("origin")?;
    remote
        .fetch(
            &[
                "refs/heads/*:refs/remotes/origin/*",
                "refs/tags/*:refs/tags/*",
            ],
            Some(&mut fo),
            None,
        )
        .context("git fetch origin")?;
    Ok(())
}

/// Checkout a specific revision (branch, tag, or commit).
///
/// If the working tree has uncommitted changes, returns [`SyncOutcome::SkippedDirty`]
/// without modifying the working tree or HEAD.
///
/// Resolution order:
/// 1. Remote branch (`refs/remotes/origin/<rev>`) → create/update local tracking branch and attach HEAD
/// 2. Local-only branch (`refs/heads/<rev>`) → safely check out and attach HEAD
/// 3. Tag (`refs/tags/<rev>`) → peel to the commit and detach HEAD
/// 4. Commit SHA or revspec → peel to the commit and detach HEAD
///
/// - Branches are checked out in an **attached** state (HEAD tracks the branch).
/// - Tags and raw commits are checked out in a **detached** state.
///
/// # Errors
/// Returns an error if the revision cannot be resolved or if checkout fails.
pub fn checkout_rev(repo: &Repository, rev: &str) -> Result<SyncOutcome> {
    if is_dirty(repo) {
        return Ok(SyncOutcome::SkippedDirty);
    }

    if let Ok(remote_ref) = repo.find_reference(&format!("refs/remotes/origin/{}", rev)) {
        let target_commit = remote_ref.peel_to_commit()?;
        let upstream = format!("origin/{}", rev);
        sync_local_branch_to_commit(repo, rev, &target_commit, Some(&upstream))?;
        return Ok(SyncOutcome::Updated);
    }

    if let Ok(reference) = repo.find_reference(&format!("refs/heads/{}", rev)) {
        let target_commit = reference.peel_to_commit()?;
        sync_local_branch_to_commit(repo, rev, &target_commit, None)?;
        return Ok(SyncOutcome::Updated);
    }

    if let Ok(tag_obj) = repo.revparse_single(&format!("refs/tags/{}", rev)) {
        let commit = tag_obj
            .peel(ObjectType::Commit)?
            .into_commit()
            .map_err(|_| anyhow!("tag didn't peel to a commit"))?;
        checkout_commit_safe(repo, &commit)?;
        repo.set_head_detached(commit.id())?;
        return Ok(SyncOutcome::Updated);
    }

    let obj = repo
        .revparse_single(rev)
        .with_context(|| format!("rev not found: {}", rev))?;
    let commit = obj
        .peel(ObjectType::Commit)?
        .into_commit()
        .map_err(|_| anyhow!("rev didn't peel to a commit"))?;
    checkout_commit_safe(repo, &commit)?;
    repo.set_head_detached(commit.id())?;
    Ok(SyncOutcome::Updated)
}

pub fn is_dirty(repo: &Repository) -> bool {
    let mut opt = StatusOptions::new();
    opt.include_untracked(true)
        .recurse_untracked_dirs(true)
        .include_ignored(false);

    match repo.statuses(Some(&mut opt)) {
        Ok(statuses) => !statuses.is_empty(),
        Err(_) => false,
    }
}

pub fn is_dirty_repo_root(repo_root: &Path) -> bool {
    match Repository::open(repo_root) {
        Ok(repo) => is_dirty(&repo),
        Err(_) => false,
    }
}

fn compute_attached_status(repo: &Repository, branch: &str, dirty: bool) -> UpdateStatus {
    let local_refname = format!("refs/heads/{}", branch);
    let upstream_refname = format!("refs/remotes/origin/{}", branch);

    let local_oid = repo
        .find_reference(&local_refname)
        .and_then(|r| {
            r.target()
                .ok_or_else(|| git2::Error::from_str("local ref has no target"))
        })
        .or_else(|_| {
            repo.head()?
                .target()
                .ok_or_else(|| git2::Error::from_str("HEAD has no target"))
        });

    let upstream_oid = repo.find_reference(&upstream_refname).and_then(|r| {
        r.target()
            .ok_or_else(|| git2::Error::from_str("upstream ref has no target"))
    });

    let (local_oid, upstream_oid) = match (local_oid, upstream_oid) {
        (Ok(l), Ok(u)) => (l, u),
        _ => {
            return UpdateStatus {
                unknown: true,
                dirty,
                ahead: 0,
                behind: 0,
            };
        }
    };

    let (ahead, behind) = repo
        .graph_ahead_behind(local_oid, upstream_oid)
        .unwrap_or((0, 0));

    UpdateStatus {
        unknown: false,
        dirty,
        ahead,
        behind,
    }
}

/// Fetch `origin` in parallel for each unique repository path.
///
/// Deduplicates input paths so the same repository is never fetched concurrently.
/// Returns a map from repository root to whether `fetch_origin` succeeded.
pub fn fetch_repos_parallel(repo_roots: &[PathBuf]) -> HashMap<PathBuf, bool> {
    let mut unique: Vec<PathBuf> = Vec::new();
    let mut seen: HashSet<&PathBuf> = HashSet::new();
    for root in repo_roots {
        if seen.insert(root) {
            unique.push(root.clone());
        }
    }

    unique
        .into_par_iter()
        .map(|root| {
            let ok = Repository::open(&root)
                .map(|repo| fetch_origin(&repo).is_ok())
                .unwrap_or(false);
            (root, ok)
        })
        .collect()
}

/// Compute update status for an attached branch using already-fetched remote refs.
pub fn attached_update_status_cached(
    repo_root: &Path,
    branch: &str,
    fetch_ok: bool,
) -> UpdateStatus {
    let repo = match Repository::open(repo_root) {
        Ok(r) => r,
        Err(_) => {
            return UpdateStatus {
                unknown: true,
                dirty: false,
                ahead: 0,
                behind: 0,
            };
        }
    };

    let dirty = is_dirty(&repo);
    if !fetch_ok {
        return UpdateStatus {
            unknown: true,
            dirty,
            ahead: 0,
            behind: 0,
        };
    }

    compute_attached_status(&repo, branch, dirty)
}

#[cfg(test)]
mod tests {
    use super::*;
    use git2::{IndexAddOption, Signature};
    use std::fs;
    use tempfile::tempdir;

    fn test_sig() -> Signature<'static> {
        Signature::now("Test User", "test@example.com").unwrap()
    }

    fn commit_all(repo: &Repository, ref_name: &str, message: &str) -> git2::Oid {
        let mut index = repo.index().unwrap();
        index
            .add_all(["*"].iter(), IndexAddOption::DEFAULT, None)
            .unwrap();
        index.write().unwrap();
        let tree_id = index.write_tree().unwrap();
        let tree = repo.find_tree(tree_id).unwrap();
        let sig = test_sig();

        let parent = repo
            .find_reference(ref_name)
            .ok()
            .and_then(|r| r.peel_to_commit().ok());
        let parents: Vec<&Commit> = parent.iter().collect();
        repo.commit(Some(ref_name), &sig, &sig, message, &tree, &parents)
            .unwrap()
    }

    fn setup_remote_with_branches() -> (tempfile::TempDir, std::path::PathBuf, std::path::PathBuf) {
        let tmp = tempdir().unwrap();
        let remote_dir = tmp.path().join("remote.git");
        let work_dir = tmp.path().join("seed");

        let bare = Repository::init_bare(&remote_dir).unwrap();
        bare.set_head("refs/heads/main").unwrap();

        let seed = Repository::init(&work_dir).unwrap();
        seed.set_head("refs/heads/main").unwrap();
        seed.remote("origin", remote_dir.to_str().unwrap()).unwrap();

        fs::write(work_dir.join("plugin.zsh"), "echo main-v1\n").unwrap();
        fs::write(work_dir.join("obsolete.zsh"), "echo old\n").unwrap();
        let main_c1 = commit_all(&seed, "refs/heads/main", "main v1");

        // Create a lightweight tag v1.0.0 on main_c1
        let c1_obj = seed.find_object(main_c1, None).unwrap();
        seed.tag_lightweight("v1.0.0", &c1_obj, false).unwrap();

        // Create develop branch with initial commit
        let main_commit = seed.find_commit(main_c1).unwrap();
        seed.branch("develop", &main_commit, false).unwrap();
        seed.set_head("refs/heads/develop").unwrap();
        fs::write(work_dir.join("plugin.zsh"), "echo dev-v1\n").unwrap();
        commit_all(&seed, "refs/heads/develop", "dev v1");

        // Push branches and tag to bare remote
        let mut remote = seed.find_remote("origin").unwrap();
        remote
            .push(
                &[
                    "refs/heads/main:refs/heads/main",
                    "refs/heads/develop:refs/heads/develop",
                    "refs/tags/v1.0.0:refs/tags/v1.0.0",
                ],
                None,
            )
            .unwrap();

        (tmp, remote_dir, work_dir)
    }

    #[test]
    fn ensure_repo_updates_existing_branch_tracking_rev() {
        let (_tmp, remote_dir, seed_dir) = setup_remote_with_branches();
        let local_dir = _tmp.path().join("local");
        let url = remote_dir.to_str().unwrap();

        // Initial clone with branch rev = "develop"
        let out1 = ensure_repo(url, &local_dir, Some("develop")).unwrap();
        assert_eq!(out1, SyncOutcome::Updated);
        assert_eq!(
            fs::read_to_string(local_dir.join("plugin.zsh")).unwrap(),
            "echo dev-v1\n"
        );
        assert!(local_dir.join("obsolete.zsh").exists());

        // Advance remote develop branch (modify, add, delete)
        let seed = Repository::open(&seed_dir).unwrap();
        seed.set_head("refs/heads/develop").unwrap();
        fs::write(seed_dir.join("plugin.zsh"), "echo dev-v2\n").unwrap();
        fs::write(seed_dir.join("new.zsh"), "echo added\n").unwrap();
        fs::remove_file(seed_dir.join("obsolete.zsh")).unwrap();
        let mut idx = seed.index().unwrap();
        idx.remove_path(Path::new("obsolete.zsh")).unwrap();
        idx.write().unwrap();
        let dev_c2 = commit_all(&seed, "refs/heads/develop", "dev v2");
        seed.find_remote("origin")
            .unwrap()
            .push(&["refs/heads/develop:refs/heads/develop"], None)
            .unwrap();

        // Second sync must fast-forward existing local branch `develop` to remote tip
        let out2 = ensure_repo(url, &local_dir, Some("develop")).unwrap();
        assert_eq!(out2, SyncOutcome::Updated);
        assert_eq!(
            fs::read_to_string(local_dir.join("plugin.zsh")).unwrap(),
            "echo dev-v2\n"
        );
        assert_eq!(
            fs::read_to_string(local_dir.join("new.zsh")).unwrap(),
            "echo added\n"
        );
        assert!(!local_dir.join("obsolete.zsh").exists());

        let local_repo = Repository::open(&local_dir).unwrap();
        assert_eq!(local_repo.head().unwrap().target(), Some(dev_c2));
        assert!(!is_dirty(&local_repo));
    }

    #[test]
    fn ensure_repo_skips_dirty_repo_without_discarding_changes() {
        let (_tmp, remote_dir, seed_dir) = setup_remote_with_branches();
        let local_dir = _tmp.path().join("local");
        let url = remote_dir.to_str().unwrap();

        assert_eq!(
            ensure_repo(url, &local_dir, None).unwrap(),
            SyncOutcome::Updated
        );

        // Push a new commit on remote main
        let seed = Repository::open(&seed_dir).unwrap();
        seed.set_head("refs/heads/main").unwrap();
        let mut co = CheckoutBuilder::new();
        co.force();
        seed.checkout_head(Some(&mut co)).unwrap();
        fs::write(seed_dir.join("plugin.zsh"), "echo main-v2\n").unwrap();
        commit_all(&seed, "refs/heads/main", "main v2");
        seed.find_remote("origin")
            .unwrap()
            .push(&["refs/heads/main:refs/heads/main"], None)
            .unwrap();

        // Make local uncommitted edits
        fs::write(local_dir.join("plugin.zsh"), "echo local-wip\n").unwrap();

        assert_eq!(
            ensure_repo(url, &local_dir, None).unwrap(),
            SyncOutcome::SkippedDirty
        );
        assert_eq!(
            fs::read_to_string(local_dir.join("plugin.zsh")).unwrap(),
            "echo local-wip\n"
        );

        let local_repo = Repository::open(&local_dir).unwrap();
        assert_eq!(
            attach_default_branch(&local_repo).unwrap(),
            SyncOutcome::SkippedDirty
        );
        assert_eq!(
            checkout_rev(&local_repo, "develop").unwrap(),
            SyncOutcome::SkippedDirty
        );
        assert_eq!(
            fs::read_to_string(local_dir.join("plugin.zsh")).unwrap(),
            "echo local-wip\n"
        );
    }

    #[test]
    fn ensure_repo_checks_out_tag_detached() {
        let (_tmp, remote_dir, _) = setup_remote_with_branches();
        let local_dir = _tmp.path().join("local");
        let url = remote_dir.to_str().unwrap();

        assert_eq!(
            ensure_repo(url, &local_dir, Some("v1.0.0")).unwrap(),
            SyncOutcome::Updated
        );
        let local_repo = Repository::open(&local_dir).unwrap();
        assert!(local_repo.head_detached().unwrap());
        assert_eq!(
            fs::read_to_string(local_dir.join("plugin.zsh")).unwrap(),
            "echo main-v1\n"
        );
    }

    #[test]
    fn fetch_repos_parallel_deduplicates_and_reports_behind_status() {
        let (_tmp, remote_dir, seed_dir) = setup_remote_with_branches();
        let local_a = _tmp.path().join("local-a");
        let local_b = _tmp.path().join("local-b");
        let missing = _tmp.path().join("does-not-exist");
        let url = remote_dir.to_str().unwrap();

        ensure_repo(url, &local_a, None).unwrap();
        ensure_repo(url, &local_b, Some("develop")).unwrap();

        // Push a new commit to remote main so local_a becomes 1 commit behind
        let seed = Repository::open(&seed_dir).unwrap();
        seed.set_head("refs/heads/main").unwrap();
        let mut co = CheckoutBuilder::new();
        co.force();
        seed.checkout_head(Some(&mut co)).unwrap();
        fs::write(seed_dir.join("plugin.zsh"), "echo main-v2\n").unwrap();
        commit_all(&seed, "refs/heads/main", "main v2");
        seed.find_remote("origin")
            .unwrap()
            .push(&["refs/heads/main:refs/heads/main"], None)
            .unwrap();

        // Make local_b dirty
        fs::write(local_b.join("untracked.zsh"), "echo dirty\n").unwrap();

        // Include duplicate paths to verify deduplication without concurrent fetch races
        let results = fetch_repos_parallel(&[
            local_a.clone(),
            local_b.clone(),
            local_a.clone(),
            missing.clone(),
        ]);

        assert_eq!(results.get(&local_a), Some(&true));
        assert_eq!(results.get(&local_b), Some(&true));
        assert_eq!(results.get(&missing), Some(&false));

        let st_a = attached_update_status_cached(&local_a, "main", true);
        assert!(!st_a.unknown);
        assert!(!st_a.dirty);
        assert_eq!(st_a.ahead, 0);
        assert_eq!(st_a.behind, 1);

        let st_b = attached_update_status_cached(&local_b, "develop", true);
        assert!(!st_b.unknown);
        assert!(st_b.dirty);
        assert_eq!(st_b.ahead, 0);
        assert_eq!(st_b.behind, 0);

        let st_failed = attached_update_status_cached(&local_b, "develop", false);
        assert!(st_failed.unknown);
        assert!(st_failed.dirty);
    }

    #[test]
    fn checkout_rev_supports_commit_sha_and_errors_on_unknown_rev() {
        let (_tmp, remote_dir, _) = setup_remote_with_branches();
        let local_dir = _tmp.path().join("local");
        let url = remote_dir.to_str().unwrap();

        ensure_repo(url, &local_dir, None).unwrap();
        let repo = Repository::open(&local_dir).unwrap();
        let target_oid = repo
            .find_reference("refs/remotes/origin/develop")
            .unwrap()
            .peel_to_commit()
            .unwrap()
            .id();
        let short_sha = &target_oid.to_string()[..7];

        assert_eq!(
            checkout_rev(&repo, short_sha).unwrap(),
            SyncOutcome::Updated
        );
        assert!(repo.head_detached().unwrap());
        assert_eq!(repo.head().unwrap().target(), Some(target_oid));
        assert_eq!(
            fs::read_to_string(local_dir.join("plugin.zsh")).unwrap(),
            "echo dev-v1\n"
        );

        let err = checkout_rev(&repo, "no-such-rev-xyz").unwrap_err();
        assert!(format!("{err:#}").contains("rev not found"));
    }

    #[test]
    fn checkout_rev_attaches_local_only_branch() {
        let (_tmp, remote_dir, _) = setup_remote_with_branches();
        let local_dir = _tmp.path().join("local");
        let url = remote_dir.to_str().unwrap();

        ensure_repo(url, &local_dir, None).unwrap();
        let repo = Repository::open(&local_dir).unwrap();

        // Create a local-only branch with a custom commit, then switch back to main
        let head_commit = repo.head().unwrap().peel_to_commit().unwrap();
        repo.branch("local-feature", &head_commit, false).unwrap();
        repo.set_head("refs/heads/local-feature").unwrap();
        fs::write(local_dir.join("plugin.zsh"), "echo local-feature\n").unwrap();
        let feat_oid = commit_all(&repo, "refs/heads/local-feature", "local feature");

        // Switch back to main cleanly
        checkout_rev(&repo, "main").unwrap();
        assert_eq!(
            fs::read_to_string(local_dir.join("plugin.zsh")).unwrap(),
            "echo main-v1\n"
        );

        // Now checkout_rev should attach local-only branch
        assert_eq!(
            checkout_rev(&repo, "local-feature").unwrap(),
            SyncOutcome::Updated
        );
        assert!(!repo.head_detached().unwrap());
        assert_eq!(
            repo.head().unwrap().name(),
            Some("refs/heads/local-feature")
        );
        assert_eq!(repo.head().unwrap().target(), Some(feat_oid));
        assert_eq!(
            fs::read_to_string(local_dir.join("plugin.zsh")).unwrap(),
            "echo local-feature\n"
        );
    }

    #[test]
    fn attach_default_branch_falls_back_to_origin_master_and_errors_when_missing() {
        let tmp = tempdir().unwrap();
        let repo_dir = tmp.path().join("repo");
        let repo = Repository::init(&repo_dir).unwrap();
        repo.remote("origin", "https://example.com/repo.git")
            .unwrap();

        // Initial commit on refs/heads/temp so we can create refs/remotes/origin/master
        fs::write(repo_dir.join("a.zsh"), "echo master\n").unwrap();
        let oid = commit_all(&repo, "refs/heads/temp", "init");
        repo.set_head("refs/heads/temp").unwrap();

        // No origin/HEAD, origin/main, or origin/master -> error
        let err = attach_default_branch(&repo).unwrap_err();
        assert!(format!("{err:#}").contains("could not determine default branch"));

        // Add refs/remotes/origin/master -> attaches to master
        repo.reference("refs/remotes/origin/master", oid, true, "test")
            .unwrap();
        assert_eq!(attach_default_branch(&repo).unwrap(), SyncOutcome::Updated);
        assert_eq!(repo.head().unwrap().name(), Some("refs/heads/master"));
        assert_eq!(repo.head().unwrap().target(), Some(oid));
    }

    #[test]
    fn is_dirty_detects_untracked_modified_and_staged_changes() {
        let (_tmp, remote_dir, _) = setup_remote_with_branches();
        let local_dir = _tmp.path().join("local");
        let url = remote_dir.to_str().unwrap();

        ensure_repo(url, &local_dir, None).unwrap();
        let repo = Repository::open(&local_dir).unwrap();
        assert!(!is_dirty(&repo));
        assert!(!is_dirty_repo_root(&local_dir));
        assert!(!is_dirty_repo_root(&_tmp.path().join("nonexistent")));

        // Untracked file
        let untracked = local_dir.join("new.zsh");
        fs::write(&untracked, "echo new\n").unwrap();
        assert!(is_dirty(&repo));
        assert!(is_dirty_repo_root(&local_dir));

        // Staged file
        let mut idx = repo.index().unwrap();
        idx.add_path(Path::new("new.zsh")).unwrap();
        idx.write().unwrap();
        assert!(is_dirty(&repo));

        // Clean up staged file, then modify tracked file
        repo.reset(
            repo.head().unwrap().peel_to_commit().unwrap().as_object(),
            git2::ResetType::Hard,
            None,
        )
        .unwrap();
        assert!(!untracked.exists());
        assert!(!is_dirty(&repo));

        fs::write(local_dir.join("plugin.zsh"), "echo modified\n").unwrap();
        assert!(is_dirty(&repo));
    }
}
