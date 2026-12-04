# UI Specification

## Visual system

- Dark and light themes are persisted in the validated TOML configuration.
- Navigation uses a compact left rail; the title bar and status line provide
  application context.
- Technical identifiers and raw values use monospaced text where appropriate.
- Status colors distinguish healthy, information, warning, critical, and
  unavailable values.
- Loading, empty, unsupported, and error states should remain explicit. Missing
  metrics are never rendered as measured zeroes.

## Pages

- **Dashboard** — disk and volume inventory, health summary, monitoring state,
  active alerts, current disk activity, and recent events.
- **Storage Analyzer** — read-only cancellable scan, cached treemap, largest
  files/folders, file types, and retained scan summaries.
- **Drive Health** — provider support and device-reported ATA/NVMe values.
- **Performance** — live per-disk rates, selected history range, pause/resume,
  and sampling interval.
- **File Intelligence** — size-first duplicate discovery, verified content
  groups, and explicitly confirmed Recycle Bin moves.
- **Alerts Center** — persisted events, severity/device filtering,
  acknowledgement, and retention.
- **Export & Reports** — inventory, analysis, duplicates, health, performance,
  and alert reports in CSV, JSON, or standalone HTML.
- **Settings** — theme, monitoring and alert thresholds, retention, duplicate
  scan limits, startup, and close-to-tray behavior.

The application targets Windows 10/11 x64. System tray, Windows startup,
Explorer actions, health/performance hardware providers, and native save
dialogs are unavailable on other platforms. Hardware limitations are reported
as unavailable rather than replaced by decorative metrics.
