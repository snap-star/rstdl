#!/bin/sh
# rstdl — one-line installer for Linux & macOS.
#
#     curl -fsSL https://raw.githubusercontent.com/<REPO>/master/scripts/install.sh | sh
#
# Downloads the prebuilt binary for your OS/arch from the latest GitHub
# Release, verifies its sha256 checksum, and installs it to ~/.local/bin
# (plus a copy of the Chrome extension under ~/.local/share/rstdl).
#
# Overrides (set as environment variables before/while running):
#   RSTDL_REPO      GitHub owner/repo, e.g. octocat/rstdl   (default: snap-star/rstdl)
#   RSTDL_VERSION   release tag to install, e.g. v0.1.0      (default: latest)
#   RSTDL_BASE_URL  full download base URL (for mirrors/tests)
#   RSTDL_PREFIX    install root                             (default: ~/.local)
set -eu

REPO="${RSTDL_REPO:-snap-star/rstdl}"
VERSION="${RSTDL_VERSION:-latest}"
if [ -n "${RSTDL_BASE_URL:-}" ]; then
  BASE_URL="$RSTDL_BASE_URL"
elif [ "$VERSION" = "latest" ]; then
  BASE_URL="https://github.com/$REPO/releases/latest/download"
else
  # A pinned tag uses GitHub's canonical asset path.
  BASE_URL="https://github.com/$REPO/releases/download/$VERSION"
fi
PREFIX="${RSTDL_PREFIX:-$HOME/.local}"

# --- detect OS / arch -----------------------------------------------------
OS="$(uname -s)"
ARCH="$(uname -m)"
case "$OS" in
  Linux) os="linux" ;;
  Darwin) os="macos" ;;
  *) echo "error: unsupported OS: $OS" >&2; exit 1 ;;
esac
case "$ARCH" in
  x86_64|amd64) arch="x86_64" ;;
  arm64|aarch64) arch="aarch64" ;;
  *) echo "error: unsupported architecture: $ARCH" >&2; exit 1 ;;
esac
case "$os-$arch" in
  linux-x86_64)  target="x86_64-unknown-linux-musl" ;;
  linux-aarch64) target="aarch64-unknown-linux-gnu" ;;
  macos-*)       target="universal-apple-darwin" ;;
esac

command -v curl >/dev/null 2>&1 || { echo "error: curl is required" >&2; exit 1; }
# macOS ships `shasum -a 256`; Linux ships `sha256sum`. Both accept `-c`.
SHA="sha256sum"
[ "$os" = "macos" ] && SHA="shasum -a 256"

archive="rstdl-$target.tar.gz"
url="$BASE_URL/$archive"
echo "==> downloading $url"
tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT HUP INT TERM
curl -fsSL "$url" -o "$tmp/$archive" || {
  echo "error: download failed — is RSTDL_REPO set to your GitHub repo?" >&2
  exit 1
}

# Verify checksum when a .sha256 file is published next to the artifact.
curl -fsSL "$url.sha256" -o "$tmp/$archive.sha256" 2>/dev/null || true
if [ -s "$tmp/$archive.sha256" ]; then
  (cd "$tmp" && $SHA -c "$archive.sha256") || {
    echo "error: checksum verification failed" >&2
    exit 1
  }
fi

tar -xzf "$tmp/$archive" -C "$tmp"

# --- install ---------------------------------------------------------------
mkdir -p "$PREFIX/bin"
install -m 0755 "$tmp/rstdl" "$PREFIX/bin/rstdl"
echo "==> installed $("$PREFIX/bin/rstdl" --version | head -n1) to $PREFIX/bin/rstdl"

if [ -d "$tmp/extension" ]; then
  mkdir -p "$PREFIX/share/rstdl"
  cp -R "$tmp/extension" "$PREFIX/share/rstdl/"
  echo "==> Chrome extension copied to $PREFIX/share/rstdl/extension"
  echo "    (load it unpacked at chrome://extensions to enable browser triggering)"
fi

case ":$PATH:" in
  *":$PREFIX/bin:"*) ;;
  *)
    echo
    echo "note: $PREFIX/bin is not on your PATH. Add it, e.g.:"
    case "$os" in
      macos) echo "  echo 'export PATH=\"$PREFIX/bin:\$PATH\"' >> ~/.zshrc && source ~/.zshrc" ;;
      *)     echo "  echo 'export PATH=\"$PREFIX/bin:\$PATH\"' >> ~/.bashrc && source ~/.bashrc" ;;
    esac
    ;;
esac

echo "==> done. Run \`rstdl\` to start the TUI, or \`rstdl serve\` for headless mode."
