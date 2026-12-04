use std::{collections::HashMap, time::Duration};

pub fn parse_physical_disk_instance(instance: &str) -> Option<u32> {
    let index = instance.split_whitespace().next()?;
    if index.is_empty() || !index.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    index.parse().ok()
}

pub fn map_disk_instances<T: Copy>(
    instances: impl IntoIterator<Item = (String, Option<T>)>,
) -> HashMap<u32, Option<T>> {
    let mut mapped = HashMap::new();
    for (instance, value) in instances {
        let Some(index) = parse_physical_disk_instance(&instance) else {
            continue;
        };
        match mapped.entry(index) {
            std::collections::hash_map::Entry::Vacant(entry) => {
                entry.insert(value);
            }
            std::collections::hash_map::Entry::Occupied(mut entry) => {
                entry.insert(None);
            }
        }
    }
    mapped
}

pub fn counter_rate(previous: u64, current: u64, elapsed: Duration) -> Option<f64> {
    let seconds = elapsed.as_secs_f64();
    if current < previous || !seconds.is_finite() || seconds <= 0.0 {
        return None;
    }
    let rate = (current - previous) as f64 / seconds;
    rate.is_finite().then_some(rate)
}

pub fn valid_metric(value: f64) -> Option<f64> {
    (value.is_finite() && value >= 0.0).then_some(value)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_instances_by_numeric_physical_disk_prefix() {
        let mapped = map_disk_instances([
            ("0 C: D:".to_owned(), Some(10u64)),
            ("1 E:".to_owned(), Some(20)),
            ("_Total".to_owned(), Some(30)),
            ("Disk 2".to_owned(), Some(40)),
        ]);
        assert_eq!(mapped.get(&0), Some(&Some(10)));
        assert_eq!(mapped.get(&1), Some(&Some(20)));
        assert!(!mapped.contains_key(&2));
    }

    #[test]
    fn duplicate_instance_indexes_are_marked_ambiguous() {
        let mapped = map_disk_instances([
            ("0 C:".to_owned(), Some(10u64)),
            ("0 D:".to_owned(), Some(20)),
        ]);
        assert_eq!(mapped.get(&0), Some(&None));
    }

    #[test]
    fn calculates_rates_from_elapsed_time_and_rejects_resets() {
        assert_eq!(
            counter_rate(1_000, 3_000, Duration::from_secs(2)),
            Some(1_000.0)
        );
        assert_eq!(counter_rate(3_000, 1_000, Duration::from_secs(2)), None);
        assert_eq!(counter_rate(1, 2, Duration::ZERO), None);
    }

    #[test]
    fn rejects_non_finite_and_negative_metrics() {
        assert_eq!(valid_metric(5.0), Some(5.0));
        assert_eq!(valid_metric(f64::NAN), None);
        assert_eq!(valid_metric(f64::INFINITY), None);
        assert_eq!(valid_metric(-1.0), None);
    }
}
