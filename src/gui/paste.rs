//! Pasting files copied elsewhere (Explorer, File Pilot, a zip folder...) into the device pane.
//!
//! egui turns Ctrl+V into a text paste and drops the keystroke when the clipboard holds no
//! text, which is the case for copied files. So the window is subclassed to notice the
//! shortcut itself, and the files are read from the clipboard through OLE, the same way a
//! drop from Explorer is read.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use eframe::egui;
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::System::Com::{FORMATETC, TYMED_HGLOBAL};
use windows::Win32::System::DataExchange::{IsClipboardFormatAvailable, RegisterClipboardFormatW};
use windows::Win32::System::Memory::{GlobalLock, GlobalUnlock};
use windows::Win32::System::Ole::{CF_HDROP, DROPEFFECT_MOVE, OleGetClipboard, OleSetClipboard, ReleaseStgMedium};
use windows::Win32::UI::Input::KeyboardAndMouse::{GetKeyState, VIRTUAL_KEY, VK_CONTROL, VK_INSERT, VK_MENU, VK_SHIFT, VK_V};
use windows::Win32::UI::Shell::{CFSTR_PREFERREDDROPEFFECT, DefSubclassProc, SetWindowSubclass};
use windows::Win32::UI::WindowsAndMessaging::WM_KEYDOWN;

use crate::dnd;

struct Hook {
    pressed: Arc<AtomicBool>,
    ctx: egui::Context,
}

/// Watch the window for Ctrl+V and Shift+Insert. The returned flag is set when one is pressed.
pub fn watch_shortcut(hwnd: HWND, ctx: egui::Context) -> Arc<AtomicBool> {
    let pressed = Arc::new(AtomicBool::new(false));
    // Lives as long as the window, which is as long as the app.
    let hook = Box::into_raw(Box::new(Hook { pressed: pressed.clone(), ctx }));
    unsafe {
        if !SetWindowSubclass(hwnd, Some(subclass), 1, hook as usize).as_bool() {
            drop(Box::from_raw(hook));
        }
    }
    pressed
}

unsafe extern "system" fn subclass(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM, _id: usize, data: usize) -> LRESULT {
    // Bit 30 of lparam: the key was already down (auto-repeat).
    if msg == WM_KEYDOWN && lparam.0 & (1 << 30) == 0 {
        let down = |vk: VIRTUAL_KEY| unsafe { GetKeyState(vk.0 as i32) } < 0;
        let key = VIRTUAL_KEY(wparam.0 as u16);
        // Ctrl+Alt is AltGr on many layouts: leave that alone.
        let ctrl_v = key == VK_V && down(VK_CONTROL) && !down(VK_MENU);
        let shift_insert = key == VK_INSERT && down(VK_SHIFT) && !down(VK_CONTROL) && !down(VK_MENU);
        if ctrl_v || shift_insert {
            let hook = unsafe { &*(data as *const Hook) };
            hook.pressed.store(true, Ordering::SeqCst);
            hook.ctx.request_repaint();
        }
    }
    unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) }
}

/// Whether the clipboard holds files right now. Cheap enough to call while a menu is open.
pub fn has_files() -> bool {
    unsafe {
        IsClipboardFormatAvailable(CF_HDROP.0 as u32).is_ok()
            || IsClipboardFormatAvailable(dnd::descriptor_format() as u32).is_ok()
    }
}

/// The files on the clipboard, or `None` if it holds no files. Virtual files (items inside
/// a zip, say) are extracted to a temporary folder first, returned as the second item.
pub fn read() -> anyhow::Result<Option<(Vec<PathBuf>, Option<PathBuf>)>> {
    let data = unsafe { OleGetClipboard() }?;
    if !dnd::offers(&data, CF_HDROP.0) && !dnd::offers(&data, dnd::descriptor_format()) {
        return Ok(None);
    }
    let (paths, temp) = dnd::read_drop(&data)?;
    if paths.is_empty() {
        if let Some(t) = temp {
            let _ = std::fs::remove_dir_all(t);
        }
        return Ok(None);
    }
    Ok(Some((paths, temp)))
}

/// Whether the files on the clipboard were cut rather than copied: Explorer (and DroidHaul)
/// mark a cut with a preferred drop effect of "move".
pub fn is_cut() -> bool {
    unsafe {
        let Ok(data) = OleGetClipboard() else { return false };
        let format = RegisterClipboardFormatW(CFSTR_PREFERREDDROPEFFECT) as u16;
        let fe = FORMATETC { cfFormat: format, ptd: std::ptr::null_mut(), dwAspect: 1, lindex: -1, tymed: TYMED_HGLOBAL.0 as u32 };
        let Ok(mut medium) = data.GetData(&fe) else { return false };
        let h = medium.u.hGlobal;
        let p = GlobalLock(h) as *const u32;
        let effect = if p.is_null() { 0 } else { p.read_unaligned() };
        let _ = GlobalUnlock(h);
        ReleaseStgMedium(&mut medium);
        effect & DROPEFFECT_MOVE.0 != 0
    }
}

/// Empty the clipboard, as Explorer does once cut files have been pasted.
pub fn clear() {
    unsafe {
        let _ = OleSetClipboard(None);
    }
}
