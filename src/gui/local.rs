//! The PC side: folder listings, the "This PC" start page, and shell actions.

use std::os::windows::ffi::OsStrExt;
use std::os::windows::fs::MetadataExt;
use std::path::{Path, PathBuf};

use windows::Win32::Storage::FileSystem::{GetDiskFreeSpaceExW, GetLogicalDriveStringsW, GetVolumeInformationW};
use windows::Win32::UI::Shell::{
    FO_DELETE, FOF_ALLOWUNDO, FOF_NOCONFIRMATION, FOF_NOERRORUI, FOF_SILENT, FOLDERID_Desktop, FOLDERID_Documents,
    FOLDERID_Downloads, FOLDERID_Music, FOLDERID_Pictures, FOLDERID_Videos, KF_FLAG_DEFAULT, SHFILEOPSTRUCTW,
    SHFileOperationW, SHGetKnownFolderPath, ShellExecuteW,
};
use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
use windows::core::{GUID, HSTRING, PCWSTR, w};

use crate::pane::Row;
use crate::theme::{file_icon, icon};

const HIDDEN: u32 = 0x2;
const SYSTEM: u32 = 0x4;

fn wide(s: &std::ffi::OsStr) -> Vec<u16> {
    s.encode_wide().chain(Some(0)).collect()
}

pub fn row_for(path: &Path, meta: &std::fs::Metadata) -> Row {
    let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| path.display().to_string());
    let is_dir = meta.is_dir();
    let attrs = meta.file_attributes();
    Row {
        key: path.display().to_string(),
        icon: file_icon(&name, is_dir),
        hidden: attrs & (HIDDEN | SYSTEM) != 0 || name.starts_with('.'),
        size: if is_dir { 0 } else { meta.len() },
        modified: meta.modified().ok(),
        name,
        is_dir,
        note: String::new(),
        entry: None,
        path: Some(path.to_path_buf()),
    }
}

/// List a folder. Runs on a helper thread: network and sleeping disks can be slow.
pub fn list(path: &Path) -> Result<Vec<Row>, String> {
    let rd = std::fs::read_dir(path).map_err(|e| e.to_string())?;
    let mut rows = Vec::new();
    for item in rd.flatten() {
        // Files still being written by a transfer are not shown.
        if item.file_name().to_string_lossy().ends_with(droidcopy::transfer::PART_SUFFIX) {
            continue;
        }
        let p = item.path();
        // Follow links so linked folders open like folders.
        let meta = match std::fs::metadata(&p).or_else(|_| item.metadata()) {
            Ok(m) => m,
            Err(_) => continue,
        };
        rows.push(row_for(&p, &meta));
    }
    Ok(rows)
}

fn known_folder(id: &GUID) -> Option<PathBuf> {
    unsafe {
        let p = SHGetKnownFolderPath(id, KF_FLAG_DEFAULT, None).ok()?;
        let s = p.to_string().ok();
        windows::Win32::System::Com::CoTaskMemFree(Some(p.0 as *const _));
        s.map(PathBuf::from)
    }
}

/// The start page: common folders, then every drive.
pub fn roots() -> Vec<Row> {
    let mut rows = Vec::new();
    for (id, name, glyph) in [
        (FOLDERID_Desktop, "Desktop", icon::DESKTOP),
        (FOLDERID_Downloads, "Downloads", icon::DOWNLOAD),
        (FOLDERID_Documents, "Documents", icon::FILE_DOC),
        (FOLDERID_Pictures, "Pictures", icon::FILE_IMAGE),
        (FOLDERID_Videos, "Videos", icon::FILE_VIDEO),
        (FOLDERID_Music, "Music", icon::FILE_AUDIO),
    ] {
        if let Some(path) = known_folder(&id).filter(|p| p.is_dir()) {
            rows.push(Row {
                key: path.display().to_string(),
                name: name.into(),
                is_dir: true,
                size: 0,
                modified: None,
                hidden: false,
                icon: glyph,
                note: String::new(),
                entry: None,
                path: Some(path),
            });
        }
    }
    for drive in drives() {
        let label = volume_label(&drive);
        let letter = drive.trim_end_matches('\\').to_string();
        let name = if label.is_empty() { format!("Local disk ({letter})") } else { format!("{label} ({letter})") };
        let note = disk_space(Path::new(&drive))
            .map(|(total, free)| format!("{} free of {}", droidcopy::human_size(free), droidcopy::human_size(total)))
            .unwrap_or_default();
        rows.push(Row {
            key: drive.clone(),
            name,
            is_dir: true,
            size: 0,
            modified: None,
            hidden: false,
            icon: icon::HARD_DRIVE,
            note,
            entry: None,
            path: Some(PathBuf::from(drive)),
        });
    }
    rows
}

fn drives() -> Vec<String> {
    let mut buf = vec![0u16; 512];
    let n = unsafe { GetLogicalDriveStringsW(Some(&mut buf)) } as usize;
    buf[..n.min(buf.len())].split(|&c| c == 0).filter(|s| !s.is_empty()).map(String::from_utf16_lossy).collect()
}

fn volume_label(root: &str) -> String {
    let mut name = [0u16; 261];
    let ok = unsafe { GetVolumeInformationW(&HSTRING::from(root), Some(&mut name), None, None, None, None) }.is_ok();
    if !ok {
        return String::new();
    }
    let end = name.iter().position(|&c| c == 0).unwrap_or(0);
    String::from_utf16_lossy(&name[..end])
}

/// (total, free) bytes on the volume holding `path`.
pub fn disk_space(path: &Path) -> Option<(u64, u64)> {
    let (mut free, mut total) = (0u64, 0u64);
    unsafe { GetDiskFreeSpaceExW(&HSTRING::from(path.as_os_str()), Some(&mut free), Some(&mut total), None) }.ok()?;
    Some((total, free))
}

/// Move files and folders to the Recycle Bin.
pub fn recycle(paths: &[PathBuf]) -> Result<(), String> {
    let mut list: Vec<u16> = Vec::new();
    for p in paths {
        list.extend(p.as_os_str().encode_wide());
        list.push(0);
    }
    list.push(0);
    let mut op = SHFILEOPSTRUCTW {
        wFunc: FO_DELETE,
        pFrom: PCWSTR(list.as_ptr()),
        fFlags: (FOF_ALLOWUNDO | FOF_NOCONFIRMATION | FOF_SILENT | FOF_NOERRORUI).0 as u16,
        ..Default::default()
    };
    let code = unsafe { SHFileOperationW(&mut op) };
    if code != 0 {
        return Err(format!("Windows could not move them to the Recycle Bin (code {code:#x})"));
    }
    if op.fAnyOperationsAborted.as_bool() {
        return Err("Some items were not deleted".into());
    }
    Ok(())
}

/// Open a file with its default app.
pub fn open(path: &Path) {
    let file = wide(path.as_os_str());
    unsafe {
        ShellExecuteW(None, w!("open"), PCWSTR(file.as_ptr()), PCWSTR::null(), PCWSTR::null(), SW_SHOWNORMAL);
    }
}

/// Show a file selected in Explorer.
pub fn reveal(path: &Path) {
    let _ = std::process::Command::new("explorer.exe").arg(format!("/select,{}", path.display())).spawn();
}
