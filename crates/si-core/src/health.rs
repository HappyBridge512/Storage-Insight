use crate::models::{AtaSmartAttribute, HealthAssessment, HealthStatus, NvmeHealthLog};

pub fn assess_nvme_health(
    log: &NvmeHealthLog,
    temperature_warning_c: f32,
    temperature_critical_c: f32,
) -> HealthAssessment {
    let mut critical_reasons = Vec::new();
    let mut warning_reasons = Vec::new();

    if log.critical_warning != 0 {
        critical_reasons.push(format!(
            "The device reports critical-warning bits 0x{:02X}.",
            log.critical_warning
        ));
    }
    if log.available_spare_percent <= log.available_spare_threshold_percent {
        critical_reasons.push(format!(
            "Available spare {}% is at or below the device threshold {}%.",
            log.available_spare_percent, log.available_spare_threshold_percent
        ));
    }
    if log
        .temperature_celsius
        .is_some_and(|temperature| temperature >= temperature_critical_c)
    {
        critical_reasons.push(format!(
            "Composite temperature exceeds the configured critical threshold of {temperature_critical_c:.1} C."
        ));
    } else if log
        .temperature_celsius
        .is_some_and(|temperature| temperature >= temperature_warning_c)
    {
        warning_reasons.push(format!(
            "Composite temperature exceeds the configured warning threshold of {temperature_warning_c:.1} C."
        ));
    }

    if log.percentage_used >= 100 {
        warning_reasons.push(format!(
            "The device reports {}% of estimated endurance used.",
            log.percentage_used
        ));
    }
    if log.media_and_data_integrity_errors > 0 {
        warning_reasons.push(format!(
            "The device reports {} media/data integrity errors.",
            log.media_and_data_integrity_errors
        ));
    }

    let (status, explanation) = if !critical_reasons.is_empty() {
        (HealthStatus::Critical, critical_reasons.join(" "))
    } else if !warning_reasons.is_empty() {
        (HealthStatus::Warning, warning_reasons.join(" "))
    } else if log.temperature_celsius.is_none() {
        (
            HealthStatus::Unknown,
            "The NVMe health log contains no valid composite temperature, so not all health indicators are available.".to_owned(),
        )
    } else {
        (
            HealthStatus::Healthy,
            "The available NVMe health-log indicators are within configured checks; this is not a guarantee of future reliability.".to_owned(),
        )
    };

    HealthAssessment {
        status,
        source: "Storage Insight NVMe rule evaluation".to_owned(),
        explanation,
        device_reported_status: None,
    }
}

pub fn assess_ata_health(
    overall_status: Option<bool>,
    attributes: &[AtaSmartAttribute],
) -> HealthAssessment {
    if let Some(attribute) = attributes.iter().find(|attribute| {
        attribute
            .threshold
            .is_some_and(|threshold| threshold > 0 && attribute.current <= threshold)
    }) {
        return HealthAssessment {
            status: HealthStatus::Critical,
            source: "ATA SMART device threshold".to_owned(),
            explanation: format!(
                "SMART attribute {} ({}) has normalized value {} at or below its device-reported threshold {}.",
                attribute.id,
                attribute.name,
                attribute.current,
                attribute.threshold.unwrap_or_default()
            ),
            device_reported_status: Some("ATTRIBUTE THRESHOLD EXCEEDED".to_owned()),
        };
    }
    match overall_status {
        Some(false) => HealthAssessment {
            status: HealthStatus::Critical,
            source: "ATA SMART device-reported status".to_owned(),
            explanation: "The drive reports SMART overall health failure.".to_owned(),
            device_reported_status: Some("FAILED".to_owned()),
        },
        Some(true) => HealthAssessment {
            status: HealthStatus::Unknown,
            source: "ATA SMART device-reported status".to_owned(),
            explanation: "The drive reports SMART overall status as passing. Attribute thresholds are vendor-specific and have not been independently interpreted.".to_owned(),
            device_reported_status: Some("PASSED".to_owned()),
        },
        None => HealthAssessment {
            status: HealthStatus::Unknown,
            source: "ATA SMART".to_owned(),
            explanation: if attributes.is_empty() {
                "ATA SMART status and attributes are unavailable.".to_owned()
            } else {
                "SMART attributes are available, but the device-reported overall status is unavailable; vendor-specific raw values are not interpreted.".to_owned()
            },
            device_reported_status: None,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn nvme_log() -> NvmeHealthLog {
        NvmeHealthLog {
            critical_warning: 0,
            temperature_kelvin: 300,
            temperature_celsius: Some(26.85),
            available_spare_percent: 100,
            available_spare_threshold_percent: 10,
            percentage_used: 5,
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
        }
    }

    #[test]
    fn nvme_available_indicators_without_detected_issues_are_healthy() {
        assert_eq!(
            assess_nvme_health(&nvme_log(), 70.0, 80.0).status,
            HealthStatus::Healthy
        );
    }

    #[test]
    fn nvme_critical_warning_is_critical() {
        let mut log = nvme_log();
        log.critical_warning = 1;
        assert_eq!(
            assess_nvme_health(&log, 70.0, 80.0).status,
            HealthStatus::Critical
        );
    }

    #[test]
    fn missing_nvme_temperature_does_not_claim_healthy() {
        let mut log = nvme_log();
        log.temperature_celsius = None;
        assert_eq!(
            assess_nvme_health(&log, 70.0, 80.0).status,
            HealthStatus::Unknown
        );
    }

    #[test]
    fn ata_missing_status_is_unknown() {
        assert_eq!(assess_ata_health(None, &[]).status, HealthStatus::Unknown);
    }

    #[test]
    fn ata_pass_does_not_claim_full_health() {
        assert_eq!(
            assess_ata_health(Some(true), &[]).status,
            HealthStatus::Unknown
        );
        assert_eq!(
            assess_ata_health(Some(false), &[]).status,
            HealthStatus::Critical
        );
    }

    #[test]
    fn ata_device_threshold_failure_is_critical() {
        let attribute = AtaSmartAttribute {
            id: 5,
            name: "Reallocated sectors".to_owned(),
            current: 10,
            worst: 10,
            threshold: Some(10),
            raw_value: 0,
            raw_bytes: [0; 6],
        };
        assert_eq!(
            assess_ata_health(None, &[attribute]).status,
            HealthStatus::Critical
        );
    }
}
