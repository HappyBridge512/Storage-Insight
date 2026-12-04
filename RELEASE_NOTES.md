# Storage Insight 2.0.0

Storage Insight is a native Windows application for storage inventory,
read-only directory analysis, drive health, disk performance, duplicate
discovery, alerts, and report export.

## Safety and data

- Filesystem analysis is read-only. Duplicate files are never removed
  automatically; moving a selected copy to the Recycle Bin requires explicit
  confirmation and a verified retained copy.
- Hardware metrics depend on the disk, controller, and Windows driver. Values
  that cannot be collected are reported as unavailable.
- Configuration, database, and rolling logs are stored in
  `%APPDATA%\Storage Insight`.

## Platform and distribution

- The portable release is built for 64-bit Windows using the MSVC Rust target.
- The ZIP contains `storage-insight.exe`, this file, the README, and build
  information. No installer is required.
- System tray, Windows startup integration, Explorer operations, hardware
  diagnostics, and native save dialogs are Windows-only.
