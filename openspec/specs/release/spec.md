# release Specification

## Purpose

How merged commits become versions and which files every release carries.

## Requirements

### Requirement: Commit types decide releases

Each push to main SHALL be released according to the non-merge commit subjects since the last tag:

- A `[ FEAT ]` commit bumps the minor version.
- Otherwise, a `[ FIX ]`, `[ PATCHSEC ]` or `[ PERF ]` commit bumps the patch version.
- Any other commit makes no release.

The release commit and tag come from the release bot. Pull requests never change the version.

#### Scenario: A feature merges

- **WHEN** a pull request with a `[ FEAT ]` commit merges into main at 0.22.2
- **THEN** 0.23.0 is tagged and built
- Checked by: the Auto release job summary on each push to main.

#### Scenario: Only docs merge

- **WHEN** only `[ DOCS ]` or `[ CHORE ]` commits merged since the last tag
- **THEN** no release is made
- Checked by: the Auto release job summary on each push to main.

### Requirement: Every release has every platform

A release SHALL have a tar.gz and a .sha256 for Linux x86_64, Linux arm64, macOS Intel and macOS Apple Silicon. The installer then picks the one for the machine.

#### Scenario: A release finishes

- **WHEN** the release workflow and the Apple Silicon job finish
- **THEN** the release has 8 files
- Checked by: `gh release view vX.Y.Z` after the release.
