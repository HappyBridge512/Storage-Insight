use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AppConfig {
    pub theme: Theme,
    pub monitoring_interval_ms: u64,
    pub data_retention_days: u32,
    #[serde(default = "default_health_collection_interval_seconds")]
    pub health_collection_interval_seconds: u64,
    #[serde(default = "default_temperature_warning_celsius")]
    pub temperature_warning_celsius: u8,
    #[serde(default = "default_temperature_critical_celsius")]
    pub temperature_critical_celsius: u8,
    #[serde(default = "default_health_history_retention_days")]
    pub health_history_retention_days: u32,
    #[serde(default = "default_performance_history_retention_days")]
    pub performance_history_retention_days: u32,
    #[serde(default = "default_alert_history_retention_days")]
    pub alert_history_retention_days: u32,
    #[serde(default = "default_high_activity_percent")]
    pub high_activity_threshold_percent: u8,
    #[serde(default = "default_high_activity_duration_seconds")]
    pub high_activity_duration_seconds: u32,
    #[serde(default = "default_response_time_threshold_ms")]
    pub response_time_threshold_ms: u32,
    #[serde(default = "default_response_time_duration_seconds")]
    pub response_time_duration_seconds: u32,
    #[serde(default = "default_duplicate_hash_threads")]
    pub duplicate_hash_threads: u8,
    #[serde(default = "default_true")]
    pub enable_drive_health_alerts: bool,
    #[serde(default = "default_true")]
    pub enable_performance_alerts: bool,
    #[serde(default = "default_true")]
    pub enable_monitoring_error_alerts: bool,
    #[serde(default)]
    pub hide_to_tray_on_close: bool,
    #[serde(default)]
    pub auto_start_with_windows: bool,
}

fn default_temperature_warning_celsius() -> u8 {
    70
}

fn default_health_collection_interval_seconds() -> u64 {
    3600
}

fn default_temperature_critical_celsius() -> u8 {
    80
}

fn default_health_history_retention_days() -> u32 {
    90
}

fn default_performance_history_retention_days() -> u32 {
    30
}

fn default_alert_history_retention_days() -> u32 {
    90
}

fn default_high_activity_percent() -> u8 {
    90
}

fn default_high_activity_duration_seconds() -> u32 {
    60
}

fn default_response_time_threshold_ms() -> u32 {
    100
}

fn default_response_time_duration_seconds() -> u32 {
    30
}

fn default_duplicate_hash_threads() -> u8 {
    4
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Theme {
    Dark,
    Light,
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            theme: Theme::Dark,
            monitoring_interval_ms: 2_000,
            data_retention_days: 30,
            health_collection_interval_seconds: default_health_collection_interval_seconds(),
            temperature_warning_celsius: default_temperature_warning_celsius(),
            temperature_critical_celsius: default_temperature_critical_celsius(),
            health_history_retention_days: default_health_history_retention_days(),
            performance_history_retention_days: default_performance_history_retention_days(),
            alert_history_retention_days: default_alert_history_retention_days(),
            high_activity_threshold_percent: default_high_activity_percent(),
            high_activity_duration_seconds: default_high_activity_duration_seconds(),
            response_time_threshold_ms: default_response_time_threshold_ms(),
            response_time_duration_seconds: default_response_time_duration_seconds(),
            duplicate_hash_threads: default_duplicate_hash_threads(),
            enable_drive_health_alerts: true,
            enable_performance_alerts: true,
            enable_monitoring_error_alerts: true,
            hide_to_tray_on_close: false,
            auto_start_with_windows: false,
        }
    }
}

impl AppConfig {
    pub fn toml(&self) -> Result<String, toml::ser::Error> {
        toml::to_string_pretty(self)
    }

    pub fn from_toml(input: &str) -> Result<Self, toml::de::Error> {
        toml::from_str(input)
    }

    pub fn validate(&self) -> Result<(), String> {
        if !(500..=60_000).contains(&self.monitoring_interval_ms) {
            return Err("monitoring_interval_ms must be between 500 and 60000".to_owned());
        }
        if !(1..=365).contains(&self.data_retention_days) {
            return Err("data_retention_days must be between 1 and 365".to_owned());
        }
        if !(300..=86_400).contains(&self.health_collection_interval_seconds) {
            return Err(
                "health collection interval must be between 300 and 86400 seconds".to_owned(),
            );
        }
        if !(30..=100).contains(&self.temperature_warning_celsius)
            || !(40..=120).contains(&self.temperature_critical_celsius)
            || self.temperature_warning_celsius >= self.temperature_critical_celsius
        {
            return Err(
                "temperature thresholds must be valid and critical must exceed warning".to_owned(),
            );
        }
        if !(1..=3_650).contains(&self.health_history_retention_days)
            || !(1..=3_650).contains(&self.performance_history_retention_days)
            || !(1..=3_650).contains(&self.alert_history_retention_days)
        {
            return Err(
                "performance, health, and alert retention must be between 1 and 3650 days"
                    .to_owned(),
            );
        }
        if !(50..=100).contains(&self.high_activity_threshold_percent)
            || !(1..=3_600).contains(&self.high_activity_duration_seconds)
        {
            return Err("high-activity alert threshold or duration is out of range".to_owned());
        }
        if !(1..=60_000).contains(&self.response_time_threshold_ms)
            || !(1..=3_600).contains(&self.response_time_duration_seconds)
        {
            return Err("response-time alert threshold or duration is out of range".to_owned());
        }
        if !(1..=8).contains(&self.duplicate_hash_threads) {
            return Err("duplicate_hash_threads must be between 1 and 8".to_owned());
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn toml_round_trip() {
        let config = AppConfig::default();
        let encoded = config.toml().unwrap();
        let decoded = AppConfig::from_toml(&encoded).unwrap();
        assert_eq!(decoded.theme, Theme::Dark);
        assert_eq!(decoded.monitoring_interval_ms, 2_000);
        assert_eq!(decoded.health_collection_interval_seconds, 3600);
        assert!(decoded.validate().is_ok());
    }

    #[test]
    fn rejects_invalid_thresholds_and_resource_limits() {
        let mut config = AppConfig::default();
        config.temperature_critical_celsius = config.temperature_warning_celsius;
        assert!(config.validate().is_err());
        config = AppConfig::default();
        config.duplicate_hash_threads = 0;
        assert!(config.validate().is_err());
        config = AppConfig::default();
        config.monitoring_interval_ms = u64::MAX;
        assert!(config.validate().is_err());
    }
}
