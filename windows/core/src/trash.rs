//! Moving to the Recycle Bin and putting things back. Never deletes outright.
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TrashReceipt {
    pub original_path: PathBuf,
    pub bytes: u64,
    /// When it was moved, seconds since the epoch.
    pub trashed_at: u64,
    /// The Recycle Bin's own id for the item, when it could be found right after the move.
    /// Without it, restoring falls back to matching name, folder and time.
    pub trash_id: Option<String>,
}

pub trait TrashService: Send + Sync {
    fn trash(&self, path: &Path, bytes: u64) -> Result<TrashReceipt, String>;
    /// Put an item back where it was. Refuses when something now exists at that place.
    fn restore(&self, receipt: &TrashReceipt) -> Result<(), String>;
    /// Whether the item is still in the Recycle Bin (None when that can't be told).
    fn still_in_trash(&self, receipt: &TrashReceipt) -> Option<bool>;
    /// After a run: look the moved items up once and record each one's Recycle Bin id. An item
    /// left without an id could not be found there.
    fn resolve_ids(&self, _receipts: &mut [TrashReceipt]) {}
}

/// What Windows will do with an item sent to the Recycle Bin on its drive.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BinPolicy {
    /// "Don't move files to the Recycle Bin. Remove files immediately" is on for this drive.
    pub deletes_immediately: bool,
    /// The most the bin holds; anything bigger would be deleted for good.
    pub capacity: Option<u64>,
}

/// Why sending `bytes` to the Recycle Bin would delete them for good, or None when it's safe.
pub fn permanent_delete_risk(policy: BinPolicy, bytes: u64) -> Option<String> {
    if policy.deletes_immediately {
        return Some("The Recycle Bin is turned off for this drive, so Windows would delete this for good. Turn it on in the Recycle Bin's Properties, then try again.".into());
    }
    match policy.capacity {
        Some(capacity) if bytes > capacity => Some(format!(
            "At {}, this is bigger than this drive's Recycle Bin ({}), so Windows would delete it for good. It was left in place.",
            crate::fs::format_bytes(bytes),
            crate::fs::format_bytes(capacity)
        )),
        _ => None,
    }
}

/// Windows' default bin size when none was chosen: 10% of the first 40 GB plus 5% of the rest.
pub fn default_bin_capacity(volume_bytes: u64) -> u64 {
    const FORTY_GB: u64 = 40 * 1024 * 1024 * 1024;
    volume_bytes.min(FORTY_GB) / 10 + volume_bytes.saturating_sub(FORTY_GB) / 20
}

/// Reads the Recycle Bin settings for the drive `path` is on.
#[cfg(windows)]
pub fn bin_policy(path: &Path) -> BinPolicy {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::{GetDiskFreeSpaceExW, GetVolumeNameForVolumeMountPointW, GetVolumePathNameW};
    use winreg::enums::{HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE};
    use winreg::RegKey;
    let policies = "Software\\Microsoft\\Windows\\CurrentVersion\\Policies\\Explorer";
    let forced_off = [HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE].into_iter().any(|hive| {
        RegKey::predef(hive).open_subkey(policies).and_then(|k| k.get_value::<u32, _>("NoRecycleFiles")).map(|v| v != 0).unwrap_or(false)
    });
    let wide: Vec<u16> = path.as_os_str().encode_wide().chain(std::iter::once(0)).collect();
    let mut root = [0u16; 261];
    let mut volume = [0u16; 64];
    let mut total = 0u64;
    let known = unsafe {
        GetVolumePathNameW(wide.as_ptr(), root.as_mut_ptr(), root.len() as u32) != 0
            && GetVolumeNameForVolumeMountPointW(root.as_ptr(), volume.as_mut_ptr(), volume.len() as u32) != 0
    };
    if known {
        unsafe { GetDiskFreeSpaceExW(root.as_ptr(), std::ptr::null_mut(), &mut total, std::ptr::null_mut()) };
    }
    // "\\?\Volume{GUID}\" -> "{GUID}"
    let name = String::from_utf16_lossy(&volume);
    let guid = name.find('{').and_then(|a| name.find('}').map(|b| name[a..=b].to_string()));
    let settings = guid.and_then(|g| {
        RegKey::predef(HKEY_CURRENT_USER).open_subkey(format!("Software\\Microsoft\\Windows\\CurrentVersion\\Explorer\\BitBucket\\Volume\\{g}")).ok()
    });
    let turned_off = settings.as_ref().and_then(|k| k.get_value::<u32, _>("NukeOnDelete").ok()).map(|v| v != 0).unwrap_or(false);
    let chosen = settings.as_ref().and_then(|k| k.get_value::<u32, _>("MaxCapacity").ok()).map(|mb| mb as u64 * 1024 * 1024);
    let capacity = chosen.or((total > 0).then(|| default_bin_capacity(total)));
    BinPolicy { deletes_immediately: forced_off || turned_off, capacity }
}

#[cfg(not(windows))]
pub fn bin_policy(_path: &Path) -> BinPolicy {
    BinPolicy { deletes_immediately: false, capacity: None }
}

/// The system Recycle Bin (Windows), or the freedesktop Trash when developing on Linux.
pub struct RecycleBin;

#[cfg(any(windows, all(unix, not(target_os = "macos"))))]
mod platform {
    use super::*;

    fn matches(item: &trash::TrashItem, receipt: &TrashReceipt) -> bool {
        // Compared in long form: the receipt may hold a short name (RUNNER~1) while the bin
        // always records the full one.
        let original = item.original_parent.join(&item.name);
        crate::fs::comparison_key(&crate::fs::long_path(&original)) == crate::fs::comparison_key(&crate::fs::long_path(&receipt.original_path))
            && (item.time_deleted - receipt.trashed_at as i64).abs() <= 120
    }

    pub fn find(receipt: &TrashReceipt) -> Result<Option<trash::TrashItem>, String> {
        let items = trash::os_limited::list().map_err(|e| e.to_string())?;
        // A receipt that knows its Recycle Bin id is matched by that id only: if the item is gone,
        // a newer item from the same place must never be put back in its name.
        if let Some(id) = &receipt.trash_id {
            return Ok(items.into_iter().find(|i| i.id.to_string_lossy() == *id));
        }
        Ok(items.into_iter().filter(|i| matches(i, receipt)).max_by_key(|i| i.time_deleted))
    }

    /// One listing of the Recycle Bin for a whole run's receipts.
    pub fn resolve_ids(receipts: &mut [TrashReceipt]) {
        let Ok(items) = trash::os_limited::list() else { return };
        for receipt in receipts.iter_mut().filter(|r| r.trash_id.is_none()) {
            receipt.trash_id = items.iter().filter(|i| matches(i, receipt)).max_by_key(|i| i.time_deleted).map(|i| i.id.to_string_lossy().to_string());
        }
    }

    pub fn restore(receipt: &TrashReceipt) -> Result<(), String> {
        let item = find(receipt)?.ok_or("It's no longer in the Recycle Bin.")?;
        trash::os_limited::restore_all([item]).map_err(|e| match e {
            trash::Error::RestoreCollision { .. } => "Something else is already at its original place.".to_string(),
            other => other.to_string(),
        })
    }
}

impl TrashService for RecycleBin {
    fn trash(&self, path: &Path, bytes: u64) -> Result<TrashReceipt, String> {
        // Never hand Windows something it would delete for good instead of recycling.
        if let Some(reason) = permanent_delete_risk(bin_policy(path), bytes) {
            return Err(reason);
        }
        let trashed_at = crate::fs::now_secs();
        trash::delete(path).map_err(|e| e.to_string())?;
        // The id is looked up once for the whole run (resolve_ids), not per item.
        Ok(TrashReceipt { original_path: path.to_path_buf(), bytes, trashed_at, trash_id: None })
    }

    fn resolve_ids(&self, receipts: &mut [TrashReceipt]) {
        #[cfg(any(windows, all(unix, not(target_os = "macos"))))]
        platform::resolve_ids(receipts);
        #[cfg(not(any(windows, all(unix, not(target_os = "macos")))))]
        let _ = receipts;
    }

    fn restore(&self, receipt: &TrashReceipt) -> Result<(), String> {
        if receipt.original_path.exists() {
            return Err("Something else is already at its original place.".into());
        }
        #[cfg(any(windows, all(unix, not(target_os = "macos"))))]
        return platform::restore(receipt);
        #[cfg(not(any(windows, all(unix, not(target_os = "macos")))))]
        return Err("Restore it from the Trash yourself.".into());
    }

    fn still_in_trash(&self, receipt: &TrashReceipt) -> Option<bool> {
        #[cfg(any(windows, all(unix, not(target_os = "macos"))))]
        return platform::find(receipt).ok().map(|i| i.is_some());
        #[cfg(not(any(windows, all(unix, not(target_os = "macos")))))]
        return None;
    }
}

/// A folder standing in for the Recycle Bin, for tests.
pub struct FolderTrash {
    pub folder: PathBuf,
}

impl TrashService for FolderTrash {
    fn trash(&self, path: &Path, bytes: u64) -> Result<TrashReceipt, String> {
        std::fs::create_dir_all(&self.folder).map_err(|e| e.to_string())?;
        let id = format!("{}-{}", crate::fs::now_secs(), path.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default());
        let dest = self.folder.join(&id);
        std::fs::rename(path, &dest).map_err(|e| e.to_string())?;
        Ok(TrashReceipt { original_path: path.to_path_buf(), bytes, trashed_at: crate::fs::now_secs(), trash_id: Some(id) })
    }

    fn restore(&self, receipt: &TrashReceipt) -> Result<(), String> {
        if receipt.original_path.exists() {
            return Err("Something else is already at its original place.".into());
        }
        let id = receipt.trash_id.as_ref().ok_or("No Recycle Bin id.")?;
        std::fs::rename(self.folder.join(id), &receipt.original_path).map_err(|e| e.to_string())
    }

    fn still_in_trash(&self, receipt: &TrashReceipt) -> Option<bool> {
        receipt.trash_id.as_ref().map(|id| self.folder.join(id).exists())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refuses_what_windows_would_delete_for_good() {
        let off = BinPolicy { deletes_immediately: true, capacity: Some(u64::MAX) };
        assert!(permanent_delete_risk(off, 1).unwrap().contains("turned off"));
        let small = BinPolicy { deletes_immediately: false, capacity: Some(1_000) };
        assert!(permanent_delete_risk(small, 1_001).unwrap().contains("bigger"));
        assert!(permanent_delete_risk(small, 1_000).is_none());
        assert!(permanent_delete_risk(BinPolicy { deletes_immediately: false, capacity: None }, u64::MAX).is_none());
        let gb = 1024 * 1024 * 1024u64;
        assert_eq!(default_bin_capacity(40 * gb), 4 * gb);
        assert_eq!(default_bin_capacity(240 * gb), 14 * gb);
    }

    /// The real Recycle Bin on a real Windows machine (CI): move, find, put back.
    #[cfg(windows)]
    #[test]
    fn real_recycle_bin_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let unique = format!("macmint-test-{}-{}", std::process::id(), crate::fs::now_secs());
        let file = dir.path().join(format!("{unique}.txt"));
        let folder = dir.path().join(format!("{unique}-folder"));
        std::fs::write(&file, b"keep me").unwrap();
        std::fs::create_dir_all(folder.join("inner")).unwrap();
        std::fs::write(folder.join("inner/data.bin"), vec![3u8; 4096]).unwrap();

        let policy = bin_policy(&file);
        assert!(!policy.deletes_immediately, "the test machine recycles");
        assert!(policy.capacity.map(|c| c > 1_000_000).unwrap_or(true));

        let bin = RecycleBin;
        let mut receipts = vec![bin.trash(&file, 7).unwrap(), bin.trash(&folder, 4096).unwrap()];
        assert!(!file.exists() && !folder.exists());
        bin.resolve_ids(&mut receipts);
        assert!(receipts.iter().all(|r| r.trash_id.is_some()), "both were found in the Recycle Bin: {receipts:?}");
        assert_eq!(bin.still_in_trash(&receipts[0]), Some(true));

        // A receipt whose id is gone never falls back to "something from the same place".
        let stale = TrashReceipt { trash_id: Some("not-a-real-id".into()), ..receipts[0].clone() };
        assert_eq!(bin.still_in_trash(&stale), Some(false));
        assert!(bin.restore(&stale).is_err());

        // Something new at the original place blocks the restore instead of overwriting it.
        std::fs::write(&file, b"newer").unwrap();
        assert!(bin.restore(&receipts[0]).is_err());
        std::fs::remove_file(&file).unwrap();

        bin.restore(&receipts[0]).unwrap();
        bin.restore(&receipts[1]).unwrap();
        assert_eq!(std::fs::read(&file).unwrap(), b"keep me");
        assert_eq!(std::fs::read(folder.join("inner/data.bin")).unwrap().len(), 4096);
        assert_eq!(bin.still_in_trash(&receipts[0]), Some(false));
    }
}
