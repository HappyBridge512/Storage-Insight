use si_core::{
    models::DiskPerformanceSample,
    performance::{counter_rate, valid_metric},
};
use std::{
    collections::{HashMap, HashSet},
    mem::size_of,
    time::Instant,
};
use windows::{
    core::PCWSTR,
    Win32::{
        Foundation::{CloseHandle, HANDLE, INVALID_HANDLE_VALUE},
        Storage::FileSystem::{
            CreateFileW, FILE_FLAGS_AND_ATTRIBUTES, FILE_SHARE_READ, FILE_SHARE_WRITE,
            OPEN_EXISTING,
        },
        System::{
            Ioctl::{DISK_PERFORMANCE, IOCTL_DISK_PERFORMANCE},
            IO::DeviceIoControl,
        },
    },
};

#[derive(Clone, Copy)]
struct PreviousSnapshot {
    sampled_at: Instant,
    bytes_read: Option<u64>,
    bytes_written: Option<u64>,
    read_count: Option<u64>,
    write_count: Option<u64>,
    read_time: Option<u64>,
    write_time: Option<u64>,
    idle_time: Option<u64>,
}

struct DiskHandle {
    handle: Option<HANDLE>,
    open_error: Option<String>,
    previous: Option<PreviousSnapshot>,
}

impl DiskHandle {
    fn open(index: u32) -> Self {
        let path = format!(r"\\.\PhysicalDrive{index}");
        let wide_path = path.encode_utf16().chain(Some(0)).collect::<Vec<_>>();
        let handle = unsafe {
            CreateFileW(
                PCWSTR(wide_path.as_ptr()),
                0,
                FILE_SHARE_READ | FILE_SHARE_WRITE,
                None,
                OPEN_EXISTING,
                FILE_FLAGS_AND_ATTRIBUTES(0),
                HANDLE::default(),
            )
        };
        match handle {
            Ok(handle) if handle != INVALID_HANDLE_VALUE => Self {
                handle: Some(handle),
                open_error: None,
                previous: None,
            },
            Ok(_) => Self {
                handle: None,
                open_error: Some("CreateFileW returned an invalid disk handle".to_owned()),
                previous: None,
            },
            Err(error) => Self {
                handle: None,
                open_error: Some(format!("could not open physical disk {index}: {error}")),
                previous: None,
            },
        }
    }

    fn collect(
        &mut self,
        disk_id: &str,
        sampled_at: chrono::DateTime<chrono::Utc>,
    ) -> DiskPerformanceSample {
        let Some(handle) = self.handle else {
            return unavailable_sample(
                disk_id,
                sampled_at,
                self.open_error
                    .as_deref()
                    .unwrap_or("physical disk handle unavailable")
                    .to_owned(),
            );
        };

        let mut counters = DISK_PERFORMANCE::default();
        let mut returned = 0u32;
        let result = unsafe {
            DeviceIoControl(
                handle,
                IOCTL_DISK_PERFORMANCE,
                None,
                0,
                Some((&mut counters as *mut DISK_PERFORMANCE).cast()),
                size_of::<DISK_PERFORMANCE>() as u32,
                Some(&mut returned),
                None,
            )
        };
        if let Err(error) = result {
            self.previous = None;
            return unavailable_sample(
                disk_id,
                sampled_at,
                format!("IOCTL_DISK_PERFORMANCE failed: {error}"),
            );
        }
        if returned < size_of::<DISK_PERFORMANCE>() as u32 {
            self.previous = None;
            return unavailable_sample(
                disk_id,
                sampled_at,
                format!(
                    "IOCTL_DISK_PERFORMANCE returned {returned} bytes; expected at least {}",
                    size_of::<DISK_PERFORMANCE>()
                ),
            );
        }

        let now = Instant::now();
        let current = PreviousSnapshot {
            sampled_at: now,
            bytes_read: positive_counter(counters.BytesRead),
            bytes_written: positive_counter(counters.BytesWritten),
            read_count: Some(u64::from(counters.ReadCount)),
            write_count: Some(u64::from(counters.WriteCount)),
            read_time: positive_counter(counters.ReadTime),
            write_time: positive_counter(counters.WriteTime),
            idle_time: positive_counter(counters.IdleTime),
        };
        let previous = self.previous.replace(current);

        let Some(previous) = previous else {
            return DiskPerformanceSample {
                disk_id: disk_id.to_owned(),
                sampled_at,
                read_bytes_per_second: None,
                write_bytes_per_second: None,
                read_iops: None,
                write_iops: None,
                total_iops: None,
                active_time_percent: None,
                read_response_time_ms: None,
                write_response_time_ms: None,
                average_response_time_ms: None,
                queue_length: valid_metric(f64::from(counters.QueueDepth)),
                error: None,
            };
        };

        let elapsed = now.duration_since(previous.sampled_at);
        let read_bytes_per_second = rate(previous.bytes_read, current.bytes_read, elapsed);
        let write_bytes_per_second = rate(previous.bytes_written, current.bytes_written, elapsed);
        let read_iops = rate(previous.read_count, current.read_count, elapsed);
        let write_iops = rate(previous.write_count, current.write_count, elapsed);
        let read_time = counter_delta(previous.read_time, current.read_time);
        let write_time = counter_delta(previous.write_time, current.write_time);
        let read_operations = counter_delta(previous.read_count, current.read_count);
        let write_operations = counter_delta(previous.write_count, current.write_count);
        let read_response_time_ms = mean_response_time_ms(read_time, read_operations);
        let write_response_time_ms = mean_response_time_ms(write_time, write_operations);
        let average_response_time_ms = read_time
            .zip(write_time)
            .and_then(|(read_time, write_time)| read_time.checked_add(write_time))
            .zip(
                read_operations
                    .zip(write_operations)
                    .and_then(|(read, write)| read.checked_add(write)),
            )
            .and_then(|(time, operations)| mean_response_time_ms(Some(time), Some(operations)));
        let active_time_percent = counter_delta(previous.idle_time, current.idle_time)
            .and_then(|idle_delta| {
                let elapsed_ticks = elapsed.as_secs_f64() * 10_000_000.0;
                (elapsed_ticks.is_finite() && elapsed_ticks > 0.0)
                    .then_some((elapsed_ticks - idle_delta as f64) / elapsed_ticks * 100.0)
            })
            .and_then(valid_metric)
            .filter(|value| *value <= 100.0);

        DiskPerformanceSample {
            disk_id: disk_id.to_owned(),
            sampled_at,
            read_bytes_per_second,
            write_bytes_per_second,
            read_iops,
            write_iops,
            total_iops: read_iops
                .zip(write_iops)
                .and_then(|(read, write)| valid_metric(read + write)),
            active_time_percent,
            read_response_time_ms,
            write_response_time_ms,
            average_response_time_ms,
            queue_length: valid_metric(f64::from(counters.QueueDepth)),
            error: None,
        }
    }
}

impl Drop for DiskHandle {
    fn drop(&mut self) {
        if let Some(handle) = self.handle.take() {
            if let Err(error) = unsafe { CloseHandle(handle) } {
                tracing::warn!(%error, "failed to close physical disk performance handle");
            }
        }
    }
}

pub struct DiskPerformanceCollector {
    disks: HashMap<u32, DiskHandle>,
}

impl DiskPerformanceCollector {
    pub fn new() -> anyhow::Result<Self> {
        Ok(Self {
            disks: HashMap::new(),
        })
    }

    pub fn reset_baselines(&mut self) {
        self.disks.clear();
    }

    pub fn sample(&mut self, disk_ids: &[String]) -> Vec<DiskPerformanceSample> {
        let sampled_at = chrono::Utc::now();
        let mut requested_indices = HashSet::with_capacity(disk_ids.len());
        let samples = disk_ids
            .iter()
            .map(|disk_id| {
                let Some(index) = parse_physical_disk_id(disk_id) else {
                    return unavailable_sample(
                        disk_id,
                        sampled_at,
                        format!("invalid physical disk identifier: {disk_id}"),
                    );
                };
                requested_indices.insert(index);
                self.disks
                    .entry(index)
                    .or_insert_with(|| DiskHandle::open(index))
                    .collect(disk_id, sampled_at)
            })
            .collect::<Vec<_>>();
        self.disks
            .retain(|index, _| requested_indices.contains(index));
        samples
    }
}

fn rate(previous: Option<u64>, current: Option<u64>, elapsed: std::time::Duration) -> Option<f64> {
    counter_rate(previous?, current?, elapsed)
}

fn parse_physical_disk_id(disk_id: &str) -> Option<u32> {
    disk_id.strip_prefix("physical-")?.parse().ok()
}

fn counter_delta(previous: Option<u64>, current: Option<u64>) -> Option<u64> {
    current?.checked_sub(previous?)
}

fn positive_counter(value: i64) -> Option<u64> {
    u64::try_from(value).ok()
}

fn mean_response_time_ms(time_100ns: Option<u64>, operations: Option<u64>) -> Option<f64> {
    let operations = operations?;
    if operations == 0 {
        return None;
    }
    let milliseconds = time_100ns? as f64 / operations as f64 / 10_000.0;
    valid_metric(milliseconds)
}

fn unavailable_sample(
    disk_id: &str,
    sampled_at: chrono::DateTime<chrono::Utc>,
    error: String,
) -> DiskPerformanceSample {
    DiskPerformanceSample {
        disk_id: disk_id.to_owned(),
        sampled_at,
        read_bytes_per_second: None,
        write_bytes_per_second: None,
        read_iops: None,
        write_iops: None,
        total_iops: None,
        active_time_percent: None,
        read_response_time_ms: None,
        write_response_time_ms: None,
        average_response_time_ms: None,
        queue_length: None,
        error: Some(error),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_only_physical_disk_ids_to_device_numbers() {
        assert_eq!(parse_physical_disk_id("physical-12"), Some(12));
        assert_eq!(parse_physical_disk_id("physical-"), None);
        assert_eq!(parse_physical_disk_id("volume-12"), None);
    }

    #[test]
    fn rejects_counter_resets_and_calculates_rates_from_elapsed_time() {
        assert_eq!(counter_delta(Some(100), Some(150)), Some(50));
        assert_eq!(counter_delta(Some(150), Some(100)), None);
        assert_eq!(
            rate(Some(1_000), Some(3_000), std::time::Duration::from_secs(2)),
            Some(1_000.0)
        );
    }

    #[test]
    fn converts_average_response_time_from_100_nanosecond_ticks() {
        assert_eq!(mean_response_time_ms(Some(10_000), Some(2)), Some(0.5));
        assert_eq!(mean_response_time_ms(Some(10_000), Some(0)), None);
        assert_eq!(mean_response_time_ms(None, Some(1)), None);
    }
}
