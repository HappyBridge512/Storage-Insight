use std::path::PathBuf;

#[cfg(windows)]
pub fn save_report_dialog(default_name: &str, extension: &str) -> anyhow::Result<Option<PathBuf>> {
    use std::{mem::size_of, os::windows::ffi::OsStringExt};
    use windows::{
        core::{PCWSTR, PWSTR},
        Win32::{
            Foundation::HWND,
            UI::Controls::Dialogs::{
                CommDlgExtendedError, GetSaveFileNameW, OFN_EXPLORER, OFN_NOCHANGEDIR,
                OFN_OVERWRITEPROMPT, OFN_PATHMUSTEXIST, OPENFILENAMEW,
            },
        },
    };

    let (label, pattern) = match extension {
        "csv" => ("CSV report", "*.csv"),
        "json" => ("JSON report", "*.json"),
        "html" => ("HTML report", "*.html"),
        _ => anyhow::bail!("unsupported report extension: {extension}"),
    };
    let filter = format!("{label} (*.{extension})\0{pattern}\0All files (*.*)\0*.*\0\0")
        .encode_utf16()
        .collect::<Vec<_>>();
    let default_extension = extension.encode_utf16().chain(Some(0)).collect::<Vec<_>>();
    let title = "Save Storage Insight report"
        .encode_utf16()
        .chain(Some(0))
        .collect::<Vec<_>>();
    let mut filename = vec![0u16; 32_768];
    let max_default_name_units = filename.len() - 1;
    for (slot, unit) in filename
        .iter_mut()
        .zip(default_name.encode_utf16().take(max_default_name_units))
    {
        *slot = unit;
    }

    let mut dialog = OPENFILENAMEW {
        lStructSize: size_of::<OPENFILENAMEW>() as u32,
        hwndOwner: HWND::default(),
        lpstrFilter: PCWSTR(filter.as_ptr()),
        nFilterIndex: 1,
        lpstrFile: PWSTR(filename.as_mut_ptr()),
        nMaxFile: filename.len() as u32,
        lpstrTitle: PCWSTR(title.as_ptr()),
        lpstrDefExt: PCWSTR(default_extension.as_ptr()),
        Flags: OFN_EXPLORER | OFN_OVERWRITEPROMPT | OFN_PATHMUSTEXIST | OFN_NOCHANGEDIR,
        ..Default::default()
    };
    let saved = unsafe { GetSaveFileNameW(&mut dialog) };
    if saved.as_bool() {
        let length = filename
            .iter()
            .position(|unit| *unit == 0)
            .unwrap_or(filename.len());
        return Ok(Some(PathBuf::from(std::ffi::OsString::from_wide(
            &filename[..length],
        ))));
    }
    let error = unsafe { CommDlgExtendedError() }.0;
    if error != 0 {
        anyhow::bail!("Windows Save File dialog failed with code 0x{error:08X}");
    }
    Ok(None)
}

#[cfg(not(windows))]
pub fn save_report_dialog(
    _default_name: &str,
    _extension: &str,
) -> anyhow::Result<Option<PathBuf>> {
    anyhow::bail!("the Windows Save File dialog is supported only on Windows")
}
