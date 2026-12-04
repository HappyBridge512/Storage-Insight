# Storage Insight 2.0

Storage Insight is a native Windows desktop application for storage inventory,
read-only directory analysis, drive health, disk performance, duplicate
discovery, alerts, and report export. The supported application is the Rust
Cargo workspace binary, `storage-insight`.

The legacy Tauri/React/Python prototype has been removed. The Rust Cargo
workspace is the supported application and portable release.

## Features

- Physical disk and volume discovery, capacity, filesystem, and mapping.
- Cancellable Storage Analyzer scans, file-type summaries, treemap, and
  retained scan history.
- ATA/NVMe drive-health data where the device and controller expose it.
- Per-disk performance collection, charts, and bounded SQLite history.
- Size-first duplicate candidate filtering and streaming SHA-256 verification.
  Duplicate moves require explicit confirmation and a verified retained copy;
  files are sent to the Windows Recycle Bin, never permanently deleted.
- Persisted, deduplicated health and performance alerts.
- CSV, JSON, and standalone HTML reports.
- Validated settings, dark/light themes, Windows system tray, and optional
  per-user startup registration.

Hardware capabilities vary by disk, controller, driver, and permissions.
Metrics that cannot be collected are shown as unavailable; no hardware values
are simulated.

## Platform support

- Windows 10 and Windows 11, x64, for the supported release workflow.
- The minimum Windows build has not been independently established.
- Non-Windows builds can run workspace logic and tests but do not provide
  Windows hardware, tray, startup, Explorer, or native save-dialog features.

## Build and verification

Install stable Rust with the `x86_64-pc-windows-msvc` target, Visual Studio
Build Tools (MSVC), and a Windows 10/11 SDK. The SDK resource compiler is used
to embed the application icon and version metadata.

```powershell
cargo fmt --all -- --check
cargo check --workspace
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
cargo build --release -p storage-insight
git diff --check
```

Run the app in development with `cargo run -p storage-insight`.

## Portable release

The release is a portable ZIP; no installer framework or runtime download is
required.

```powershell
.\scripts\assert-release-ready.ps1
.\scripts\package-portable.ps1
```

The package is written to
`dist\Storage-Insight-2.0.0-windows-x64.zip`. The executable is
`target\release\storage-insight.exe`. The script refuses to overwrite an
existing versioned package.

## Data and logs

On Windows, application data is stored in `%APPDATA%\Storage Insight`:

- `storage-insight.db` — SQLite history and settings-related data.
- `config.toml` — validated user configuration.
- `storage-insight.log.YYYY-MM-DD` — daily application logs, pruned to a
  14-day retention window.

Reports are saved to the location selected by the user. Duplicate scanning is
read-only; Recycle Bin operations are user-confirmed and revalidate the file
before moving it.

## Documentation

- [Architecture](ARCHITECTURE.md)
- [Roadmap](ROADMAP.md)
- [Database](DATABASE.md)
- [Technology stack](TECH_STACK.md)
- [UI specification](UI_SPEC.md)
- [Release notes](RELEASE_NOTES.md)
