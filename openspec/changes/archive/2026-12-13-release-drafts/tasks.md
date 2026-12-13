## 1. Release

- [x] 1.1 release.yml: create the release as a draft; add the `publish` job
- [x] 1.2 `scripts/publish-release.sh`: check the 8 files, then publish and mark latest
- [x] 1.3 `scripts/release-mac.sh`: build, upload and publish from the Mac

## 2. Verify

- [x] 2.1 `openspec validate --all --strict`; both scripts pass `sh -n`
- [x] 2.2 `scripts/publish-release.sh v0.23.0` refused while the Apple Silicon files were missing
