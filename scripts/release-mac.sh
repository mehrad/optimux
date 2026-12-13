#!/bin/sh
# Build the Apple Silicon file of an omx release on this Mac, add it to the
# release, and publish the release if every platform's files are then there.
# The same as release.yml's mac-arm64 job, for when the self-hosted runner is
# off or broken. Needs an Apple Silicon Mac, rustup and gh signed in.
#   scripts/release-mac.sh vX.Y.Z
set -eu
tag=${1:?usage: scripts/release-mac.sh vX.Y.Z}
repo=${GH_REPO:-mehrad/optimux}
[ "$(uname -s)/$(uname -m)" = Darwin/arm64 ] || { echo "Run this on an Apple Silicon Mac." >&2; exit 1; }
here=$(cd "$(dirname "$0")/.." && pwd)
work=$(mktemp -d)
trap 'git -C "$here" worktree remove --force "$work/src" >/dev/null 2>&1 || true; rm -rf "$work"' EXIT
git -C "$here" fetch -q origin tag "$tag"
# a clean checkout of the tag, whatever state this one is in
git -C "$here" worktree add -q --detach "$work/src" "$tag"
cd "$work/src"
version=$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)
[ "v$version" = "$tag" ] || { echo "$tag doesn't match version $version in Cargo.toml" >&2; exit 1; }
# shared with the normal checkout, so only what changed is rebuilt
CARGO_TARGET_DIR=${CARGO_TARGET_DIR:-$here/target} cargo build --release --locked -p omx
bin=${CARGO_TARGET_DIR:-$here/target}/release/omx
file "$bin" | grep -q arm64
name=omx-aarch64-apple-darwin
mkdir "$work/dist"
tar -C "$(dirname "$bin")" -czf "$work/dist/$name.tar.gz" omx
(cd "$work/dist" && shasum -a 256 "$name.tar.gz" > "$name.tar.gz.sha256")
"$bin" --version
gh release upload "$tag" "$work"/dist/* --clobber --repo "$repo"
GH_REPO=$repo "$here/scripts/publish-release.sh" "$tag"
