# Roadmap

Storage Insight 2.0 implementation phases:

1. **Foundation** — implemented: Rust workspace, native UI, validated
   configuration, persistent tracing, and transactional SQLite migrations.
2. **Disk Discovery** — implemented: Windows physical disks, volumes, capacity,
   filesystem data, and disk-to-volume mapping.
3. **Storage Analyzer** — implemented: read-only scans, cancellation, progress,
   folder summaries, treemap, and scan history.
4. **Drive Health** — implemented for supported interfaces: ATA/NVMe
   diagnostics and persisted snapshots.
5. **Performance Monitor** — implemented: real Windows disk activity, per-disk
   rates, charts, alerts, and bounded SQLite history.
6. **Advanced Features** — implemented: duplicate discovery and guarded
   Recycle Bin moves, Alerts Center, system tray, reports, and settings.
7. **Release readiness** — current stabilization work: reliability fixes,
   bounded scans, portable Windows packaging, documentation, automated
   verification, and Windows smoke testing.

No subsequent development phase is included in this roadmap.
