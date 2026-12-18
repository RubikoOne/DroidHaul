//! What the transfer engine and the UI need from a device, whichever way it is reached.
//!
//! Two implementations exist: [`crate::mtp::MtpDevice`] (Windows Portable Devices, works with
//! any phone set to "File transfer") and [`crate::adb::AdbDevice`] (the Android Debug Bridge,
//! needs USB debugging but is much faster with many small files).
//!
//! Every method is blocking. A backend lives on the thread that created it.

use std::io::{Read, Write};
use std::time::SystemTime;

use anyhow::Result;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Kind {
    Mtp,
    Adb,
}

impl Kind {
    pub fn label(self) -> &'static str {
        match self {
            Kind::Mtp => "MTP",
            Kind::Adb => "ADB",
        }
    }
}

/// A file, folder or storage on the device.
#[derive(Clone, Debug, PartialEq)]
pub struct Entry {
    /// Backend handle: an MTP object ID, or an absolute device path for ADB.
    pub id: String,
    pub name: String,
    pub is_dir: bool,
    pub size: u64,
    pub modified: Option<SystemTime>,
}

/// Receives byte counts as data moves; returns `false` to cancel.
pub type Progress<'a> = dyn FnMut(u64) -> bool + 'a;

pub trait Backend {
    fn kind(&self) -> Kind;

    /// The pseudo-folder whose children are the storages (internal storage, SD card).
    fn root(&self) -> Entry;

    /// Children of a folder, storage or the root, folders first, then by name.
    fn list(&self, dir_id: &str) -> Result<Vec<Entry>>;

    /// Fresh properties of one object.
    fn stat(&self, id: &str) -> Result<Entry>;

    /// (capacity, free) in bytes for a storage.
    fn space(&self, storage_id: &str) -> Option<(u64, u64)>;

    /// Stream a file's contents into `out`. Returns the number of bytes written.
    fn download(&self, entry: &Entry, out: &mut dyn Write, progress: &mut Progress) -> Result<u64>;

    /// Create a file named `name` in `parent_id` from exactly `size` bytes of `src`.
    /// Returns the new object's ID.
    fn upload(
        &self,
        parent_id: &str,
        name: &str,
        src: &mut dyn Read,
        size: u64,
        modified: Option<SystemTime>,
        progress: &mut Progress,
    ) -> Result<String>;

    /// Create a folder and return its ID.
    fn mkdir(&self, parent_id: &str, name: &str) -> Result<String>;

    /// Delete a file, or a folder with everything in it.
    fn delete(&self, entry: &Entry) -> Result<()>;

    /// Rename in place. Returns the (possibly changed) ID.
    fn rename(&self, entry: &Entry, new_name: &str) -> Result<String>;

    /// Move a file or folder into folder `dest_id`, naming it `name` there, without the
    /// data leaving the device. `Ok(false)` when the device can't do that by itself.
    fn move_within(&self, _entry: &Entry, _dest_id: &str, _name: &str) -> Result<bool> {
        Ok(false)
    }

    /// Copy a file or folder into folder `dest_id` as `name`, on the device itself.
    /// `Ok(false)` when the device can't.
    fn copy_within(&self, _entry: &Entry, _dest_id: &str, _name: &str) -> Result<bool> {
        Ok(false)
    }

    /// A small preview of a photo or video, as an encoded image. `Ok(None)` when there is
    /// none to be had cheaply.
    fn thumbnail(&self, _entry: &Entry) -> Result<Option<crate::thumbs::Encoded>> {
        Ok(None)
    }

    /// True when `err` means the connection is gone rather than this one item failing.
    fn is_disconnect(&self, err: &anyhow::Error) -> bool;

    /// How many small files are worth sending in one batch. 1 means no batching.
    fn batch_size(&self) -> usize {
        1
    }

    /// Upload several small files into one folder. Results are in order; once one fails,
    /// the rest may fail too without having been tried.
    fn upload_batch(&self, parent_id: &str, files: &[SmallFile], progress: &mut Progress) -> Vec<Result<String>> {
        let mut out = Vec::with_capacity(files.len());
        for f in files {
            let r = self.upload(parent_id, &f.name, &mut &f.data[..], f.data.len() as u64, f.modified, progress);
            let stop = r.is_err();
            out.push(r);
            if stop {
                break;
            }
        }
        out
    }

    /// Read several small files into memory. Same ordering rules as `upload_batch`.
    fn download_batch(&self, entries: &[Entry], progress: &mut Progress) -> Vec<Result<Vec<u8>>> {
        let mut out = Vec::with_capacity(entries.len());
        for e in entries {
            let mut data = Vec::with_capacity(e.size as usize);
            let r = self.download(e, &mut data, progress).map(|_| data);
            let stop = r.is_err();
            out.push(r);
            if stop {
                break;
            }
        }
        out
    }
}

/// A small file held in memory for a batch upload.
pub struct SmallFile {
    pub name: String,
    pub data: Vec<u8>,
    pub modified: Option<SystemTime>,
}

/// Sort the way both panes show things: folders first, then case-insensitive name.
pub fn sort_entries(entries: &mut [Entry]) {
    entries.sort_by(|a, b| {
        b.is_dir.cmp(&a.is_dir).then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
    });
}
