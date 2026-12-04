use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum HealthStatus {
    Healthy,
    Warning,
    Critical,
    Unknown,
    Unsupported,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DiagnosticSource {
    pub source: String,
    pub available: bool,
    pub confidence: String,
    pub explanation: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PhysicalDrive {
    pub id: String,
    pub name: String,
    pub interface: String,
    pub health: HealthStatus,
    pub capacity_bytes: Option<u64>,
    pub removable: bool,
    pub model: Option<String>,
    pub serial: Option<String>,
    pub volumes: Vec<Volume>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Volume {
    pub id: String,
    pub drive_id: Option<String>,
    pub label: Option<String>,
    pub mount_point: Option<String>,
    pub filesystem: Option<String>,
    pub capacity_bytes: Option<u64>,
    pub used_bytes: Option<u64>,
    pub free_bytes: Option<u64>,
    pub removable: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Alert {
    pub id: String,
    pub severity: AlertSeverity,
    pub timestamp: DateTime<Utc>,
    pub device_id: Option<String>,
    pub explanation: String,
    pub acknowledged: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DriveHealthReport {
    pub drive_id: String,
    pub model: Option<String>,
    pub serial: Option<String>,
    pub bus_type: String,
    pub capacity_bytes: Option<u64>,
    pub collected_at: DateTime<Utc>,
    pub providers: Vec<DiagnosticProviderReport>,
    pub nvme: Option<NvmeHealthLog>,
    pub ata_attributes: Vec<AtaSmartAttribute>,
    pub assessment: HealthAssessment,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DiagnosticProviderReport {
    pub source: String,
    pub supported: bool,
    pub capabilities: Vec<String>,
    pub unsupported_metrics: Vec<String>,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NvmeHealthLog {
    pub critical_warning: u8,
    pub temperature_kelvin: u16,
    pub temperature_celsius: Option<f32>,
    pub available_spare_percent: u8,
    pub available_spare_threshold_percent: u8,
    pub percentage_used: u8,
    pub data_units_read: u128,
    pub data_units_read_bytes: Option<u128>,
    pub data_units_written: u128,
    pub data_units_written_bytes: Option<u128>,
    pub host_read_commands: u128,
    pub host_write_commands: u128,
    pub controller_busy_minutes: u128,
    pub power_cycles: u128,
    pub power_on_hours: u128,
    pub unsafe_shutdowns: u128,
    pub media_and_data_integrity_errors: u128,
    pub error_information_log_entries: u128,
    pub temperature_sensors_kelvin: Vec<u16>,
    pub raw: Vec<u8>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AtaSmartAttribute {
    pub id: u8,
    pub name: String,
    pub current: u8,
    pub worst: u8,
    pub threshold: Option<u8>,
    pub raw_value: u64,
    pub raw_bytes: [u8; 6],
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HealthAssessment {
    pub status: HealthStatus,
    pub source: String,
    pub explanation: String,
    pub device_reported_status: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DiskPerformanceSample {
    pub disk_id: String,
    pub sampled_at: DateTime<Utc>,
    pub read_bytes_per_second: Option<f64>,
    pub write_bytes_per_second: Option<f64>,
    pub read_iops: Option<f64>,
    pub write_iops: Option<f64>,
    pub total_iops: Option<f64>,
    pub active_time_percent: Option<f64>,
    pub read_response_time_ms: Option<f64>,
    pub write_response_time_ms: Option<f64>,
    pub average_response_time_ms: Option<f64>,
    pub queue_length: Option<f64>,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AlertSeverity {
    Information,
    Warning,
    Critical,
}
