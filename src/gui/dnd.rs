//! Drops from other apps (Explorer, file dialogs, zip folders, browsers) via OLE.
//!
//! This replaces winit's drop handler so we know exactly where the pointer is (which pane,
//! which folder row) and can accept "virtual" files that have no path on disk, such as
//! items inside a zip archive or on another phone. Those are copied to a temporary folder
//! first and uploaded from there.

use std::cell::{Cell, RefCell};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use eframe::egui;
use windows::Win32::Foundation::{HGLOBAL, HWND, POINT, POINTL, S_OK};
use windows::Win32::Graphics::Gdi::ScreenToClient;
use windows::Win32::Storage::FileSystem::FILE_ATTRIBUTE_DIRECTORY;
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, CoCreateInstance, DVASPECT_CONTENT, FORMATETC, IDataObject, TYMED_HGLOBAL, TYMED_ISTREAM,
};
use windows::Win32::System::DataExchange::RegisterClipboardFormatW;
use windows::Win32::System::Memory::{GlobalLock, GlobalSize, GlobalUnlock};
use windows::Win32::System::Ole::{
    CF_HDROP, DROPEFFECT, DROPEFFECT_COPY, DROPEFFECT_NONE, IDropTarget, IDropTarget_Impl, RegisterDragDrop,
    ReleaseStgMedium, RevokeDragDrop,
};
use windows::Win32::System::SystemServices::MODIFIERKEYS_FLAGS;
use windows::Win32::UI::Shell::{
    CFSTR_FILECONTENTS, CFSTR_FILEDESCRIPTORW, CLSID_DragDropHelper, DragQueryFileW, FD_ATTRIBUTES, FD_WRITESTIME,
    FILEDESCRIPTORW, FILEGROUPDESCRIPTORW, HDROP, IDropTargetHelper,
};
use windows::core::{Ref, implement};

use crate::pane::Side;

/// A place a drop can land, published by the panes every frame (in points).
#[derive(Clone)]
pub struct Zone {
    pub rect: egui::Rect,
    pub side: Side,
    /// A folder row's key, or `None` for the pane's open folder.
    pub key: Option<String>,
    pub accepts: bool,
}

pub struct ExternalDrop {
    pub side: Side,
    pub key: Option<String>,
    pub paths: Vec<PathBuf>,
    /// Temporary folder holding extracted virtual files, to delete after the upload.
    pub temp: Option<PathBuf>,
}

#[derive(Default)]
pub struct Shared {
    pub zones: Vec<Zone>,
    pub pixels_per_point: f32,
    /// The zone under an external drag right now.
    pub hover: Option<(Side, Option<String>)>,
    pub drops: Vec<ExternalDrop>,
    pub errors: Vec<String>,
}

pub fn register(hwnd: HWND, shared: Arc<Mutex<Shared>>, ctx: egui::Context) -> windows::core::Result<IDropTarget> {
    let helper: Option<IDropTargetHelper> =
        unsafe { CoCreateInstance(&CLSID_DragDropHelper, None, CLSCTX_INPROC_SERVER) }.ok();
    let target: IDropTarget =
        Target { hwnd, shared, ctx, helper, accept: Cell::new(false), data: RefCell::new(None) }.into();
    unsafe {
        // winit registered its own handler; ours replaces it.
        let _ = RevokeDragDrop(hwnd);
        RegisterDragDrop(hwnd, &target)?;
    }
    Ok(target)
}

/// Testing aid: run a drop of the shell items at `paths` through `target`, as if the
/// user dragged them from Explorer to client point `at` (in pixels).
pub fn simulate_drop(target: &IDropTarget, hwnd: HWND, paths: &[PathBuf], at: (i32, i32)) -> anyhow::Result<()> {
    use windows::Win32::Graphics::Gdi::ClientToScreen;
    use windows::Win32::UI::Shell::Common::ITEMIDLIST;
    use windows::Win32::UI::Shell::{BHID_DataObject, IShellItemArray, ILFree, SHCreateShellItemArrayFromIDLists, SHParseDisplayName};
    unsafe {
        let mut pidls: Vec<*mut ITEMIDLIST> = Vec::new();
        for p in paths {
            let mut pidl = std::ptr::null_mut();
            SHParseDisplayName(&windows::core::HSTRING::from(p.as_os_str()), None, &mut pidl, 0, None)?;
            pidls.push(pidl);
        }
        let consts: Vec<*const ITEMIDLIST> = pidls.iter().map(|p| *p as *const _).collect();
        let array: IShellItemArray = SHCreateShellItemArrayFromIDLists(&consts)?;
        for p in pidls {
            ILFree(Some(p));
        }
        let data: IDataObject = array.BindToHandler(None, &BHID_DataObject)?;
        let mut pt = POINT { x: at.0, y: at.1 };
        let _ = ClientToScreen(hwnd, &mut pt);
        let pt = POINTL { x: pt.x, y: pt.y };
        let mut effect = DROPEFFECT_COPY;
        target.DragEnter(&data, MODIFIERKEYS_FLAGS(0), pt, &mut effect)?;
        target.DragOver(MODIFIERKEYS_FLAGS(0), pt, &mut effect)?;
        let mut effect = DROPEFFECT_COPY;
        target.Drop(&data, MODIFIERKEYS_FLAGS(0), pt, &mut effect)?;
        Ok(())
    }
}

#[implement(IDropTarget)]
struct Target {
    hwnd: HWND,
    shared: Arc<Mutex<Shared>>,
    ctx: egui::Context,
    helper: Option<IDropTargetHelper>,
    accept: Cell<bool>,
    data: RefCell<Option<IDataObject>>,
}

fn formatetc(format: u16, index: i32, tymed: i32) -> FORMATETC {
    FORMATETC { cfFormat: format, ptd: std::ptr::null_mut(), dwAspect: DVASPECT_CONTENT.0, lindex: index, tymed: tymed as u32 }
}

pub fn descriptor_format() -> u16 {
    unsafe { RegisterClipboardFormatW(CFSTR_FILEDESCRIPTORW) as u16 }
}

fn contents_format() -> u16 {
    unsafe { RegisterClipboardFormatW(CFSTR_FILECONTENTS) as u16 }
}

pub fn offers(data: &IDataObject, format: u16) -> bool {
    unsafe { data.QueryGetData(&formatetc(format, -1, TYMED_HGLOBAL.0)) == S_OK }
}

impl Target_Impl {
    /// Find the zone under a screen point and publish it as the hover target.
    fn locate(&self, pt: &POINTL) -> Option<Zone> {
        let mut p = POINT { x: pt.x, y: pt.y };
        unsafe {
            let _ = ScreenToClient(self.hwnd, &mut p);
        }
        let mut shared = self.shared.lock().unwrap();
        let ppp = if shared.pixels_per_point > 0.0 { shared.pixels_per_point } else { 1.0 };
        let pos = egui::pos2(p.x as f32 / ppp, p.y as f32 / ppp);
        let zone = shared
            .zones
            .iter()
            .filter(|z| z.rect.contains(pos))
            .min_by_key(|z| z.key.is_none())
            .cloned()
            .filter(|z| z.accepts);
        shared.hover = zone.as_ref().map(|z| (z.side, z.key.clone()));
        zone
    }

    fn effect(&self, pt: &POINTL) -> DROPEFFECT {
        let zone = self.locate(pt);
        self.ctx.request_repaint();
        if self.accept.get() && zone.is_some() { DROPEFFECT_COPY } else { DROPEFFECT_NONE }
    }
}

impl IDropTarget_Impl for Target_Impl {
    fn DragEnter(
        &self,
        data: Ref<IDataObject>,
        _keys: MODIFIERKEYS_FLAGS,
        pt: &POINTL,
        effect: *mut DROPEFFECT,
    ) -> windows::core::Result<()> {
        let data = data.ok()?;
        // Our own drags out of the window are not taken back in.
        let ours = offers(data, crate::dragout::self_format());
        self.accept.set(!ours && (offers(data, CF_HDROP.0) || offers(data, descriptor_format())));
        *self.data.borrow_mut() = Some(data.clone());
        let e = self.effect(pt);
        unsafe {
            *effect = e;
            if let Some(h) = &self.helper {
                let _ = h.DragEnter(self.hwnd, data, &POINT { x: pt.x, y: pt.y }, e);
            }
        }
        Ok(())
    }

    fn DragOver(&self, _keys: MODIFIERKEYS_FLAGS, pt: &POINTL, effect: *mut DROPEFFECT) -> windows::core::Result<()> {
        let e = self.effect(pt);
        unsafe {
            *effect = e;
            if let Some(h) = &self.helper {
                let _ = h.DragOver(&POINT { x: pt.x, y: pt.y }, e);
            }
        }
        Ok(())
    }

    fn DragLeave(&self) -> windows::core::Result<()> {
        self.shared.lock().unwrap().hover = None;
        *self.data.borrow_mut() = None;
        if let Some(h) = &self.helper {
            unsafe {
                let _ = h.DragLeave();
            }
        }
        self.ctx.request_repaint();
        Ok(())
    }

    fn Drop(
        &self,
        data: Ref<IDataObject>,
        _keys: MODIFIERKEYS_FLAGS,
        pt: &POINTL,
        effect: *mut DROPEFFECT,
    ) -> windows::core::Result<()> {
        let data = data.ok()?;
        let zone = self.locate(pt);
        let mut result = DROPEFFECT_NONE;
        if let (true, Some(zone)) = (self.accept.get(), zone) {
            match read_drop(data) {
                Ok((paths, temp)) if !paths.is_empty() => {
                    self.shared.lock().unwrap().drops.push(ExternalDrop { side: zone.side, key: zone.key, paths, temp });
                    result = DROPEFFECT_COPY;
                }
                Ok(_) => {}
                Err(e) => self.shared.lock().unwrap().errors.push(format!("Couldn't read the dropped files: {e:#}")),
            }
        }
        unsafe {
            *effect = result;
            if let Some(h) = &self.helper {
                let _ = h.Drop(data, &POINT { x: pt.x, y: pt.y }, result);
            }
        }
        self.shared.lock().unwrap().hover = None;
        *self.data.borrow_mut() = None;
        self.ctx.request_repaint();
        Ok(())
    }
}

/// Paths of the dropped items. Virtual files are extracted to a temporary folder first.
pub fn read_drop(data: &IDataObject) -> anyhow::Result<(Vec<PathBuf>, Option<PathBuf>)> {
    if offers(data, CF_HDROP.0) {
        return Ok((hdrop_paths(data)?, None));
    }
    let dir = std::env::temp_dir().join(format!("droidhaul-drop-{}-{}", std::process::id(), unique()));
    fs::create_dir_all(&dir)?;
    match extract_virtual(data, &dir) {
        Ok(paths) => Ok((paths, Some(dir))),
        Err(e) => {
            let _ = fs::remove_dir_all(&dir);
            Err(e)
        }
    }
}

fn unique() -> u128 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0)
}

fn hdrop_paths(data: &IDataObject) -> anyhow::Result<Vec<PathBuf>> {
    unsafe {
        let mut medium = data.GetData(&formatetc(CF_HDROP.0, -1, TYMED_HGLOBAL.0))?;
        let hdrop = HDROP(medium.u.hGlobal.0);
        let count = DragQueryFileW(hdrop, u32::MAX, None);
        let mut out = Vec::with_capacity(count as usize);
        for i in 0..count {
            let len = DragQueryFileW(hdrop, i, None) as usize;
            let mut buf = vec![0u16; len + 1];
            DragQueryFileW(hdrop, i, Some(&mut buf));
            out.push(PathBuf::from(String::from_utf16_lossy(&buf[..len])));
        }
        ReleaseStgMedium(&mut medium);
        Ok(out)
    }
}

/// Copy FileGroupDescriptorW + FileContents items into `dir`. Returns the top-level items.
fn extract_virtual(data: &IDataObject, dir: &Path) -> anyhow::Result<Vec<PathBuf>> {
    let descriptors: Vec<FILEDESCRIPTORW> = unsafe {
        let mut medium = data.GetData(&formatetc(descriptor_format(), -1, TYMED_HGLOBAL.0))?;
        let hg: HGLOBAL = medium.u.hGlobal;
        let group = GlobalLock(hg) as *const FILEGROUPDESCRIPTORW;
        if group.is_null() {
            ReleaseStgMedium(&mut medium);
            anyhow::bail!("empty file list");
        }
        let count = (*group).cItems as usize;
        let first = std::ptr::addr_of!((*group).fgd) as *const FILEDESCRIPTORW;
        let list = (0..count).map(|i| std::ptr::read_unaligned(first.add(i))).collect();
        let _ = GlobalUnlock(hg);
        ReleaseStgMedium(&mut medium);
        list
    };

    let mut top = Vec::new();
    for (i, d) in descriptors.iter().enumerate() {
        // The struct is packed: copy fields out before borrowing them.
        let (name_buf, flags, attrs, written) = (d.cFileName, d.dwFlags, d.dwFileAttributes, d.ftLastWriteTime);
        let end = name_buf.iter().position(|&c| c == 0).unwrap_or(name_buf.len());
        let rel = String::from_utf16_lossy(&name_buf[..end]);
        // Only plain relative parts; never let a name climb out of the temp folder.
        let parts: Vec<String> = rel
            .split(['\\', '/'])
            .filter(|p| !p.is_empty() && *p != "." && *p != "..")
            .map(droidhaul::transfer::local_name)
            .collect();
        if parts.is_empty() {
            continue;
        }
        let target = parts.iter().fold(dir.to_path_buf(), |p, part| p.join(part));
        let is_dir = flags & FD_ATTRIBUTES.0 as u32 != 0 && attrs & FILE_ATTRIBUTE_DIRECTORY.0 != 0;
        if is_dir {
            fs::create_dir_all(&target)?;
        } else {
            if let Some(parent) = target.parent() {
                fs::create_dir_all(parent)?;
            }
            write_contents(data, i as i32, &target)?;
            if flags & FD_WRITESTIME.0 as u32 != 0 {
                let ft = written;
                let ticks = ((ft.dwHighDateTime as u64) << 32) | ft.dwLowDateTime as u64;
                if let Some(unix) = ticks.checked_sub(116_444_736_000_000_000) {
                    let t = std::time::UNIX_EPOCH + std::time::Duration::from_nanos(unix * 100);
                    if let Ok(f) = fs::OpenOptions::new().write(true).open(&target) {
                        let _ = f.set_modified(t);
                    }
                }
            }
        }
        if parts.len() == 1 {
            top.push(target);
        }
    }
    Ok(top)
}

fn write_contents(data: &IDataObject, index: i32, target: &Path) -> anyhow::Result<()> {
    unsafe {
        let mut medium = data.GetData(&formatetc(contents_format(), index, TYMED_ISTREAM.0 | TYMED_HGLOBAL.0))?;
        let mut file = fs::File::create(target)?;
        let result = (|| -> anyhow::Result<()> {
            if medium.tymed == TYMED_ISTREAM.0 as u32 {
                let stream = (*medium.u.pstm).as_ref().ok_or_else(|| anyhow::anyhow!("no data stream"))?;
                let mut buf = vec![0u8; 1024 * 1024];
                loop {
                    let mut read = 0u32;
                    stream.Read(buf.as_mut_ptr() as *mut _, buf.len() as u32, Some(&mut read)).ok()?;
                    if read == 0 {
                        break;
                    }
                    file.write_all(&buf[..read as usize])?;
                }
            } else {
                let hg = medium.u.hGlobal;
                let size = GlobalSize(hg);
                let p = GlobalLock(hg) as *const u8;
                if !p.is_null() {
                    file.write_all(std::slice::from_raw_parts(p, size))?;
                    let _ = GlobalUnlock(hg);
                }
            }
            Ok(())
        })();
        ReleaseStgMedium(&mut medium);
        result
    }
}
