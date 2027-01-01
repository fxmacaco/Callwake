#!/usr/bin/env sh
# callwake installer for macOS and Linux (x86_64 & arm64)
# Usage: curl -fsSL https://raw.githubusercontent.com/fxmacaco/callwake/main/install.sh | sh
# Then starts `callwake setup`, which asks before it changes anything. CALLWAKE_NO_SETUP=1 skips it.
set -eu

REPO="fxmacaco/callwake"
INSTALL_DIR="${CALLWAKE_INSTALL_DIR:-$HOME/.local/bin}"

say() {
  printf '%s\n' "$*"
}

err() {
  printf 'error: %s\n' "$*" >&2
  exit 1
}

need_cmd() {
  command -v "$1" >/dev/null 2>&1 || err "required command '$1' not found"
}

download() {
  url="$1"
  dest="$2"
  if command -v curl >/dev/null 2>&1; then
    curl -fsSL -H "User-Agent: callwake-installer" "$url" -o "$dest"
  elif command -v wget >/dev/null 2>&1; then
    wget -q -U "callwake-installer" -O "$dest" "$url"
  else
    err "either 'curl' or 'wget' is required to download callwake"
  fi
}

# Prints the address that the given one leads to.
final_url() {
  url="$1"
  if command -v curl >/dev/null 2>&1; then
    curl -fsSLI -H "User-Agent: callwake-installer" -o /dev/null -w '%{url_effective}' "$url"
  elif command -v wget >/dev/null 2>&1; then
    wget -S --spider -U "callwake-installer" "$url" 2>&1 \
      | tr -d '\r' | sed -n 's/^ *[Ll]ocation: *\([^ ]*\).*/\1/p' | tail -n 1
  else
    err "either 'curl' or 'wget' is required to query GitHub Releases"
  fi
}

detect_target() {
  os="$(uname -s)"
  arch="$(uname -m)"

  case "$os" in
    Linux)
      case "$arch" in
        x86_64|amd64) printf '%s' "x86_64-unknown-linux-musl" ;;
        aarch64|arm64) printf '%s' "aarch64-unknown-linux-musl" ;;
        *) err "unsupported Linux architecture: $arch" ;;
      esac
      ;;
    Darwin)
      case "$arch" in
        x86_64|amd64) printf '%s' "x86_64-apple-darwin" ;;
        aarch64|arm64) printf '%s' "aarch64-apple-darwin" ;;
        *) err "unsupported macOS architecture: $arch" ;;
      esac
      ;;
    *)
      err "unsupported operating system: $os (for Windows, use install.ps1)"
      ;;
  esac
}

resolve_version() {
  if [ -n "${CALLWAKE_VERSION:-}" ]; then
    ver="$CALLWAKE_VERSION"
    case "$ver" in
      v*) printf '%s' "$ver" ;;
      *) printf 'v%s' "$ver" ;;
    esac
    return
  fi

  # The API of GitHub would tell as well, but only answers 60 times per hour and network.
  latest_url="https://github.com/${REPO}/releases/latest"
  release_url="$(final_url "$latest_url")" || release_url=""
  case "$release_url" in
    */releases/tag/v*) printf '%s' "${release_url##*/}" ;;
    *) err "failed to determine latest callwake release tag from $latest_url" ;;
  esac
}

compute_sha256() {
  file="$1"
  if command -v sha256sum >/dev/null 2>&1; then
    sha256sum "$file" | awk '{print $1}'
  elif command -v shasum >/dev/null 2>&1; then
    shasum -a 256 "$file" | awk '{print $1}'
  else
    err "either 'sha256sum' or 'shasum' is required to verify release checksums"
  fi
}

main() {
  need_cmd tar
  need_cmd mktemp

  target="$(detect_target)"
  version="$(resolve_version)"
  stage="callwake-${version}-${target}"
  archive="${stage}.tar.gz"
  base_url="https://github.com/${REPO}/releases/download/${version}"

  tmpdir="$(mktemp -d)"
  staged=""
  trap 'rm -rf "$tmpdir" ${staged:+"$staged"}' EXIT INT TERM

  say "Downloading callwake ${version} (${target})..."
  download "${base_url}/${archive}" "${tmpdir}/${archive}"
  download "${base_url}/SHA256SUMS.txt" "${tmpdir}/SHA256SUMS.txt"

  expected_hash="$(awk -v name="$archive" '$2 == name || $2 == "*" name { print $1; exit }' "${tmpdir}/SHA256SUMS.txt")"
  [ -n "$expected_hash" ] || err "checksum entry for ${archive} not found in SHA256SUMS.txt"

  actual_hash="$(compute_sha256 "${tmpdir}/${archive}")"
  if [ "$actual_hash" != "$expected_hash" ]; then
    err "SHA256 mismatch for ${archive}: expected ${expected_hash}, got ${actual_hash}"
  fi
  say "Verified SHA256 checksum (${actual_hash})."

  tar -xzf "${tmpdir}/${archive}" -C "$tmpdir"
  bin_src="${tmpdir}/${stage}/callwake"
  if [ ! -f "$bin_src" ]; then
    bin_src="$(find "$tmpdir" -type f -name callwake | head -n 1)"
  fi
  [ -n "$bin_src" ] && [ -f "$bin_src" ] || err "extracted archive did not contain 'callwake' binary"

  mkdir -p "$INSTALL_DIR"
  dest="${INSTALL_DIR}/callwake"
  # Replaces the file instead of writing to it: Linux refuses to write to a running program, such as
  # the daemon of the installed version, and macOS kills one whose signed file has changed.
  staged="${dest}.new.$$"
  cp "$bin_src" "$staged"
  chmod +x "$staged"
  mv -f "$staged" "$dest"

  say ""
  say "Installed callwake ${version} to ${dest}"

  case ":${PATH}:" in
    *":${INSTALL_DIR}:"*) ;;
    *)
      say ""
      say "WARNING: ${INSTALL_DIR} is not currently in your PATH."
      say "Add it to your shell profile, for example:"
      say "  export PATH=\"${INSTALL_DIR}:\$PATH\""
      ;;
  esac

  say ""
  # The script itself may come from standard input, so the answers have to come from the terminal.
  if [ -z "${CALLWAKE_NO_SETUP:-}" ] && [ -t 1 ] && (: </dev/tty) 2>/dev/null; then
    "$dest" setup </dev/tty
  else
    say "Next step, in the directory with your projects: callwake setup"
  fi
}

main "$@"
