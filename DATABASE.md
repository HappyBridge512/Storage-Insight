# Database

SQLite access is isolated in `si-storage`. On Windows, the database is
`%APPDATA%\Storage Insight\storage-insight.db`; the configuration file is
separate at `%APPDATA%\Storage Insight\config.toml`.

Connections enable foreign keys and WAL mode. Startup applies versioned
migrations transactionally and runs `PRAGMA integrity_check`. Initialization or
integrity failures are surfaced to the user and logged; the application stops
instead of continuing with an unverified database.

## Schema and migrations

`schema_migrations` records the applied schema version. The current schema
version is 5:

1. Inventory, SMART snapshots, disk metrics, scan sessions/entries, alerts,
   settings, and initial indexes.
2. Scan history counters and start-time index.
3. Health snapshots and health-alert records with drive/time and active
   condition indexes.
4. Performance samples with disk/time and time indexes.
5. Alert episodes with condition deduplication, acknowledgement, source, metric,
   occurrence, and resolution fields.

Declared foreign keys use cascades for dependent scan and health/performance
records. A partial unique index prevents duplicate active alert conditions.
Schema changes belong in `si-storage` migrations; do not modify the database
from UI code.

## Retention and access patterns

Performance samples, health snapshots, and alerts are pruned according to
validated retention settings. Performance writes are batched in transactions.
Performance and report-history reads have explicit result limits to bound
memory use. Scan history stores summaries rather than a full filesystem
snapshot; it is user-managed and the UI offers deletion of individual records
or records older than 30 days. Scan history has no automatic retention policy.

Configuration values are persisted atomically in TOML rather than the
`settings` table. Report history is read from existing repositories; generated
report files are saved only to a user-selected path and are not stored in the
database.
