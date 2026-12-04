# Architecture

## Cargo workspace

- `si-core` contains shared models, configuration validation, health
  interpretation, performance math, navigation events, and report rendering.
- `si-windows` isolates Windows disk/volume APIs, health/performance IOCTLs,
  file identity, Recycle Bin operations, native dialogs, tray actions, and
  per-user startup registration.
- `si-scanner` performs read-only directory traversal and duplicate discovery.
  Directory results are sorted by parent path for indexed navigation; scan
  batches and progress are bounded.
- `si-monitor` is currently a minimal crate. The disk performance collector
  remains in `si-windows` because it directly calls Windows device APIs.
- `si-alerts` evaluates health and sustained performance conditions.
- `si-storage` owns SQLite migrations, repositories, batched writes, and
  retention cleanup.
- `si-ui` is the eframe application and coordinates page state and background
  work; Windows API calls and database SQL do not live in the UI.

The UI depends on shared models and adapter/repository interfaces. Windows
system calls remain in `si-windows`; SQLite access remains in `si-storage`.
The Tauri/React/Python directories are a separate older prototype and are not
part of the supported Rust release package.

## Background work and shutdown

Directory scans use four workers, an eight-batch bounded channel, and a
latest-value progress channel. Cancellation drains and discards queued batches
before joining workers, so a full channel cannot deadlock shutdown. Treemap
data is cached per directory/filter; selection and display sorting are bounded
to the largest 500 entries.

Duplicate hashing is streaming and uses configured bounded Rayon parallelism.
Health collection, report generation, and filesystem analysis run away from
the egui update loop. Performance sampling and SQLite persistence use bounded
channels and are stopped/joined on application shutdown. Analyzer and duplicate
workers are cancelled and joined; a confirmed Recycle Bin operation is allowed
to finish before shutdown. Logging uses a non-blocking writer and daily files
with a 14-day retention cleanup worker.

## Data safety

- Storage Analyzer traversal is read-only and does not follow directory
  symlinks or reparse points.
- Duplicate candidates are bucketed by file size before streaming SHA-256.
  Windows file IDs are used to recognize hard links when available.
- A selected duplicate move requires explicit confirmation, a verified
  independent retained copy, and revalidation of identity, size, and hash.
  Windows moves the file to the Recycle Bin; automatic and permanent deletion
  are not implemented.
- Hardware metrics are reported as unavailable when a device, controller, or
  driver does not expose them.

## Reports and platform boundary

Report data is queried and rendered on a worker; the Windows Save File dialog
and filesystem integrations are in `si-windows`. CSV and JSON are UTF-8;
HTML reports are self-contained. Reports are written only to a user-selected
path.

Hardware and shell integration are Windows-only. The release workflow targets
64-bit Windows 10/11; a minimum Windows build has not been established.
Controllers, RAID, USB bridges, and vendor drivers may hide health or
performance metrics.
