//! External drives: which ones are connected, and whether one is still the drive it was.
//!
//! Listing them only asks the kernel about its mounts. Nothing on a drive is read until it's
//! scanned, because that is what makes macOS ask whether Storage may use removable volumes.

use crate::sys::{self, Disk};
use serde::Serialize;
use std::ffi::CStr;
use std::os::unix::ffi::OsStrExt;
use std::path::{Component, Path, PathBuf};

/// A mounted drive.
#[derive(Clone, Debug, Default, Serialize)]
pub struct Volume {
    /// The file system's UUID, so that another drive with the same name isn't taken for this one.
    pub id: String,
    pub name: String,
    pub path: PathBuf,
    /// `apfs`, `hfs`, `exfat`, …
    pub fs: String,
    pub disk: Disk,
    #[serde(skip)]
    pub dev: u64,
}

impl Volume {
    /// Whether this same drive is still mounted at the same place.
    pub fn connected(&self) -> bool {
        at(&self.path).is_some_and(|now| now.id == self.id && now.dev == self.dev)
    }

    /// The user's Trash on it. Every volume has its own, with a folder for each user.
    pub fn trash(&self) -> PathBuf {
        self.path.join(".Trashes").join(sys::uid().to_string())
    }

    /// Whether Time Machine backs up to it. Its snapshots are full of `node_modules` and caches,
    /// and taking anything out of one breaks the backup. Reads the drive.
    pub fn is_backup(&self) -> bool {
        ["backup_manifest.plist", "Backups.backupdb"]
            .iter()
            .any(|marker| std::fs::symlink_metadata(self.path.join(marker)).is_ok())
    }
}

/// The drives that can be scanned: local, writable, shown in Finder, and not the one `home` is on.
/// Network shares are left out (a walk over the network takes hours, and what is on one is rarely
/// one person's to clear), and so are read-only disk images and NTFS drives, where nothing can be
/// cleared.
pub fn list(home: &Path) -> Vec<Volume> {
    let home_dev = device(home);
    let mut found: Vec<Volume> = mounts()
        .iter()
        .filter(|s| {
            let flags = s.f_flags as i32;
            flags & libc::MNT_LOCAL != 0
                && flags & (libc::MNT_RDONLY | libc::MNT_DONTBROWSE) == 0
                && is_drive_path(&mount_path(s))
                && device(&mount_path(s)) != home_dev
        })
        .map(volume)
        .collect();
    found.sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()).then_with(|| a.path.cmp(&b.path)));
    found
}

/// The volume mounted at exactly `path`.
pub fn at(path: &Path) -> Option<Volume> {
    let s = sys::statfs(path)?;
    (mount_path(&s) == path).then(|| volume(&s))
}

/// The drive a path is on, if it isn't connected: `/Volumes/<name>` with nothing mounted there.
/// What is on it hasn't been deleted, it just can't be seen.
pub fn absent(path: &Path) -> Option<String> {
    let mut parts = path.strip_prefix("/Volumes").ok()?.components();
    let Some(Component::Normal(name)) = parts.next() else { return None };
    // The startup disk is there too, as a link to `/`.
    let root = Path::new("/Volumes").join(name);
    let there = std::fs::canonicalize(&root).is_ok_and(|p| p == Path::new("/") || at(&p).is_some());
    (!there).then(|| name.to_string_lossy().into_owned())
}

fn is_drive_path(path: &Path) -> bool {
    path.parent() == Some(Path::new("/Volumes"))
}

fn volume(s: &libc::statfs) -> Volume {
    let path = mount_path(s);
    let source = text(&s.f_mntfromname);
    let (total, free) = sys::blocks(s);
    Volume {
        // Some FAT volumes have no UUID; the device they came from is the next best thing.
        id: uuid(&path).unwrap_or_else(|| source.clone()),
        name: path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or(source),
        fs: text(&s.f_fstypename),
        // As the kernel last knew it: asking the drive would keep one that has gone to sleep awake.
        disk: Disk { total, free, held: 0 },
        dev: device(&path).unwrap_or_default(),
        path,
    }
}

fn device(path: &Path) -> Option<u64> {
    use std::os::unix::fs::MetadataExt;
    std::fs::metadata(path).ok().map(|m| m.dev())
}

fn mount_path(s: &libc::statfs) -> PathBuf {
    // SAFETY: the kernel fills the array with a NUL-terminated path.
    let path = unsafe { CStr::from_ptr(s.f_mntonname.as_ptr()) };
    PathBuf::from(std::ffi::OsStr::from_bytes(path.to_bytes()))
}

fn text(chars: &[libc::c_char]) -> String {
    let bytes: Vec<u8> = chars.iter().take_while(|c| **c != 0).map(|c| *c as u8).collect();
    String::from_utf8_lossy(&bytes).into_owned()
}

/// What is mounted, without waiting on a drive or server that doesn't answer.
fn mounts() -> Vec<libc::statfs> {
    // SAFETY: with no buffer it only returns how many file systems are mounted.
    let count = unsafe { libc::getfsstat(std::ptr::null_mut(), 0, libc::MNT_NOWAIT) }.max(0) as usize;
    // SAFETY: statfs is plain data, for which all zeroes is a valid value.
    let mut list = vec![unsafe { std::mem::zeroed::<libc::statfs>() }; count + 8];
    let size = size_of_val(list.as_slice()) as libc::c_int;
    // SAFETY: the buffer is `size` bytes long.
    let count = unsafe { libc::getfsstat(list.as_mut_ptr(), size, libc::MNT_NOWAIT) }.max(0) as usize;
    list.truncate(count);
    list
}

/// The UUID of the volume mounted at `path`.
fn uuid(path: &Path) -> Option<String> {
    let path = std::ffi::CString::new(path.as_os_str().as_bytes()).ok()?;
    // SAFETY: attrlist is plain data; the unused fields must be zero.
    let mut want: libc::attrlist = unsafe { std::mem::zeroed() };
    want.bitmapcount = libc::ATTR_BIT_MAP_COUNT;
    want.volattr = libc::ATTR_VOL_INFO | libc::ATTR_VOL_UUID;
    // The answer is its own length and then the sixteen bytes.
    let mut buf = [0u8; 20];
    // SAFETY: the path is NUL-terminated and both buffers are as long as stated.
    let result =
        unsafe { libc::getattrlist(path.as_ptr(), (&raw mut want).cast(), buf.as_mut_ptr().cast(), buf.len(), 0) };
    let length = u32::from_ne_bytes(buf[..4].try_into().ok()?) as usize;
    let id = &buf[4..];
    (result == 0 && length == buf.len() && id.iter().any(|b| *b != 0))
        .then(|| id.iter().map(|b| format!("{b:02X}")).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_startup_disk_is_not_an_external_drive() {
        let home = sys::home();
        assert!(list(&home).iter().all(|v| Some(v.dev) != device(&home) && is_drive_path(&v.path)));

        let root = at(Path::new("/")).expect("something is mounted at /");
        assert!(root.connected() && root.disk.total > 0);
        assert!(at(Path::new("/usr")).is_none(), "a folder on a volume isn't the volume");
        assert!(!Volume { id: "another".into(), ..root.clone() }.connected(), "same place, different drive");
    }

    #[test]
    fn a_path_on_a_drive_that_is_not_connected() {
        assert_eq!(absent(Path::new("/Volumes/No Such Drive/app/.git")).as_deref(), Some("No Such Drive"));
        assert_eq!(absent(Path::new("/Users/someone/app")), None);
        assert_eq!(absent(Path::new("/Volumes")), None);
        for entry in std::fs::read_dir("/Volumes").unwrap().flatten() {
            if std::fs::canonicalize(entry.path()).is_ok_and(|p| p == Path::new("/")) {
                assert_eq!(absent(&entry.path().join("Users")), None, "the startup disk is always there");
            }
        }
    }
}
