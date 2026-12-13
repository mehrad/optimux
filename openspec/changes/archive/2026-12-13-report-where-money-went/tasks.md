## 1. Data

- [x] 1.1 `ProjectSpend`, `ChatSpend` (agents at once, failed cost), `Day::cost_by_model`

## 2. Output

- [x] 2.1 Day bars split by model; "Where the money went" section
- [x] 2.2 Share bars in `omx usage`; `/cost` format and per-model bars; no negative zero

## 3. Verify

- [x] 3.1 `cargo fmt --all`, `cargo clippy --workspace --all-targets -- -D warnings`, `cargo test --workspace`
- [x] 3.2 pty runs on macOS against a copy of real usage: `omx report`, `omx usage`, `/cost`; `omx report` piped
