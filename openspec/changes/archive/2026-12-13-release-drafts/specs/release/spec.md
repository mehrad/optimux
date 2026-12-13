## MODIFIED Requirements

### Requirement: Every release has every platform

A release SHALL have a tar.gz and a .sha256 for Linux x86_64, Linux arm64, macOS Intel and macOS Apple Silicon. The installer then picks the one for the machine. A release SHALL stay a draft, and the previous release SHALL stay the latest, until all 8 files are attached.

#### Scenario: A release finishes

- **WHEN** the release workflow and the Apple Silicon job finish
- **THEN** the release has 8 files, is published and is the latest
- Checked by: `gh release view vX.Y.Z` after the release.

#### Scenario: A build is missing

- **WHEN** any platform's files are missing from a release
- **THEN** `scripts/publish-release.sh` fails, naming the missing files, and the release stays a draft
- Checked by: running `scripts/publish-release.sh v0.23.0` while its Apple Silicon files were missing (2026-12-13): it named both files and changed nothing.

#### Scenario: Building on the Mac by hand

- **WHEN** the self-hosted runner can't build and the maintainer runs `scripts/release-mac.sh vX.Y.Z` on an Apple Silicon Mac
- **THEN** the Apple Silicon files are uploaded and the release is published if it is then complete
- Checked by: the next release built this way.
