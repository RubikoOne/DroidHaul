//! MTP backend: talks to a device through Windows Portable Devices (WPD).
//!
//! Everything here is blocking and must run on a thread that called [`init_com`].
//! MTP runs one operation at a time per device; a second session on the same device
//! fails with "resource in use", so callers must funnel all access through one thread.

use std::io::{Read, Write};
use std::sync::Mutex;
use std::sync::mpsc::{Sender, channel};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, anyhow, bail};
use windows::Win32::Devices::DeviceAndDriverInstallation::{
    CM_Get_Device_IDW, CM_Get_Device_Interface_PropertyW, CM_Get_Parent,
    CM_LOCATE_DEVNODE_NORMAL, CM_Locate_DevNodeW, CR_SUCCESS,
};
use windows::Win32::Devices::PortableDevices::*;
use windows::Win32::Devices::Properties::{DEVPKEY_Device_InstanceId, DEVPROPTYPE};
use windows::Win32::Foundation::{FILETIME, S_OK, SYSTEMTIME};
use windows::Win32::System::Com::StructuredStorage::{PROPVARIANT, PropVariantClear};
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoTaskMemAlloc, CoTaskMemFree,
    IStream, STGC_DEFAULT, STGM_READ,
};
use windows::Win32::System::Time::{
    FileTimeToSystemTime, SystemTimeToFileTime, SystemTimeToTzSpecificLocalTime, TzSpecificLocalTimeToSystemTime,
};
use windows::Win32::System::Variant::{SystemTimeToVariantTime, VT_DATE, VT_ERROR, VT_LPWSTR, VariantTimeToSystemTime};
use windows::core::{GUID, HRESULT, HSTRING, Interface, PCWSTR, PWSTR, implement};

use crate::backend::{Backend, Entry, Kind, Progress, sort_entries};

/// Object ID of the device root; its children are the storages.
pub const ROOT_ID: &str = "DEVICE";

/// Bytes moved per stream call. Larger made no difference on a Pixel Tablet; smaller was slower.
const CHUNK: usize = 1024 * 1024;

/// 100 ns ticks between 1601-01-01 (FILETIME epoch) and 1970-01-01.
const FILETIME_UNIX_OFFSET: u64 = 116_444_736_000_000_000;

/// Initialise COM for the calling thread. Safe to call more than once.
pub fn init_com() -> Result<()> {
    unsafe { CoInitializeEx(None, COINIT_MULTITHREADED).ok()? };
    Ok(())
}

#[derive(Clone, Debug)]
pub struct DeviceInfo {
    /// Plug-and-play interface path, used to open the device.
    pub id: String,
    pub name: String,
    pub manufacturer: String,
    /// USB serial number when Windows knows it; the same string ADB reports.
    pub serial: Option<String>,
    /// False for drives and card readers that Windows also exposes through WPD.
    pub is_mtp: bool,
}

/// Copy a COM-allocated wide string into a `String` and free the original.
unsafe fn take_pwstr(p: PWSTR) -> String {
    if p.is_null() {
        return String::new();
    }
    let s = unsafe { p.to_string() }.unwrap_or_default();
    unsafe { CoTaskMemFree(Some(p.0 as *const _)) };
    s
}

fn wide_to_string(buf: &[u16]) -> String {
    let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..end])
}

/// List every portable device Windows currently knows about.
pub fn list_devices() -> Result<Vec<DeviceInfo>> {
    unsafe {
        let mgr: IPortableDeviceManager = CoCreateInstance(&PortableDeviceManager, None, CLSCTX_INPROC_SERVER)?;
        let _ = mgr.RefreshDeviceList();

        let mut count = 0u32;
        mgr.GetDevices(std::ptr::null_mut(), &mut count)?;
        let mut raw = vec![PWSTR::null(); count as usize];
        if count > 0 {
            mgr.GetDevices(raw.as_mut_ptr(), &mut count)?;
        }

        let mut out = Vec::new();
        for p in raw.into_iter().take(count as usize) {
            let id = take_pwstr(p);
            let hid = HSTRING::from(id.as_str());
            let pcw = PCWSTR(hid.as_ptr());
            let read = |f: &dyn Fn(PWSTR, &mut u32) -> windows::core::Result<()>| {
                let mut len = 0u32;
                let _ = f(PWSTR::null(), &mut len);
                let mut buf = vec![0u16; len as usize + 1];
                if len > 0 && f(PWSTR(buf.as_mut_ptr()), &mut len).is_ok() { wide_to_string(&buf) } else { String::new() }
            };
            let name = read(&|b, l| mgr.GetDeviceFriendlyName(pcw, b, l));
            let manufacturer = read(&|b, l| mgr.GetDeviceManufacturer(pcw, b, l));
            // Drives and card readers are surfaced by the "WPD bus enumerator".
            let is_mtp = !id.to_ascii_lowercase().contains("wpdbusenum");
            let serial = if is_mtp { usb_serial(&id) } else { None };
            out.push(DeviceInfo { id, name: name.trim().to_string(), manufacturer: manufacturer.trim().to_string(), serial, is_mtp });
        }
        Ok(out)
    }
}

/// Find the USB serial number behind a WPD interface path.
///
/// A plain MTP device's instance ID ends in the serial (`USB\VID_18D1&PID_4EE1\0123456789ABCDEF`).
/// With USB debugging on, the phone becomes a composite device and the MTP interface gets a
/// generated ID (`...&MI_00\7&2A8F&0&0000`); the serial is then on the parent node.
fn usb_serial(interface_path: &str) -> Option<String> {
    unsafe {
        let path = HSTRING::from(interface_path);
        let mut buf = vec![0u16; 512];
        let mut size = (buf.len() * 2) as u32;
        let mut ty = DEVPROPTYPE::default();
        let cr = CM_Get_Device_Interface_PropertyW(
            &path,
            &DEVPKEY_Device_InstanceId,
            &mut ty,
            Some(buf.as_mut_ptr() as *mut u8),
            &mut size,
            0,
        );
        if cr != CR_SUCCESS {
            return None;
        }
        let instance = wide_to_string(&buf);
        let mut node = 0u32;
        if CM_Locate_DevNodeW(&mut node, &HSTRING::from(instance.as_str()), CM_LOCATE_DEVNODE_NORMAL) != CR_SUCCESS {
            return None;
        }
        let mut id = instance;
        for _ in 0..2 {
            let last = id.rsplit('\\').next().unwrap_or("");
            if !last.contains('&') && !last.is_empty() {
                return Some(last.to_string());
            }
            let mut parent = 0u32;
            if CM_Get_Parent(&mut parent, node, 0) != CR_SUCCESS {
                return None;
            }
            node = parent;
            let mut b = vec![0u16; 512];
            if CM_Get_Device_IDW(node, &mut b, 0) != CR_SUCCESS {
                return None;
            }
            id = wide_to_string(&b);
        }
        None
    }
}

/// An open MTP session with one device.
pub struct MtpDevice {
    _device: IPortableDevice,
    content: IPortableDeviceContent,
    props: IPortableDeviceProperties,
    resources: IPortableDeviceResources,
    bulk: Option<IPortableDevicePropertiesBulk>,
    list_keys: IPortableDeviceKeyCollection,
}

impl MtpDevice {
    pub fn open(id: &str) -> Result<MtpDevice> {
        unsafe {
            let device: IPortableDevice = CoCreateInstance(&PortableDeviceFTM, None, CLSCTX_INPROC_SERVER)?;
            let info = new_values()?;
            info.SetStringValue(&WPD_CLIENT_NAME, &HSTRING::from("DroidHaul"))?;
            info.SetUnsignedIntegerValue(&WPD_CLIENT_MAJOR_VERSION, 0)?;
            info.SetUnsignedIntegerValue(&WPD_CLIENT_MINOR_VERSION, 2)?;
            info.SetUnsignedIntegerValue(&WPD_CLIENT_REVISION, 0)?;
            device
                .Open(&HSTRING::from(id), &info)
                .context("could not open the device (is it unlocked and set to File transfer?)")?;

            let content = device.Content()?;
            let props = content.Properties()?;
            let resources = content.Transfer()?;
            let bulk = props.cast::<IPortableDevicePropertiesBulk>().ok();

            let list_keys: IPortableDeviceKeyCollection =
                CoCreateInstance(&PortableDeviceKeyCollection, None, CLSCTX_INPROC_SERVER)?;
            for key in [
                &WPD_OBJECT_ID,
                &WPD_OBJECT_NAME,
                &WPD_OBJECT_ORIGINAL_FILE_NAME,
                &WPD_OBJECT_CONTENT_TYPE,
                &WPD_OBJECT_SIZE,
                &WPD_OBJECT_DATE_MODIFIED,
            ] {
                list_keys.Add(key)?;
            }
            Ok(MtpDevice { _device: device, content, props, resources, bulk, list_keys })
        }
    }

    /// The device's protocol string, e.g. `MTP: 1.00`.
    pub fn protocol(&self) -> String {
        unsafe {
            self.props
                .GetValues(&HSTRING::from(ROOT_ID), None)
                .and_then(|v| v.GetStringValue(&WPD_DEVICE_PROTOCOL))
                .map(|p| take_pwstr(p))
                .unwrap_or_default()
        }
    }

    /// Listing using one property read per child. Slow on big folders but works everywhere.
    fn list_slow(&self, parent_id: &str) -> Result<Vec<Entry>> {
        let mut entries = Vec::new();
        unsafe {
            let en = self.content.EnumObjects(0, &HSTRING::from(parent_id), None)?;
            loop {
                let mut ids = [PWSTR::null(); 256];
                let mut fetched = 0u32;
                let hr = en.Next(&mut ids, &mut fetched);
                hr.ok()?;
                for p in &ids[..fetched as usize] {
                    let id = take_pwstr(*p);
                    // An object can vanish between enumeration and the property read.
                    if let Ok(e) = self.stat(&id) {
                        entries.push(e);
                    }
                }
                if hr != S_OK || fetched == 0 {
                    break;
                }
            }
        }
        Ok(entries)
    }

    /// Listing with one bulk request (MTP GetObjPropList), far faster on big folders.
    fn list_bulk(&self, bulk: &IPortableDevicePropertiesBulk, parent_id: &str) -> Result<Vec<Entry>> {
        let (tx, rx) = channel();
        let callback: IPortableDevicePropertiesBulkCallback =
            BulkCallback { parent: parent_id.to_string(), found: Mutex::new(Default::default()), done: Mutex::new(Some(tx)) }
                .into();
        unsafe {
            let context = bulk.QueueGetValuesByObjectFormat(
                &WPD_OBJECT_FORMAT_ALL,
                &HSTRING::from(parent_id),
                1,
                &self.list_keys,
                &callback,
            )?;
            bulk.Start(&context)?;
            match rx.recv_timeout(Duration::from_secs(300)) {
                Ok((hr, entries)) => {
                    hr.ok().context("bulk listing failed")?;
                    Ok(entries)
                }
                Err(_) => {
                    let _ = bulk.Cancel(&context);
                    bail!("the device did not answer a folder listing in time")
                }
            }
        }
    }
}

/// Properties of one object gathered from bulk results. Android answers a bulk request
/// with one result set per property, so the pieces arrive separately.
#[derive(Default)]
struct Partial {
    original: Option<String>,
    name: Option<String>,
    content_type: Option<GUID>,
    size: Option<u64>,
    modified: Option<f64>,
}

#[implement(IPortableDevicePropertiesBulkCallback)]
struct BulkCallback {
    parent: String,
    found: Mutex<(Vec<String>, std::collections::HashMap<String, Partial>)>,
    done: Mutex<Option<Sender<BulkResult>>>,
}

/// How a bulk listing ended, and what it found.
type BulkResult = (HRESULT, Vec<Entry>);

impl IPortableDevicePropertiesBulkCallback_Impl for BulkCallback_Impl {
    fn OnStart(&self, _context: *const GUID) -> windows::core::Result<()> {
        Ok(())
    }

    fn OnProgress(
        &self,
        _context: *const GUID,
        results: windows::core::Ref<IPortableDeviceValuesCollection>,
    ) -> windows::core::Result<()> {
        let results = results.ok()?;
        let count = 0u32;
        unsafe { results.GetCount(&count)? };
        let mut guard = self.found.lock().unwrap();
        let (order, map) = &mut *guard;
        for i in 0..count {
            let Ok(v) = (unsafe { results.GetAt(i) }) else { continue };
            unsafe {
                let id = v.GetStringValue(&WPD_OBJECT_ID).map(|p| take_pwstr(p)).unwrap_or_default();
                // Depth 1 may include the parent itself.
                if id.is_empty() || id == self.parent {
                    continue;
                }
                let p = map.entry(id.clone()).or_insert_with(|| {
                    order.push(id);
                    Partial::default()
                });
                if let Ok(s) = v.GetStringValue(&WPD_OBJECT_ORIGINAL_FILE_NAME) {
                    p.original = Some(take_pwstr(s));
                }
                if let Ok(s) = v.GetStringValue(&WPD_OBJECT_NAME) {
                    p.name = Some(take_pwstr(s));
                }
                if let Ok(g) = v.GetGuidValue(&WPD_OBJECT_CONTENT_TYPE) {
                    p.content_type = Some(g);
                }
                if let Ok(n) = v.GetUnsignedLargeIntegerValue(&WPD_OBJECT_SIZE) {
                    p.size = Some(n);
                }
                if let Ok(pv) = v.GetValue(&WPD_OBJECT_DATE_MODIFIED) {
                    let inner = &pv.Anonymous.Anonymous;
                    if inner.vt == VT_DATE {
                        p.modified = Some(inner.Anonymous.date);
                    }
                }
            }
        }
        Ok(())
    }

    fn OnEnd(&self, _context: *const GUID, status: HRESULT) -> windows::core::Result<()> {
        let (order, mut map) = std::mem::take(&mut *self.found.lock().unwrap());
        let mut entries = Vec::with_capacity(order.len());
        let mut complete = true;
        for id in order {
            let p = map.remove(&id).unwrap_or_default();
            let name = p.original.filter(|n| !n.is_empty()).or(p.name).unwrap_or_default();
            let Some(ct) = p.content_type else {
                complete = false;
                continue;
            };
            let is_dir = ct == WPD_CONTENT_TYPE_FOLDER || ct == WPD_CONTENT_TYPE_FUNCTIONAL_OBJECT;
            if name.is_empty() || (!is_dir && p.size.is_none()) {
                complete = false;
            }
            entries.push(Entry {
                id,
                name,
                is_dir,
                size: if is_dir { 0 } else { p.size.unwrap_or(0) },
                modified: p.modified.and_then(ole_local_to_system_time),
            });
        }
        // Anything missing means the driver answered only part of the request; the caller
        // then falls back to reading objects one by one.
        let status = if complete { status } else { windows::Win32::Foundation::E_FAIL };
        if let Some(tx) = self.done.lock().unwrap().take() {
            let _ = tx.send((status, entries));
        }
        Ok(())
    }
}

unsafe fn entry_from_values(id: String, v: &IPortableDeviceValues) -> Entry {
    unsafe {
        let name = match v.GetStringValue(&WPD_OBJECT_ORIGINAL_FILE_NAME) {
            Ok(p) => take_pwstr(p),
            Err(_) => String::new(),
        };
        let name = if name.is_empty() {
            v.GetStringValue(&WPD_OBJECT_NAME).map(|p| take_pwstr(p)).unwrap_or_default()
        } else {
            name
        };
        let content_type = v.GetGuidValue(&WPD_OBJECT_CONTENT_TYPE).unwrap_or(GUID::zeroed());
        let is_dir = content_type == WPD_CONTENT_TYPE_FOLDER || content_type == WPD_CONTENT_TYPE_FUNCTIONAL_OBJECT;
        let size = if is_dir { 0 } else { v.GetUnsignedLargeIntegerValue(&WPD_OBJECT_SIZE).unwrap_or(0) };
        let modified = v.GetValue(&WPD_OBJECT_DATE_MODIFIED).ok().and_then(|pv| {
            let inner = &pv.Anonymous.Anonymous;
            (inner.vt == VT_DATE).then(|| inner.Anonymous.date)
        });
        Entry { id, name, is_dir, size, modified: modified.and_then(ole_local_to_system_time) }
    }
}

impl Backend for MtpDevice {
    fn kind(&self) -> Kind {
        Kind::Mtp
    }

    fn root(&self) -> Entry {
        Entry { id: ROOT_ID.into(), name: String::new(), is_dir: true, size: 0, modified: None }
    }

    fn list(&self, parent_id: &str) -> Result<Vec<Entry>> {
        let mut entries = match (&self.bulk, parent_id == ROOT_ID) {
            (Some(bulk), false) => match self.list_bulk(bulk, parent_id) {
                Ok(e) => e,
                // Some drivers lack bulk support or fail it for odd folders.
                Err(_) => self.list_slow(parent_id)?,
            },
            _ => self.list_slow(parent_id)?,
        };
        sort_entries(&mut entries);
        Ok(entries)
    }

    fn stat(&self, id: &str) -> Result<Entry> {
        unsafe {
            let v = self.props.GetValues(&HSTRING::from(id), &self.list_keys)?;
            Ok(entry_from_values(id.to_string(), &v))
        }
    }

    fn space(&self, storage_id: &str) -> Option<(u64, u64)> {
        unsafe {
            let v = self.props.GetValues(&HSTRING::from(storage_id), None).ok()?;
            let capacity = v.GetUnsignedLargeIntegerValue(&WPD_STORAGE_CAPACITY).ok()?;
            let free = v.GetUnsignedLargeIntegerValue(&WPD_STORAGE_FREE_SPACE_IN_BYTES).ok()?;
            Some((capacity, free))
        }
    }

    fn download(&self, entry: &Entry, out: &mut dyn Write, progress: &mut Progress) -> Result<u64> {
        unsafe {
            let mut optimal = 0u32;
            let mut stream: Option<IStream> = None;
            self.resources
                .GetStream(&HSTRING::from(entry.id.as_str()), &WPD_RESOURCE_DEFAULT, STGM_READ.0, &mut optimal, &mut stream)
                .context("could not open the file on the device")?;
            let stream = stream.ok_or_else(|| anyhow!("device returned no data stream"))?;

            let mut buf = vec![0u8; CHUNK.max(optimal as usize)];
            let mut total = 0u64;
            loop {
                let mut read = 0u32;
                stream
                    .Read(buf.as_mut_ptr() as *mut _, buf.len() as u32, Some(&mut read))
                    .ok()
                    .context("read from device failed")?;
                if read == 0 {
                    break;
                }
                out.write_all(&buf[..read as usize])?;
                total += read as u64;
                if !progress(read as u64) {
                    bail!(Cancelled);
                }
            }
            Ok(total)
        }
    }

    fn upload(
        &self,
        parent_id: &str,
        name: &str,
        src: &mut dyn Read,
        size: u64,
        modified: Option<SystemTime>,
        progress: &mut Progress,
    ) -> Result<String> {
        unsafe {
            let values = new_values()?;
            values.SetStringValue(&WPD_OBJECT_PARENT_ID, &HSTRING::from(parent_id))?;
            values.SetStringValue(&WPD_OBJECT_NAME, &HSTRING::from(name))?;
            values.SetStringValue(&WPD_OBJECT_ORIGINAL_FILE_NAME, &HSTRING::from(name))?;
            values.SetGuidValue(&WPD_OBJECT_CONTENT_TYPE, &WPD_CONTENT_TYPE_GENERIC_FILE)?;
            values.SetGuidValue(&WPD_OBJECT_FORMAT, &WPD_OBJECT_FORMAT_UNSPECIFIED)?;
            values.SetUnsignedLargeIntegerValue(&WPD_OBJECT_SIZE, size)?;
            if let Some(date) = modified.and_then(system_time_to_ole_local) {
                let _ = values.SetValue(&WPD_OBJECT_DATE_MODIFIED, &pv_date(date));
            }

            let mut optimal = 0u32;
            let mut stream: Option<IStream> = None;
            self.content
                .CreateObjectWithPropertiesAndData(&values, &mut stream, &mut optimal, std::ptr::null_mut())
                .context("device refused to create the file")?;
            let stream = stream.ok_or_else(|| anyhow!("device returned no data stream"))?;
            let abort = |stream: &IStream| {
                if let Ok(ds) = stream.cast::<IPortableDeviceDataStream>() {
                    let _ = ds.Cancel();
                }
            };

            let mut buf = vec![0u8; CHUNK.max(optimal as usize)];
            let mut sent = 0u64;
            while sent < size {
                let want = (size - sent).min(buf.len() as u64) as usize;
                let n = match src.read(&mut buf[..want]) {
                    Ok(0) => {
                        abort(&stream);
                        bail!("the local file got shorter while it was being copied");
                    }
                    Ok(n) => n,
                    Err(e) => {
                        abort(&stream);
                        return Err(anyhow::Error::from(e).context("could not read the local file"));
                    }
                };
                let mut done = 0usize;
                while done < n {
                    let mut written = 0u32;
                    let hr = stream.Write(buf[done..n].as_ptr() as *const _, (n - done) as u32, Some(&mut written));
                    if let Err(e) = hr.ok() {
                        abort(&stream);
                        return Err(anyhow::Error::from(e).context("write to device failed"));
                    }
                    if written == 0 {
                        abort(&stream);
                        bail!("device stopped accepting data");
                    }
                    done += written as usize;
                }
                sent += n as u64;
                if !progress(n as u64) {
                    abort(&stream);
                    bail!(Cancelled);
                }
            }
            stream.Commit(STGC_DEFAULT).context("device rejected the file when finishing it")?;

            let id = stream
                .cast::<IPortableDeviceDataStream>()
                .and_then(|ds| ds.GetObjectID())
                .map(|p| take_pwstr(p))
                .unwrap_or_default();
            if id.is_empty() {
                bail!("device did not report the new file's ID");
            }
            Ok(id)
        }
    }

    fn mkdir(&self, parent_id: &str, name: &str) -> Result<String> {
        unsafe {
            let values = new_values()?;
            values.SetStringValue(&WPD_OBJECT_PARENT_ID, &HSTRING::from(parent_id))?;
            values.SetStringValue(&WPD_OBJECT_NAME, &HSTRING::from(name))?;
            values.SetStringValue(&WPD_OBJECT_ORIGINAL_FILE_NAME, &HSTRING::from(name))?;
            values.SetGuidValue(&WPD_OBJECT_CONTENT_TYPE, &WPD_CONTENT_TYPE_FOLDER)?;
            let mut id = PWSTR::null();
            self.content
                .CreateObjectWithPropertiesOnly(&values, &mut id)
                .with_context(|| format!("could not create folder '{name}'"))?;
            Ok(take_pwstr(id))
        }
    }

    fn delete(&self, entry: &Entry) -> Result<()> {
        if entry.id == ROOT_ID {
            bail!("refusing to delete the device root");
        }
        unsafe {
            let ids = id_collection(&entry.id)?;
            let option =
                if entry.is_dir { PORTABLE_DEVICE_DELETE_WITH_RECURSION } else { PORTABLE_DEVICE_DELETE_NO_RECURSION };
            let mut results: Option<IPortableDevicePropVariantCollection> = None;
            self.content.Delete(option.0 as u32, &ids, &mut results)?;

            // Delete reports per-object failures only through the results collection.
            if let Some(code) = first_error(results) {
                bail!("device refused to delete it (error {code:#010x})");
            }
            Ok(())
        }
    }

    fn move_within(&self, entry: &Entry, dest_id: &str, name: &str) -> Result<bool> {
        self.copy_or_move(entry, dest_id, name, true)
    }

    fn thumbnail(&self, entry: &Entry) -> Result<Option<crate::thumbs::Encoded>> {
        use crate::thumbs;
        if entry.is_dir {
            return Ok(None);
        }
        if thumbs::is_image(&entry.name) {
            // The camera's own preview sits near the start of the file, with the orientation.
            let whole = entry.size <= thumbs::WHOLE_MAX;
            let limit = if whole { usize::MAX } else { thumbs::HEAD_BYTES };
            let head = self.read_resource(&entry.id, &WPD_RESOURCE_DEFAULT, limit)?;
            if let Some(t) = thumbs::from_head(&entry.name, head, whole) {
                return Ok(Some(t));
            }
        }
        // Otherwise whatever preview the device keeps (videos, for one).
        match self.read_resource(&entry.id, &WPD_RESOURCE_THUMBNAIL, 512 * 1024) {
            Ok(bytes) if !bytes.is_empty() => Ok(Some(thumbs::Encoded { bytes, orientation: 1 })),
            Ok(_) => Ok(None),
            Err(e) if is_disconnect_error(&e) => Err(e),
            Err(_) => Ok(None),
        }
    }

    fn copy_within(&self, entry: &Entry, dest_id: &str, name: &str) -> Result<bool> {
        self.copy_or_move(entry, dest_id, name, false)
    }

    fn rename(&self, entry: &Entry, new_name: &str) -> Result<String> {
        unsafe {
            let values = new_values()?;
            values.SetStringValue(&WPD_OBJECT_ORIGINAL_FILE_NAME, &HSTRING::from(new_name))?;
            let results = self
                .props
                .SetValues(&HSTRING::from(entry.id.as_str()), &values)
                .context("device refused the rename")?;
            if let Ok(hr) = results.GetErrorValue(&WPD_OBJECT_ORIGINAL_FILE_NAME) {
                hr.ok().context("device refused the rename")?;
            }
            Ok(entry.id.clone())
        }
    }

    fn is_disconnect(&self, err: &anyhow::Error) -> bool {
        is_disconnect_error(err)
    }
}

impl MtpDevice {
    /// Up to `limit` bytes of one of an object's resources (its data, or its thumbnail).
    fn read_resource(&self, id: &str, key: &windows::Win32::Foundation::PROPERTYKEY, limit: usize) -> Result<Vec<u8>> {
        unsafe {
            let mut optimal = 0u32;
            let mut stream: Option<IStream> = None;
            self.resources
                .GetStream(&HSTRING::from(id), key, STGM_READ.0, &mut optimal, &mut stream)
                .context("could not open the file on the device")?;
            let stream = stream.ok_or_else(|| anyhow!("device returned no data stream"))?;
            let mut out = Vec::new();
            let mut buf = vec![0u8; CHUNK.max(optimal as usize).min(limit.max(1))];
            while out.len() < limit {
                let want = buf.len().min(limit - out.len()) as u32;
                let mut read = 0u32;
                stream.Read(buf.as_mut_ptr() as *mut _, want, Some(&mut read)).ok().context("read from device failed")?;
                if read == 0 {
                    return Ok(out);
                }
                out.extend_from_slice(&buf[..read as usize]);
            }
            // Stopped early: tell the device it can stop sending.
            if let Ok(ds) = stream.cast::<IPortableDeviceDataStream>() {
                let _ = ds.Cancel();
            }
            Ok(out)
        }
    }

    /// MTP's MoveObject / CopyObject through WPD. They keep the name, so a new name means
    /// the caller has to copy through the PC.
    fn copy_or_move(&self, entry: &Entry, dest_id: &str, name: &str, moving: bool) -> Result<bool> {
        if name != entry.name || entry.id == ROOT_ID {
            return Ok(false);
        }
        unsafe {
            let ids = id_collection(&entry.id)?;
            let mut results: Option<IPortableDevicePropVariantCollection> = None;
            let dest = HSTRING::from(dest_id);
            let done = if moving {
                self.content.Move(&ids, PCWSTR(dest.as_ptr()), &mut results)
            } else {
                self.content.Copy(&ids, PCWSTR(dest.as_ptr()), &mut results)
            };
            let code = match done {
                Ok(()) => first_error(results),
                Err(e) => Some(e.code().0),
            };
            match code {
                None => Ok(true),
                Some(c) if unsupported(c) => Ok(false),
                Some(c) => {
                    let err = anyhow::Error::from(windows::core::Error::from_hresult(HRESULT(c)));
                    Err(err.context(if moving { "the device refused to move it" } else { "the device refused to copy it" }))
                }
            }
        }
    }
}

/// "The device doesn't do that" rather than "that failed".
fn unsupported(code: i32) -> bool {
    const CODES: [u32; 3] = [
        0x8000_4001, // E_NOTIMPL
        0x8007_0032, // ERROR_NOT_SUPPORTED
        0x8007_0001, // ERROR_INVALID_FUNCTION
    ];
    CODES.contains(&(code as u32))
}

/// A collection holding one object ID, as WPD's bulk calls take them.
unsafe fn id_collection(id: &str) -> Result<IPortableDevicePropVariantCollection> {
    unsafe {
        let ids: IPortableDevicePropVariantCollection = CoCreateInstance(&PortableDevicePropVariantCollection, None, CLSCTX_INPROC_SERVER)?;
        // The string must come from the COM allocator and be released with
        // PropVariantClear; pointing at a Rust buffer here corrupted the heap.
        let wide: Vec<u16> = id.encode_utf16().chain(Some(0)).collect();
        let mem = CoTaskMemAlloc(wide.len() * 2) as *mut u16;
        if mem.is_null() {
            bail!("out of memory");
        }
        std::ptr::copy_nonoverlapping(wide.as_ptr(), mem, wide.len());
        let mut pv = PROPVARIANT::default();
        {
            let inner = &mut *pv.Anonymous.Anonymous;
            inner.vt = VT_LPWSTR;
            inner.Anonymous.pwszVal = PWSTR(mem);
        }
        let added = ids.Add(&pv);
        let _ = PropVariantClear(&mut pv);
        added?;
        Ok(ids)
    }
}

/// WPD reports per-object failures of bulk calls only in their results collection.
unsafe fn first_error(results: Option<IPortableDevicePropVariantCollection>) -> Option<i32> {
    let results = results?;
    let r = PROPVARIANT::default();
    unsafe {
        results.GetAt(0, &r).ok()?;
        let inner = &r.Anonymous.Anonymous;
        (inner.vt == VT_ERROR && inner.Anonymous.scode < 0).then_some(inner.Anonymous.scode)
    }
}

/// HRESULTs that mean the device went away or the session broke, as opposed to a
/// problem with one object.
pub fn is_disconnect_error(err: &anyhow::Error) -> bool {
    const CODES: [u32; 11] = [
        0x8007048F, // ERROR_DEVICE_NOT_CONNECTED
        0x8007001F, // ERROR_GEN_FAILURE
        0x80070079, // ERROR_SEM_TIMEOUT
        0x80070015, // ERROR_NOT_READY
        0x800701B1, // ERROR_NO_SUCH_DEVICE
        0x8007045D, // ERROR_IO_DEVICE
        0x800703E3, // ERROR_OPERATION_ABORTED
        0x80042002, // E_WPD_DEVICE_NOT_OPEN
        0x80042006, // E_WPD_DEVICE_IS_HUNG
        0x80070006, // E_HANDLE
        // RO_E_CLOSED: the session was shut down under us, e.g. a phone switching from
        // "Charging only" to "File transfer" resets MTP without leaving the device list.
        0x802A0002,
    ];
    err.chain().any(|cause| {
        cause.downcast_ref::<windows::core::Error>().is_some_and(|e| CODES.contains(&(e.code().0 as u32)))
    })
}

/// Marker error for a transfer stopped by the caller.
#[derive(Debug)]
pub struct Cancelled;

impl std::fmt::Display for Cancelled {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("cancelled")
    }
}

impl std::error::Error for Cancelled {}

unsafe fn new_values() -> Result<IPortableDeviceValues> {
    Ok(unsafe { CoCreateInstance(&PortableDeviceValues, None, CLSCTX_INPROC_SERVER)? })
}

fn pv_date(date: f64) -> PROPVARIANT {
    let mut pv = PROPVARIANT::default();
    unsafe {
        let inner = &mut *pv.Anonymous.Anonymous;
        inner.vt = VT_DATE;
        inner.Anonymous.date = date;
    }
    pv
}

/// Convert a device-local OLE date to a UTC `SystemTime`, using this PC's time zone.
fn ole_local_to_system_time(date: f64) -> Option<SystemTime> {
    unsafe {
        let mut local = SYSTEMTIME::default();
        if VariantTimeToSystemTime(date, &mut local) == 0 {
            return None;
        }
        let mut utc = SYSTEMTIME::default();
        TzSpecificLocalTimeToSystemTime(None, &local, &mut utc).ok()?;
        let mut ft = FILETIME::default();
        SystemTimeToFileTime(&utc, &mut ft).ok()?;
        let ticks = ((ft.dwHighDateTime as u64) << 32) | ft.dwLowDateTime as u64;
        let unix_ticks = ticks.checked_sub(FILETIME_UNIX_OFFSET)?;
        Some(UNIX_EPOCH + Duration::from_nanos(unix_ticks.checked_mul(100)?))
    }
}

fn system_time_to_ole_local(t: SystemTime) -> Option<f64> {
    let since_unix = t.duration_since(UNIX_EPOCH).ok()?;
    let ticks = (since_unix.as_nanos() / 100) as u64 + FILETIME_UNIX_OFFSET;
    let ft = FILETIME { dwLowDateTime: ticks as u32, dwHighDateTime: (ticks >> 32) as u32 };
    unsafe {
        let mut utc = SYSTEMTIME::default();
        FileTimeToSystemTime(&ft, &mut utc).ok()?;
        let mut local = SYSTEMTIME::default();
        SystemTimeToTzSpecificLocalTime(None, &utc, &mut local).ok()?;
        let mut date = 0f64;
        (SystemTimeToVariantTime(&local, &mut date) != 0).then_some(date)
    }
}
