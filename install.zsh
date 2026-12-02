#!/usr/bin/env zsh
set -euo pipefail
setopt NULL_GLOB EXTENDED_GLOB

# OS
case "$(uname -s)" in
  Linux)  OS="linux" ;;
  Darwin) OS="macos" ;;
  *) echo "Unsupported OS: $(uname -s)" >&2; exit 1 ;;
esac

# ARCH
case "$(uname -m)" in
  x86_64|amd64) ARCH="x86_64" ;;
  arm64|aarch64) ARCH="aarch64" ;;
  *) echo "Unsupported ARCH: $(uname -m)" >&2; exit 1 ;;
esac

# logging
_rz_info() {
  print -r -- "$*"
}

_rz_error() {
  print -r -- "$*" >&2
  exit 1
}

_rz_resolve_config_path() {
  local raw="${1:-}"
  local default_path="$2"
  local trimmed="${raw//[[:space:]]/}"
  if [[ -z "$trimmed" ]]; then
    print -r -- "$default_path"
    return 0
  fi
  if [[ -d "$raw" || "$raw" == */ ]]; then
    _rz_error "RZ_CONFIG must be a file path, not a directory: $raw"
  fi
  print -r -- "$raw"
}

RZ_HOME="${XDG_CONFIG_HOME:-$HOME}/.rz"
BIN_DIR="$RZ_HOME/bin"
PLUGINS_DIR="$RZ_HOME/plugins"
REPOS_DIR="$RZ_HOME/repos"
CONFIG="$(_rz_resolve_config_path "${RZ_CONFIG:-}" "$RZ_HOME/config.toml")"

mkdir -p "$BIN_DIR" "$PLUGINS_DIR" "$REPOS_DIR"

OWNER="gotokazuki"
REPO="rat-zsh"

_rz_info "resolving latest release for ${OWNER}/${REPO} (${OS}/${ARCH})"
API="https://api.github.com/repos/${OWNER}/${REPO}/releases/latest"

TMPDIR="$(mktemp -d)"
trap 'rm -rf "$TMPDIR"' EXIT

typeset -a _curl_api_args
_curl_api_args=(
  -sSL
  --connect-timeout 10
  --max-time 30
  -H "Accept: application/vnd.github+json"
  -H "User-Agent: gotokazuki-rz-installer"
)
if [[ -n "${GITHUB_TOKEN:-}" ]]; then
  _curl_api_args+=(-H "Authorization: Bearer ${GITHUB_TOKEN}")
fi

API_BODY="$TMPDIR/release.json"
API_HEADERS="$TMPDIR/release.headers"
HTTP_CODE="$(curl "${_curl_api_args[@]}" -D "$API_HEADERS" -o "$API_BODY" -w '%{http_code}' "$API" || true)"

ASSET_URL=""
CHECKSUMS_URL=""

if [[ "$HTTP_CODE" == "200" ]]; then
  DOWNLOAD_URLS="$(
    grep -oE '"browser_download_url": *"[^"]+"' "$API_BODY" \
      | sed -E 's/"browser_download_url": *"([^"]+)"/\1/' \
      || true
  )"

  ASSET_URL="$(
    print -r -- "$DOWNLOAD_URLS" \
      | grep -E "/rz-v[^/]*-${OS}-${ARCH}\.tar\.gz$" \
      | head -n1 \
      || true
  )"

  CHECKSUMS_URL="$(
    print -r -- "$DOWNLOAD_URLS" \
      | grep -E '/SHA256SUMS\.txt$' \
      | head -n1 \
      || true
  )"
elif [[ "$HTTP_CODE" == "403" || "$HTTP_CODE" == "429" ]]; then
  IS_RATE_LIMIT=0
  if tr -d '\r' < "$API_HEADERS" | grep -iqE '^x-ratelimit-remaining:[[:space:]]*0[[:space:]]*$' \
    || tr -d '\r' < "$API_HEADERS" | grep -iqE '^retry-after:' \
    || grep -iq 'rate limit' "$API_BODY" 2>/dev/null; then
    IS_RATE_LIMIT=1
  fi

  if (( IS_RATE_LIMIT )); then
    _rz_info "GitHub API rate limit exceeded (HTTP ${HTTP_CODE}); falling back to release redirect..."
    LATEST_WEB="https://github.com/${OWNER}/${REPO}/releases/latest"
    EFFECTIVE_URL="$(
      curl -fsSL --connect-timeout 10 --max-time 30 -I -o /dev/null -w '%{url_effective}' "$LATEST_WEB" 2>/dev/null \
        || true
    )"
    TAG="${EFFECTIVE_URL##*/releases/tag/}"
    TAG="${TAG%%\?*}"
    TAG="${TAG%%#*}"
    if [[ -n "$TAG" && "$TAG" != "$EFFECTIVE_URL" && "$TAG" != */* ]]; then
      ASSET_URL="https://github.com/${OWNER}/${REPO}/releases/download/${TAG}/rz-${TAG}-${OS}-${ARCH}.tar.gz"
      CHECKSUMS_URL="https://github.com/${OWNER}/${REPO}/releases/download/${TAG}/SHA256SUMS.txt"
    else
      _rz_error "GitHub API rate limit exceeded (HTTP ${HTTP_CODE}) and release redirect fallback failed. Wait a few minutes or set GITHUB_TOKEN and retry."
    fi
  else
    _rz_error "GitHub API request failed with HTTP ${HTTP_CODE}."
  fi
else
  _rz_error "failed to query GitHub API (HTTP ${HTTP_CODE:-000}). Check your network connection and retry."
fi

[[ -z "${ASSET_URL:-}" ]] && _rz_error "could not find a matching asset (OS=${OS} ARCH=${ARCH})."
[[ -z "${CHECKSUMS_URL:-}" ]] && _rz_error "could not find SHA256SUMS.txt in latest release."

_rz_info "downloading: $ASSET_URL"
ASSET_NAME="${ASSET_URL##*/}"
TAR="$TMPDIR/$ASSET_NAME"
CHECKSUMS="$TMPDIR/SHA256SUMS.txt"
curl -fsSL --connect-timeout 10 --max-time 120 "$ASSET_URL" -o "$TAR"
curl -fsSL --connect-timeout 10 --max-time 30 "$CHECKSUMS_URL" -o "$CHECKSUMS"

_rz_info "verifying checksum"
EXPECTED_SHA256="$(
  awk -v target="$ASSET_NAME" '
    NF >= 2 {
      file = $2
      sub(/^\*/, "", file)
      sub(/^\.\//, "", file)
      if (file == target) {
        print tolower($1)
        exit
      }
    }
  ' "$CHECKSUMS"
)"

if [[ ! "$EXPECTED_SHA256" =~ ^[0-9a-f]{64}$ ]]; then
  _rz_error "could not find valid SHA-256 checksum for ${ASSET_NAME} in SHA256SUMS.txt"
fi

if command -v sha256sum >/dev/null 2>&1; then
  ACTUAL_SHA256="$(sha256sum "$TAR" | awk '{print tolower($1)}')"
elif command -v shasum >/dev/null 2>&1; then
  ACTUAL_SHA256="$(shasum -a 256 "$TAR" | awk '{print tolower($1)}')"
else
  _rz_error "neither sha256sum nor shasum is available to verify download integrity"
fi

if [[ "$ACTUAL_SHA256" != "$EXPECTED_SHA256" ]]; then
  _rz_error "checksum mismatch for ${ASSET_NAME}: expected ${EXPECTED_SHA256}, got ${ACTUAL_SHA256}"
fi

_rz_info "extracting"
tar -C "$TMPDIR" -xzf "$TAR"

typeset -a _candidates
_candidates=("$TMPDIR"/**/rz(.N))
EXE="${_candidates[1]:-}"

[[ -z "${EXE:-}" ]] && _rz_error "extracted archive does not contain 'rz' binary"

install -m 0755 "$EXE" "$BIN_DIR/rz"

# generate config.toml if not exists
if [[ ! -f "$CONFIG" ]]; then
  mkdir -p "$(dirname "$CONFIG")"
  cat > "$CONFIG" <<'EOF'
# generated by Rat Zsh
[[plugins]]
source = "github"
repo = "zsh-users/zsh-autosuggestions"
type = "source"
file = "zsh-autosuggestions.zsh"

[[plugins]]
source = "github"
repo = "zsh-users/zsh-completions"
type = "fpath"
fpath_dirs = ["src"]

[[plugins]]
source = "github"
repo = "zsh-users/zsh-syntax-highlighting"
type = "source"
file = "zsh-syntax-highlighting.zsh"

[[plugins]]
source = "github"
repo = "zsh-users/zsh-history-substring-search"
type = "source"
file = "zsh-history-substring-search.zsh"

[[plugins]]
source = "github"
repo = "olets/zsh-abbr"
type = "source"
file = "zsh-abbr.zsh"

[[plugins]]
source = "github"
repo = "gotokazuki/rat-zsh"
type = "fpath"
fpath_dirs = ["contrib/completions/zsh"]

[[plugins]]
source = "github"
repo = "Aloxaf/fzf-tab"
type = "source"
file = "fzf-tab.plugin.zsh"
requires = ["fzf"]
EOF
  _rz_info "Wrote sample config: $CONFIG"
fi

$BIN_DIR/rz sync

_rz_info "rat-zsh installed to: $BIN_DIR/rz"
_rz_info "Add this line to your .zshrc if not present:"
_rz_info 'eval "$("${XDG_CONFIG_HOME:-$HOME}/.rz/bin/rz" init)"'
