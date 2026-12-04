use std::{
    env, fs,
    io::{Error, ErrorKind},
    path::PathBuf,
};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let icon =
        PathBuf::from(env::var("CARGO_MANIFEST_DIR")?).join("../../assets/storage-insight.ico");
    println!("cargo:rerun-if-changed={}", icon.display());

    let target = env::var("TARGET")?;
    let host = env::var("HOST")?;
    if !target.contains("windows") || !host.contains("windows") {
        return Ok(());
    }

    add_windows_sdk_resource_compiler(&target)?;
    let icon = icon.canonicalize()?;
    let icon = icon.to_str().ok_or_else(|| {
        Error::new(
            ErrorKind::InvalidData,
            "application icon path is not valid UTF-8",
        )
    })?;
    let version = env::var("CARGO_PKG_VERSION")?;
    let mut resources = winres::WindowsResource::new();
    resources.set_icon(icon);
    resources.set("FileDescription", "Storage Insight");
    resources.set("ProductName", "Storage Insight");
    resources.set("OriginalFilename", "storage-insight.exe");
    resources.set("InternalName", "storage-insight");
    resources.set("FileVersion", &version);
    resources.set("ProductVersion", &version);
    resources.compile().map_err(|error| {
        Error::other(format!(
            "could not embed Windows executable resources: {error}"
        ))
    })?;
    Ok(())
}

fn add_windows_sdk_resource_compiler(target: &str) -> Result<(), Box<dyn std::error::Error>> {
    let mut path_entries =
        env::split_paths(&env::var_os("PATH").unwrap_or_default()).collect::<Vec<_>>();
    if path_entries
        .iter()
        .any(|entry| entry.join("rc.exe").is_file())
    {
        return Ok(());
    }

    let sdk_root = env::var_os("WindowsSdkDir")
        .map(PathBuf::from)
        .or_else(|| {
            env::var_os("ProgramFiles(x86)")
                .map(PathBuf::from)
                .map(|program_files| program_files.join("Windows Kits").join("10"))
        })
        .ok_or_else(|| Error::new(ErrorKind::NotFound, "Windows SDK directory was not found"))?;
    let architecture = if target.starts_with("aarch64-") {
        "arm64"
    } else if target.starts_with("i686-") {
        "x86"
    } else {
        "x64"
    };
    let mut versions = fs::read_dir(sdk_root.join("bin"))?
        .filter_map(Result::ok)
        .filter(|entry| entry.path().is_dir())
        .collect::<Vec<_>>();
    versions.sort_by_key(|entry| entry.file_name());

    if let Some(resource_directory) = versions
        .iter()
        .rev()
        .map(|version| version.path().join(architecture))
        .find(|directory| directory.join("rc.exe").is_file())
    {
        path_entries.insert(0, resource_directory);
        env::set_var("PATH", env::join_paths(path_entries)?);
        Ok(())
    } else {
        Err(Error::new(
            ErrorKind::NotFound,
            "Windows SDK rc.exe was not found for the target architecture",
        )
        .into())
    }
}
