//! Health and threshold alert evaluation boundary.

use chrono::{DateTime, Utc};
use si_core::models::{DiskPerformanceSample, DriveHealthReport, HealthStatus};
use std::collections::HashMap;

#[derive(Debug, Clone)]
pub struct HealthAlertFinding {
    pub condition: String,
    pub severity: &'static str,
    pub explanation: String,
    pub source: String,
}

#[derive(Debug, Clone, Copy)]
pub struct PerformanceAlertThresholds {
    pub high_activity_percent: u8,
    pub high_activity_duration_seconds: u32,
    pub response_time_ms: u32,
    pub response_time_duration_seconds: u32,
    pub performance_alerts_enabled: bool,
    pub monitoring_error_alerts_enabled: bool,
}

#[derive(Debug, Default)]
pub struct PerformanceAlertTracker {
    high_activity_since: HashMap<String, DateTime<Utc>>,
    high_latency_since: HashMap<String, DateTime<Utc>>,
}

#[derive(Debug, Default)]
pub struct PerformanceAlertEvaluation {
    pub findings: Vec<HealthAlertFinding>,
    pub cleared_conditions: Vec<String>,
}

impl PerformanceAlertTracker {
    pub fn evaluate(
        &mut self,
        sample: &DiskPerformanceSample,
        thresholds: PerformanceAlertThresholds,
    ) -> PerformanceAlertEvaluation {
        let mut evaluation = PerformanceAlertEvaluation::default();
        let activity_condition = "sustained-high-activity";
        if !thresholds.performance_alerts_enabled {
            self.high_activity_since.remove(&sample.disk_id);
            self.high_latency_since.remove(&sample.disk_id);
            evaluation.cleared_conditions.extend([
                activity_condition.to_owned(),
                "sustained-high-response-time".to_owned(),
            ]);
        }
        if thresholds.performance_alerts_enabled {
            match sample
                .active_time_percent
                .filter(|value| value.is_finite() && (0.0..=100.0).contains(value))
            {
                Some(value) if value >= f64::from(thresholds.high_activity_percent) => {
                    let since = *self
                        .high_activity_since
                        .entry(sample.disk_id.clone())
                        .or_insert(sample.sampled_at);
                    if sample.sampled_at.signed_duration_since(since).num_seconds()
                        >= i64::from(thresholds.high_activity_duration_seconds)
                    {
                        evaluation.findings.push(HealthAlertFinding {
                            condition: activity_condition.to_owned(),
                            severity: "warning",
                            explanation: format!(
                            "Disk active time remained at or above {}% for at least {} seconds.",
                            thresholds.high_activity_percent,
                            thresholds.high_activity_duration_seconds
                        ),
                            source: format!("IOCTL_DISK_PERFORMANCE ({value:.1}% active)"),
                        });
                    }
                }
                Some(_) => {
                    self.high_activity_since.remove(&sample.disk_id);
                    evaluation
                        .cleared_conditions
                        .push(activity_condition.to_owned());
                }
                None => {}
            }

            let latency_condition = "sustained-high-response-time";
            match sample
                .average_response_time_ms
                .filter(|value| value.is_finite() && *value >= 0.0)
            {
                Some(value) if value >= f64::from(thresholds.response_time_ms) => {
                    let since = *self
                        .high_latency_since
                        .entry(sample.disk_id.clone())
                        .or_insert(sample.sampled_at);
                    if sample.sampled_at.signed_duration_since(since).num_seconds()
                        >= i64::from(thresholds.response_time_duration_seconds)
                    {
                        evaluation.findings.push(HealthAlertFinding {
                        condition: latency_condition.to_owned(),
                        severity: "warning",
                        explanation: format!(
                            "Average response time remained at or above {} ms for at least {} seconds.",
                            thresholds.response_time_ms,
                            thresholds.response_time_duration_seconds
                        ),
                        source: format!("IOCTL_DISK_PERFORMANCE ({value:.2} ms average)"),
                    });
                    }
                }
                Some(_) => {
                    self.high_latency_since.remove(&sample.disk_id);
                    evaluation
                        .cleared_conditions
                        .push(latency_condition.to_owned());
                }
                None => {}
            }
        }

        if thresholds.monitoring_error_alerts_enabled {
            if let Some(error) = &sample.error {
                evaluation.findings.push(HealthAlertFinding {
                    condition: "disk-monitoring-error".to_owned(),
                    severity: "warning",
                    explanation: format!("Disk performance metrics are unavailable: {error}"),
                    source: "Windows disk performance interface".to_owned(),
                });
            } else {
                evaluation
                    .cleared_conditions
                    .push("disk-monitoring-error".to_owned());
            }
        } else {
            evaluation
                .cleared_conditions
                .push("disk-monitoring-error".to_owned());
        }
        evaluation
    }
}

pub fn evaluate_drive_health(
    report: &DriveHealthReport,
    warning_temperature_c: f32,
    critical_temperature_c: f32,
) -> Vec<HealthAlertFinding> {
    let mut findings = Vec::new();
    if report.assessment.status == HealthStatus::Critical {
        findings.push(HealthAlertFinding {
            condition: "device-health-critical".to_owned(),
            severity: "critical",
            explanation: report.assessment.explanation.clone(),
            source: report.assessment.source.clone(),
        });
    } else if report.assessment.status == HealthStatus::Warning {
        findings.push(HealthAlertFinding {
            condition: "device-health-warning".to_owned(),
            severity: "warning",
            explanation: report.assessment.explanation.clone(),
            source: report.assessment.source.clone(),
        });
    }

    if let Some(nvme) = &report.nvme {
        if nvme.critical_warning != 0
            && !findings
                .iter()
                .any(|finding| finding.condition == "device-health-critical")
        {
            findings.push(HealthAlertFinding {
                condition: "nvme-critical-warning".to_owned(),
                severity: "critical",
                explanation: format!(
                    "NVMe Critical Warning bits are set: 0x{:02X}.",
                    nvme.critical_warning
                ),
                source: "NVMe SMART/Health Information Log".to_owned(),
            });
        }
        if nvme.available_spare_percent <= nvme.available_spare_threshold_percent {
            findings.push(HealthAlertFinding {
                condition: "nvme-low-spare".to_owned(),
                severity: "critical",
                explanation: format!(
                    "Available spare {}% is at or below device threshold {}%.",
                    nvme.available_spare_percent, nvme.available_spare_threshold_percent
                ),
                source: "NVMe SMART/Health Information Log".to_owned(),
            });
        }
        if let Some(temperature) = nvme.temperature_celsius {
            if temperature >= critical_temperature_c {
                findings.push(HealthAlertFinding {
                    condition: "temperature-critical".to_owned(),
                    severity: "critical",
                    explanation: format!(
                        "Composite temperature is {temperature:.1} C, above the configured critical threshold."
                    ),
                    source: "NVMe composite temperature".to_owned(),
                });
            } else if temperature >= warning_temperature_c {
                findings.push(HealthAlertFinding {
                    condition: "temperature-warning".to_owned(),
                    severity: "warning",
                    explanation: format!(
                        "Composite temperature is {temperature:.1} C, above the configured warning threshold."
                    ),
                    source: "NVMe composite temperature".to_owned(),
                });
            }
        }
        if nvme.percentage_used >= 100 {
            findings.push(HealthAlertFinding {
                condition: "nvme-endurance-used".to_owned(),
                severity: "warning",
                explanation: format!(
                    "The drive reports {}% endurance used.",
                    nvme.percentage_used
                ),
                source: "NVMe SMART/Health Information Log".to_owned(),
            });
        }
        if nvme.media_and_data_integrity_errors > 0 {
            findings.push(HealthAlertFinding {
                condition: "nvme-media-errors".to_owned(),
                severity: "warning",
                explanation: format!(
                    "The device reports {} media/data integrity errors.",
                    nvme.media_and_data_integrity_errors
                ),
                source: "NVMe SMART/Health Information Log".to_owned(),
            });
        }
    }
    findings
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Utc;
    use si_core::models::{
        DiagnosticProviderReport, DriveHealthReport, HealthAssessment, NvmeHealthLog,
    };

    #[test]
    fn no_alerts_for_unknown_unsupported_data() {
        let report = DriveHealthReport {
            drive_id: "physical-0".to_owned(),
            model: None,
            serial: None,
            bus_type: "Unknown".to_owned(),
            capacity_bytes: None,
            collected_at: Utc::now(),
            providers: vec![DiagnosticProviderReport {
                source: "test".to_owned(),
                supported: false,
                capabilities: Vec::new(),
                unsupported_metrics: vec!["all".to_owned()],
                error: Some("not supported".to_owned()),
            }],
            nvme: None,
            ata_attributes: Vec::new(),
            assessment: HealthAssessment {
                status: HealthStatus::Unknown,
                source: "test".to_owned(),
                explanation: "unavailable".to_owned(),
                device_reported_status: None,
            },
        };
        assert!(evaluate_drive_health(&report, 70.0, 80.0).is_empty());
    }

    #[test]
    fn generates_nvme_temperature_and_spare_findings() {
        let mut report = minimal_report();
        report.nvme = Some(NvmeHealthLog {
            critical_warning: 0,
            temperature_kelvin: 360,
            temperature_celsius: Some(86.85),
            available_spare_percent: 5,
            available_spare_threshold_percent: 10,
            percentage_used: 1,
            data_units_read: 0,
            data_units_read_bytes: Some(0),
            data_units_written: 0,
            data_units_written_bytes: Some(0),
            host_read_commands: 0,
            host_write_commands: 0,
            controller_busy_minutes: 0,
            power_cycles: 0,
            power_on_hours: 0,
            unsafe_shutdowns: 0,
            media_and_data_integrity_errors: 0,
            error_information_log_entries: 0,
            temperature_sensors_kelvin: Vec::new(),
            raw: Vec::new(),
        });
        let findings = evaluate_drive_health(&report, 70.0, 80.0);
        assert!(findings
            .iter()
            .any(|finding| finding.condition == "temperature-critical"));
        assert!(findings
            .iter()
            .any(|finding| finding.condition == "nvme-low-spare"));
    }

    #[test]
    fn performance_alerts_require_sustained_available_metrics() {
        let mut tracker = PerformanceAlertTracker::default();
        let thresholds = PerformanceAlertThresholds {
            high_activity_percent: 90,
            high_activity_duration_seconds: 10,
            response_time_ms: 100,
            response_time_duration_seconds: 10,
            performance_alerts_enabled: true,
            monitoring_error_alerts_enabled: true,
        };
        let start = Utc::now();
        let sample = |at, activity, response| DiskPerformanceSample {
            disk_id: "physical-0".to_owned(),
            sampled_at: at,
            read_bytes_per_second: None,
            write_bytes_per_second: None,
            read_iops: None,
            write_iops: None,
            total_iops: None,
            active_time_percent: activity,
            read_response_time_ms: None,
            write_response_time_ms: None,
            average_response_time_ms: response,
            queue_length: None,
            error: None,
        };
        assert!(tracker
            .evaluate(&sample(start, Some(99.0), Some(200.0)), thresholds)
            .findings
            .is_empty());
        assert!(tracker
            .evaluate(
                &sample(start + chrono::Duration::seconds(11), None, None),
                thresholds
            )
            .findings
            .is_empty());
        let findings = tracker
            .evaluate(
                &sample(
                    start + chrono::Duration::seconds(12),
                    Some(99.0),
                    Some(200.0),
                ),
                thresholds,
            )
            .findings;
        assert_eq!(findings.len(), 2);
        assert!(tracker
            .evaluate(
                &sample(start + chrono::Duration::seconds(13), Some(1.0), Some(1.0),),
                thresholds,
            )
            .cleared_conditions
            .contains(&"sustained-high-activity".to_owned()));
    }

    fn minimal_report() -> DriveHealthReport {
        DriveHealthReport {
            drive_id: "physical-0".to_owned(),
            model: None,
            serial: None,
            bus_type: "NVMe".to_owned(),
            capacity_bytes: None,
            collected_at: Utc::now(),
            providers: Vec::new(),
            nvme: None,
            ata_attributes: Vec::new(),
            assessment: HealthAssessment {
                status: HealthStatus::Unknown,
                source: "test".to_owned(),
                explanation: "unknown".to_owned(),
                device_reported_status: None,
            },
        }
    }
}
