use anyhow::{Context, Result};
use rusqlite::{Connection, OptionalExtension};
use si_core::models::{DiskPerformanceSample, DriveHealthReport, HealthStatus};
use std::path::{Path, PathBuf};

pub struct Database {
    connection: Connection,
    path: PathBuf,
}

#[derive(Debug, Clone)]
pub struct ScanHistoryRecord {
    pub id: String,
    pub root_path: String,
    pub started_at: String,
    pub completed_at: Option<String>,
    pub status: String,
    pub files_processed: u64,
    pub directories_processed: u64,
    pub total_size: u64,
    pub error_count: u64,
    pub elapsed_ms: u64,
}

pub struct ScanUpdate {
    pub status: String,
    pub files_processed: u64,
    pub directories_processed: u64,
    pub total_size: u64,
    pub error_count: u64,
    pub elapsed_ms: u64,
}

#[derive(Debug, Clone)]
pub struct HealthHistoryRecord {
    pub captured_at: String,
    pub health: String,
    pub temperature_celsius: Option<f64>,
    pub percentage_used: Option<u8>,
    pub available_spare: Option<u8>,
    pub media_errors: Option<String>,
}

#[derive(Debug, Clone)]
pub struct HealthAlertRecord {
    pub condition_key: String,
    pub drive_id: String,
    pub severity: String,
    pub explanation: String,
    pub source: String,
}

#[derive(Debug, Clone)]
pub struct AlertEventInput {
    pub condition_key: String,
    pub severity: String,
    pub category: String,
    pub device_id: Option<String>,
    pub explanation: String,
    pub source: String,
    pub metric_value: Option<String>,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct AlertHistoryRecord {
    pub id: String,
    pub condition_key: String,
    pub severity: String,
    pub category: String,
    pub device_id: Option<String>,
    pub explanation: String,
    pub source: String,
    pub metric_value: Option<String>,
    pub occurred_at: String,
    pub last_seen_at: String,
    pub resolved_at: Option<String>,
    pub acknowledged: bool,
    pub active: bool,
    pub occurrences: u64,
}

impl Database {
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref();
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).with_context(|| {
                format!("failed to create database directory {}", parent.display())
            })?;
        }

        let connection = Connection::open(path)
            .with_context(|| format!("failed to open SQLite database {}", path.display()))?;
        connection.execute_batch(
            r#"
            PRAGMA foreign_keys = ON;
            PRAGMA journal_mode = WAL;
            CREATE TABLE IF NOT EXISTS schema_migrations (
                version INTEGER PRIMARY KEY,
                applied_at TEXT NOT NULL
            );
            "#,
        )?;

        let version = 5;
        let current_version: i64 = connection.query_row(
            "SELECT COALESCE(MAX(version), 0) FROM schema_migrations",
            [],
            |row| row.get(0),
        )?;
        if current_version > version {
            anyhow::bail!(
                "database schema version {} is newer than this application supports ({})",
                current_version,
                version
            );
        }
        if current_version < version {
            let transaction = connection.unchecked_transaction()?;
            if current_version < 1 {
                apply_migration_1(&transaction)?;
            }
            if current_version < 2 {
                apply_migration_2(&transaction)?;
            }
            if current_version < 3 {
                apply_migration_3(&transaction)?;
            }
            if current_version < 4 {
                apply_migration_4(&transaction)?;
            }
            if current_version < 5 {
                apply_migration_5(&transaction)?;
            }
            transaction.execute(
                "INSERT INTO schema_migrations(version, applied_at) VALUES (?1, ?2)",
                rusqlite::params![version, chrono_timestamp()],
            )?;
            transaction.commit()?;
        }

        let integrity =
            connection.query_row("PRAGMA integrity_check", [], |row| row.get::<_, String>(0))?;
        if integrity != "ok" {
            anyhow::bail!("SQLite integrity check failed: {}", integrity);
        }

        Ok(Self {
            connection,
            path: path.to_path_buf(),
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn integrity_check(&self) -> Result<String> {
        Ok(self
            .connection
            .query_row("PRAGMA integrity_check", [], |row| row.get(0))?)
    }

    pub fn create_scan(&self, id: &str, root_path: &Path) -> Result<()> {
        self.connection.execute(
            "INSERT INTO scan_history(id, root_path, started_at, status) VALUES (?1, ?2, ?3, 'running')",
            rusqlite::params![id, root_path.to_string_lossy(), chrono_timestamp()],
        )?;
        Ok(())
    }

    pub fn update_scan(&self, id: &str, update: &ScanUpdate, completed: bool) -> Result<()> {
        if completed {
            self.connection.execute(
                r#"UPDATE scan_history SET
                    completed_at=?2, status=?3, files_processed=?4,
                    directories_processed=?5, total_size=?6, error_count=?7,
                    elapsed_ms=?8
                   WHERE id=?1"#,
                rusqlite::params![
                    id,
                    chrono_timestamp(),
                    update.status,
                    update.files_processed as i64,
                    update.directories_processed as i64,
                    update.total_size as i64,
                    update.error_count as i64,
                    update.elapsed_ms as i64
                ],
            )?;
        } else {
            self.connection.execute(
                r#"UPDATE scan_history SET
                    status=?2, files_processed=?3, directories_processed=?4,
                    total_size=?5, error_count=?6, elapsed_ms=?7
                   WHERE id=?1"#,
                rusqlite::params![
                    id,
                    update.status,
                    update.files_processed as i64,
                    update.directories_processed as i64,
                    update.total_size as i64,
                    update.error_count as i64,
                    update.elapsed_ms as i64
                ],
            )?;
        }
        Ok(())
    }

    pub fn list_scans(&self) -> Result<Vec<ScanHistoryRecord>> {
        let mut statement = self.connection.prepare(
            r#"SELECT id, root_path, started_at, completed_at, status,
                      files_processed, directories_processed, total_size,
                      error_count, elapsed_ms
               FROM scan_history
               ORDER BY started_at DESC
               LIMIT 100"#,
        )?;
        let rows = statement.query_map([], |row| {
            Ok(ScanHistoryRecord {
                id: row.get(0)?,
                root_path: row.get(1)?,
                started_at: row.get(2)?,
                completed_at: row.get(3)?,
                status: row.get(4)?,
                files_processed: row.get::<_, i64>(5)? as u64,
                directories_processed: row.get::<_, i64>(6)? as u64,
                total_size: row.get::<_, i64>(7)? as u64,
                error_count: row.get::<_, i64>(8)? as u64,
                elapsed_ms: row.get::<_, i64>(9)? as u64,
            })
        })?;
        let mut records = Vec::new();
        for row in rows {
            records.push(row?);
        }
        Ok(records)
    }

    pub fn delete_scan(&self, id: &str) -> Result<()> {
        self.connection
            .execute("DELETE FROM scan_history WHERE id=?1", [id])?;
        Ok(())
    }

    pub fn delete_old_scans(&self, retention_days: u32) -> Result<u64> {
        let cutoff =
            (chrono::Utc::now() - chrono::Duration::days(i64::from(retention_days))).to_rfc3339();
        let count = self.connection.execute(
            "DELETE FROM scan_history WHERE started_at < ?1",
            [cutoff.as_str()],
        )?;
        Ok(count as u64)
    }

    pub fn save_health_report(&self, report: &DriveHealthReport) -> Result<()> {
        let payload = serde_json::to_string(report)?;
        let id = format!(
            "{}:{}",
            report.drive_id,
            report.collected_at.timestamp_millis()
        );
        let identity = health_identity(report);
        let temperature = report
            .nvme
            .as_ref()
            .and_then(|log| log.temperature_celsius.map(f64::from));
        let percentage_used = report.nvme.as_ref().map(|log| log.percentage_used);
        let available_spare = report.nvme.as_ref().map(|log| log.available_spare_percent);
        let media_errors = report
            .nvme
            .as_ref()
            .map(|log| log.media_and_data_integrity_errors.to_string());
        self.connection.execute(
            r#"INSERT INTO health_snapshots(
                    id, drive_id, identity, collected_at, health, temperature_celsius,
                    percentage_used, available_spare, media_errors, raw_json
                ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)"#,
            rusqlite::params![
                id,
                report.drive_id,
                identity,
                report.collected_at.to_rfc3339(),
                health_status_name(report.assessment.status),
                temperature,
                percentage_used,
                available_spare,
                media_errors,
                payload
            ],
        )?;
        Ok(())
    }

    pub fn health_history(&self, drive_id: &str) -> Result<Vec<HealthHistoryRecord>> {
        let mut statement = self.connection.prepare(
            r#"SELECT collected_at, health, temperature_celsius, percentage_used,
                      available_spare, media_errors
               FROM health_snapshots
               WHERE drive_id=?1
               ORDER BY collected_at DESC LIMIT 300"#,
        )?;
        let rows = statement.query_map([drive_id], |row| {
            Ok(HealthHistoryRecord {
                captured_at: row.get(0)?,
                health: row.get(1)?,
                temperature_celsius: row.get(2)?,
                percentage_used: row.get(3)?,
                available_spare: row.get(4)?,
                media_errors: row.get(5)?,
            })
        })?;
        let mut history = Vec::new();
        for row in rows {
            history.push(row?);
        }
        history.reverse();
        Ok(history)
    }

    pub fn health_reports_since(
        &self,
        since: chrono::DateTime<chrono::Utc>,
        limit: u32,
    ) -> Result<Vec<DriveHealthReport>> {
        let mut statement = self.connection.prepare(
            r#"SELECT raw_json FROM health_snapshots
               WHERE collected_at>=?1
               ORDER BY collected_at DESC LIMIT ?2"#,
        )?;
        let rows = statement.query_map(
            rusqlite::params![since.to_rfc3339(), limit.min(10_000)],
            |row| row.get::<_, String>(0),
        )?;
        let mut reports = rows
            .map(|row| {
                let json = row?;
                serde_json::from_str(&json).context("invalid stored drive health snapshot")
            })
            .collect::<Result<Vec<DriveHealthReport>>>()?;
        reports.reverse();
        Ok(reports)
    }

    pub fn upsert_health_alert(&self, alert: &HealthAlertRecord) -> Result<bool> {
        let transaction = self.connection.unchecked_transaction()?;
        let existing_active: Option<bool> = transaction
            .query_row(
                "SELECT active FROM health_alerts WHERE condition_key=?1",
                [&alert.condition_key],
                |row| row.get::<_, i64>(0).map(|value| value != 0),
            )
            .optional()?;
        let is_new_episode = existing_active != Some(true);
        let now = chrono_timestamp();
        transaction.execute(
            r#"INSERT INTO health_alerts(
                    condition_key, drive_id, severity, explanation, source,
                    active, opened_at, last_seen_at, resolved_at, occurrences
                ) VALUES (?1, ?2, ?3, ?4, ?5, 1, ?6, ?6, NULL, 1)
                ON CONFLICT(condition_key) DO UPDATE SET
                    severity=excluded.severity,
                    explanation=excluded.explanation,
                    source=excluded.source,
                    active=1,
                    opened_at=CASE WHEN health_alerts.active=0 THEN excluded.opened_at
                                   ELSE health_alerts.opened_at END,
                    last_seen_at=excluded.last_seen_at,
                    resolved_at=NULL,
                    occurrences=health_alerts.occurrences +
                        CASE WHEN health_alerts.active=0 THEN 1 ELSE 0 END"#,
            rusqlite::params![
                alert.condition_key,
                alert.drive_id,
                alert.severity,
                alert.explanation,
                alert.source,
                now
            ],
        )?;
        transaction.commit()?;
        Ok(is_new_episode)
    }

    pub fn resolve_health_alerts(&self, drive_id: &str) -> Result<()> {
        self.connection.execute(
            "UPDATE health_alerts SET active=0, resolved_at=?2 WHERE drive_id=?1 AND active=1",
            rusqlite::params![drive_id, chrono_timestamp()],
        )?;
        Ok(())
    }

    pub fn reconcile_health_alerts(
        &self,
        drive_id: &str,
        active_conditions: &[String],
    ) -> Result<()> {
        let transaction = self.connection.unchecked_transaction()?;
        if active_conditions.is_empty() {
            transaction.execute(
                "UPDATE health_alerts SET active=0, resolved_at=?2 WHERE drive_id=?1 AND active=1",
                rusqlite::params![drive_id, chrono_timestamp()],
            )?;
        } else {
            let placeholders = std::iter::repeat("?")
                .take(active_conditions.len())
                .collect::<Vec<_>>()
                .join(",");
            let sql = format!(
                "UPDATE health_alerts SET active=0, resolved_at=?2 WHERE drive_id=?1 AND active=1 AND condition_key NOT IN ({placeholders})"
            );
            let mut values: Vec<&dyn rusqlite::ToSql> =
                Vec::with_capacity(active_conditions.len() + 2);
            values.push(&drive_id);
            let now = chrono_timestamp();
            values.push(&now);
            for condition in active_conditions {
                values.push(condition);
            }
            transaction.execute(&sql, values.as_slice())?;
        }
        transaction.commit()?;
        Ok(())
    }

    pub fn delete_old_health_snapshots(&self, retention_days: u32) -> Result<u64> {
        let cutoff =
            (chrono::Utc::now() - chrono::Duration::days(i64::from(retention_days))).to_rfc3339();
        let deleted = self.connection.execute(
            "DELETE FROM health_snapshots WHERE collected_at < ?1",
            [cutoff.as_str()],
        )?;
        Ok(deleted as u64)
    }

    pub fn upsert_alert_event(&self, alert: &AlertEventInput) -> Result<bool> {
        let transaction = self.connection.unchecked_transaction()?;
        let now = chrono_timestamp();
        let active_id: Option<String> = transaction
            .query_row(
                "SELECT id FROM alert_events WHERE condition_key=?1 AND active=1",
                [&alert.condition_key],
                |row| row.get(0),
            )
            .optional()?;
        let new_episode = active_id.is_none();
        if let Some(id) = active_id {
            transaction.execute(
                r#"UPDATE alert_events SET severity=?2, category=?3, device_id=?4,
                    explanation=?5, source=?6, metric_value=?7, last_seen_at=?8,
                    occurrences=occurrences+1
                   WHERE id=?1 AND active=1"#,
                rusqlite::params![
                    id,
                    alert.severity,
                    alert.category,
                    alert.device_id,
                    alert.explanation,
                    alert.source,
                    alert.metric_value,
                    now
                ],
            )?;
        } else {
            transaction.execute(
                r#"INSERT INTO alert_events(
                    id, condition_key, severity, category, device_id, explanation,
                    source, metric_value, occurred_at, last_seen_at, resolved_at,
                    acknowledged, active, occurrences
                ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?9, NULL, 0, 1, 1)"#,
                rusqlite::params![
                    uuid::Uuid::new_v4().to_string(),
                    alert.condition_key,
                    alert.severity,
                    alert.category,
                    alert.device_id,
                    alert.explanation,
                    alert.source,
                    alert.metric_value,
                    now
                ],
            )?;
        }
        transaction.commit()?;
        Ok(new_episode)
    }

    pub fn resolve_alert_event(&self, condition_key: &str) -> Result<bool> {
        let changed = self.connection.execute(
            "UPDATE alert_events SET active=0, resolved_at=?2 WHERE condition_key=?1 AND active=1",
            rusqlite::params![condition_key, chrono_timestamp()],
        )?;
        Ok(changed > 0)
    }

    pub fn list_alert_events(&self, limit: u32) -> Result<Vec<AlertHistoryRecord>> {
        let mut statement = self.connection.prepare(
            r#"SELECT id, condition_key, severity, category, device_id, explanation,
                      source, metric_value, occurred_at, last_seen_at, resolved_at,
                      acknowledged, active, occurrences
               FROM alert_events
               ORDER BY occurred_at DESC
               LIMIT ?1"#,
        )?;
        let rows = statement.query_map([limit.min(10_000)], |row| {
            Ok(AlertHistoryRecord {
                id: row.get(0)?,
                condition_key: row.get(1)?,
                severity: row.get(2)?,
                category: row.get(3)?,
                device_id: row.get(4)?,
                explanation: row.get(5)?,
                source: row.get(6)?,
                metric_value: row.get(7)?,
                occurred_at: row.get(8)?,
                last_seen_at: row.get(9)?,
                resolved_at: row.get(10)?,
                acknowledged: row.get::<_, i64>(11)? != 0,
                active: row.get::<_, i64>(12)? != 0,
                occurrences: row.get::<_, i64>(13)? as u64,
            })
        })?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .context("failed to read alert history")
    }

    pub fn acknowledge_alert_event(&self, id: &str) -> Result<bool> {
        let changed = self.connection.execute(
            "UPDATE alert_events SET acknowledged=1 WHERE id=?1 AND acknowledged=0",
            [id],
        )?;
        Ok(changed > 0)
    }

    pub fn alert_counts(&self) -> Result<(u64, u64)> {
        self.connection
            .query_row(
                r#"SELECT
                    SUM(CASE WHEN severity='critical' AND active=1 THEN 1 ELSE 0 END),
                    SUM(CASE WHEN acknowledged=0 THEN 1 ELSE 0 END)
                   FROM alert_events"#,
                [],
                |row| {
                    Ok((
                        row.get::<_, Option<i64>>(0)?.unwrap_or(0) as u64,
                        row.get::<_, Option<i64>>(1)?.unwrap_or(0) as u64,
                    ))
                },
            )
            .context("failed to count alerts")
    }

    pub fn delete_old_alert_events(&self, retention_days: u32) -> Result<u64> {
        let cutoff =
            (chrono::Utc::now() - chrono::Duration::days(i64::from(retention_days))).to_rfc3339();
        let deleted = self.connection.execute(
            "DELETE FROM alert_events WHERE occurred_at < ?1 AND active=0",
            [cutoff.as_str()],
        )?;
        Ok(deleted as u64)
    }

    pub fn save_performance_samples(&self, samples: &[DiskPerformanceSample]) -> Result<()> {
        if samples.is_empty() {
            return Ok(());
        }
        let transaction = self.connection.unchecked_transaction()?;
        {
            let mut statement = transaction.prepare_cached(
                r#"INSERT INTO performance_samples(
                    disk_id, sampled_at, read_bytes_per_second, write_bytes_per_second,
                    read_iops, write_iops, total_iops, active_time_percent,
                    read_response_time_ms, write_response_time_ms,
                    average_response_time_ms, queue_length, error
                ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)"#,
            )?;
            for sample in samples {
                statement.execute(rusqlite::params![
                    sample.disk_id,
                    sample.sampled_at.to_rfc3339(),
                    sample.read_bytes_per_second,
                    sample.write_bytes_per_second,
                    sample.read_iops,
                    sample.write_iops,
                    sample.total_iops,
                    sample.active_time_percent,
                    sample.read_response_time_ms,
                    sample.write_response_time_ms,
                    sample.average_response_time_ms,
                    sample.queue_length,
                    sample.error
                ])?;
            }
        }
        transaction.commit()?;
        Ok(())
    }

    pub fn performance_history(
        &self,
        disk_id: &str,
        since: chrono::DateTime<chrono::Utc>,
        limit: u32,
    ) -> Result<Vec<DiskPerformanceSample>> {
        let mut statement = self.connection.prepare(
            r#"SELECT disk_id, sampled_at, read_bytes_per_second, write_bytes_per_second,
                      read_iops, write_iops, total_iops, active_time_percent,
                      read_response_time_ms, write_response_time_ms,
                      average_response_time_ms, queue_length, error
               FROM performance_samples
               WHERE disk_id=?1 AND sampled_at>=?2
               ORDER BY sampled_at DESC
               LIMIT ?3"#,
        )?;
        let rows = statement.query_map(
            rusqlite::params![disk_id, since.to_rfc3339(), limit.min(10_000)],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, Option<f64>>(2)?,
                    row.get::<_, Option<f64>>(3)?,
                    row.get::<_, Option<f64>>(4)?,
                    row.get::<_, Option<f64>>(5)?,
                    row.get::<_, Option<f64>>(6)?,
                    row.get::<_, Option<f64>>(7)?,
                    row.get::<_, Option<f64>>(8)?,
                    row.get::<_, Option<f64>>(9)?,
                    row.get::<_, Option<f64>>(10)?,
                    row.get::<_, Option<f64>>(11)?,
                    row.get::<_, Option<String>>(12)?,
                ))
            },
        )?;
        let mut samples = rows
            .map(|row| {
                let (
                    disk_id,
                    sampled_at,
                    read_bytes_per_second,
                    write_bytes_per_second,
                    read_iops,
                    write_iops,
                    total_iops,
                    active_time_percent,
                    read_response_time_ms,
                    write_response_time_ms,
                    average_response_time_ms,
                    queue_length,
                    error,
                ) = row?;
                Ok(DiskPerformanceSample {
                    disk_id,
                    sampled_at: chrono::DateTime::parse_from_rfc3339(&sampled_at)?
                        .with_timezone(&chrono::Utc),
                    read_bytes_per_second,
                    write_bytes_per_second,
                    read_iops,
                    write_iops,
                    total_iops,
                    active_time_percent,
                    read_response_time_ms,
                    write_response_time_ms,
                    average_response_time_ms,
                    queue_length,
                    error,
                })
            })
            .collect::<Result<Vec<_>>>()?;
        samples.reverse();
        Ok(samples)
    }

    pub fn performance_history_all(
        &self,
        since: chrono::DateTime<chrono::Utc>,
        limit: u32,
    ) -> Result<Vec<DiskPerformanceSample>> {
        let mut statement = self.connection.prepare(
            r#"SELECT disk_id, sampled_at, read_bytes_per_second, write_bytes_per_second,
                      read_iops, write_iops, total_iops, active_time_percent,
                      read_response_time_ms, write_response_time_ms,
                      average_response_time_ms, queue_length, error
               FROM performance_samples
               WHERE sampled_at>=?1
               ORDER BY sampled_at DESC
               LIMIT ?2"#,
        )?;
        let rows = statement.query_map(
            rusqlite::params![since.to_rfc3339(), limit.min(100_000)],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, Option<f64>>(2)?,
                    row.get::<_, Option<f64>>(3)?,
                    row.get::<_, Option<f64>>(4)?,
                    row.get::<_, Option<f64>>(5)?,
                    row.get::<_, Option<f64>>(6)?,
                    row.get::<_, Option<f64>>(7)?,
                    row.get::<_, Option<f64>>(8)?,
                    row.get::<_, Option<f64>>(9)?,
                    row.get::<_, Option<f64>>(10)?,
                    row.get::<_, Option<f64>>(11)?,
                    row.get::<_, Option<String>>(12)?,
                ))
            },
        )?;
        let mut samples = rows
            .map(|row| {
                let (
                    disk_id,
                    sampled_at,
                    read_bytes_per_second,
                    write_bytes_per_second,
                    read_iops,
                    write_iops,
                    total_iops,
                    active_time_percent,
                    read_response_time_ms,
                    write_response_time_ms,
                    average_response_time_ms,
                    queue_length,
                    error,
                ) = row?;
                Ok(DiskPerformanceSample {
                    disk_id,
                    sampled_at: chrono::DateTime::parse_from_rfc3339(&sampled_at)?
                        .with_timezone(&chrono::Utc),
                    read_bytes_per_second,
                    write_bytes_per_second,
                    read_iops,
                    write_iops,
                    total_iops,
                    active_time_percent,
                    read_response_time_ms,
                    write_response_time_ms,
                    average_response_time_ms,
                    queue_length,
                    error,
                })
            })
            .collect::<Result<Vec<_>>>()?;
        samples.reverse();
        Ok(samples)
    }

    pub fn delete_old_performance_samples(&self, retention_days: u32) -> Result<u64> {
        let cutoff =
            (chrono::Utc::now() - chrono::Duration::days(i64::from(retention_days))).to_rfc3339();
        let deleted = self.connection.execute(
            "DELETE FROM performance_samples WHERE sampled_at < ?1",
            [cutoff.as_str()],
        )?;
        Ok(deleted as u64)
    }
}

fn health_identity(report: &DriveHealthReport) -> String {
    let slot = format!("slot:{}", report.drive_id);
    if let Some(serial) = report
        .serial
        .as_deref()
        .filter(|serial| !serial.trim().is_empty())
    {
        return format!("{slot}|serial:{serial}");
    }

    format!(
        "{slot}|model:{}|bus:{}|capacity:{}",
        report.model.as_deref().unwrap_or("unknown"),
        report.bus_type,
        report
            .capacity_bytes
            .map_or_else(|| "unknown".to_owned(), |value| value.to_string())
    )
}

fn health_status_name(status: HealthStatus) -> &'static str {
    match status {
        HealthStatus::Healthy => "healthy",
        HealthStatus::Warning => "warning",
        HealthStatus::Critical => "critical",
        HealthStatus::Unknown => "unknown",
        HealthStatus::Unsupported => "unsupported",
    }
}

fn apply_migration_1(connection: &Connection) -> Result<()> {
    connection.execute_batch(
        r#"
        CREATE TABLE IF NOT EXISTS drives (
            id TEXT PRIMARY KEY,
            name TEXT NOT NULL,
            interface TEXT NOT NULL,
            health TEXT NOT NULL,
            capacity_bytes INTEGER
        );
        CREATE TABLE IF NOT EXISTS volumes (
            id TEXT PRIMARY KEY,
            drive_id TEXT,
            label TEXT,
            mount_point TEXT,
            capacity_bytes INTEGER,
            used_bytes INTEGER,
            free_bytes INTEGER,
            FOREIGN KEY(drive_id) REFERENCES drives(id) ON DELETE SET NULL
        );
        CREATE TABLE IF NOT EXISTS smart_snapshots (
            id TEXT PRIMARY KEY,
            drive_id TEXT NOT NULL,
            captured_at TEXT NOT NULL,
            payload_json TEXT NOT NULL,
            FOREIGN KEY(drive_id) REFERENCES drives(id) ON DELETE CASCADE
        );
        CREATE TABLE IF NOT EXISTS disk_metrics (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            drive_id TEXT NOT NULL,
            captured_at TEXT NOT NULL,
            read_bytes_per_second INTEGER,
            write_bytes_per_second INTEGER,
            iops REAL,
            active_percent REAL,
            FOREIGN KEY(drive_id) REFERENCES drives(id) ON DELETE CASCADE
        );
        CREATE TABLE IF NOT EXISTS scan_sessions (
            id TEXT PRIMARY KEY,
            root_path TEXT NOT NULL,
            started_at TEXT NOT NULL,
            completed_at TEXT,
            status TEXT NOT NULL
        );
        CREATE TABLE IF NOT EXISTS scanned_entries (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            scan_id TEXT NOT NULL,
            path TEXT NOT NULL,
            size_bytes INTEGER,
            is_directory INTEGER NOT NULL,
            FOREIGN KEY(scan_id) REFERENCES scan_sessions(id) ON DELETE CASCADE
        );
        CREATE TABLE IF NOT EXISTS alerts (
            id TEXT PRIMARY KEY,
            severity TEXT NOT NULL,
            timestamp TEXT NOT NULL,
            device_id TEXT,
            explanation TEXT NOT NULL,
            acknowledged INTEGER NOT NULL DEFAULT 0
        );
        CREATE TABLE IF NOT EXISTS settings (
            key TEXT PRIMARY KEY,
            value TEXT NOT NULL
        );
        CREATE INDEX IF NOT EXISTS idx_disk_metrics_drive_time
            ON disk_metrics(drive_id, captured_at);
        CREATE INDEX IF NOT EXISTS idx_scanned_entries_scan
            ON scanned_entries(scan_id);
        CREATE INDEX IF NOT EXISTS idx_alerts_timestamp
            ON alerts(timestamp);
        "#,
    )?;
    Ok(())
}

fn apply_migration_2(connection: &Connection) -> Result<()> {
    connection.execute_batch(
        r#"
        ALTER TABLE scan_sessions ADD COLUMN files_processed INTEGER NOT NULL DEFAULT 0;
        ALTER TABLE scan_sessions ADD COLUMN directories_processed INTEGER NOT NULL DEFAULT 0;
        ALTER TABLE scan_sessions ADD COLUMN total_size INTEGER NOT NULL DEFAULT 0;
        ALTER TABLE scan_sessions ADD COLUMN error_count INTEGER NOT NULL DEFAULT 0;
        ALTER TABLE scan_sessions ADD COLUMN elapsed_ms INTEGER NOT NULL DEFAULT 0;

        CREATE TABLE IF NOT EXISTS scan_history (
            id TEXT PRIMARY KEY,
            root_path TEXT NOT NULL,
            started_at TEXT NOT NULL,
            completed_at TEXT,
            status TEXT NOT NULL,
            files_processed INTEGER NOT NULL DEFAULT 0,
            directories_processed INTEGER NOT NULL DEFAULT 0,
            total_size INTEGER NOT NULL DEFAULT 0,
            error_count INTEGER NOT NULL DEFAULT 0,
            elapsed_ms INTEGER NOT NULL DEFAULT 0
        );
        CREATE INDEX IF NOT EXISTS idx_scan_history_started
            ON scan_history(started_at DESC);
        "#,
    )?;
    Ok(())
}

fn apply_migration_3(connection: &Connection) -> Result<()> {
    connection.execute_batch(
        r#"
        CREATE TABLE IF NOT EXISTS health_snapshots (
            id TEXT PRIMARY KEY,
            drive_id TEXT NOT NULL,
            identity TEXT NOT NULL,
            collected_at TEXT NOT NULL,
            health TEXT NOT NULL,
            temperature_celsius REAL,
            percentage_used INTEGER,
            available_spare INTEGER,
            media_errors TEXT,
            raw_json TEXT NOT NULL
        );
        CREATE INDEX IF NOT EXISTS idx_health_snapshots_drive_time
            ON health_snapshots(drive_id, collected_at);
        CREATE TABLE IF NOT EXISTS health_alerts (
            condition_key TEXT PRIMARY KEY,
            drive_id TEXT NOT NULL,
            severity TEXT NOT NULL,
            explanation TEXT NOT NULL,
            source TEXT NOT NULL,
            active INTEGER NOT NULL,
            opened_at TEXT NOT NULL,
            last_seen_at TEXT NOT NULL,
            resolved_at TEXT,
            occurrences INTEGER NOT NULL DEFAULT 1
        );
        CREATE INDEX IF NOT EXISTS idx_health_alerts_drive_active
            ON health_alerts(drive_id, active);
        "#,
    )?;
    Ok(())
}

fn apply_migration_4(connection: &Connection) -> Result<()> {
    connection.execute_batch(
        r#"
        CREATE TABLE IF NOT EXISTS performance_samples (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            disk_id TEXT NOT NULL,
            sampled_at TEXT NOT NULL,
            read_bytes_per_second REAL,
            write_bytes_per_second REAL,
            read_iops REAL,
            write_iops REAL,
            total_iops REAL,
            active_time_percent REAL,
            read_response_time_ms REAL,
            write_response_time_ms REAL,
            average_response_time_ms REAL,
            queue_length REAL,
            error TEXT
        );
        CREATE INDEX IF NOT EXISTS idx_performance_samples_disk_time
            ON performance_samples(disk_id, sampled_at);
        CREATE INDEX IF NOT EXISTS idx_performance_samples_time
            ON performance_samples(sampled_at);
        "#,
    )?;
    Ok(())
}

fn apply_migration_5(connection: &Connection) -> Result<()> {
    connection.execute_batch(
        r#"
        CREATE TABLE IF NOT EXISTS alert_events (
            id TEXT PRIMARY KEY,
            condition_key TEXT NOT NULL,
            severity TEXT NOT NULL,
            category TEXT NOT NULL,
            device_id TEXT,
            explanation TEXT NOT NULL,
            source TEXT NOT NULL,
            metric_value TEXT,
            occurred_at TEXT NOT NULL,
            last_seen_at TEXT NOT NULL,
            resolved_at TEXT,
            acknowledged INTEGER NOT NULL DEFAULT 0,
            active INTEGER NOT NULL DEFAULT 1,
            occurrences INTEGER NOT NULL DEFAULT 1
        );
        CREATE UNIQUE INDEX IF NOT EXISTS idx_alert_events_active_condition
            ON alert_events(condition_key) WHERE active=1;
        CREATE INDEX IF NOT EXISTS idx_alert_events_time
            ON alert_events(occurred_at DESC);
        CREATE INDEX IF NOT EXISTS idx_alert_events_device_level
            ON alert_events(device_id, severity, acknowledged);
        "#,
    )?;
    Ok(())
}

fn chrono_timestamp() -> String {
    chrono::Utc::now().to_rfc3339()
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Utc;
    use si_core::models::{HealthAssessment, NvmeHealthLog};

    #[test]
    fn creates_database_and_passes_integrity_check() {
        let directory = tempfile::tempdir().unwrap();
        let database = Database::open(directory.path().join("storage-insight.db")).unwrap();
        assert_eq!(database.integrity_check().unwrap(), "ok");
    }

    #[test]
    fn reopening_database_does_not_repeat_migration() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("storage-insight.db");
        {
            let database = Database::open(&path).unwrap();
            assert_eq!(database.integrity_check().unwrap(), "ok");
        }
        {
            let database = Database::open(&path).unwrap();
            assert_eq!(database.integrity_check().unwrap(), "ok");
        }
    }

    #[test]
    fn persists_and_removes_scan_history() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("storage-insight.db");
        let database = Database::open(&path).unwrap();
        database.create_scan("scan-test", directory.path()).unwrap();
        database
            .update_scan(
                "scan-test",
                &ScanUpdate {
                    status: "completed".to_owned(),
                    files_processed: 12,
                    directories_processed: 3,
                    total_size: 1024,
                    error_count: 0,
                    elapsed_ms: 500,
                },
                true,
            )
            .unwrap();
        let scans = database.list_scans().unwrap();
        assert_eq!(scans.len(), 1);
        assert_eq!(scans[0].total_size, 1024);
        database.delete_scan("scan-test").unwrap();
        assert!(database.list_scans().unwrap().is_empty());
    }

    #[test]
    fn batches_performance_history_and_applies_retention() {
        let directory = tempfile::tempdir().unwrap();
        let database = Database::open(directory.path().join("storage-insight.db")).unwrap();
        let now = Utc::now();
        let sample = |sampled_at, read_rate| DiskPerformanceSample {
            disk_id: "physical-0".to_owned(),
            sampled_at,
            read_bytes_per_second: read_rate,
            write_bytes_per_second: Some(0.0),
            read_iops: Some(2.0),
            write_iops: Some(0.0),
            total_iops: Some(2.0),
            active_time_percent: Some(1.0),
            read_response_time_ms: None,
            write_response_time_ms: Some(0.0),
            average_response_time_ms: None,
            queue_length: Some(0.0),
            error: None,
        };
        let samples = [
            sample(now - chrono::Duration::days(2), Some(1024.0)),
            sample(now, None),
        ];
        database.save_performance_samples(&samples).unwrap();
        assert_eq!(database.delete_old_performance_samples(1).unwrap(), 1);

        let history = database
            .performance_history("physical-0", Utc::now() - chrono::Duration::days(1), 100)
            .unwrap();
        assert_eq!(history.len(), 1);
        assert_eq!(history[0].read_bytes_per_second, None);
        assert_eq!(history[0].read_iops, Some(2.0));
        assert_eq!(history[0].read_response_time_ms, None);
    }

    #[test]
    fn persists_health_snapshots_and_deduplicates_alert_episodes() {
        let directory = tempfile::tempdir().unwrap();
        let database = Database::open(directory.path().join("storage-insight.db")).unwrap();
        let mut report = DriveHealthReport {
            drive_id: "physical-0".to_owned(),
            model: Some("Test Device".to_owned()),
            serial: Some("TEST-SERIAL".to_owned()),
            bus_type: "NVMe".to_owned(),
            capacity_bytes: Some(1024),
            collected_at: Utc::now(),
            providers: Vec::new(),
            nvme: Some(NvmeHealthLog {
                critical_warning: 0,
                temperature_kelvin: 300,
                temperature_celsius: Some(26.85),
                available_spare_percent: 95,
                available_spare_threshold_percent: 10,
                percentage_used: 5,
                data_units_read: u128::MAX,
                data_units_read_bytes: None,
                data_units_written: 0,
                data_units_written_bytes: Some(0),
                host_read_commands: 0,
                host_write_commands: 0,
                controller_busy_minutes: 0,
                power_cycles: 0,
                power_on_hours: 0,
                unsafe_shutdowns: 0,
                media_and_data_integrity_errors: u128::MAX,
                error_information_log_entries: 0,
                temperature_sensors_kelvin: Vec::new(),
                raw: vec![1, 2, 3],
            }),
            ata_attributes: Vec::new(),
            assessment: HealthAssessment {
                status: HealthStatus::Warning,
                source: "test".to_owned(),
                explanation: "test fixture report".to_owned(),
                device_reported_status: None,
            },
        };
        let mut duplicate_serial = report.clone();
        duplicate_serial.drive_id = "physical-1".to_owned();
        assert_ne!(health_identity(&report), health_identity(&duplicate_serial));
        report.serial = None;
        assert!(health_identity(&report).contains("model:Test Device"));
        report.serial = Some("TEST-SERIAL".to_owned());
        database.save_health_report(&report).unwrap();
        let history = database.health_history(&report.drive_id).unwrap();
        assert_eq!(history.len(), 1);
        assert!((history[0].temperature_celsius.unwrap() - 26.85).abs() < 0.001);
        assert_eq!(history[0].percentage_used, Some(5));
        let payload: String = database
            .connection
            .query_row(
                "SELECT raw_json FROM health_snapshots WHERE drive_id=?1",
                [&report.drive_id],
                |row| row.get(0),
            )
            .unwrap();
        assert!(payload.contains(&u128::MAX.to_string()));

        let alert = HealthAlertRecord {
            condition_key: "physical-0:test-warning".to_owned(),
            drive_id: report.drive_id.clone(),
            severity: "warning".to_owned(),
            explanation: "test condition".to_owned(),
            source: "test".to_owned(),
        };
        assert!(database.upsert_health_alert(&alert).unwrap());
        assert!(!database.upsert_health_alert(&alert).unwrap());
        database
            .reconcile_health_alerts(&report.drive_id, &[])
            .unwrap();
        assert!(database.upsert_health_alert(&alert).unwrap());

        report.collected_at = Utc::now() + chrono::Duration::seconds(1);
        database.save_health_report(&report).unwrap();
        assert_eq!(database.health_history(&report.drive_id).unwrap().len(), 2);
    }

    #[test]
    fn persists_acknowledges_deduplicates_and_retains_alert_episodes() {
        let directory = tempfile::tempdir().unwrap();
        let database = Database::open(directory.path().join("storage-insight.db")).unwrap();
        let input = AlertEventInput {
            condition_key: "physical-0:high-activity".to_owned(),
            severity: "warning".to_owned(),
            category: "performance".to_owned(),
            device_id: Some("physical-0".to_owned()),
            explanation: "Sustained high active time.".to_owned(),
            source: "IOCTL_DISK_PERFORMANCE".to_owned(),
            metric_value: Some("active=96%".to_owned()),
        };
        assert!(database.upsert_alert_event(&input).unwrap());
        assert!(!database.upsert_alert_event(&input).unwrap());
        let alerts = database.list_alert_events(100).unwrap();
        assert_eq!(alerts.len(), 1);
        assert_eq!(alerts[0].occurrences, 2);
        assert!(alerts[0].active);
        assert!(!alerts[0].acknowledged);

        assert!(database.acknowledge_alert_event(&alerts[0].id).unwrap());
        assert!(!database.acknowledge_alert_event(&alerts[0].id).unwrap());
        assert_eq!(database.alert_counts().unwrap(), (0, 0));
        assert!(database.resolve_alert_event(&input.condition_key).unwrap());
        assert!(database.upsert_alert_event(&input).unwrap());
        assert_eq!(database.list_alert_events(100).unwrap().len(), 2);

        database
            .connection
            .execute(
                "UPDATE alert_events SET occurred_at=?1, active=0 WHERE id=?2",
                rusqlite::params![
                    (chrono::Utc::now() - chrono::Duration::days(10)).to_rfc3339(),
                    alerts[0].id
                ],
            )
            .unwrap();
        assert_eq!(database.delete_old_alert_events(1).unwrap(), 1);
        assert_eq!(database.list_alert_events(100).unwrap().len(), 1);
    }
}
