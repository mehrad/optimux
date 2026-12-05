#!/bin/sh
# Install omx from a GitHub Release, then start it. No Rust needed.
#
#   curl -fsSL https://raw.githubusercontent.com/mehrad/optimux/main/install.sh | sh
#
# If omx is already installed, this just starts it. Options (as environment
# variables, or after `sh -s --` when piped):
#   --update         OMX_UPDATE=1        install the latest release even if omx is there
#   --version vX.Y.Z OMX_VERSION=vX.Y.Z  install that release instead of the latest
#   --dir PATH       OMX_INSTALL_DIR=... where to put omx (default ~/.local/bin)
#   --no-start       OMX_NO_START=1      don't start omx afterwards
set -eu

REPO="mehrad/optimux"
UPDATE="${OMX_UPDATE:-}"
VERSION="${OMX_VERSION:-}"
DIR="${OMX_INSTALL_DIR:-$HOME/.local/bin}"
NO_START="${OMX_NO_START:-}"

while [ $# -gt 0 ]; do
  case "$1" in
    --update) UPDATE=1 ;;
    --version) VERSION="${2:?--version needs a tag}"; shift ;;
    --dir) DIR="${2:?--dir needs a folder}"; shift ;;
    --no-start) NO_START=1 ;;
    -h|--help) sed -n '2,13p' "$0" 2>/dev/null | sed 's/^# \{0,1\}//'; exit 0 ;;
    *) echo "omx install: unknown option $1" >&2; exit 2 ;;
  esac
  shift
done

say() { printf '%s\n' "$*"; }
die() { printf 'omx install: %s\n' "$*" >&2; exit 1; }

start() {
  [ -n "$NO_START" ] && return 0
  # Piped into sh, stdin is the script: give omx the terminal instead
  if [ -t 1 ] && { : </dev/tty; } 2>/dev/null; then
    exec "$1" </dev/tty
  fi
  say "Run \`omx\` in a project folder to start."
}

if [ -z "$UPDATE" ] && [ -z "$VERSION" ] && existing=$(command -v omx 2>/dev/null); then
  say "omx is already installed at $existing."
  start "$existing"
  exit 0
fi

case "$(uname -s)" in
  Darwin) os=apple-darwin ;;
  Linux) os=unknown-linux-gnu ;;
  *) die "no prebuilt omx for $(uname -s); build it with: cargo install --git https://github.com/$REPO omx" ;;
esac
case "$(uname -m)" in
  x86_64|amd64) arch=x86_64 ;;
  arm64|aarch64) arch=aarch64 ;;
  *) die "no prebuilt omx for $(uname -m)" ;;
esac
# An Intel shell under Rosetta on an Apple silicon Mac: use the native build
if [ "$os" = apple-darwin ] && [ "$arch" = x86_64 ] &&
   [ "$(sysctl -n sysctl.proc_translated 2>/dev/null || echo 0)" = 1 ]; then
  arch=aarch64
fi
target="$arch-$os"

if [ -n "${OMX_DOWNLOAD_BASE:-}" ]; then
  base="$OMX_DOWNLOAD_BASE" # a mirror, or a local folder for testing
elif [ -n "$VERSION" ]; then
  base="https://github.com/$REPO/releases/download/$VERSION"
else
  base="https://github.com/$REPO/releases/latest/download"
fi
file="omx-$target.tar.gz"

if command -v curl >/dev/null 2>&1; then
  fetch() { curl -fsSL --retry 2 -o "$2" "$1"; }
elif command -v wget >/dev/null 2>&1; then
  fetch() { wget -q -O "$2" "$1"; }
else
  die "needs curl or wget"
fi

tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT INT TERM

say "Installing omx ${VERSION:-(latest)} for $target..."
fetch "$base/$file" "$tmp/$file" || die "couldn't download $base/$file"
fetch "$base/$file.sha256" "$tmp/$file.sha256" || die "couldn't download the checksum for $file"

want=$(awk '{print $1}' "$tmp/$file.sha256")
if command -v sha256sum >/dev/null 2>&1; then
  got=$(sha256sum "$tmp/$file" | awk '{print $1}')
else
  got=$(shasum -a 256 "$tmp/$file" | awk '{print $1}')
fi
[ -n "$want" ] && [ "$want" = "$got" ] || die "checksum mismatch for $file; nothing was installed"

tar -xzf "$tmp/$file" -C "$tmp"
mkdir -p "$DIR"
# Replace by rename, so a running omx keeps working
cp "$tmp/omx" "$DIR/.omx.new"
chmod 755 "$DIR/.omx.new"
mv -f "$DIR/.omx.new" "$DIR/omx"
rm -rf "$tmp"
say "Installed $("$DIR/omx" --version) to $DIR/omx."

case ":$PATH:" in
  *":$DIR:"*) ;;
  *)
    say "$DIR isn't on your PATH. Add it, e.g. in ~/.zshrc or ~/.bashrc:"
    say "  export PATH=\"$DIR:\$PATH\""
    ;;
esac

start "$DIR/omx"
