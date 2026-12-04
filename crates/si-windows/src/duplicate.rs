use std::{
    fs::File,
    io::{self, Read},
    path::{Path, PathBuf},
};

use sha2::{Digest, Sha256};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecycleCandidate {
    pub path: PathBuf,
    pub size_bytes: u64,
    pub sha256: String,
    pub file_identity: Option<String>,
}

pub fn move_verified_duplicate_to_recycle_bin(
    target: &RecycleCandidate,
    retained_copies: &[RecycleCandidate],
    confirmed: bool,
) -> anyhow::Result<()> {
    move_verified_duplicate_with(target, retained_copies, confirmed, shell_recycle)
}

fn move_verified_duplicate_with<Recycle>(
    target: &RecycleCandidate,
    retained_copies: &[RecycleCandidate],
    confirmed: bool,
    recycle: Recycle,
) -> anyhow::Result<()>
where
    Recycle: FnOnce(&Path) -> anyhow::Result<()>,
{
    if !confirmed {
        anyhow::bail!("explicit user confirmation is required");
    }
    let target_identity = target
        .file_identity
        .as_deref()
        .filter(|identity| !identity.is_empty())
        .ok_or_else(|| anyhow::anyhow!("target file identity is unavailable"))?;
    verify_duplicate_candidate(target)?;

    let mut retained_identity = false;
    for candidate in retained_copies {
        if candidate.file_identity.as_deref() == Some(target_identity) {
            continue;
        }
        if verify_duplicate_candidate(candidate).is_ok() {
            retained_identity = true;
            break;
        }
    }
    if !retained_identity {
        anyhow::bail!(
            "no independently verified duplicate remains; the last copy will not be moved"
        );
    }
    recycle(&target.path)
}

fn verify_duplicate_candidate(candidate: &RecycleCandidate) -> anyhow::Result<()> {
    if candidate.file_identity.is_none() {
        anyhow::bail!("file identity is unavailable");
    }
    let path_metadata = std::fs::symlink_metadata(&candidate.path)?;
    if !path_metadata.is_file()
        || path_metadata.file_type().is_symlink()
        || is_reparse_point(&path_metadata)
        || path_metadata.len() != candidate.size_bytes
    {
        anyhow::bail!("file type or size changed since the duplicate scan");
    }

    let mut file = open_read_only_no_follow(&candidate.path)?;
    let before = file.metadata()?;
    let identity_before = file_identity(&file)?;
    if !before.is_file()
        || before.len() != candidate.size_bytes
        || identity_before != candidate.file_identity
    {
        anyhow::bail!("file identity or size changed since the duplicate scan");
    }
    let mut hasher = Sha256::new();
    let mut buffer = [0u8; 64 * 1024];
    loop {
        let length = file.read(&mut buffer)?;
        if length == 0 {
            break;
        }
        hasher.update(&buffer[..length]);
    }
    let hash = format!("{:x}", hasher.finalize());
    let after = file.metadata()?;
    let identity_after = file_identity(&file)?;
    let path_after = std::fs::symlink_metadata(&candidate.path)?;
    let path_handle_after = open_read_only_no_follow(&candidate.path)?;
    if after.len() != candidate.size_bytes
        || path_after.len() != candidate.size_bytes
        || path_after.file_type().is_symlink()
        || is_reparse_point(&path_after)
        || identity_before != identity_after
        || file_identity(&path_handle_after)? != candidate.file_identity
        || hash != candidate.sha256
    {
        anyhow::bail!("file changed while validating its duplicate content");
    }
    Ok(())
}

#[cfg(windows)]
fn is_reparse_point(metadata: &std::fs::Metadata) -> bool {
    use std::os::windows::fs::MetadataExt;
    metadata.file_attributes() & 0x400 != 0
}

#[cfg(not(windows))]
fn is_reparse_point(_metadata: &std::fs::Metadata) -> bool {
    false
}

#[cfg(windows)]
fn shell_recycle(path: &Path) -> anyhow::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use windows::{
        core::PCWSTR,
        Win32::{
            Foundation::HWND,
            UI::Shell::{
                SHFileOperationW, FOF_ALLOWUNDO, FOF_NOCONFIRMATION, FOF_NOERRORUI, FO_DELETE,
                SHFILEOPSTRUCTW,
            },
        },
    };

    let path = long_path(path);
    let source = path.encode_wide().chain([0, 0]).collect::<Vec<_>>();
    let mut operation = SHFILEOPSTRUCTW {
        hwnd: HWND::default(),
        wFunc: FO_DELETE,
        pFrom: PCWSTR(source.as_ptr()),
        pTo: PCWSTR::null(),
        fFlags: (FOF_ALLOWUNDO | FOF_NOCONFIRMATION | FOF_NOERRORUI).0 as u16,
        ..Default::default()
    };
    let result = unsafe { SHFileOperationW(&mut operation) };
    if result != 0 {
        anyhow::bail!("Windows Recycle Bin operation failed with code {result}");
    }
    if operation.fAnyOperationsAborted.as_bool() {
        anyhow::bail!("Windows cancelled the Recycle Bin operation");
    }
    Ok(())
}

#[cfg(not(windows))]
fn shell_recycle(_path: &Path) -> anyhow::Result<()> {
    anyhow::bail!("moving files to the Recycle Bin is supported only on Windows")
}

#[cfg(windows)]
pub fn open_read_only_no_follow(path: &Path) -> io::Result<File> {
    use std::{os::windows::ffi::OsStrExt, os::windows::io::FromRawHandle};
    use windows::{
        core::PCWSTR,
        Win32::{
            Foundation::HANDLE,
            Storage::FileSystem::{
                CreateFileW, FILE_FLAGS_AND_ATTRIBUTES, FILE_SHARE_DELETE, FILE_SHARE_READ,
                FILE_SHARE_WRITE, OPEN_EXISTING,
            },
        },
    };

    let path = long_path(path);
    let wide = path.encode_wide().chain(Some(0)).collect::<Vec<_>>();
    let handle = unsafe {
        CreateFileW(
            PCWSTR(wide.as_ptr()),
            0x8000_0000,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            None,
            OPEN_EXISTING,
            FILE_FLAGS_AND_ATTRIBUTES(0x0020_0000),
            HANDLE::default(),
        )
    }
    .map_err(io::Error::other)?;
    Ok(unsafe { File::from_raw_handle(handle.0 as _) })
}

#[cfg(not(windows))]
pub fn open_read_only_no_follow(path: &Path) -> io::Result<File> {
    File::open(path)
}

#[cfg(windows)]
pub fn file_identity(file: &File) -> io::Result<Option<String>> {
    use std::os::windows::io::AsRawHandle;
    use windows::Win32::{
        Foundation::HANDLE,
        Storage::FileSystem::{GetFileInformationByHandle, BY_HANDLE_FILE_INFORMATION},
    };

    let handle = HANDLE(file.as_raw_handle() as _);
    let mut information = BY_HANDLE_FILE_INFORMATION::default();
    unsafe { GetFileInformationByHandle(handle, &mut information) }.map_err(io::Error::other)?;
    let file_index =
        (u64::from(information.nFileIndexHigh) << 32) | u64::from(information.nFileIndexLow);
    Ok(Some(format!(
        "{:08x}:{file_index:016x}",
        information.dwVolumeSerialNumber
    )))
}

#[cfg(not(windows))]
pub fn file_identity(file: &File) -> io::Result<Option<String>> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let metadata = file.metadata()?;
        return Ok(Some(format!("{}:{}", metadata.dev(), metadata.ino())));
    }
    #[cfg(not(unix))]
    {
        let _ = file;
        Ok(None)
    }
}

#[cfg(windows)]
fn long_path(path: &Path) -> std::ffi::OsString {
    use std::{
        ffi::OsString,
        os::windows::ffi::{OsStrExt, OsStringExt},
    };
    let value = path.as_os_str();
    let encoded = value.encode_wide().collect::<Vec<_>>();
    let already_extended = encoded.starts_with(&[92, 92, 63, 92]);
    if already_extended || encoded.len() < 240 {
        return value.to_os_string();
    }
    if encoded.starts_with(&[92, 92]) {
        let mut extended = r"\\?\UNC\".encode_utf16().collect::<Vec<_>>();
        extended.extend_from_slice(&encoded[2..]);
        OsString::from_wide(&extended)
    } else {
        let mut extended = r"\\?\".encode_utf16().collect::<Vec<_>>();
        extended.extend_from_slice(&encoded);
        OsString::from_wide(&extended)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refuses_recycle_without_explicit_confirmation() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("duplicate.bin");
        std::fs::write(&path, b"duplicate").unwrap();
        let candidate = RecycleCandidate {
            path: path.clone(),
            size_bytes: 9,
            sha256: "not-read".to_owned(),
            file_identity: Some("identity".to_owned()),
        };
        let called = std::cell::Cell::new(false);
        let result = move_verified_duplicate_with(&candidate, &[], false, |_| {
            called.set(true);
            Ok(())
        });
        assert!(result.is_err());
        assert!(!called.get());
        assert!(path.exists());
    }

    #[test]
    fn requires_a_verified_independent_copy_before_recycle() {
        let directory = tempfile::tempdir().unwrap();
        let target_path = directory.path().join("target.bin");
        let retained_path = directory.path().join("retained.bin");
        std::fs::write(&target_path, b"duplicate").unwrap();
        std::fs::write(&retained_path, b"duplicate").unwrap();
        let mut target = recycle_candidate(&target_path, "same-hash");
        let retained = recycle_candidate(&retained_path, "same-hash");
        let called = std::cell::Cell::new(false);
        let result =
            move_verified_duplicate_with(&target, std::slice::from_ref(&retained), true, |_| {
                called.set(true);
                Ok(())
            });
        assert!(result.is_err());
        assert!(!called.get());
        assert!(target_path.exists());

        target.sha256 = actual_sha256(&target_path);
        let mut retained = retained;
        retained.sha256 = actual_sha256(&retained_path);
        let result = move_verified_duplicate_with(&target, &[retained], true, |_| Ok(()));
        assert!(result.is_ok());
    }

    fn recycle_candidate(path: &Path, sha256: &str) -> RecycleCandidate {
        RecycleCandidate {
            path: path.to_path_buf(),
            size_bytes: 9,
            sha256: sha256.to_owned(),
            file_identity: file_identity(&File::open(path).unwrap()).unwrap(),
        }
    }

    fn actual_sha256(path: &Path) -> String {
        format!("{:x}", Sha256::digest(std::fs::read(path).unwrap()))
    }

    #[cfg(windows)]
    #[test]
    fn identifies_hard_links_as_the_same_file() {
        let directory = tempfile::tempdir().unwrap();
        let original = directory.path().join("original.bin");
        let hard_link = directory.path().join("hard-link.bin");
        std::fs::write(&original, b"same").unwrap();
        std::fs::hard_link(&original, &hard_link).unwrap();
        let first = super::open_read_only_no_follow(&original).unwrap();
        let second = super::open_read_only_no_follow(&hard_link).unwrap();
        assert_eq!(
            super::file_identity(&first).unwrap(),
            super::file_identity(&second).unwrap()
        );
    }
}
