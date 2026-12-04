//! Windows system integration boundary.
//!
//! Hardware discovery implementations will live here. The UI must not depend on
//! this crate directly.

use si_core::{
    health::{assess_ata_health, assess_nvme_health},
    models::{
        AtaSmartAttribute, DiagnosticProviderReport, DriveHealthReport, HealthAssessment,
        HealthStatus, NvmeHealthLog, PhysicalDrive, Volume,
    },
};
use std::path::Path;
use windows::{
    core::PCWSTR,
    Win32::{
        Foundation::{CloseHandle, HANDLE},
        Storage::FileSystem::{
            CreateFileW, GetDiskFreeSpaceExW, GetDriveTypeW, GetLogicalDrives,
            GetVolumeInformationW, FILE_FLAGS_AND_ATTRIBUTES, FILE_SHARE_READ, FILE_SHARE_WRITE,
            OPEN_EXISTING,
        },
        System::IO::DeviceIoControl,
    },
};

mod duplicate;
mod performance;
pub use duplicate::{
    file_identity, move_verified_duplicate_to_recycle_bin, open_read_only_no_follow,
    RecycleCandidate,
};
mod dialogs;
pub use dialogs::save_report_dialog;
pub use performance::DiskPerformanceCollector;
#[cfg(windows)]
mod tray;
#[cfg(windows)]
pub use tray::{set_auto_start_with_windows, TrayAction, TrayController};

pub fn discover_stub() -> (Vec<PhysicalDrive>, Vec<Volume>) {
    (Vec::new(), Vec::new())
}

const IOCTL_STORAGE_QUERY_PROPERTY: u32 = 0x2D1400;
const IOCTL_DISK_GET_DRIVE_GEOMETRY_EX: u32 = 0x000700A0;
const IOCTL_VOLUME_GET_VOLUME_DISK_EXTENTS: u32 = 0x000560000;
const SMART_RCV_DRIVE_DATA: u32 = 0x0007C088;
const STORAGE_DEVICE_PROTOCOL_SPECIFIC_PROPERTY: u32 = 50;
const STORAGE_QUERY_TYPE_STANDARD: u32 = 0;
const STORAGE_PROTOCOL_TYPE_NVME: u32 = 3;
const STORAGE_PROTOCOL_NVME_DATA_TYPE_LOG_PAGE: u32 = 2;
const NVME_LOG_PAGE_HEALTH_INFO: u32 = 2;
const NVME_HEALTH_LOG_LENGTH: usize = 512;

pub fn discover_physical_disks() -> Vec<PhysicalDrive> {
    #[cfg(not(windows))]
    {
        return Vec::new();
    }

    #[cfg(windows)]
    {
        let mut disks = Vec::new();
        let mut consecutive_failures = 0u32;

        for index in 0..128u32 {
            let path = format!(r"\\.\PhysicalDrive{}", index);
            let wide = to_wide(&path);
            let handle = match open_handle(PCWSTR(wide.as_ptr()), 0) {
                Ok(handle) => handle,
                Err(error) => {
                    tracing::debug!(disk_index = index, %error, "could not open physical disk");
                    consecutive_failures += 1;
                    if index >= 8 && consecutive_failures >= 8 {
                        break;
                    }
                    continue;
                }
            };
            consecutive_failures = 0;

            let (bus_type, removable, model, serial) = storage_descriptor(handle);
            let interface = bus_type_name(bus_type);
            let capacity = disk_capacity(handle);
            close_handle(handle, "physical disk discovery");

            disks.push(PhysicalDrive {
                id: format!("physical-{}", index),
                name: format!("Physical Drive {}", index),
                interface,
                health: HealthStatus::Unknown,
                capacity_bytes: capacity,
                removable,
                model,
                serial,
                volumes: Vec::new(),
            });
        }

        let mut volumes = discover_volumes();
        map_volumes_to_disks(&disks, &mut volumes);

        for disk in &mut disks {
            disk.volumes = volumes
                .iter()
                .filter(|volume| volume.drive_id.as_deref() == Some(disk.id.as_str()))
                .cloned()
                .collect();
        }

        disks
    }
}

pub fn discover_volumes() -> Vec<Volume> {
    #[cfg(not(windows))]
    {
        return Vec::new();
    }

    #[cfg(windows)]
    {
        let drives = unsafe { GetLogicalDrives() };
        tracing::info!(logical_drive_mask = drives, "enumerating logical drives");
        if drives == 0 {
            tracing::warn!(error = %std::io::Error::last_os_error(), "Windows returned no logical drives");
        }
        let mut volumes = Vec::new();

        for index in 0..26u32 {
            if drives & (1 << index) == 0 {
                continue;
            }

            let letter = (b'A' + index as u8) as char;
            let root = format!("{}:\\", letter);
            let wide = to_wide(&root);
            let drive_type = unsafe { GetDriveTypeW(PCWSTR(wide.as_ptr())) };
            let removable = drive_type == 2;

            let mut free_available = 0u64;
            let mut total = 0u64;
            let mut free = 0u64;
            let capacity = match unsafe {
                GetDiskFreeSpaceExW(
                    PCWSTR(wide.as_ptr()),
                    Some(&mut free_available),
                    Some(&mut total),
                    Some(&mut free),
                )
            } {
                Ok(()) => true,
                Err(error) => {
                    tracing::debug!(volume = %root, %error, "could not query volume capacity");
                    false
                }
            };

            let mut label = [0u16; 128];
            let mut filesystem = [0u16; 32];
            let volume_name = match unsafe {
                GetVolumeInformationW(
                    PCWSTR(wide.as_ptr()),
                    Some(&mut label),
                    None,
                    None,
                    None,
                    Some(&mut filesystem),
                )
            } {
                Ok(()) => true,
                Err(error) => {
                    tracing::debug!(volume = %root, %error, "could not query volume information");
                    false
                }
            };

            let label = if volume_name {
                wide_string(&label).filter(|value| !value.is_empty())
            } else {
                None
            };
            let filesystem = if volume_name {
                wide_string(&filesystem).filter(|value| !value.is_empty())
            } else {
                None
            };

            let (used, capacity_bytes, free_bytes) = if capacity && total > 0 {
                (Some(total.saturating_sub(free)), Some(total), Some(free))
            } else {
                (None, None, None)
            };

            volumes.push(Volume {
                id: root.clone(),
                drive_id: None,
                label,
                mount_point: Some(root),
                filesystem,
                capacity_bytes,
                used_bytes: used,
                free_bytes,
                removable,
            });
        }

        volumes
    }
}

fn map_volumes_to_disks(disks: &[PhysicalDrive], volumes: &mut [Volume]) {
    #[cfg(windows)]
    {
        for volume in volumes.iter_mut() {
            let Some(mount) = volume.mount_point.as_deref() else {
                continue;
            };
            let volume_path = if mount.len() >= 2 {
                format!(r"\\.\{}:", mount.chars().next().unwrap_or_default())
            } else {
                continue;
            };
            let wide = to_wide(&volume_path);
            let handle = match open_handle(PCWSTR(wide.as_ptr()), 0) {
                Ok(handle) => handle,
                Err(error) => {
                    tracing::debug!(volume = %volume_path, %error, "could not open volume for disk mapping");
                    continue;
                }
            };

            let mut extents = [0u8; 4096];
            let mut returned = 0u32;
            let success = unsafe {
                DeviceIoControl(
                    handle,
                    IOCTL_VOLUME_GET_VOLUME_DISK_EXTENTS,
                    None,
                    0,
                    Some(extents.as_mut_ptr().cast()),
                    extents.len() as u32,
                    Some(&mut returned),
                    None,
                )
                .is_ok()
            };
            close_handle(handle, "volume-to-disk mapping");
            if !success || returned < 8 {
                continue;
            }

            let count = u32::from_ne_bytes(extents[0..4].try_into().unwrap_or([0; 4]));
            for index in 0..count.min(128) as usize {
                let offset = 8 + index * 24;
                if offset + 24 > extents.len() {
                    break;
                }
                let disk_number = parse_extent_disk_number(&extents, offset);
                let Some(disk_number) = disk_number else {
                    continue;
                };
                let disk_id = format!("physical-{}", disk_number);
                if disks.iter().any(|disk| disk.id == disk_id) {
                    volume.drive_id = Some(disk_id);
                }
            }
        }
    }
}

fn open_handle(path: PCWSTR, access: u32) -> windows::core::Result<HANDLE> {
    unsafe {
        CreateFileW(
            path,
            access,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            None,
            OPEN_EXISTING,
            FILE_FLAGS_AND_ATTRIBUTES(0),
            HANDLE::default(),
        )
    }
}

fn close_handle(handle: HANDLE, context: &str) {
    if let Err(error) = unsafe { CloseHandle(handle) } {
        tracing::warn!(%error, context, "failed to close Windows storage handle");
    }
}

fn disk_capacity(handle: HANDLE) -> Option<u64> {
    let mut output = [0u8; 32];
    let mut returned = 0u32;
    let success = unsafe {
        DeviceIoControl(
            handle,
            IOCTL_DISK_GET_DRIVE_GEOMETRY_EX,
            None,
            0,
            Some(output.as_mut_ptr().cast()),
            output.len() as u32,
            Some(&mut returned),
            None,
        )
        .is_ok()
    };
    if success && returned >= 32 {
        Some(u64::from_ne_bytes(output[24..32].try_into().ok()?))
    } else {
        None
    }
}

fn storage_descriptor(handle: HANDLE) -> (u32, bool, Option<String>, Option<String>) {
    let mut query = [0u32; 3];
    let mut output = [0u8; 4096];
    let mut returned = 0u32;
    let success = unsafe {
        DeviceIoControl(
            handle,
            IOCTL_STORAGE_QUERY_PROPERTY,
            Some(query.as_mut_ptr().cast()),
            (query.len() * 4) as u32,
            Some(output.as_mut_ptr().cast()),
            output.len() as u32,
            Some(&mut returned),
            None,
        )
        .is_ok()
    };
    if !success {
        return (0, false, None, None);
    }
    parse_storage_device_descriptor(&output, returned as usize).unwrap_or((0, false, None, None))
}

fn parse_storage_device_descriptor(
    output: &[u8],
    returned: usize,
) -> Option<(u32, bool, Option<String>, Option<String>)> {
    const STORAGE_DEVICE_DESCRIPTOR_MIN_SIZE: usize = 36;
    if returned > output.len() || returned < STORAGE_DEVICE_DESCRIPTOR_MIN_SIZE {
        return None;
    }

    let bus_type = le_u32(output, 28).ok()?;
    let removable = output[10] != 0;
    let vendor_offset = le_u32(output, 12).ok()?;
    let product_offset = le_u32(output, 16).ok()?;
    let serial_offset = le_u32(output, 24).ok()?;

    let vendor = descriptor_string(output, vendor_offset);
    let product = descriptor_string(output, product_offset);
    let serial = descriptor_string(output, serial_offset);
    let model = match (vendor, product) {
        (Some(vendor), Some(product)) => Some(format!("{} {}", vendor, product).trim().to_owned()),
        (Some(vendor), None) => Some(vendor),
        (None, Some(product)) => Some(product),
        (None, None) => None,
    };

    Some((bus_type, removable, model, serial))
}

fn descriptor_string(output: &[u8], offset: u32) -> Option<String> {
    let offset = offset as usize;
    if offset == 0 || offset >= output.len() {
        return None;
    }
    let bytes = &output[offset..];
    let length = bytes
        .iter()
        .position(|byte| *byte == 0)
        .unwrap_or(bytes.len());
    let value = String::from_utf8_lossy(&bytes[..length]).trim().to_owned();
    (!value.is_empty()).then_some(value)
}

fn bus_type_name(bus_type: u32) -> String {
    match bus_type {
        17 => "NVMe".to_owned(),
        11 => "SATA HDD/SSD".to_owned(),
        3 => "ATA HDD/SSD".to_owned(),
        7 => "USB HDD/SSD".to_owned(),
        1 => "SCSI HDD/SSD".to_owned(),
        8 => "RAID".to_owned(),
        12 => "SD".to_owned(),
        13 => "MMC".to_owned(),
        14..=16 => "Virtual".to_owned(),
        _ => "Unknown".to_owned(),
    }
}

fn to_wide(value: &str) -> Vec<u16> {
    value.encode_utf16().chain(std::iter::once(0)).collect()
}

fn wide_string(value: &[u16]) -> Option<String> {
    let length = value
        .iter()
        .position(|character| *character == 0)
        .unwrap_or(value.len());
    let result = String::from_utf16_lossy(&value[..length]).trim().to_owned();
    (!result.is_empty()).then_some(result)
}

fn parse_extent_disk_number(extents: &[u8], offset: usize) -> Option<u32> {
    let bytes = extents.get(offset..offset + 4)?;
    Some(u32::from_ne_bytes(bytes.try_into().ok()?))
}

pub fn parse_nvme_health_log(raw: &[u8]) -> anyhow::Result<NvmeHealthLog> {
    if raw.len() < NVME_HEALTH_LOG_LENGTH {
        anyhow::bail!(
            "NVMe health log is truncated: expected at least {} bytes, received {}",
            NVME_HEALTH_LOG_LENGTH,
            raw.len()
        );
    }

    let temperature_kelvin = le_u16(raw, 1)?;
    let temperature_celsius = if temperature_kelvin == 0 || temperature_kelvin == u16::MAX {
        None
    } else {
        Some(temperature_kelvin as f32 - 273.15)
    };

    Ok(NvmeHealthLog {
        critical_warning: raw[0],
        temperature_kelvin,
        temperature_celsius,
        available_spare_percent: raw[3],
        available_spare_threshold_percent: raw[4],
        percentage_used: raw[5],
        data_units_read: le_u128(raw, 32)?,
        data_units_read_bytes: le_u128(raw, 32)?.checked_mul(512_000),
        data_units_written: le_u128(raw, 48)?,
        data_units_written_bytes: le_u128(raw, 48)?.checked_mul(512_000),
        host_read_commands: le_u128(raw, 64)?,
        host_write_commands: le_u128(raw, 80)?,
        controller_busy_minutes: le_u128(raw, 96)?,
        power_cycles: le_u128(raw, 112)?,
        power_on_hours: le_u128(raw, 128)?,
        unsafe_shutdowns: le_u128(raw, 144)?,
        media_and_data_integrity_errors: le_u128(raw, 160)?,
        error_information_log_entries: le_u128(raw, 176)?,
        temperature_sensors_kelvin: (0..8)
            .filter_map(|index| le_u16(raw, 200 + index * 2).ok())
            .filter(|value| *value != 0 && *value != u16::MAX)
            .collect(),
        raw: raw[..NVME_HEALTH_LOG_LENGTH].to_vec(),
    })
}

fn parse_nvme_health_response(response: &[u8], returned: usize) -> anyhow::Result<NvmeHealthLog> {
    const DESCRIPTOR_SIZE: usize = 8;
    const PROTOCOL_SPECIFIC_DATA_SIZE: usize = 40;
    if returned > response.len() || returned < DESCRIPTOR_SIZE + PROTOCOL_SPECIFIC_DATA_SIZE {
        anyhow::bail!("NVMe protocol response descriptor is incomplete");
    }

    let protocol_offset = le_u32(response, 24)? as usize;
    let protocol_length = le_u32(response, 28)? as usize;
    if protocol_length < NVME_HEALTH_LOG_LENGTH {
        anyhow::bail!("NVMe health response declares an incomplete data payload");
    }
    let data_offset = DESCRIPTOR_SIZE
        .checked_add(protocol_offset)
        .ok_or_else(|| anyhow::anyhow!("NVMe response offset overflow"))?;
    let data_end = data_offset
        .checked_add(NVME_HEALTH_LOG_LENGTH)
        .ok_or_else(|| anyhow::anyhow!("NVMe response length overflow"))?;
    if protocol_offset < PROTOCOL_SPECIFIC_DATA_SIZE || data_end > returned {
        anyhow::bail!("NVMe health payload falls outside the returned protocol descriptor");
    }
    parse_nvme_health_log(&response[data_offset..data_end])
}

pub fn parse_ata_smart_data(raw: &[u8]) -> anyhow::Result<Vec<AtaSmartAttribute>> {
    if raw.len() < 512 {
        anyhow::bail!(
            "ATA SMART data is truncated: expected 512 bytes, received {}",
            raw.len()
        );
    }
    let mut attributes = Vec::new();
    for attribute in raw[2..362].chunks_exact(12) {
        let id = attribute[0];
        if id == 0 {
            continue;
        }
        let mut raw_bytes = [0; 6];
        raw_bytes.copy_from_slice(&attribute[5..11]);
        let raw_value = raw_bytes
            .iter()
            .enumerate()
            .fold(0u64, |value, (index, byte)| {
                value | (u64::from(*byte) << (index * 8))
            });
        attributes.push(AtaSmartAttribute {
            id,
            name: ata_attribute_name(id).to_owned(),
            current: attribute[3],
            worst: attribute[4],
            threshold: None,
            raw_value,
            raw_bytes,
        });
    }
    Ok(attributes)
}

pub fn parse_ata_smart_thresholds(
    raw: &[u8],
    attributes: &mut [AtaSmartAttribute],
) -> anyhow::Result<()> {
    if raw.len() < 512 {
        anyhow::bail!("ATA SMART threshold data is truncated");
    }
    for threshold in raw[2..362].chunks_exact(12) {
        let id = threshold[0];
        if let Some(attribute) = attributes.iter_mut().find(|attribute| attribute.id == id) {
            attribute.threshold = Some(threshold[1]);
        }
    }
    Ok(())
}

fn le_u16(bytes: &[u8], offset: usize) -> anyhow::Result<u16> {
    Ok(u16::from_le_bytes(
        bytes
            .get(offset..offset + 2)
            .ok_or_else(|| anyhow::anyhow!("missing 16-bit field at byte {offset}"))?
            .try_into()?,
    ))
}

fn le_u32(bytes: &[u8], offset: usize) -> anyhow::Result<u32> {
    Ok(u32::from_le_bytes(
        bytes
            .get(offset..offset + 4)
            .ok_or_else(|| anyhow::anyhow!("missing 32-bit field at byte {offset}"))?
            .try_into()?,
    ))
}

fn le_u128(bytes: &[u8], offset: usize) -> anyhow::Result<u128> {
    Ok(u128::from_le_bytes(
        bytes
            .get(offset..offset + 16)
            .ok_or_else(|| anyhow::anyhow!("missing 128-bit field at byte {offset}"))?
            .try_into()?,
    ))
}

fn ata_attribute_name(id: u8) -> &'static str {
    match id {
        5 => "Reallocated sectors",
        9 => "Power-on time (vendor-defined)",
        12 => "Power cycles (vendor-defined raw)",
        194 => "Temperature (vendor raw format)",
        197 => "Current pending sectors",
        198 => "Offline uncorrectable sectors",
        177 => "Wear leveling count",
        202 => "Percent lifetime remaining",
        _ => "Vendor-specific attribute",
    }
}

pub fn collect_drive_health(drive: &PhysicalDrive) -> DriveHealthReport {
    collect_drive_health_with_thresholds(drive, 70.0, 80.0)
}

pub fn collect_drive_health_with_thresholds(
    drive: &PhysicalDrive,
    warning_temperature_c: f32,
    critical_temperature_c: f32,
) -> DriveHealthReport {
    let collected_at = chrono::Utc::now();
    #[cfg(not(windows))]
    {
        let _ = drive;
        return DriveHealthReport {
            drive_id: drive.id.clone(),
            model: drive.model.clone(),
            serial: drive.serial.clone(),
            bus_type: drive.interface.clone(),
            capacity_bytes: drive.capacity_bytes,
            collected_at,
            providers: vec![DiagnosticProviderReport {
                source: "Windows storage protocols".to_owned(),
                supported: false,
                capabilities: Vec::new(),
                unsupported_metrics: vec!["All hardware health metrics".to_owned()],
                error: Some("Windows-only provider".to_owned()),
            }],
            nvme: None,
            ata_attributes: Vec::new(),
            assessment: HealthAssessment {
                status: HealthStatus::Unsupported,
                source: "No platform provider".to_owned(),
                explanation: "Drive health collection is supported only on Windows.".to_owned(),
                device_reported_status: None,
            },
        };
    }
    #[cfg(windows)]
    {
        let index = drive
            .id
            .strip_prefix("physical-")
            .and_then(|value| value.parse::<u32>().ok());
        let Some(index) = index else {
            return unsupported_report(
                drive,
                collected_at,
                HealthStatus::Unknown,
                "Unrecognized physical drive identifier",
            );
        };
        let is_nvme = drive.interface.to_ascii_lowercase().contains("nvme");
        let is_ata = ["sata", "ata"]
            .iter()
            .any(|bus| drive.interface.to_ascii_lowercase().contains(bus));
        if !is_nvme && !is_ata {
            return unsupported_report(
                drive,
                collected_at,
                HealthStatus::Unsupported,
                "No health provider is implemented for this device bus.",
            );
        }
        let wide = to_wide(&format!(r"\\.\PhysicalDrive{index}"));
        let access = if is_nvme { 0 } else { 0xC000_0000 };
        let handle = match unsafe {
            CreateFileW(
                PCWSTR(wide.as_ptr()),
                access,
                FILE_SHARE_READ | FILE_SHARE_WRITE,
                None,
                OPEN_EXISTING,
                FILE_FLAGS_AND_ATTRIBUTES(0),
                HANDLE::default(),
            )
        } {
            Ok(handle) => handle,
            Err(error) => {
                let message = if is_nvme {
                    format!("Could not open NVMe device handle: {error}")
                } else {
                    format!(
                        "Could not open ATA device handle; administrator permissions may be required: {error}"
                    )
                };
                return unsupported_report(drive, collected_at, HealthStatus::Unknown, &message);
            }
        };

        let (nvme, ata_attributes, mut providers, assessment) = if is_nvme {
            match query_nvme_health(handle) {
                Ok(log) => {
                    let assessment =
                        assess_nvme_health(&log, warning_temperature_c, critical_temperature_c);
                    (
                        Some(log),
                        Vec::new(),
                        vec![DiagnosticProviderReport {
                            source: "Windows Storage Protocol NVMe health log".to_owned(),
                            supported: true,
                            capabilities: vec![
                                "NVMe SMART/Health Information Log (02h)".to_owned(),
                                "Temperature sensors".to_owned(),
                            ],
                            unsupported_metrics: vec![
                                "Firmware revision".to_owned(),
                                "ATA SMART attributes".to_owned(),
                            ],
                            error: None,
                        }],
                        assessment,
                    )
                }
                Err(error) => {
                    let message = error.to_string();
                    (
                        None,
                        Vec::new(),
                        vec![DiagnosticProviderReport {
                            source: "Windows Storage Protocol NVMe health log".to_owned(),
                            supported: false,
                            capabilities: Vec::new(),
                            unsupported_metrics: vec!["NVMe health log".to_owned()],
                            error: Some(message.clone()),
                        }],
                        HealthAssessment {
                            status: HealthStatus::Unknown,
                            source: "NVMe provider unavailable".to_owned(),
                            explanation: message,
                            device_reported_status: None,
                        },
                    )
                }
            }
        } else {
            match query_ata_smart(handle) {
                Ok((attributes, error)) => {
                    let report = DiagnosticProviderReport {
                        source: "ATA SMART pass-through".to_owned(),
                        supported: !attributes.is_empty(),
                        capabilities: if attributes.is_empty() {
                            Vec::new()
                        } else {
                            vec!["SMART attributes".to_owned()]
                        },
                        unsupported_metrics: vec![
                            "Vendor-specific normalized interpretation".to_owned(),
                            "Temperature where no known attribute exists".to_owned(),
                            "Device-reported overall SMART status".to_owned(),
                        ],
                        error,
                    };
                    let assessment = assess_ata_health(None, &attributes);
                    (None, attributes, vec![report], assessment)
                }
                Err(error) => {
                    let message = error.to_string();
                    (
                        None,
                        Vec::new(),
                        vec![DiagnosticProviderReport {
                            source: "ATA SMART pass-through".to_owned(),
                            supported: false,
                            capabilities: Vec::new(),
                            unsupported_metrics: vec!["ATA SMART data".to_owned()],
                            error: Some(message.clone()),
                        }],
                        HealthAssessment {
                            status: HealthStatus::Unknown,
                            source: "ATA SMART provider unavailable".to_owned(),
                            explanation: message,
                            device_reported_status: None,
                        },
                    )
                }
            }
        };
        providers.push(DiagnosticProviderReport {
            source: "Windows Storage Reliability Counter".to_owned(),
            supported: false,
            capabilities: Vec::new(),
            unsupported_metrics: vec![
                "Temperature".to_owned(),
                "Wear".to_owned(),
                "Read/write errors".to_owned(),
            ],
            error: Some(
                "Storage reliability property is not yet queried by this provider.".to_owned(),
            ),
        });
        close_handle(handle, "drive health collection");

        DriveHealthReport {
            drive_id: drive.id.clone(),
            model: drive.model.clone(),
            serial: drive.serial.clone(),
            bus_type: drive.interface.clone(),
            capacity_bytes: drive.capacity_bytes,
            collected_at,
            providers,
            nvme,
            ata_attributes,
            assessment,
        }
    }
}

#[cfg(windows)]
fn unsupported_report(
    drive: &PhysicalDrive,
    at: chrono::DateTime<chrono::Utc>,
    status: HealthStatus,
    reason: &str,
) -> DriveHealthReport {
    DriveHealthReport {
        drive_id: drive.id.clone(),
        model: drive.model.clone(),
        serial: drive.serial.clone(),
        bus_type: drive.interface.clone(),
        capacity_bytes: drive.capacity_bytes,
        collected_at: at,
        providers: vec![DiagnosticProviderReport {
            source: "Windows storage protocol provider".to_owned(),
            supported: false,
            capabilities: Vec::new(),
            unsupported_metrics: vec!["Hardware health metrics".to_owned()],
            error: Some(reason.to_owned()),
        }],
        nvme: None,
        ata_attributes: Vec::new(),
        assessment: HealthAssessment {
            status,
            source: "No health provider result".to_owned(),
            explanation: reason.to_owned(),
            device_reported_status: None,
        },
    }
}

#[cfg(windows)]
fn query_nvme_health(handle: HANDLE) -> anyhow::Result<NvmeHealthLog> {
    const STORAGE_PROTOCOL_SPECIFIC_DATA_SIZE: usize = 40;
    let mut query = [0u8; 8 + STORAGE_PROTOCOL_SPECIFIC_DATA_SIZE];
    query[0..4].copy_from_slice(&STORAGE_DEVICE_PROTOCOL_SPECIFIC_PROPERTY.to_le_bytes());
    query[4..8].copy_from_slice(&STORAGE_QUERY_TYPE_STANDARD.to_le_bytes());
    query[8..12].copy_from_slice(&STORAGE_PROTOCOL_TYPE_NVME.to_le_bytes());
    query[12..16].copy_from_slice(&STORAGE_PROTOCOL_NVME_DATA_TYPE_LOG_PAGE.to_le_bytes());
    query[16..20].copy_from_slice(&NVME_LOG_PAGE_HEALTH_INFO.to_le_bytes());
    query[20..24].copy_from_slice(&0u32.to_le_bytes());
    query[24..28].copy_from_slice(&(STORAGE_PROTOCOL_SPECIFIC_DATA_SIZE as u32).to_le_bytes());
    query[28..32].copy_from_slice(&(NVME_HEALTH_LOG_LENGTH as u32).to_le_bytes());

    let mut output = vec![0u8; 8 + STORAGE_PROTOCOL_SPECIFIC_DATA_SIZE + NVME_HEALTH_LOG_LENGTH];
    let mut returned = 0u32;
    unsafe {
        DeviceIoControl(
            handle,
            IOCTL_STORAGE_QUERY_PROPERTY,
            Some(query.as_ptr().cast()),
            query.len() as u32,
            Some(output.as_mut_ptr().cast()),
            output.len() as u32,
            Some(&mut returned),
            None,
        )
        .map_err(|error| anyhow::anyhow!("NVMe health query failed: {error}"))?;
    }
    parse_nvme_health_response(&output, returned as usize)
}

#[cfg(windows)]
fn query_ata_smart(handle: HANDLE) -> anyhow::Result<(Vec<AtaSmartAttribute>, Option<String>)> {
    let smart_data = ata_smart_ioctl(handle, 0xD0)?;
    let mut attributes = parse_ata_smart_data(&smart_data)?;
    let threshold_error = match ata_smart_ioctl(handle, 0xD1) {
        Ok(threshold) => parse_ata_smart_thresholds(&threshold, &mut attributes)
            .err()
            .map(|error| error.to_string()),
        Err(error) => Some(error.to_string()),
    };
    let error = if attributes.is_empty() {
        Some("Controller returned no ATA SMART attributes.".to_owned())
    } else {
        threshold_error
    };
    Ok((attributes, error))
}

#[cfg(windows)]
fn ata_smart_ioctl(handle: HANDLE, feature: u8) -> anyhow::Result<Vec<u8>> {
    let mut input = [0u8; 32];
    input[0..4].copy_from_slice(&(512u32).to_le_bytes());
    input[4] = feature;
    input[5] = 1;
    input[6] = 1;
    input[7] = 0x4F;
    input[8] = 0xC2;
    input[10] = 0xB0;
    input[12] = 0;
    let mut output = [0u8; 528];
    let mut returned = 0u32;
    unsafe {
        DeviceIoControl(
            handle,
            SMART_RCV_DRIVE_DATA,
            Some(input.as_ptr().cast()),
            input.len() as u32,
            Some(output.as_mut_ptr().cast()),
            output.len() as u32,
            Some(&mut returned),
            None,
        )
        .map_err(|error| anyhow::anyhow!("ATA SMART command 0x{feature:02X} failed: {error}"))?;
    }
    if returned < 528 {
        anyhow::bail!("ATA SMART response is truncated ({returned} bytes)");
    }
    if output[4] != 0 || output[5] != 0 {
        anyhow::bail!(
            "ATA SMART provider returned driver error 0x{:02X} and IDE error 0x{:02X}",
            output[4],
            output[5]
        );
    }
    Ok(output[16..528].to_vec())
}

pub fn show_startup_error(message: &str) {
    #[cfg(windows)]
    {
        use windows::Win32::UI::WindowsAndMessaging::{MessageBoxW, MB_ICONERROR, MB_OK};
        let text = to_wide(message);
        let title = to_wide("Storage Insight 2.0");
        unsafe {
            let _ = MessageBoxW(
                None,
                PCWSTR(text.as_ptr()),
                PCWSTR(title.as_ptr()),
                MB_OK | MB_ICONERROR,
            );
        }
    }

    #[cfg(not(windows))]
    {
        eprintln!("{}", message);
    }
}

pub fn open_location(path: &Path) -> anyhow::Result<()> {
    if !path.exists() {
        anyhow::bail!("selected path no longer exists");
    }
    #[cfg(windows)]
    {
        let location = if path.is_dir() {
            path.to_path_buf()
        } else {
            path.parent().unwrap_or(path).to_path_buf()
        };
        std::process::Command::new("explorer.exe")
            .arg(location)
            .spawn()?;
        Ok(())
    }
    #[cfg(not(windows))]
    {
        let _ = path;
        anyhow::bail!("opening Explorer locations is supported only on Windows")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_nvme_health_log_without_truncating_128_bit_counters() {
        let mut raw = [0u8; NVME_HEALTH_LOG_LENGTH];
        raw[1..3].copy_from_slice(&300u16.to_le_bytes());
        let large_counter = (1u128 << 100) + 71;
        raw[32..48].copy_from_slice(&large_counter.to_le_bytes());
        raw[112..128].copy_from_slice(&u128::MAX.to_le_bytes());
        raw[200..202].copy_from_slice(&310u16.to_le_bytes());

        let log = parse_nvme_health_log(&raw).unwrap();
        assert_eq!(log.temperature_kelvin, 300);
        assert!((log.temperature_celsius.unwrap() - 26.85).abs() < 0.01);
        assert_eq!(log.data_units_read, large_counter);
        assert_eq!(log.power_cycles, u128::MAX);
        assert_eq!(log.temperature_sensors_kelvin, vec![310]);
        assert_eq!(log.raw.len(), NVME_HEALTH_LOG_LENGTH);
    }

    #[test]
    fn rejects_invalid_nvme_log_length() {
        assert!(parse_nvme_health_log(&[0; 128]).is_err());
    }

    #[test]
    fn treats_unavailable_nvme_temperature_as_missing() {
        let mut raw = [0u8; NVME_HEALTH_LOG_LENGTH];
        raw[1..3].copy_from_slice(&u16::MAX.to_le_bytes());
        let log = parse_nvme_health_log(&raw).unwrap();
        assert_eq!(log.temperature_kelvin, u16::MAX);
        assert_eq!(log.temperature_celsius, None);
        assert!(log.temperature_sensors_kelvin.is_empty());
    }

    #[test]
    fn reads_nvme_payload_at_the_returned_protocol_offset() {
        let mut response = vec![0u8; 8 + 40 + NVME_HEALTH_LOG_LENGTH];
        response[24..28].copy_from_slice(&40u32.to_le_bytes());
        response[28..32].copy_from_slice(&(NVME_HEALTH_LOG_LENGTH as u32).to_le_bytes());
        response[48 + 1..48 + 3].copy_from_slice(&300u16.to_le_bytes());
        let log = parse_nvme_health_response(&response, response.len()).unwrap();
        assert_eq!(log.temperature_kelvin, 300);
    }

    #[test]
    fn rejects_nvme_payload_offset_outside_the_response() {
        let mut response = vec![0u8; 8 + 40 + NVME_HEALTH_LOG_LENGTH];
        response[24..28].copy_from_slice(&400u32.to_le_bytes());
        response[28..32].copy_from_slice(&(NVME_HEALTH_LOG_LENGTH as u32).to_le_bytes());
        assert!(parse_nvme_health_response(&response, response.len()).is_err());
    }

    #[test]
    fn parses_ata_attributes_and_vendor_ids() {
        let mut raw = [0u8; 512];
        let attribute = &mut raw[2..14];
        attribute[0] = 5;
        attribute[3] = 100;
        attribute[4] = 99;
        attribute[5..11].copy_from_slice(&[1, 0, 0, 0, 0, 0]);
        raw[14] = 250;
        raw[17] = 80;
        raw[18] = 70;

        let mut attributes = parse_ata_smart_data(&raw).unwrap();
        assert_eq!(attributes[0].name, "Reallocated sectors");
        assert_eq!(attributes[0].raw_value, 1);
        assert_eq!(attributes[1].name, "Vendor-specific attribute");

        let mut thresholds = [0u8; 512];
        thresholds[2] = 5;
        thresholds[3] = 10;
        parse_ata_smart_thresholds(&thresholds, &mut attributes).unwrap();
        assert_eq!(attributes[0].threshold, Some(10));
        assert_eq!(attributes[1].threshold, None);
    }

    #[test]
    fn parses_disk_number_from_volume_extent() {
        let mut extents = [0u8; 32];
        extents[8..12].copy_from_slice(&4u32.to_ne_bytes());
        assert_eq!(parse_extent_disk_number(&extents, 8), Some(4));
    }

    #[test]
    fn decodes_storage_descriptor_strings_as_ansi_bytes() {
        let output = [
            0, 0, 0, 0, 0, 0, 0, 0, b'M', b'o', b'd', b'e', b'l', b' ', b'X', 0, b'S', b'N', 0,
        ];
        assert_eq!(descriptor_string(&output, 8).as_deref(), Some("Model X"));
        assert_eq!(descriptor_string(&output, 16).as_deref(), Some("SN"));
    }

    #[test]
    fn parses_storage_device_descriptor_fields_and_offsets() {
        let mut output = vec![0u8; 64];
        output[4..8].copy_from_slice(&64u32.to_le_bytes());
        output[10] = 1;
        output[12..16].copy_from_slice(&36u32.to_le_bytes());
        output[16..20].copy_from_slice(&42u32.to_le_bytes());
        output[24..28].copy_from_slice(&52u32.to_le_bytes());
        output[28..32].copy_from_slice(&17u32.to_le_bytes());
        output[36..41].copy_from_slice(b"ACME\0");
        output[42..52].copy_from_slice(b"NVMe disk\0");
        output[52..59].copy_from_slice(b"SER123\0");

        assert_eq!(
            parse_storage_device_descriptor(&output, output.len()),
            Some((
                17,
                true,
                Some("ACME NVMe disk".to_owned()),
                Some("SER123".to_owned())
            ))
        );
    }

    #[test]
    fn rejects_truncated_volume_extent() {
        assert_eq!(parse_extent_disk_number(&[0u8; 3], 0), None);
    }

    #[test]
    fn identifies_reliable_bus_names() {
        assert_eq!(bus_type_name(17), "NVMe");
        assert_eq!(bus_type_name(11), "SATA HDD/SSD");
        assert_eq!(bus_type_name(7), "USB HDD/SSD");
        assert_eq!(bus_type_name(999), "Unknown");
    }
}
