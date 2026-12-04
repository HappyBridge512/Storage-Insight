# Agent Instructions

- Treat the Rust Cargo workspace as the supported Storage Insight application.
  The Tauri/React/Python directories are a separate legacy prototype.
- Make small, verifiable changes and preserve existing behavior.
- UI code must not call Windows APIs or perform long-running work.
- Windows integration belongs in `si-windows`; SQLite repositories belong in
  `si-storage`; shared models and events belong in `si-core`.
- Filesystem scanning belongs in `si-scanner` and remains read-only. Duplicate
  management must require explicit confirmation and use the Recycle Bin.
- Keep background queues and parallelism bounded; make cancellation and
  shutdown explicit.
- Do not add simulated hardware values or success-shaped fallbacks.
- Update documentation when behavior or architecture changes.
- Before reporting, run:
  `cargo fmt --all -- --check`,
  `cargo check --workspace`,
  `cargo test --workspace`,
  `cargo clippy --workspace --all-targets -- -D warnings`,
  `cargo build --release -p storage-insight`, and `git diff --check`.
- The Windows portable release is produced with
  `.\scripts\package-portable.ps1`.
