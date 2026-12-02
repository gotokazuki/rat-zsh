mod archive;
mod github;

use anyhow::{Context, Result, bail};
use indicatif::ProgressBar;
use std::path::Path;
use std::{fs, time::Duration};

use crate::progress::ok_style;
use crate::{paths::paths, progress::spinner_style};
use archive::{
    extract_if_archive, find_expected_sha256, make_executable, sha256_file, verify_sha256,
};
use github::{
    Asset, candidate_asset_names, download_text, download_to_temp, fetch_latest_release, gh_client,
};

const CHECKSUMS_ASSET_NAME: &str = "SHA256SUMS.txt";

/// Resolve the target binary path inside `bin_dir`.
/// Always returns `<bin_dir>/rz`.
fn target_bin_path(bin_dir: &Path) -> std::path::PathBuf {
    bin_dir.join("rz")
}

fn select_asset<'a>(assets: &'a [Asset], candidates: &[String]) -> Result<&'a Asset> {
    candidates
        .iter()
        .find_map(|want| assets.iter().find(|a| a.name == *want))
        .ok_or_else(|| {
            anyhow::anyhow!(
                "no matching release asset found for this platform (expected: {})",
                candidates.join(", ")
            )
        })
}

fn find_checksums_asset(assets: &[Asset]) -> Result<&Asset> {
    assets
        .iter()
        .find(|a| a.name == CHECKSUMS_ASSET_NAME)
        .ok_or_else(|| anyhow::anyhow!("release is missing checksum file {}", CHECKSUMS_ASSET_NAME))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ReplaceOutcome {
    Replaced,
    Unchanged,
}

/// Upgrade the `rz` binary to the latest GitHub release.
///
/// Process:
/// 1. Create `~/.rz/bin` directory if missing.
/// 2. Fetch the latest release metadata from GitHub API.
/// 3. Compare release tag with current `CARGO_PKG_VERSION`.
///    - If equal → print "already up to date" and exit.
/// 4. Find the matching release asset for this OS/arch and `SHA256SUMS.txt`.
///    - Returns an error if no matching asset or checksum file exists.
/// 5. Download the asset tarball and `SHA256SUMS.txt`, and verify the SHA-256 digest.
/// 6. Extract the `rz` binary from archive.
/// 7. Atomically replace the old binary with the new one
///    (skip replacement if SHA-256 hash is unchanged).
pub fn cmd_upgrade() -> Result<()> {
    let p = paths()?;
    fs::create_dir_all(&p.bin)?;
    let target_bin = target_bin_path(&p.bin);

    let pb = ProgressBar::new_spinner();
    pb.set_style(spinner_style());
    pb.enable_steady_tick(Duration::from_millis(200));
    pb.set_message("resolving latest release…");

    let client = gh_client()?;
    let rel = fetch_latest_release(&client)?;

    let latest_version = rel.tag_name.trim_start_matches('v');
    let current_version = env!("CARGO_PKG_VERSION");
    if latest_version == current_version {
        pb.set_style(ok_style());
        pb.finish_with_message(format!("already up to date ({})", rel.tag_name));
        return Ok(());
    }

    let tag = rel.tag_name.as_str();
    pb.set_message(format!("choosing asset for {}", tag));

    let cands = candidate_asset_names(tag)?;
    let asset = select_asset(&rel.assets, &cands)?;
    let checksums_asset = find_checksums_asset(&rel.assets)?;

    pb.set_message(format!("downloading {}", asset.name));
    let downloaded = download_to_temp(&client, &asset.browser_download_url)
        .with_context(|| format!("failed to download: {}", asset.browser_download_url))?;

    pb.set_message("verifying checksum…");
    let checksums_text = download_text(&client, &checksums_asset.browser_download_url)
        .with_context(|| {
            format!(
                "failed to download checksums: {}",
                checksums_asset.browser_download_url
            )
        })?;
    let expected_sha256 = find_expected_sha256(&checksums_text, &asset.name)?;
    if let Err(e) = verify_sha256(downloaded.path(), &expected_sha256) {
        bail!("checksum verification failed for {}: {}", asset.name, e);
    }

    pb.set_message("extracting package…");
    let extracted = extract_if_archive(downloaded.path())?;

    pb.set_message("installing rz…");
    match atomic_replace(extracted.path(), &target_bin)? {
        ReplaceOutcome::Unchanged => {
            pb.set_style(ok_style());
            pb.finish_with_message(format!("already up-to-date ({})", rel.tag_name));
        }
        ReplaceOutcome::Replaced => {
            pb.set_style(ok_style());
            pb.finish_with_message(format!("upgraded to {}", rel.tag_name));
        }
    }

    Ok(())
}

/// Replace the destination binary (`dst`) atomically with `src`.
///
/// Steps:
/// - Copy `src` to a temporary file `<dst>.new`.
/// - Mark it as executable.
/// - If `dst` already exists:
///   - Compare SHA-256 of old and new binaries.
///   - If hashes match → remove temp file and print "already up-to-date".
/// - Otherwise, rename temp file to overwrite `dst`.
fn atomic_replace(src: &Path, dst: &Path) -> Result<ReplaceOutcome> {
    let tmp_dst = dst.with_extension("new");
    if tmp_dst.exists() {
        let _ = fs::remove_file(&tmp_dst);
    }
    fs::copy(src, &tmp_dst)?;
    make_executable(&tmp_dst)?;
    if dst.exists() {
        let old = sha256_file(dst).unwrap_or_default();
        let new = sha256_file(&tmp_dst).unwrap_or_default();
        if old == new {
            let _ = fs::remove_file(&tmp_dst);
            return Ok(ReplaceOutcome::Unchanged);
        }
    }
    fs::rename(&tmp_dst, dst)?;
    Ok(ReplaceOutcome::Replaced)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn asset(name: &str) -> Asset {
        Asset {
            name: name.to_string(),
            browser_download_url: format!("https://example.com/{name}"),
        }
    }

    #[test]
    fn select_asset_returns_exact_match_and_errors_without_fallback() {
        let assets = vec![
            asset("SHA256SUMS.txt"),
            asset("rz-v1.0.0-linux-x86_64.tar.gz"),
        ];

        let matched = select_asset(&assets, &["rz-v1.0.0-linux-x86_64.tar.gz".into()]).unwrap();
        assert_eq!(matched.name, "rz-v1.0.0-linux-x86_64.tar.gz");

        let err = select_asset(&assets, &["rz-v1.0.0-macos-x86_64.tar.gz".into()]).unwrap_err();
        assert!(format!("{err:#}").contains("no matching release asset"));
    }

    #[test]
    fn find_checksums_asset_finds_or_errors() {
        let with_sums = vec![
            asset("rz-v1.0.0-linux-x86_64.tar.gz"),
            asset("SHA256SUMS.txt"),
        ];
        assert_eq!(
            find_checksums_asset(&with_sums).unwrap().name,
            "SHA256SUMS.txt"
        );

        let without_sums = vec![asset("rz-v1.0.0-linux-x86_64.tar.gz")];
        assert!(find_checksums_asset(&without_sums).is_err());
    }
}
