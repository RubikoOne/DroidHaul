//! How a device is attached over USB: the speed its link runs at, and whether the device and
//! the PC port could go faster. Windows only knows this at the hub the device is plugged
//! into, so it is read from there with the same requests USB View uses.

use std::cmp::Ordering;

use windows::Win32::Devices::DeviceAndDriverInstallation::{
    CM_GET_DEVICE_INTERFACE_LIST_PRESENT, CM_GETIDLIST_FILTER_ENUMERATOR, CM_GETIDLIST_FILTER_PRESENT,
    CM_Get_DevNode_PropertyW, CM_Get_Device_IDW, CM_Get_Device_ID_ListW, CM_Get_Device_ID_List_SizeW,
    CM_Get_Device_Interface_ListW, CM_Get_Device_Interface_List_SizeW, CM_Get_Device_Interface_PropertyW,
    CM_Get_Parent, CM_LOCATE_DEVNODE_NORMAL, CM_Locate_DevNodeW, CR_SUCCESS,
};
use windows::Win32::Devices::Properties::{
    DEVPKEY_Device_Address, DEVPKEY_Device_DeviceDesc, DEVPKEY_Device_FriendlyName, DEVPKEY_Device_InstanceId,
    DEVPROPTYPE,
};
use windows::Win32::Devices::Usb::{
    GUID_DEVINTERFACE_USB_HUB, IOCTL_USB_GET_NODE_CONNECTION_INFORMATION_EX,
    IOCTL_USB_GET_NODE_CONNECTION_INFORMATION_EX_V2, IOCTL_USB_GET_PORT_CONNECTOR_PROPERTIES,
    USB_NODE_CONNECTION_INFORMATION_EX, USB_PORT_CONNECTOR_PROPERTIES,
    USB_NODE_CONNECTION_INFORMATION_EX_V2, USB_PIPE_INFO,
};
use windows::Win32::Foundation::{CloseHandle, DEVPROPKEY, GENERIC_WRITE, HANDLE};
use windows::Win32::Storage::FileSystem::{CreateFileW, FILE_FLAGS_AND_ATTRIBUTES, FILE_SHARE_WRITE, OPEN_EXISTING};
use windows::Win32::System::IO::DeviceIoControl;
use windows::core::HSTRING;

/// The speed a USB link negotiated, slowest first.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Speed {
    Low,
    Full,
    High,
    Super,
    SuperPlus,
}

impl Speed {
    /// The name people know it by.
    pub fn label(self) -> &'static str {
        match self {
            Speed::Low => "USB 1.0",
            Speed::Full => "USB 1.1",
            Speed::High => "USB 2.0",
            Speed::Super => "USB 3 (5 Gb/s)",
            Speed::SuperPlus => "USB 3 (10 Gb/s)",
        }
    }

    pub fn signal_rate(self) -> &'static str {
        match self {
            Speed::Low => "1.5 Mb/s",
            Speed::Full => "12 Mb/s",
            Speed::High => "480 Mb/s",
            Speed::Super => "5 Gb/s",
            Speed::SuperPlus => "10 Gb/s or more",
        }
    }

    /// A rough best case for copying files over this link.
    pub fn practical_max(self) -> &'static str {
        match self {
            Speed::Low => "well under 1 MB/s",
            Speed::Full => "about 1 MB/s",
            Speed::High => "about 35-40 MB/s",
            Speed::Super => "several hundred MB/s",
            Speed::SuperPlus => "close to 1 GB/s",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Link {
    /// What the link runs at now.
    pub speed: Speed,
    /// The device itself supports USB 3 (from its descriptors, even when running slower).
    pub device_usb3: bool,
    /// The PC port supports USB 3.
    pub port_usb3: bool,
}

impl Link {
    /// The device and the port both support USB 3, but the link came up slower: usually a
    /// USB 2 cable, a hub or an adapter in between.
    pub fn held_back(&self) -> bool {
        self.speed < Speed::Super && self.device_usb3 && self.port_usb3
    }

    /// Short text for a status chip, e.g. `USB 2.0`.
    pub fn summary(&self) -> String {
        self.speed.label().to_string()
    }

    /// What this link means for copying speed, and what could make it faster.
    pub fn explanation(&self) -> String {
        let head = format!(
            "Connected at {} ({}). Copies over this link top out at {}.",
            self.speed.label(),
            self.speed.signal_rate(),
            self.speed.practical_max()
        );
        let advice = match self.speed.cmp(&Speed::Super) {
            Ordering::Less if self.held_back() => {
                "Both this device and the PC port support USB 3, but the link is running at USB 2.0. \
                 The cable is the usual cause: many phone cables only carry USB 2.0. Try a USB 3 cable \
                 (USB-C to USB-C cables rated 5 Gb/s or more), and plug straight into the PC rather \
                 than through a hub."
            }
            Ordering::Less if self.device_usb3 => {
                "This device supports USB 3, but this PC port only does USB 2.0. Try a USB 3 port \
                 (often blue, or marked SS or with a 5/10 Gb/s label)."
            }
            Ordering::Less => {
                "This device only supports USB 2.0, so a better cable or port won't help. \
                 ADB mode is still quicker for many small files."
            }
            _ => {
                "The link is not the limit here; the device's storage and the MTP protocol are. \
                 ADB mode is often quicker, especially for many small files."
            }
        };
        format!("{head}\n\n{advice}")
    }
}

/// The link of the device behind a Windows Portable Devices interface path (an MTP phone).
pub fn for_interface(interface_path: &str) -> Option<Link> {
    let instance = interface_instance_id(interface_path)?;
    for_instance_id(&instance)
}

/// The link of the USB device whose serial number is `serial` (as ADB reports it).
pub fn for_serial(serial: &str) -> Option<Link> {
    let id = usb_device_ids().into_iter().find(|id| id.rsplit('\\').next().is_some_and(|s| s.eq_ignore_ascii_case(serial)))?;
    for_instance_id(&id)
}

/// The link of a device node, or of the USB device above it (for a composite device's
/// interface, a storage volume and the like).
pub fn for_instance_id(instance_id: &str) -> Option<Link> {
    // Walk up until a node sits directly on a hub port. Interface IDs vary too much to tell
    // from the name alone: `...&MI_00\...` on most phones, but Samsung's MTP interface is
    // `USB\VID_04E8&PID_6860&MS_COMP_MTP&SAMSUNG_ANDROID\...`, which looks like a device.
    let mut node = locate(instance_id)?;
    let mut id = instance_id.to_string();
    for _ in 0..8 {
        if is_usb_device(&id)
            && let Some(link) = query_port(node)
        {
            return Some(link);
        }
        node = parent(node)?;
        id = device_id(node)?;
    }
    None
}

/// Every USB device that is plugged in, with its name and link. Hubs are left out.
pub fn list_all() -> Vec<(String, Link)> {
    usb_device_ids()
        .into_iter()
        .filter(|id| is_usb_device(id))
        .filter_map(|id| {
            let node = locate(&id)?;
            let link = query_port(node)?;
            let name = string_property(node, &DEVPKEY_Device_FriendlyName)
                .or_else(|| string_property(node, &DEVPKEY_Device_DeviceDesc))
                .unwrap_or(id);
            Some((name, link))
        })
        .collect()
}

// ---------------------------------------------------------------------------
// Configuration manager helpers

/// `USB\VID_xxxx&PID_xxxx\...` but not one interface of a composite device, and not a hub.
fn is_usb_device(id: &str) -> bool {
    let upper = id.to_ascii_uppercase();
    upper.starts_with("USB\\VID_") && !upper.contains("&MI_")
}

fn wide_to_string(buf: &[u16]) -> String {
    let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..end])
}

/// Split a double-NUL-terminated list of strings.
fn multi_sz(buf: &[u16]) -> Vec<String> {
    buf.split(|&c| c == 0).filter(|s| !s.is_empty()).map(String::from_utf16_lossy).collect()
}

fn interface_instance_id(interface_path: &str) -> Option<String> {
    let mut buf = vec![0u16; 512];
    let mut size = (buf.len() * 2) as u32;
    let mut ty = DEVPROPTYPE::default();
    let cr = unsafe {
        CM_Get_Device_Interface_PropertyW(
            &HSTRING::from(interface_path),
            &DEVPKEY_Device_InstanceId,
            &mut ty,
            Some(buf.as_mut_ptr() as *mut u8),
            &mut size,
            0,
        )
    };
    (cr == CR_SUCCESS).then(|| wide_to_string(&buf))
}

fn locate(instance_id: &str) -> Option<u32> {
    let mut node = 0u32;
    let cr = unsafe { CM_Locate_DevNodeW(&mut node, &HSTRING::from(instance_id), CM_LOCATE_DEVNODE_NORMAL) };
    (cr == CR_SUCCESS).then_some(node)
}

fn parent(node: u32) -> Option<u32> {
    let mut p = 0u32;
    (unsafe { CM_Get_Parent(&mut p, node, 0) } == CR_SUCCESS).then_some(p)
}

fn device_id(node: u32) -> Option<String> {
    let mut buf = vec![0u16; 512];
    (unsafe { CM_Get_Device_IDW(node, &mut buf, 0) } == CR_SUCCESS).then(|| wide_to_string(&buf))
}

fn property_bytes(node: u32, key: &DEVPROPKEY) -> Option<Vec<u8>> {
    let mut ty = DEVPROPTYPE::default();
    let mut size = 0u32;
    unsafe { CM_Get_DevNode_PropertyW(node, key, &mut ty, None, &mut size, 0) };
    if size == 0 {
        return None;
    }
    let mut buf = vec![0u8; size as usize];
    let cr = unsafe { CM_Get_DevNode_PropertyW(node, key, &mut ty, Some(buf.as_mut_ptr()), &mut size, 0) };
    (cr == CR_SUCCESS).then_some(buf)
}

fn string_property(node: u32, key: &DEVPROPKEY) -> Option<String> {
    let bytes = property_bytes(node, key)?;
    let wide: Vec<u16> = bytes.chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]])).collect();
    Some(wide_to_string(&wide)).filter(|s| !s.is_empty())
}

fn u32_property(node: u32, key: &DEVPROPKEY) -> Option<u32> {
    let bytes = property_bytes(node, key)?;
    Some(u32::from_le_bytes(bytes.get(..4)?.try_into().ok()?))
}

/// Instance IDs of everything present under the USB enumerator.
fn usb_device_ids() -> Vec<String> {
    let flags = CM_GETIDLIST_FILTER_ENUMERATOR | CM_GETIDLIST_FILTER_PRESENT;
    let mut len = 0u32;
    if unsafe { CM_Get_Device_ID_List_SizeW(&mut len, &HSTRING::from("USB"), flags) } != CR_SUCCESS || len == 0 {
        return Vec::new();
    }
    let mut buf = vec![0u16; len as usize];
    if unsafe { CM_Get_Device_ID_ListW(&HSTRING::from("USB"), &mut buf, flags) } != CR_SUCCESS {
        return Vec::new();
    }
    multi_sz(&buf)
}

// ---------------------------------------------------------------------------
// Asking the hub

struct Handle(HANDLE);

impl Drop for Handle {
    fn drop(&mut self) {
        let _ = unsafe { CloseHandle(self.0) };
    }
}

fn open_hub(hub_instance_id: &str) -> Option<Handle> {
    let id = HSTRING::from(hub_instance_id);
    let mut len = 0u32;
    let cr = unsafe { CM_Get_Device_Interface_List_SizeW(&mut len, &GUID_DEVINTERFACE_USB_HUB, &id, CM_GET_DEVICE_INTERFACE_LIST_PRESENT) };
    if cr != CR_SUCCESS || len <= 1 {
        return None;
    }
    let mut buf = vec![0u16; len as usize];
    let cr = unsafe { CM_Get_Device_Interface_ListW(&GUID_DEVINTERFACE_USB_HUB, &id, &mut buf, CM_GET_DEVICE_INTERFACE_LIST_PRESENT) };
    if cr != CR_SUCCESS {
        return None;
    }
    let path = multi_sz(&buf).into_iter().next()?;
    let handle = unsafe {
        CreateFileW(
            &HSTRING::from(path),
            GENERIC_WRITE.0,
            FILE_SHARE_WRITE,
            None,
            OPEN_EXISTING,
            FILE_FLAGS_AND_ATTRIBUTES(0),
            None,
        )
    }
    .ok()?;
    Some(Handle(handle))
}

/// Ask the hub above `node` about the port `node` is plugged into.
fn query_port(node: u32) -> Option<Link> {
    // For a USB device, the Address property is its port number on the parent hub.
    let port = u32_property(node, &DEVPKEY_Device_Address)?;
    let hub = open_hub(&device_id(parent(node)?)?)?;

    // The variable-length pipe list follows the fixed part; room for 32 pipes.
    let size = size_of::<USB_NODE_CONNECTION_INFORMATION_EX>() + 32 * size_of::<USB_PIPE_INFO>();
    let mut buf = vec![0u64; size.div_ceil(8)];
    let info = buf.as_mut_ptr() as *mut USB_NODE_CONNECTION_INFORMATION_EX;
    unsafe { (*info).ConnectionIndex = port };
    let mut got = 0u32;
    unsafe {
        DeviceIoControl(
            hub.0,
            IOCTL_USB_GET_NODE_CONNECTION_INFORMATION_EX,
            Some(info as *const _),
            size as u32,
            Some(info as *mut _),
            size as u32,
            Some(&mut got),
            None,
        )
    }
    .ok()?;
    let mut speed = match unsafe { (*info).Speed } {
        0 => Speed::Low,
        1 => Speed::Full,
        2 => Speed::High,
        _ => Speed::Super,
    };

    // Windows 8 and later: what the port supports, and whether the device could do USB 3.
    let mut v2 = USB_NODE_CONNECTION_INFORMATION_EX_V2 {
        ConnectionIndex: port,
        Length: size_of::<USB_NODE_CONNECTION_INFORMATION_EX_V2>() as u32,
        ..Default::default()
    };
    v2.SupportedUsbProtocols.ul = 0b111; // ask about USB 1.1, 2.0 and 3.0
    let v2_size = size_of::<USB_NODE_CONNECTION_INFORMATION_EX_V2>() as u32;
    let ptr = &mut v2 as *mut USB_NODE_CONNECTION_INFORMATION_EX_V2;
    let ok = unsafe {
        DeviceIoControl(hub.0, IOCTL_USB_GET_NODE_CONNECTION_INFORMATION_EX_V2, Some(ptr as *const _), v2_size, Some(ptr as *mut _), v2_size, Some(&mut got), None)
    }
    .is_ok();
    let (mut device_usb3, mut port_usb3) = (speed >= Speed::Super, speed >= Speed::Super);
    if ok {
        let flags = unsafe { v2.Flags.ul };
        let protocols = unsafe { v2.SupportedUsbProtocols.ul };
        port_usb3 = protocols & 0b100 != 0;
        device_usb3 = flags & 0b0010 != 0 || flags & 0b0001 != 0;
        // The older request reports a USB 3 link as high speed, for compatibility with
        // software written before USB 3; these flags have the real answer.
        if flags & 0b0100 != 0 {
            speed = Speed::SuperPlus;
        } else if flags & 0b0001 != 0 {
            speed = Speed::Super;
        }
    }
    // A USB 3 connector shows up as two ports: a USB 2 one and a USB 3 "companion". A device
    // that came up at USB 2.0 sits on the USB 2 half, which on its own claims no USB 3
    // support; the companion shows the socket itself can do USB 3.
    if !port_usb3 && has_companion_port(&hub, port) {
        port_usb3 = true;
    }
    Some(Link { speed, device_usb3, port_usb3 })
}

/// Whether `port` is one half of a connector whose other half is on another (USB 3) port.
fn has_companion_port(hub: &Handle, port: u32) -> bool {
    // The fixed part is followed by the companion hub's name; leave room for it.
    let size = size_of::<USB_PORT_CONNECTOR_PROPERTIES>() + 1024;
    let mut buf = vec![0u64; size.div_ceil(8)];
    let props = buf.as_mut_ptr() as *mut USB_PORT_CONNECTOR_PROPERTIES;
    unsafe { (*props).ConnectionIndex = port };
    let mut got = 0u32;
    let ok = unsafe {
        DeviceIoControl(
            hub.0,
            IOCTL_USB_GET_PORT_CONNECTOR_PROPERTIES,
            Some(props as *const _),
            size as u32,
            Some(props as *mut _),
            size as u32,
            Some(&mut got),
            None,
        )
    }
    .is_ok();
    ok && unsafe { (*props).CompanionPortNumber } != 0
}

#[cfg(test)]
mod tests {
    use super::*;

    fn link(speed: Speed, device_usb3: bool, port_usb3: bool) -> Link {
        Link { speed, device_usb3, port_usb3 }
    }

    #[test]
    fn held_back_only_when_both_ends_could_do_more() {
        assert!(link(Speed::High, true, true).held_back());
        assert!(!link(Speed::High, true, false).held_back());
        assert!(!link(Speed::High, false, true).held_back());
        assert!(!link(Speed::Super, true, true).held_back());
    }

    #[test]
    fn advice_matches_the_bottleneck() {
        assert!(link(Speed::High, true, true).explanation().contains("cable"));
        assert!(link(Speed::High, true, false).explanation().contains("USB 3 port"));
        assert!(link(Speed::High, false, true).explanation().contains("only supports USB 2.0"));
        assert!(link(Speed::Super, true, true).explanation().contains("not the limit"));
    }

    #[test]
    fn device_ids() {
        assert!(is_usb_device(r"USB\VID_18D1&PID_4EE1\0123456789ABCDEF"));
        assert!(!is_usb_device(r"USB\VID_18D1&PID_4EE7&MI_00\7&2A8F&0&0000"));
        assert!(!is_usb_device(r"USB\ROOT_HUB30\4&1B2C3D&0&0"));
        assert!(!is_usb_device(r"SWD\WPDBUSENUM\{abc}"));
    }
}
