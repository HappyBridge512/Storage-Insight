# Technology Stack

| Area | Technology |
|---|---|
| Language | Rust 2021; workspace MSRV declared as 1.77 |
| Desktop UI | egui + eframe 0.29 |
| Rendering | wgpu |
| Windows integration | windows-rs 0.58, tray-icon, winreg |
| Background work | bounded standard-library threads/channels; Rayon for bounded hashing |
| Database | SQLite via rusqlite 0.32 with bundled SQLite |
| Serialization | Serde, serde_json, TOML |
| Logging | tracing + tracing-subscriber + daily tracing-appender |
| Charts | egui_plot 0.29 |
| Error handling | anyhow, thiserror |
| Windows resources | winres and the Windows SDK resource compiler |
| Release format | portable ZIP for x86_64-pc-windows-msvc |

Tokio is present in the workspace dependency catalog but is not used by the
current application runtime. Disk monitoring and storage work use bounded
threads and channels.
