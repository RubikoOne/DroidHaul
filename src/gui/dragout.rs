//! Dragging device files out of the window, onto Explorer, the desktop or another app.
//!
//! When a drag leaves the window, the files start copying from the device into a staging
//! folder and an OLE drag begins with a data object that lists the staged paths (CF_HDROP).
//! The data object hands out those paths only once the copy is complete and verified, so a
//! drop target never sees a partial file.
//!
//! The data object lives in the multithreaded apartment: Explorer's calls (which may block
//! while the copy finishes) then run on COM worker threads instead of freezing this window.
//! It also implements `IDataObjectAsyncCapability`, which lets Explorer do the copy in the
//! background with its own progress dialog.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use droidhaul::transfer::{Control, Phase, Snapshot};
use windows::Win32::Foundation::{
    DRAGDROP_S_CANCEL, DRAGDROP_S_DROP, DRAGDROP_S_USEDEFAULTCURSORS, DV_E_FORMATETC, E_FAIL, E_NOTIMPL,
    OLE_E_ADVISENOTSUPPORTED, S_OK,
};
use windows::Win32::System::Com::Marshal::CoMarshalInterThreadInterfaceInStream;
use windows::Win32::System::Com::StructuredStorage::CoGetInterfaceAndReleaseStream;
use windows::Win32::System::Com::{
    COINIT_MULTITHREADED, CoInitializeEx, DATADIR_GET, FORMATETC, IAdviseSink, IBindCtx, IDataObject, IDataObject_Impl,
    IEnumFORMATETC, IEnumSTATDATA, IStream, STGMEDIUM, STGMEDIUM_0, TYMED_HGLOBAL,
};
use windows::Win32::System::DataExchange::RegisterClipboardFormatW;
use windows::Win32::System::Memory::{GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock};
use windows::Win32::System::Ole::{
    CF_HDROP, DROPEFFECT, DROPEFFECT_COPY, DROPEFFECT_MOVE, DoDragDrop, IDropSource, IDropSource_Impl, OleFlushClipboard, OleSetClipboard, ReleaseStgMedium,
};
use windows::Win32::System::SystemServices::{MK_LBUTTON, MODIFIERKEYS_FLAGS};
use windows::Win32::UI::Shell::{
    CFSTR_PASTESUCCEEDED, CFSTR_PERFORMEDDROPEFFECT, CFSTR_PREFERREDDROPEFFECT, IDataObjectAsyncCapability, IDataObjectAsyncCapability_Impl,
    SHCreateStdEnumFmtEtc,
};
use windows::core::{BOOL, HRESULT, Interface, Ref, implement, w};

/// Shared between the drag, the data object and the app.
#[derive(Default)]
pub struct OutState {
    /// The button went up over a drop target.
    pub dropping: AtomicBool,
    /// The target took the async route (StartOperation).
    pub async_started: AtomicBool,
    /// The target finished its async copy (EndOperation).
    pub async_done: AtomicBool,
    /// The target reported moving the files (a paste of a cut), so the originals can go.
    pub moved: AtomicBool,
}

/// Private format marking our own drags, so our window doesn't accept them back.
pub fn self_format() -> u16 {
    unsafe { RegisterClipboardFormatW(w!("DroidHaulDragOut")) as u16 }
}

fn preferred_effect_format() -> u16 {
    unsafe { RegisterClipboardFormatW(CFSTR_PREFERREDDROPEFFECT) as u16 }
}

/// Run an OLE drag of `files` (staged by the copy job behind `snap`). Blocks until the drop
/// or cancel. Returns the effect and the shared state.
pub fn run(files: Vec<PathBuf>, snap: Arc<Mutex<Snapshot>>) -> anyhow::Result<(DROPEFFECT, Arc<OutState>)> {
    let state = Arc::new(OutState::default());
    let data = make_data_object(files, snap, state.clone(), None)?;
    let source: IDropSource = Source { state: state.clone() }.into();
    let mut effect = DROPEFFECT(0);
    unsafe {
        let _ = DoDragDrop(&data, &source, DROPEFFECT_COPY, &mut effect);
    }
    Ok((effect, state))
}

/// Put files that already exist on the clipboard, the way Explorer's Copy does. The data is
/// handed over at once, so it stays on the clipboard after DroidHaul closes.
///
/// With `cut`, the files are offered as a move, as Explorer's Cut does: whoever pastes them
/// moves them.
pub fn copy_existing(files: Vec<PathBuf>, cut: bool) -> anyhow::Result<()> {
    let done = Arc::new(Mutex::new(Snapshot { phase: Phase::Done, ..Default::default() }));
    let data = make_data_object(files, done, Arc::new(OutState::default()), Some(Clip { on_demand: None, cut }))?;
    unsafe {
        OleSetClipboard(&data)?;
        OleFlushClipboard()?;
    }
    Ok(())
}

/// Put device files on the clipboard. `files` are placeholders in a staging folder that the
/// copy job behind `snap` fills; the job waits, paused under `control`, until something
/// pastes. Returns the data object (to check whether the clipboard still holds it) and the
/// shared state (to know when an asynchronous paste is over, and whether a cut was moved).
pub fn copy_staged(
    files: Vec<PathBuf>,
    snap: Arc<Mutex<Snapshot>>,
    control: Arc<Control>,
    cut: bool,
) -> anyhow::Result<(IDataObject, Arc<OutState>)> {
    let state = Arc::new(OutState::default());
    let data = make_data_object(files, snap, state.clone(), Some(Clip { on_demand: Some(control), cut }))?;
    unsafe { OleSetClipboard(&data)? };
    Ok((data, state))
}

/// Whether `data` is still what the clipboard holds.
pub fn on_clipboard(data: &IDataObject) -> bool {
    // The `windows` binding folds S_FALSE ("not current") into Ok, so call it directly.
    #[link(name = "ole32")]
    unsafe extern "system" {
        fn OleIsCurrentClipboard(data: *mut std::ffi::c_void) -> HRESULT;
    }
    unsafe { OleIsCurrentClipboard(data.as_raw()) == S_OK }
}

/// Empty the clipboard if it still holds `data`.
pub fn take_off_clipboard(data: &IDataObject) {
    if on_clipboard(data) {
        unsafe {
            let _ = OleSetClipboard(None);
        }
    }
}

/// Create the data object on a multithreaded-apartment thread and return a proxy to it.
fn make_data_object(files: Vec<PathBuf>, snap: Arc<Mutex<Snapshot>>, state: Arc<OutState>, clip: Option<Clip>) -> anyhow::Result<IDataObject> {
    let (tx, rx) = std::sync::mpsc::channel::<Result<usize, String>>();
    std::thread::spawn(move || unsafe {
        // This thread joins the process's MTA; the device threads keep it alive afterwards.
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        let obj: IDataObject =
            OutData { files, snap, state, extra: Mutex::new(Vec::new()), async_mode: AtomicBool::new(true), clip }.into();
        let sent = CoMarshalInterThreadInterfaceInStream(&IDataObject::IID, &obj).map(|s| s.into_raw() as usize);
        let _ = tx.send(sent.map_err(|e| e.to_string()));
    });
    let raw = rx.recv()?.map_err(anyhow::Error::msg)?;
    unsafe {
        let stream = IStream::from_raw(raw as *mut _);
        let proxy: windows::core::Result<IDataObject> = CoGetInterfaceAndReleaseStream(&stream);
        // The call above released the stream.
        std::mem::forget(stream);
        Ok(proxy?)
    }
}

#[implement(IDropSource)]
struct Source {
    state: Arc<OutState>,
}

impl IDropSource_Impl for Source_Impl {
    fn QueryContinueDrag(&self, escape: BOOL, keys: MODIFIERKEYS_FLAGS) -> HRESULT {
        if escape.as_bool() {
            return DRAGDROP_S_CANCEL;
        }
        if keys.0 & MK_LBUTTON.0 == 0 {
            self.state.dropping.store(true, Ordering::SeqCst);
            return DRAGDROP_S_DROP;
        }
        S_OK
    }

    fn GiveFeedback(&self, _effect: DROPEFFECT) -> HRESULT {
        DRAGDROP_S_USEDEFAULTCURSORS
    }
}

#[implement(IDataObject, IDataObjectAsyncCapability, Agile = false)]
struct OutData {
    files: Vec<PathBuf>,
    snap: Arc<Mutex<Snapshot>>,
    state: Arc<OutState>,
    /// Formats other code stored with SetData (drag image helper, drop results).
    extra: Mutex<Vec<(u16, Vec<u8>)>>,
    async_mode: AtomicBool,
    /// Set when the object sits on the clipboard rather than in a drag.
    clip: Option<Clip>,
}

/// How a clipboard data object gets its files ready.
struct Clip {
    /// The staging copy waits, paused, until something asks for the files.
    on_demand: Option<Arc<Control>>,
    /// Cut rather than copied: offered as a move.
    cut: bool,
}

/// Formats a paste target sets on the data object to say what it did.
fn paste_succeeded_format() -> u16 {
    unsafe { RegisterClipboardFormatW(CFSTR_PASTESUCCEEDED) as u16 }
}
fn performed_effect_format() -> u16 {
    unsafe { RegisterClipboardFormatW(CFSTR_PERFORMEDDROPEFFECT) as u16 }
}

fn hglobal(bytes: &[u8]) -> windows::core::Result<STGMEDIUM> {
    unsafe {
        let h = GlobalAlloc(GMEM_MOVEABLE, bytes.len().max(1))?;
        let p = GlobalLock(h) as *mut u8;
        if p.is_null() {
            return Err(E_FAIL.into());
        }
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), p, bytes.len());
        let _ = GlobalUnlock(h);
        Ok(STGMEDIUM { tymed: TYMED_HGLOBAL.0 as u32, u: STGMEDIUM_0 { hGlobal: h }, pUnkForRelease: std::mem::ManuallyDrop::new(None) })
    }
}

/// DROPFILES header followed by the wide, double-NUL-terminated path list.
fn dropfiles(files: &[PathBuf]) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(&20u32.to_le_bytes()); // offset of the list
    out.extend_from_slice(&0i32.to_le_bytes()); // pt.x
    out.extend_from_slice(&0i32.to_le_bytes()); // pt.y
    out.extend_from_slice(&0i32.to_le_bytes()); // fNC
    out.extend_from_slice(&1i32.to_le_bytes()); // fWide
    for f in files {
        use std::os::windows::ffi::OsStrExt;
        for unit in f.as_os_str().encode_wide().chain(Some(0)) {
            out.extend_from_slice(&unit.to_le_bytes());
        }
    }
    out.extend_from_slice(&[0, 0]);
    out
}

impl OutData_Impl {
    /// Wait for the staging copy. Only a complete, error-free copy is handed out.
    fn wait_ready(&self) -> bool {
        if let Some(control) = self.clip.as_ref().and_then(|c| c.on_demand.as_ref()) {
            control.resume();
        }
        loop {
            let s = self.snap.lock().unwrap().clone();
            if s.phase.finished() {
                return s.phase == Phase::Done && s.failed_files == 0;
            }
            std::thread::sleep(Duration::from_millis(40));
        }
    }

    fn formats(&self) -> Vec<u16> {
        let mut f = vec![CF_HDROP.0, preferred_effect_format(), self_format()];
        f.extend(self.extra.lock().unwrap().iter().map(|(c, _)| *c));
        f
    }
}

impl IDataObject_Impl for OutData_Impl {
    fn GetData(&self, fe: *const FORMATETC) -> windows::core::Result<STGMEDIUM> {
        let fe = unsafe { &*fe };
        if fe.tymed & TYMED_HGLOBAL.0 as u32 == 0 {
            return Err(DV_E_FORMATETC.into());
        }
        if fe.cfFormat == CF_HDROP.0 {
            // While hovering, targets only peek at the list; at drop time it must be real.
            // On the clipboard every request is a paste.
            let dropping = self.clip.is_some()
                || self.state.dropping.load(Ordering::SeqCst)
                || self.state.async_started.load(Ordering::SeqCst);
            if dropping && !self.wait_ready() {
                return Err(E_FAIL.into());
            }
            return hglobal(&dropfiles(&self.files));
        }
        if fe.cfFormat == preferred_effect_format() {
            let effect = if self.clip.as_ref().is_some_and(|c| c.cut) { DROPEFFECT_MOVE } else { DROPEFFECT_COPY };
            return hglobal(&effect.0.to_le_bytes());
        }
        if fe.cfFormat == self_format() {
            return hglobal(&1u32.to_le_bytes());
        }
        if let Some((_, bytes)) = self.extra.lock().unwrap().iter().find(|(c, _)| *c == fe.cfFormat) {
            return hglobal(bytes);
        }
        Err(DV_E_FORMATETC.into())
    }

    fn GetDataHere(&self, _fe: *const FORMATETC, _medium: *mut STGMEDIUM) -> windows::core::Result<()> {
        Err(E_NOTIMPL.into())
    }

    fn QueryGetData(&self, fe: *const FORMATETC) -> HRESULT {
        let fe = unsafe { &*fe };
        if fe.tymed & TYMED_HGLOBAL.0 as u32 != 0 && self.formats().contains(&fe.cfFormat) { S_OK } else { DV_E_FORMATETC }
    }

    fn GetCanonicalFormatEtc(&self, _in: *const FORMATETC, out: *mut FORMATETC) -> HRESULT {
        unsafe {
            if !out.is_null() {
                (*out).ptd = std::ptr::null_mut();
            }
        }
        E_NOTIMPL
    }

    fn SetData(&self, fe: *const FORMATETC, medium: *const STGMEDIUM, release: BOOL) -> windows::core::Result<()> {
        unsafe {
            let fe = &*fe;
            let m = &*medium;
            if m.tymed != TYMED_HGLOBAL.0 as u32 {
                return Err(E_NOTIMPL.into());
            }
            let h = m.u.hGlobal;
            let size = GlobalSize(h);
            let p = GlobalLock(h) as *const u8;
            let bytes = if p.is_null() { Vec::new() } else { std::slice::from_raw_parts(p, size).to_vec() };
            let _ = GlobalUnlock(h);
            // A target that moved the files of a cut says so in one of these.
            if (fe.cfFormat == paste_succeeded_format() || fe.cfFormat == performed_effect_format())
                && bytes.len() >= 4
                && u32::from_le_bytes(bytes[..4].try_into().unwrap()) & DROPEFFECT_MOVE.0 != 0
            {
                self.state.moved.store(true, Ordering::SeqCst);
            }
            let mut extra = self.extra.lock().unwrap();
            extra.retain(|(c, _)| *c != fe.cfFormat);
            extra.push((fe.cfFormat, bytes));
            if release.as_bool() {
                ReleaseStgMedium(medium as *mut STGMEDIUM);
            }
            Ok(())
        }
    }

    fn EnumFormatEtc(&self, direction: u32) -> windows::core::Result<IEnumFORMATETC> {
        if direction != DATADIR_GET.0 as u32 {
            return Err(E_NOTIMPL.into());
        }
        let list: Vec<FORMATETC> = self
            .formats()
            .into_iter()
            .map(|f| FORMATETC { cfFormat: f, ptd: std::ptr::null_mut(), dwAspect: 1, lindex: -1, tymed: TYMED_HGLOBAL.0 as u32 })
            .collect();
        unsafe { SHCreateStdEnumFmtEtc(&list) }
    }

    fn DAdvise(&self, _fe: *const FORMATETC, _advf: u32, _sink: Ref<IAdviseSink>) -> windows::core::Result<u32> {
        Err(OLE_E_ADVISENOTSUPPORTED.into())
    }

    fn DUnadvise(&self, _connection: u32) -> windows::core::Result<()> {
        Err(OLE_E_ADVISENOTSUPPORTED.into())
    }

    fn EnumDAdvise(&self) -> windows::core::Result<IEnumSTATDATA> {
        Err(OLE_E_ADVISENOTSUPPORTED.into())
    }
}

impl IDataObjectAsyncCapability_Impl for OutData_Impl {
    fn SetAsyncMode(&self, on: BOOL) -> windows::core::Result<()> {
        self.async_mode.store(on.as_bool(), Ordering::SeqCst);
        Ok(())
    }

    fn GetAsyncMode(&self) -> windows::core::Result<BOOL> {
        Ok(self.async_mode.load(Ordering::SeqCst).into())
    }

    fn StartOperation(&self, _ctx: Ref<IBindCtx>) -> windows::core::Result<()> {
        self.state.async_started.store(true, Ordering::SeqCst);
        Ok(())
    }

    fn InOperation(&self) -> windows::core::Result<BOOL> {
        Ok(self.state.async_started.load(Ordering::SeqCst).into())
    }

    fn EndOperation(&self, hr: HRESULT, _ctx: Ref<IBindCtx>, effects: u32) -> windows::core::Result<()> {
        if hr.is_ok() && effects & DROPEFFECT_MOVE.0 != 0 && self.clip.as_ref().is_some_and(|c| c.cut) {
            self.state.moved.store(true, Ordering::SeqCst);
        }
        self.state.async_done.store(true, Ordering::SeqCst);
        Ok(())
    }
}

/// Testing aid: act like an async drop target in another apartment. Takes the files the
/// way Explorer does (StartOperation, GetData(CF_HDROP), copy, EndOperation) into `dest`.
pub fn simulate_target(files: Vec<PathBuf>, snap: Arc<Mutex<Snapshot>>, dest: PathBuf) -> anyhow::Result<Vec<PathBuf>> {
    let state = Arc::new(OutState::default());
    let data = make_data_object(files, snap, state.clone(), None)?;
    // Hand the proxy to a separate STA thread, as a drop target in another process would hold it.
    let stream = unsafe { CoMarshalInterThreadInterfaceInStream(&IDataObject::IID, &data)? };
    let raw = stream.into_raw() as usize;
    let worker = std::thread::spawn(move || -> anyhow::Result<Vec<PathBuf>> {
        unsafe {
            let _ = windows::Win32::System::Com::CoInitializeEx(None, windows::Win32::System::Com::COINIT_APARTMENTTHREADED);
            let stream = IStream::from_raw(raw as *mut _);
            let data: IDataObject = CoGetInterfaceAndReleaseStream(&stream)?;
            std::mem::forget(stream);
            let async_cap: IDataObjectAsyncCapability = data.cast()?;
            async_cap.StartOperation(None)?;
            let fe = FORMATETC { cfFormat: CF_HDROP.0, ptd: std::ptr::null_mut(), dwAspect: 1, lindex: -1, tymed: TYMED_HGLOBAL.0 as u32 };
            let mut medium = data.GetData(&fe)?;
            let hdrop = windows::Win32::UI::Shell::HDROP(medium.u.hGlobal.0);
            let n = windows::Win32::UI::Shell::DragQueryFileW(hdrop, u32::MAX, None);
            let mut out = Vec::new();
            for i in 0..n {
                let len = windows::Win32::UI::Shell::DragQueryFileW(hdrop, i, None) as usize;
                let mut buf = vec![0u16; len + 1];
                windows::Win32::UI::Shell::DragQueryFileW(hdrop, i, Some(&mut buf));
                out.push(PathBuf::from(String::from_utf16_lossy(&buf[..len])));
            }
            ReleaseStgMedium(&mut medium);
            let mut copied = Vec::new();
            for src in &out {
                let target = dest.join(src.file_name().unwrap());
                copy_tree(src, &target)?;
                copied.push(target);
            }
            async_cap.EndOperation(S_OK, None, DROPEFFECT_COPY.0)?;
            Ok(copied)
        }
    });
    let result = worker.join().map_err(|_| anyhow::anyhow!("simulated target panicked"))?;
    anyhow::ensure!(state.async_done.load(Ordering::SeqCst), "EndOperation was not seen");
    result
}

/// Testing aid: paste `data` (a clipboard data object of ours) the way Explorer pastes a
/// cut: StartOperation, read the files, move them into `dest`, report the move, then
/// EndOperation.
pub fn simulate_cut_paste(data: &IDataObject, dest: PathBuf) -> anyhow::Result<Vec<PathBuf>> {
    let stream = unsafe { CoMarshalInterThreadInterfaceInStream(&IDataObject::IID, data)? };
    let raw = stream.into_raw() as usize;
    let worker = std::thread::spawn(move || -> anyhow::Result<Vec<PathBuf>> {
        unsafe {
            let _ = windows::Win32::System::Com::CoInitializeEx(None, windows::Win32::System::Com::COINIT_APARTMENTTHREADED);
            let stream = IStream::from_raw(raw as *mut _);
            let data: IDataObject = CoGetInterfaceAndReleaseStream(&stream)?;
            std::mem::forget(stream);
            let async_cap: IDataObjectAsyncCapability = data.cast()?;
            async_cap.StartOperation(None)?;
            let fe = FORMATETC { cfFormat: CF_HDROP.0, ptd: std::ptr::null_mut(), dwAspect: 1, lindex: -1, tymed: TYMED_HGLOBAL.0 as u32 };
            let mut medium = data.GetData(&fe)?;
            let hdrop = windows::Win32::UI::Shell::HDROP(medium.u.hGlobal.0);
            let n = windows::Win32::UI::Shell::DragQueryFileW(hdrop, u32::MAX, None);
            let mut out = Vec::new();
            for i in 0..n {
                let len = windows::Win32::UI::Shell::DragQueryFileW(hdrop, i, None) as usize;
                let mut buf = vec![0u16; len + 1];
                windows::Win32::UI::Shell::DragQueryFileW(hdrop, i, Some(&mut buf));
                out.push(PathBuf::from(String::from_utf16_lossy(&buf[..len])));
            }
            ReleaseStgMedium(&mut medium);
            let mut moved = Vec::new();
            for src in &out {
                let target = dest.join(src.file_name().unwrap());
                copy_tree(src, &target)?;
                if src.is_dir() { std::fs::remove_dir_all(src)? } else { std::fs::remove_file(src)? }
                moved.push(target);
            }
            let fe = FORMATETC { cfFormat: paste_succeeded_format(), ptd: std::ptr::null_mut(), dwAspect: 1, lindex: -1, tymed: TYMED_HGLOBAL.0 as u32 };
            let medium = hglobal(&DROPEFFECT_MOVE.0.to_le_bytes())?;
            data.SetData(&fe, &medium, true)?;
            async_cap.EndOperation(S_OK, None, DROPEFFECT_MOVE.0)?;
            Ok(moved)
        }
    });
    worker.join().map_err(|_| anyhow::anyhow!("simulated paste panicked"))?
}

fn copy_tree(src: &std::path::Path, dst: &std::path::Path) -> std::io::Result<()> {
    if src.is_dir() {
        std::fs::create_dir_all(dst)?;
        for e in std::fs::read_dir(src)? {
            let e = e?;
            copy_tree(&e.path(), &dst.join(e.file_name()))?;
        }
        Ok(())
    } else {
        std::fs::copy(src, dst).map(|_| ())
    }
}
