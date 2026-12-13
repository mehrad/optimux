## Why

v0.23.0 was published with 6 of its 8 files: the Apple Silicon build failed on
the self-hosted runner (its bundled Node had gone missing). install.sh follows
releases/latest, so on Apple Silicon it found 0.23.0, had no file to download,
and stayed on 0.22.2. A release must not become the latest until every
platform's files are there.

## What Changes

- release.yml creates the release as a draft. A new `publish` job, after the
  Apple Silicon job, runs `scripts/publish-release.sh`: it checks all 8 files
  and only then publishes the release and marks it latest. A missing file
  fails the job and leaves the draft, so the previous version stays the latest.
- `scripts/release-mac.sh vX.Y.Z` does the Apple Silicon job by hand on the
  Mac: builds a clean checkout of the tag, uploads both files, and publishes
  if the release is then complete.
- Ships as `[ CHORE ]`: no release.

Out of scope: moving the Apple Silicon build off the self-hosted runner, and
changing install.sh.

## Capabilities

### New Capabilities

None.

### Modified Capabilities

- `release`: a release is published only when it is complete.

## Impact

`.github/workflows/release.yml`, `scripts/publish-release.sh` (new),
`scripts/release-mac.sh` (new).
