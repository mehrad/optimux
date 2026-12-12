#!/bin/sh
# Install the latest omx from GitHub Releases, then start it. No Rust needed.
#
#   curl -fsSL https://raw.githubusercontent.com/mehrad/optimux/main/install.sh | sh
#
# Run it again any time: it upgrades omx when there's a newer release, and
# just starts it when omx is up to date. Options (as environment variables,
# or after `sh -s --` when piped):
#   --version vX.Y.Z OMX_VERSION=vX.Y.Z  install that release instead of the latest
#   --dir PATH       OMX_INSTALL_DIR=... where to put omx (default ~/.local/bin)
#   --no-start       OMX_NO_START=1      don't start omx afterwards
set -eu

REPO="mehrad/optimux"
VERSION="${OMX_VERSION:-}"
DIR="${OMX_INSTALL_DIR:-$HOME/.local/bin}"
NO_START="${OMX_NO_START:-}"

while [ $# -gt 0 ]; do
  case "$1" in
    --update) ;; # the default now; kept so old commands still work
    --version) VERSION="${2:?--version needs a tag}"; shift ;;
    --dir) DIR="${2:?--dir needs a folder}"; shift ;;
    --no-start) NO_START=1 ;;
    -h|--help) sed -n '2,12p' "$0" 2>/dev/null | sed 's/^# \{0,1\}//'; exit 0 ;;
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

if command -v curl >/dev/null 2>&1; then
  fetch() { curl -fsSL --retry 2 -o "$2" "$1"; }
  # The latest release's tag, from where github.com/.../releases/latest leads
  latest_tag() {
    curl -fsSL --retry 2 -o /dev/null -w '%{url_effective}' "https://github.com/$REPO/releases/latest" |
      sed -n 's|.*/releases/tag/\(v[0-9][0-9A-Za-z.+-]*\)$|\1|p'
  }
elif command -v wget >/dev/null 2>&1; then
  fetch() { wget -q -O "$2" "$1"; }
  latest_tag() {
    wget -q -O - "https://api.github.com/repos/$REPO/releases/latest" |
      sed -n 's/.*"tag_name": *"\(v[^"]*\)".*/\1/p' | head -1
  }
else
  die "needs curl or wget"
fi

# The version of an installed omx ("omx 0.11.0" -> 0.11.0), or nothing
version_of() { "$1" --version 2>/dev/null | awk 'NR == 1 {print $2}'; }

# 0 when version $1 is newer than $2 (numbers only: 0.12.0 > 0.11.3)
newer() {
  awk -v a="$1" -v b="$2" 'BEGIN {
    n = split(a, x, "."); m = split(b, y, "."); if (m > n) n = m
    for (i = 1; i <= n; i++) { if (x[i] + 0 > y[i] + 0) exit 0; if (x[i] + 0 < y[i] + 0) exit 1 }
    exit 1 }'
}

# What's installed: on the PATH, else in the install folder
existing=$(command -v omx 2>/dev/null || true)
[ -z "$existing" ] && [ -x "$DIR/omx" ] && existing="$DIR/omx"
have=""
[ -n "$existing" ] && have=$(version_of "$existing")

tag="$VERSION"
if [ -z "$tag" ]; then
  tag=$(latest_tag 2>/dev/null || true)
  if [ -z "$tag" ]; then
    if [ -n "$existing" ]; then
      say "Couldn't check for a newer omx; starting omx ${have:-(installed)}."
      start "$existing"
      exit 0
    fi
    die "couldn't find the latest omx release at https://github.com/$REPO/releases"
  fi
fi
want="${tag#v}"

if [ -n "$have" ] && { [ "$have" = "$want" ] || { [ -z "$VERSION" ] && newer "$have" "$want"; }; }; then
  say "omx $have is up to date."
  start "$existing"
  exit 0
fi

if [ -n "${OMX_DOWNLOAD_BASE:-}" ]; then
  base="$OMX_DOWNLOAD_BASE" # a mirror, or a local folder for testing
else
  base="https://github.com/$REPO/releases/download/$tag"
fi
file="omx-$target.tar.gz"

tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT INT TERM

if [ -z "$have" ]; then
  say "Downloading omx $want for $target..."
elif [ -n "$VERSION" ] && newer "$have" "$want"; then
  say "Switching omx $have -> $want, as asked..."
else
  say "Upgrading omx $have -> $want..."
fi
if ! fetch "$base/$file" "$tmp/$file" 2>/dev/null; then
  # A new release's builds are added one by one, so the file for this
  # machine may not be there yet: keep the omx that's installed
  if [ -n "$existing" ]; then
    say "omx $want for $target isn't available yet (its build may still be running). Try again later."
    say "Starting omx ${have:-(installed)}."
    start "$existing"
    exit 0
  fi
  die "omx $want for $target isn't available yet (its build may still be running).
Try again later, or install an earlier release with --version (see https://github.com/$REPO/releases).
Couldn't download $base/$file"
fi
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
  *":$DIR:"*)
    # another omx earlier on the PATH would still run instead
    first=$(command -v omx 2>/dev/null || true)
    if [ -n "$first" ] && [ "$first" != "$DIR/omx" ]; then
      say "Note: $first ($(version_of "$first")) comes first on your PATH; remove it to use this one."
    fi
    ;;
  *)
    say "$DIR isn't on your PATH. Add it, e.g. in ~/.zshrc or ~/.bashrc:"
    say "  export PATH=\"$DIR:\$PATH\""
    ;;
esac

start "$DIR/omx"
