#!/bin/sh
# Publish a draft omx release once it has all 8 files: a tar.gz and a
# .sha256 for each platform install.sh supports. Fails, and leaves the
# release a draft, when any is missing. Used by release.yml and
# scripts/release-mac.sh. Needs gh signed in (GH_TOKEN in CI).
#   scripts/publish-release.sh vX.Y.Z
set -eu
tag=${1:?usage: scripts/publish-release.sh vX.Y.Z}
repo=${GH_REPO:-mehrad/optimux}
targets="x86_64-unknown-linux-gnu aarch64-unknown-linux-gnu x86_64-apple-darwin aarch64-apple-darwin"
have=$(gh release view "$tag" --repo "$repo" --json assets --jq '.assets[].name')
missing=""
for t in $targets; do
  for f in "omx-$t.tar.gz" "omx-$t.tar.gz.sha256"; do
    printf '%s\n' "$have" | grep -qx "$f" || missing="$missing $f"
  done
done
if [ -n "$missing" ]; then
  echo "::error::$tag is missing:$missing. It stays a draft; the previous release is still the latest."
  exit 1
fi
gh release edit "$tag" --repo "$repo" --draft=false --latest
echo "Published $tag with all 8 files."
