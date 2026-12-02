use anyhow::{Result, bail};
use reqwest::StatusCode;
use reqwest::blocking::Client;
use reqwest::blocking::Response;
use reqwest::header::{ACCEPT, HeaderMap, HeaderValue, LOCATION, USER_AGENT};
use serde::Deserialize;
use std::env;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tempfile::NamedTempFile;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(60);
const CHECKSUMS_ASSET_NAME: &str = "SHA256SUMS.txt";

/// Representation of a GitHub release response.
/// Contains the tag name and associated release assets.
#[derive(Debug, Deserialize)]
pub struct Release {
    pub tag_name: String,
    pub assets: Vec<Asset>,
}

/// Representation of a single GitHub release asset.
/// Includes the filename and the download URL.
#[derive(Debug, Deserialize)]
pub struct Asset {
    pub name: String,
    pub browser_download_url: String,
}

/// Create a GitHub API client with default headers and timeouts.
///
/// - Adds `Accept` and `User-Agent` headers (required by GitHub API).
/// - If `GITHUB_TOKEN` is set and non-empty in the environment, adds an Authorization header.
/// - Configures connect and overall request timeouts so stalled connections fail promptly.
///
/// # Errors
/// - Returns an error if the client cannot be built.
/// - Returns an error if the token is invalid for the header.
pub fn gh_client() -> Result<Client> {
    let mut headers = HeaderMap::new();
    headers.insert(
        ACCEPT,
        HeaderValue::from_static("application/vnd.github+json"),
    );
    headers.insert(
        USER_AGENT,
        HeaderValue::from_static("gotokazuki-rz-upgrader"),
    );
    if let Ok(tok) = env::var("GITHUB_TOKEN")
        && !tok.trim().is_empty()
    {
        headers.insert(
            "Authorization",
            HeaderValue::from_str(&format!("Bearer {}", tok.trim()))?,
        );
    }
    let client = Client::builder()
        .default_headers(headers)
        .connect_timeout(CONNECT_TIMEOUT)
        .timeout(REQUEST_TIMEOUT)
        .build()?;
    Ok(client)
}

fn is_rate_limited(status: StatusCode, headers: &HeaderMap, body: &str) -> bool {
    if status != StatusCode::FORBIDDEN && status != StatusCode::TOO_MANY_REQUESTS {
        return false;
    }
    let remaining_zero = headers
        .get("x-ratelimit-remaining")
        .and_then(|v| v.to_str().ok())
        .map(|s| s.trim() == "0")
        .unwrap_or(false);
    let has_retry_after = headers.contains_key("retry-after");
    let mentions_limit = body.to_ascii_lowercase().contains("rate limit");

    remaining_zero || has_retry_after || mentions_limit
}

fn format_rate_limit_message(status: StatusCode, headers: &HeaderMap) -> String {
    let hint = if let Some(retry_after) = headers
        .get("retry-after")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        format!("retry after {}s", retry_after)
    } else if let Some(reset_secs) = headers
        .get("x-ratelimit-reset")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.trim().parse::<u64>().ok())
    {
        let now_secs = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        if reset_secs > now_secs {
            let wait = reset_secs - now_secs;
            if wait >= 60 {
                format!("resets in about {}m", wait.div_ceil(60))
            } else {
                format!("resets in {}s", wait)
            }
        } else {
            "rate limit reset window reached; retry shortly".to_string()
        }
    } else {
        "try again later".to_string()
    };

    format!(
        "GitHub API rate limit exceeded (HTTP {}; {}). Set GITHUB_TOKEN to increase your rate limit.",
        status.as_u16(),
        hint
    )
}

fn check_response_status(resp: Response) -> Result<Response> {
    let status = resp.status();
    if status.is_success() {
        return Ok(resp);
    }
    let url = resp.url().clone();
    let headers = resp.headers().clone();
    let body = resp.text().unwrap_or_default();
    if is_rate_limited(status, &headers, &body) {
        bail!("{}", format_rate_limit_message(status, &headers));
    }
    bail!("HTTP {} while requesting {}", status, url);
}

/// Extract a release tag name from a GitHub release URL such as
/// `https://github.com/owner/repo/releases/tag/v1.2.3`.
fn extract_tag_from_release_url(url: &str) -> Option<String> {
    let without_query = url.split(['?', '#']).next()?;
    let (_, after) = without_query.rsplit_once("/releases/tag/")?;
    let tag = after.trim_matches('/');
    if tag.is_empty() || tag.contains('/') {
        return None;
    }
    Some(tag.to_string())
}

fn fetch_release_via_redirect(
    client: &Client,
    web_latest_url: &str,
    download_base_url: &str,
) -> Result<Release> {
    let resp = client.head(web_latest_url).send()?;
    let tag = resp
        .headers()
        .get(LOCATION)
        .and_then(|v| v.to_str().ok())
        .and_then(extract_tag_from_release_url)
        .or_else(|| extract_tag_from_release_url(resp.url().as_str()))
        .ok_or_else(|| {
            anyhow::anyhow!(
                "could not resolve latest release tag from redirect URL: {}",
                resp.url()
            )
        })?;

    if !resp.status().is_success() && !resp.status().is_redirection() {
        bail!("HTTP {} from release redirect fallback", resp.status());
    }

    let base = download_base_url.trim_end_matches('/');
    let mut assets: Vec<Asset> = candidate_asset_names(&tag)?
        .into_iter()
        .map(|name| Asset {
            browser_download_url: format!("{}/{}/{}", base, tag, name),
            name,
        })
        .collect();
    assets.push(Asset {
        name: CHECKSUMS_ASSET_NAME.to_string(),
        browser_download_url: format!("{}/{}/{}", base, tag, CHECKSUMS_ASSET_NAME),
    });

    Ok(Release {
        tag_name: tag,
        assets,
    })
}

fn fetch_latest_release_from(
    client: &Client,
    api_url: &str,
    web_latest_url: &str,
    download_base_url: &str,
) -> Result<Release> {
    let resp = client.get(api_url).send()?;
    let status = resp.status();
    if status.is_success() {
        let rel: Release = resp.json()?;
        return Ok(rel);
    }

    let headers = resp.headers().clone();
    let url = resp.url().clone();
    let body = resp.text().unwrap_or_default();

    if is_rate_limited(status, &headers, &body) {
        let rate_msg = format_rate_limit_message(status, &headers);
        if let Ok(rel) = fetch_release_via_redirect(client, web_latest_url, download_base_url) {
            return Ok(rel);
        }
        bail!("{}", rate_msg);
    }

    bail!("HTTP {} while requesting {}", status, url);
}

/// Fetch metadata for the latest release from GitHub.
///
/// Uses the `/releases/latest` API endpoint to retrieve the release tag
/// and asset list. When GitHub API returns a 403/429 rate limit error,
/// falls back to resolving the release tag via the web `/releases/latest`
/// redirect; if the fallback also fails, returns an actionable rate-limit error.
///
/// # Errors
/// - Returns an error if the request fails or the response cannot be parsed.
pub fn fetch_latest_release(client: &Client) -> Result<Release> {
    fetch_latest_release_from(
        client,
        "https://api.github.com/repos/gotokazuki/rat-zsh/releases/latest",
        "https://github.com/gotokazuki/rat-zsh/releases/latest",
        "https://github.com/gotokazuki/rat-zsh/releases/download",
    )
}

/// Generate candidate asset filenames for the current platform.
///
/// The naming convention is assumed to be:
/// `rz-<tag>-<os>-<arch>.tar.gz`
///
/// # Errors
/// - Returns an error if the current OS/arch is unsupported.
pub fn candidate_asset_names(tag: &str) -> Result<Vec<String>> {
    let (os, arch) = detect_target()?;
    Ok(vec![format!("rz-{}-{}-{}.tar.gz", tag, os, arch)])
}

/// Detect the current OS and architecture using Rust’s compile-time constants.
///
/// # Returns
/// - `"linux"` or `"macos"`
/// - `"x86_64"` or `"aarch64"`
///
/// # Errors
/// - Returns an error if the OS or architecture is not supported.
fn detect_target() -> Result<(&'static str, &'static str)> {
    let os = match std::env::consts::OS {
        "linux" => "linux",
        "macos" => "macos",
        other => bail!("unsupported OS: {}", other),
    };
    let arch = match std::env::consts::ARCH {
        "x86_64" => "x86_64",
        "aarch64" | "arm64" => "aarch64",
        other => bail!("unsupported ARCH: {}", other),
    };
    Ok((os, arch))
}

/// Download a file from GitHub to a temporary file.
///
/// The temporary file will have a `.tar.gz` suffix so it can be
/// properly identified and handled later.
///
/// # Errors
/// - Returns an error if the request fails.
/// - Returns an error if writing to the temporary file fails.
pub fn download_to_temp(client: &Client, url: &str) -> Result<NamedTempFile> {
    let mut resp: Response = check_response_status(client.get(url).send()?)?;
    let tmp = tempfile::Builder::new().suffix(".tar.gz").tempfile()?;
    std::io::copy(&mut resp, &mut tmp.as_file())?;
    Ok(tmp)
}

/// Download a UTF-8 text asset (such as `SHA256SUMS.txt`) from GitHub.
///
/// # Errors
/// - Returns an error if the request fails or returns a non-success status.
pub fn download_text(client: &Client, url: &str) -> Result<String> {
    let text = check_response_status(client.get(url).send()?)?.text()?;
    Ok(text)
}

#[cfg(test)]
mod tests {
    use super::*;
    use httpmock::Method;
    use httpmock::prelude::*;
    use std::fs;

    #[test]
    fn candidate_asset_names_formats_expected_name() {
        let os = match std::env::consts::OS {
            "linux" => "linux",
            "macos" => "macos",
            other => {
                eprintln!("unsupported test os: {other}");
                return;
            }
        };
        let arch = match std::env::consts::ARCH {
            "x86_64" => "x86_64",
            "aarch64" | "arm64" => "aarch64",
            other => {
                eprintln!("unsupported test arch: {other}");
                return;
            }
        };

        let tag = "v0.1.2";
        let got = candidate_asset_names(tag).expect("ok");
        assert_eq!(got, vec![format!("rz-{tag}-{os}-{arch}.tar.gz")]);
    }

    #[test]
    fn release_struct_deserializes_from_github_like_json() {
        let json = r#"
{
    "tag_name": "v1.2.3",
    "assets": [
        {
            "name": "rz-v1.2.3-macos-aarch64.tar.gz",
            "browser_download_url": "https://example.com/rz-v1.2.3-macos-aarch64.tar.gz"
        }
    ]
}"#;

        let rel: Release = serde_json::from_str(json).expect("deserialize");
        assert_eq!(rel.tag_name, "v1.2.3");
        assert_eq!(rel.assets.len(), 1);
        assert_eq!(rel.assets[0].name, "rz-v1.2.3-macos-aarch64.tar.gz");
    }

    #[test]
    fn download_to_temp_writes_body_and_uses_tar_gz_suffix() {
        let server = MockServer::start();
        let body = b"hello world";
        let m = server.mock(|when, then| {
            when.method(GET).path("/file.tar.gz");
            then.status(200)
                .header("Content-Type", "application/octet-stream")
                .body(body as &[_]);
        });

        let client = gh_client().expect("client");
        let url = format!("{}/file.tar.gz", server.base_url());
        let tmp = download_to_temp(&client, &url).expect("download");

        let name = tmp
            .path()
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("");
        assert!(name.ends_with(".tar.gz"), "actual name: {name}");

        let saved = fs::read(tmp.path()).expect("read");
        assert_eq!(saved, body);

        m.assert();
    }

    #[test]
    fn download_text_fetches_body_and_errors_on_http_failure() {
        let server = MockServer::start();
        let ok_mock = server.mock(|when, then| {
            when.method(GET).path("/SHA256SUMS.txt");
            then.status(200)
                .header("Content-Type", "text/plain")
                .body("deadbeef  rz.tar.gz\n");
        });
        let err_mock = server.mock(|when, then| {
            when.method(GET).path("/missing.txt");
            then.status(404);
        });

        let client = gh_client().expect("client");
        let got = download_text(&client, &format!("{}/SHA256SUMS.txt", server.base_url()))
            .expect("download_text ok");
        assert_eq!(got, "deadbeef  rz.tar.gz\n");
        ok_mock.assert();

        assert!(download_text(&client, &format!("{}/missing.txt", server.base_url())).is_err());
        err_mock.assert();
    }

    #[test]
    fn extract_tag_from_release_url_parses_tag_and_rejects_invalid() {
        assert_eq!(
            extract_tag_from_release_url(
                "https://github.com/gotokazuki/rat-zsh/releases/tag/v0.4.5"
            )
            .as_deref(),
            Some("v0.4.5")
        );
        assert_eq!(
            extract_tag_from_release_url("/gotokazuki/rat-zsh/releases/tag/v1.0.0?foo=1")
                .as_deref(),
            Some("v1.0.0")
        );
        assert!(
            extract_tag_from_release_url("https://github.com/gotokazuki/rat-zsh/releases")
                .is_none()
        );
    }

    #[test]
    fn fetch_latest_release_falls_back_to_redirect_on_403_rate_limit() {
        let server = MockServer::start();

        let api_mock = server.mock(|when, then| {
            when.method(GET).path("/api/releases/latest");
            then.status(403)
                .header("x-ratelimit-remaining", "0")
                .body(r#"{"message":"API rate limit exceeded"}"#);
        });
        let redirect_mock = server.mock(|when, then| {
            when.method(Method::HEAD).path("/web/releases/latest");
            then.status(302).header(
                "Location",
                format!("{}/releases/tag/v1.2.3", server.base_url()),
            );
        });
        let tag_mock = server.mock(|when, then| {
            when.method(Method::HEAD).path("/releases/tag/v1.2.3");
            then.status(200);
        });

        let client = gh_client().expect("client");
        let rel = fetch_latest_release_from(
            &client,
            &format!("{}/api/releases/latest", server.base_url()),
            &format!("{}/web/releases/latest", server.base_url()),
            &format!("{}/releases/download", server.base_url()),
        )
        .expect("fallback should succeed");

        assert_eq!(rel.tag_name, "v1.2.3");
        assert!(rel.assets.iter().any(|a| a.name == CHECKSUMS_ASSET_NAME));
        assert!(
            rel.assets
                .iter()
                .any(|a| a.name.starts_with("rz-v1.2.3-") && a.name.ends_with(".tar.gz"))
        );

        api_mock.assert();
        redirect_mock.assert();
        tag_mock.assert();
    }

    #[test]
    fn fetch_latest_release_reports_helpful_rate_limit_error_when_fallback_fails() {
        let server = MockServer::start();

        let api_mock = server.mock(|when, then| {
            when.method(GET).path("/api/releases/latest");
            then.status(403)
                .header("x-ratelimit-remaining", "0")
                .header("retry-after", "45")
                .body(r#"{"message":"API rate limit exceeded"}"#);
        });
        let fallback_mock = server.mock(|when, then| {
            when.method(Method::HEAD).path("/web/releases/latest");
            then.status(503);
        });

        let client = gh_client().expect("client");
        let err = fetch_latest_release_from(
            &client,
            &format!("{}/api/releases/latest", server.base_url()),
            &format!("{}/web/releases/latest", server.base_url()),
            &format!("{}/releases/download", server.base_url()),
        )
        .unwrap_err();

        let msg = format!("{err:#}");
        assert!(msg.contains("rate limit exceeded"), "msg={msg}");
        assert!(msg.contains("retry after 45s"), "msg={msg}");
        assert!(msg.contains("GITHUB_TOKEN"), "msg={msg}");

        api_mock.assert();
        fallback_mock.assert();
    }
}
