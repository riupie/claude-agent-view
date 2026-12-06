#!/bin/sh
# Install claude-sessions-ui from GitHub releases.
#   curl -fsSL https://raw.githubusercontent.com/riupie/claude-agent-view/main/install.sh | sh
# Env: VERSION (default: latest, e.g. v0.1.0), INSTALL_DIR (default: ~/.local/bin),
#      REPO_URL (default: https://github.com/riupie/claude-agent-view, for forks/mirrors)
set -eu

BIN=claude-sessions-ui
REPO_URL=${REPO_URL:-https://github.com/riupie/claude-agent-view}
INSTALL_DIR=${INSTALL_DIR:-$HOME/.local/bin}

die() { echo "error: $*" >&2; exit 1; }
need() { command -v "$1" >/dev/null 2>&1 || die "'$1' is required"; }
need curl
need tar
need uname

os=$(uname -s)
arch=$(uname -m)
case "$os/$arch" in
  Linux/x86_64 | Linux/amd64)   platform=linux-amd64 ;;
  Linux/aarch64 | Linux/arm64)  platform=linux-arm64 ;;
  Darwin/arm64)                 platform=darwin-arm64 ;;
  Darwin/x86_64)
    # Rosetta shells report x86_64 on Apple Silicon
    if [ "$(sysctl -n hw.optional.arm64 2>/dev/null || echo 0)" = 1 ]; then platform=darwin-arm64
    else die "Intel Macs are not supported; build from source: cargo build --release"; fi ;;
  *) die "unsupported platform $os/$arch; build from source: cargo build --release" ;;
esac

if [ -z "${VERSION:-}" ]; then
  # /releases/latest redirects to /releases/tag/<tag>; avoids the rate-limited API
  url=$(curl -fsSLI -o /dev/null -w '%{url_effective}' "$REPO_URL/releases/latest") || die "cannot reach $REPO_URL"
  VERSION=${url##*/tag/}
  [ "$VERSION" != "$url" ] && [ -n "$VERSION" ] || die "no release found at $REPO_URL/releases"
fi

if command -v sha256sum >/dev/null 2>&1; then sha() { sha256sum "$1"; }
elif command -v shasum >/dev/null 2>&1; then sha() { shasum -a 256 "$1"; }
else die "'sha256sum' or 'shasum' is required"; fi

pkg="$BIN-$VERSION-$platform"
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT INT TERM

echo "Installing $BIN $VERSION ($platform) to $INSTALL_DIR"
curl -fsSL -o "$tmp/$pkg.tar.gz" "$REPO_URL/releases/download/$VERSION/$pkg.tar.gz" || die "download failed: $pkg.tar.gz"
curl -fsSL -o "$tmp/$pkg.tar.gz.sha256" "$REPO_URL/releases/download/$VERSION/$pkg.tar.gz.sha256" || die "download failed: checksum"

want=$(cut -d' ' -f1 <"$tmp/$pkg.tar.gz.sha256")
got=$(sha "$tmp/$pkg.tar.gz" | cut -d' ' -f1)
[ -n "$want" ] && [ "$want" = "$got" ] || die "checksum mismatch for $pkg.tar.gz"

tar xzf "$tmp/$pkg.tar.gz" -C "$tmp"
mkdir -p "$INSTALL_DIR"
[ -w "$INSTALL_DIR" ] || die "$INSTALL_DIR is not writable; set INSTALL_DIR"
# copy-then-rename so a running instance is not corrupted mid-write
cp "$tmp/$pkg/$BIN" "$INSTALL_DIR/.$BIN.new"
chmod 755 "$INSTALL_DIR/.$BIN.new"
[ "$os" = Darwin ] && xattr -d com.apple.quarantine "$INSTALL_DIR/.$BIN.new" 2>/dev/null || true
mv -f "$INSTALL_DIR/.$BIN.new" "$INSTALL_DIR/$BIN"

echo "Installed $INSTALL_DIR/$BIN"
case ":$PATH:" in
  *":$INSTALL_DIR:"*) ;;
  *) echo "note: $INSTALL_DIR is not on PATH; add: export PATH=\"$INSTALL_DIR:\$PATH\"" ;;
esac
command -v claude >/dev/null 2>&1 || echo "note: the 'claude' CLI was not found on PATH; it is required at runtime"
echo "Run: $BIN start   then open the URL it prints"
