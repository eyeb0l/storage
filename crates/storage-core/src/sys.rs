//! Small macOS helpers: disk capacity, running commands with a time limit.

use serde::Serialize;
use std::collections::BTreeMap;
use std::ffi::{CString, OsString};
use std::io::Read;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{LazyLock, Mutex};
use std::thread;
use std::time::{Duration, Instant};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
pub struct Disk {
    pub total: u64,
    /// Blocks nothing occupies right now (what `df` calls available).
    pub free: u64,
    /// Space something still occupies that macOS gives up by itself when it's needed: Time Machine's
    /// local snapshots of files that have since been deleted, mostly. Finder counts it as available,
    /// so what is really in use is `total - free - held`. See [`Pinned`] for where Finder is behind.
    pub held: u64,
}

impl Disk {
    pub fn used(&self) -> u64 {
        self.total.saturating_sub(self.free).saturating_sub(self.held)
    }
}

/// What cleanups in this session deleted that macOS hasn't noticed yet, by device.
static PINNED: Mutex<BTreeMap<u64, Pinned>> = Mutex::new(BTreeMap::new());

/// Capacity of the volume holding `path`.
pub fn disk(path: &Path) -> Disk {
    let disk = capacity(path);
    let Ok(dev) = std::fs::metadata(path).map(|m| m.dev()) else { return disk };
    let mut pinned = PINNED.lock().unwrap();
    let Some(p) = pinned.get_mut(&dev) else { return disk };
    if p.update(&disk, &local_snapshots(path)) {
        return p.applied(disk);
    }
    pinned.remove(&dev);
    disk
}

/// The system's own figures.
fn capacity(path: &Path) -> Disk {
    let Some(s) = statfs(path) else { return Disk::default() };
    let (total, free) = blocks(&s);
    // Volumes macOS keeps no such figure for (exFAT, most external drives) answer 0.
    let held = available(path).unwrap_or(0).min(total).saturating_sub(free);
    Disk { total, free, held }
}

/// A volume just before things are deleted there. macOS may notice them while that is still going on,
/// which only a reading from before it can tell.
pub struct Baseline {
    /// The system's own figures.
    disk: Disk,
    /// What still stands in for an earlier cleanup.
    earlier: Option<Pinned>,
    pub snapshots: Vec<String>,
}

pub fn baseline(path: &Path) -> Baseline {
    let dev = std::fs::metadata(path).map(|m| m.dev()).ok();
    let earlier = dev.and_then(|dev| PINNED.lock().unwrap().get(&dev).cloned());
    Baseline { disk: capacity(path), earlier, snapshots: local_snapshots(path) }
}

/// [`disk`] just after things were deleted there, `pinned` bytes of which are still in snapshots.
pub fn disk_after(path: &Path, pinned: u64, before: &Baseline) -> Disk {
    settle(path);
    if let Ok(dev) = std::fs::metadata(path).map(|m| m.dev()) {
        let mut all = PINNED.lock().unwrap();
        all.remove(&dev);
        all.extend(Pinned::new(pinned, before).map(|p| (dev, p)));
    }
    disk(path)
}

/// Waits for the free space of the volume holding `path` to be the figure after a deletion. APFS gives
/// blocks back a moment after the call that removed them; read at once, it's the one from before.
fn settle(path: &Path) {
    unsafe extern "C" {
        fn sync_volume_np(path: *const libc::c_char, flags: libc::c_int) -> libc::c_int;
    }
    const SYNC_VOLUME_WAIT: libc::c_int = 2;
    if let Ok(c) = CString::new(path.as_os_str().as_bytes()) {
        // SAFETY: `c` is a valid NUL-terminated path.
        unsafe { sync_volume_np(c.as_ptr(), SYNC_VOLUME_WAIT) };
    }
    // Big trees are still being given back after that. Something else may be writing meanwhile, so
    // this waits for the rise to stop, not for a figure that stands still.
    let free = || statfs(path).map_or(0, |s| blocks(&s).1);
    let (mut last, until) = (free(), Instant::now() + Duration::from_secs(2));
    while Instant::now() < until {
        thread::sleep(Duration::from_millis(60));
        let now = free();
        if now <= last {
            break;
        }
        last = now;
    }
}

/// What was deleted but still occupies its blocks because local snapshots hold it.
///
/// macOS counts that as available, but only once it next asks Time Machine how much its snapshots
/// hold, which it does at irregular intervals (twenty minutes, when this was measured). Most caches
/// are older than the last hourly snapshot, so until then clearing them moves no figure at all: not
/// `df`'s, nor Finder's. This stands in for the difference
/// and hands over to macOS's own figure as that catches up.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Pinned {
    bytes: u64,
    /// [`Disk::held`] before they were deleted, and the most of `bytes` it has been seen to take in.
    held: u64,
    counted: u64,
    /// The last snapshot taken before that. Once it's gone, the blocks are free.
    snapshot: String,
}

impl Pinned {
    /// `bytes` have been deleted since `before`. Of what stood in for an earlier cleanup, only what
    /// was still uncounted then is carried on.
    fn new(bytes: u64, before: &Baseline) -> Option<Pinned> {
        let Baseline { disk, earlier, snapshots } = before;
        let earlier = earlier.clone().and_then(|mut e| e.update(disk, snapshots).then_some(e));
        let left = earlier.as_ref().map_or(0, Pinned::uncounted);
        // One end for the two of them: that of whichever is more.
        let snapshot = match &earlier {
            Some(earlier) if left >= bytes => &earlier.snapshot,
            _ => snapshots.last()?,
        };
        let bytes = bytes + left;
        (bytes > 0).then(|| Pinned { bytes, held: disk.held, counted: 0, snapshot: snapshot.clone() })
    }

    fn uncounted(&self) -> u64 {
        self.bytes - self.counted
    }

    /// Whether any of it still needs standing in for, given a fresh reading of the volume.
    pub fn update(&mut self, disk: &Disk, snapshots: &[String]) -> bool {
        // Only ever up: the figure falling again is other snapshots expiring, not this coming back.
        self.counted = self.counted.max(disk.held.saturating_sub(self.held)).min(self.bytes);
        self.uncounted() > 0 && snapshots.contains(&self.snapshot)
    }

    /// The reading with what macOS hasn't counted yet added to it.
    pub fn applied(&self, disk: Disk) -> Disk {
        Disk { held: disk.held + self.uncounted().min(disk.used()), ..disk }
    }
}

/// Total and free bytes.
pub(crate) fn blocks(s: &libc::statfs) -> (u64, u64) {
    (s.f_blocks * s.f_bsize as u64, s.f_bavail * s.f_bsize as u64)
}

pub(crate) fn statfs(path: &Path) -> Option<libc::statfs> {
    let c = CString::new(path.as_os_str().as_bytes()).ok()?;
    // SAFETY: statfs is plain data, `c` is a valid NUL-terminated path and `s` a properly sized
    // out-parameter.
    unsafe {
        let mut s: libc::statfs = std::mem::zeroed();
        (libc::statfs(c.as_ptr(), &mut s) == 0).then_some(s)
    }
}

/// What Finder shows as available on the volume holding `path`: free blocks plus what macOS would
/// purge to make room for something the user asked for.
fn available(path: &Path) -> Option<u64> {
    use std::ffi::c_void;
    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        static kCFURLVolumeAvailableCapacityForImportantUsageKey: *const c_void;
        fn CFURLCreateFromFileSystemRepresentation(
            allocator: *const c_void,
            path: *const u8,
            len: isize,
            is_dir: u8,
        ) -> *const c_void;
        fn CFURLCopyResourcePropertyForKey(
            url: *const c_void,
            key: *const c_void,
            value: *mut *const c_void,
            error: *mut *const c_void,
        ) -> u8;
        fn CFNumberGetValue(number: *const c_void, kind: isize, value: *mut c_void) -> u8;
        fn CFRelease(object: *const c_void);
    }
    const SINT64: isize = 4; // kCFNumberSInt64Type
    let bytes = path.as_os_str().as_bytes();
    // SAFETY: the URL is made from `bytes` with its own length, the key's value is a CFNumber, and
    // both objects follow the Create/Copy rule, so they are released here exactly once.
    unsafe {
        let url = CFURLCreateFromFileSystemRepresentation(std::ptr::null(), bytes.as_ptr(), bytes.len() as isize, 1);
        if url.is_null() {
            return None;
        }
        let mut number = std::ptr::null();
        let key = kCFURLVolumeAvailableCapacityForImportantUsageKey;
        let ok = CFURLCopyResourcePropertyForKey(url, key, &mut number, std::ptr::null_mut());
        let mut value = 0i64;
        let got = ok != 0 && !number.is_null() && CFNumberGetValue(number, SINT64, (&raw mut value).cast()) != 0;
        if !number.is_null() {
            CFRelease(number);
        }
        CFRelease(url);
        got.then(|| u64::try_from(value).ok()).flatten()
    }
}

/// The local snapshots of the volume holding `path`, oldest first. Time Machine takes one an hour and
/// keeps each for a day, and until then every file in it that is deleted still occupies its blocks.
pub fn local_snapshots(path: &Path) -> Vec<String> {
    let mut cmd = Command::new("/usr/bin/tmutil");
    cmd.arg("listlocalsnapshots").arg(path);
    let out = run(cmd, Some(Duration::from_secs(5))).filter(|o| o.ok);
    let mut names: Vec<String> = out
        .map(|o| o.stdout.lines().filter(|l| l.starts_with("com.apple.")).map(ToOwned::to_owned).collect())
        .unwrap_or_default();
    names.sort_unstable(); // the date is in the name
    names
}

pub fn home() -> PathBuf {
    std::env::var_os("HOME").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("/"))
}

pub fn computer_name() -> String {
    let mut cmd = Command::new("scutil");
    cmd.args(["--get", "ComputerName"]);
    run(cmd, Some(Duration::from_secs(5))).map(|o| o.stdout.trim().to_owned()).unwrap_or_default()
}

/// Apps launched from Finder get a minimal PATH; add the usual tool locations so `git`,
/// `docker`, `ollama` and `xcrun` resolve the same way they do in a terminal.
static PATH_ENV: LazyLock<OsString> = LazyLock::new(|| {
    let mut dirs: Vec<PathBuf> =
        std::env::var_os("PATH").map(|p| std::env::split_paths(&p).collect()).unwrap_or_default();
    let home = home();
    for extra in ["/opt/homebrew/bin", "/usr/local/bin", "/usr/bin", "/bin", "/usr/sbin", "/sbin"] {
        dirs.push(PathBuf::from(extra));
    }
    dirs.push(home.join(".orbstack/bin"));
    dirs.push(PathBuf::from("/Applications/Docker.app/Contents/Resources/bin"));
    let mut seen = std::collections::HashSet::new();
    dirs.retain(|d| seen.insert(d.clone()));
    std::env::join_paths(dirs).unwrap_or_default()
});

pub struct Output {
    pub ok: bool,
    pub stdout: String,
    pub stderr: String,
}

/// Runs `cmd` to completion, killing it and anything it started after `timeout`. Returns `None`
/// if it couldn't start or timed out. The limit covers reading its output too: a helper it left
/// behind holding the pipe open can't keep the caller waiting.
pub fn run(cmd: Command, timeout: Option<Duration>) -> Option<Output> {
    run_inner(cmd, timeout, None, None)
}

/// Read-only collectors can also stop on cancellation or oversized output. Both output streams
/// are bounded; a partial response is always failure, never a valid empty inventory.
pub fn run_controlled(
    cmd: Command,
    timeout: Duration,
    cancel: &std::sync::atomic::AtomicBool,
    limit: usize,
) -> Option<Output> {
    run_inner(cmd, Some(timeout), Some(cancel), Some(limit))
}

fn run_inner(
    mut cmd: Command,
    timeout: Option<Duration>,
    cancel: Option<&std::sync::atomic::AtomicBool>,
    limit: Option<usize>,
) -> Option<Output> {
    use std::os::unix::process::CommandExt;
    use std::sync::mpsc;
    if cancel.is_some_and(|c| c.load(std::sync::atomic::Ordering::Acquire)) {
        return None;
    }
    // Its own process group, so a timeout can take the helpers it spawned down with it.
    cmd.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).env("PATH", &*PATH_ENV).process_group(0);
    let mut child = cmd.spawn().ok()?;
    let group = -(child.id() as libc::pid_t);
    let (tx, rx) = mpsc::channel();
    let overflow = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let streams: [(bool, Box<dyn Read + Send>); 2] =
        [(true, Box::new(child.stdout.take()?)), (false, Box::new(child.stderr.take()?))];
    for (is_stdout, mut stream) in streams {
        let tx = tx.clone();
        let overflow = overflow.clone();
        thread::spawn(move || {
            let mut buf = Vec::new();
            let read = if let Some(limit) = limit {
                stream.take(limit as u64 + 1).read_to_end(&mut buf)
            } else {
                stream.read_to_end(&mut buf)
            };
            if limit.is_some_and(|n| buf.len() > n || read.is_err()) {
                overflow.store(true, std::sync::atomic::Ordering::Release);
            }
            let _ = tx.send((is_stdout, buf));
        });
    }
    let deadline = timeout.map(|t| Instant::now() + t);
    // SAFETY (both uses): the child leads its own group, so this signals only it and its descendants.
    let kill_group = || unsafe { libc::kill(group, libc::SIGKILL) };
    let stopped = || {
        overflow.load(std::sync::atomic::Ordering::Acquire)
            || cancel.is_some_and(|c| c.load(std::sync::atomic::Ordering::Acquire))
    };
    let status = loop {
        if stopped() {
            kill_group();
            let _ = child.kill();
            let _ = child.wait();
            return None;
        }
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if deadline.is_some_and(|d| Instant::now() >= d) => {
                kill_group();
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
            Ok(None) => thread::sleep(Duration::from_millis(10)),
            Err(_) => return None,
        }
    };
    // The command is done; its output normally is too. If something it started still holds a
    // pipe, wait no longer than the limit (or a moment, without one), then end it.
    let until = deadline.unwrap_or_else(|| Instant::now() + Duration::from_secs(2));
    let (mut stdout, mut stderr, mut got) = (Vec::new(), Vec::new(), 0);
    let mut killed = false;
    while got < 2 {
        if stopped() {
            kill_group();
            return None;
        }
        let mut wait =
            if killed { Duration::from_millis(500) } else { until.saturating_duration_since(Instant::now()) };
        if cancel.is_some() {
            wait = wait.min(Duration::from_millis(10));
        }
        match rx.recv_timeout(wait) {
            Ok((true, buf)) => (stdout, got) = (buf, got + 1),
            Ok((false, buf)) => (stderr, got) = (buf, got + 1),
            Err(mpsc::RecvTimeoutError::Timeout) if cancel.is_some() && Instant::now() < until => continue,
            Err(_) if !killed => {
                kill_group();
                killed = true;
            }
            Err(_) => break,
        }
    }
    // Output that never arrived is not empty output: to git's callers "" means "nothing changed".
    if got < 2 || stopped() {
        return None;
    }
    Some(Output {
        ok: status.success(),
        stdout: String::from_utf8_lossy(&stdout).into_owned(),
        stderr: String::from_utf8_lossy(&stderr).into_owned(),
    })
}

/// Bundle identifiers and names of the apps that are running, lowercased. Empty if the system
/// won't say, which only means no cache is flagged as belonging to a running app.
pub fn running_apps() -> std::collections::HashSet<String> {
    let mut cmd = Command::new("/usr/bin/lsappinfo");
    cmd.arg("list");
    run(cmd, Some(Duration::from_secs(5))).map(|o| parse_running(&o.stdout)).unwrap_or_default()
}

/// `lsappinfo list` prints a block per app: ` 3) "Slack" ASN:…` followed by `bundleID="com.…"`.
fn parse_running(list: &str) -> std::collections::HashSet<String> {
    let mut apps = std::collections::HashSet::new();
    for line in list.lines() {
        let line = line.trim_start();
        let quoted = if let Some(rest) = line.strip_prefix("bundleID=\"") {
            rest.split('"').next()
        } else if line.starts_with(|c: char| c.is_ascii_digit()) {
            line.split('"').nth(1)
        } else {
            None
        };
        if let Some(name) = quoted.filter(|n| !n.is_empty()) {
            apps.insert(name.to_lowercase());
        }
    }
    apps
}

/// Working directories of the user's running processes: a shell, editor or agent sitting in a
/// folder is the best sign that the folder is in use. The commands this process started itself
/// are left out: the `git` a scan runs inside a worktree isn't someone working in it.
pub fn process_cwds() -> Option<Vec<PathBuf>> {
    let mut cmd = Command::new("/usr/sbin/lsof");
    cmd.args(["-a", "-d", "cwd", "-FpgRn", "-u"]).arg(uid().to_string());
    // lsof exits 1 when it couldn't read some processes but lists the rest; no output at all is
    // the failure, and that is `None`: not being able to ask isn't "nothing is running".
    let out = run(cmd, Some(Duration::from_secs(8)))?;
    parse_cwds(&out.stdout, std::process::id())
}

/// `lsof -FpgRn` prints a block per process: `p<pid>`, `g<group>`, `R<parent>`, then `n<folder>`.
/// A child of `me` and everything in a group led by one (`run` gives each command its own group,
/// which its helpers stay in) is this process's own doing. `None` if nothing was listed at all.
fn parse_cwds(list: &str, me: u32) -> Option<Vec<PathBuf>> {
    let mut procs: Vec<(u32, u32, u32, PathBuf)> = Vec::new();
    let (mut pid, mut group, mut parent) = (0, 0, 0);
    for line in list.lines() {
        let (field, value) = line.split_at(line.len().min(1));
        let number = || value.parse().unwrap_or(0);
        match field {
            "p" => (pid, group, parent) = (number(), 0, 0),
            "g" => group = number(),
            "R" => parent = number(),
            "n" if value.len() > 1 => procs.push((pid, group, parent, PathBuf::from(value))),
            _ => {}
        }
    }
    if procs.is_empty() {
        return None;
    }
    let ours: std::collections::HashSet<u32> = procs.iter().filter(|p| p.2 == me).map(|p| p.0).collect();
    Some(procs.into_iter().filter(|p| !ours.contains(&p.0) && !ours.contains(&p.1)).map(|p| p.3).collect())
}

/// A running program: its name, and the paths it was started with.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Program {
    pub name: String,
    /// The executable, then the arguments.
    pub args: Vec<String>,
}

impl Program {
    /// Whether it was started from, or pointed at, the folder `dir` or something in it.
    fn uses(&self, dir: &str) -> bool {
        self.args.iter().any(|arg| {
            arg.match_indices(dir).any(|(at, _)| matches!(arg.as_bytes().get(at + dir.len()), None | Some(b'/')))
        })
    }
}

/// The name of a program in `programs` that was started from `dir`, or given it to work in.
/// Clearing that folder pulls the ground from under it, and it writes most of it straight back.
pub fn running_from<'a>(programs: &'a [Program], dir: &Path) -> Option<&'a str> {
    let dir = dir.to_str()?;
    programs.iter().find(|p| p.uses(dir)).map(|p| p.name.as_str())
}

/// The user's running programs. Like [`process_cwds`], leaves out the commands this process started.
/// Asked of the kernel directly, so it's cheap enough to ask again for every item of a cleanup.
pub fn programs() -> Vec<Program> {
    // SAFETY: with no buffer it only returns how many processes there are.
    let count = unsafe { libc::proc_listallpids(std::ptr::null_mut(), 0) }.max(0) as usize;
    let mut pids = vec![0 as libc::pid_t; count + 64]; // room for ones started in between
    let size = (pids.len() * size_of::<libc::pid_t>()) as libc::c_int;
    // SAFETY: the buffer is `size` bytes long.
    let count = unsafe { libc::proc_listallpids(pids.as_mut_ptr().cast(), size) }.max(0) as usize;
    pids.truncate(count);
    let me = std::process::id();
    let infos: Vec<libc::proc_bsdinfo> = pids.into_iter().filter_map(bsd_info).filter(|i| i.pbi_uid == uid()).collect();
    let ours: std::collections::HashSet<u32> = infos.iter().filter(|i| i.pbi_ppid == me).map(|i| i.pbi_pid).collect();
    infos
        .iter()
        .filter(|i| !ours.contains(&i.pbi_pid) && !ours.contains(&i.pbi_pgid))
        .filter_map(|i| parse_args(&process_args(i.pbi_pid)?))
        .collect()
}

fn bsd_info(pid: libc::pid_t) -> Option<libc::proc_bsdinfo> {
    let size = size_of::<libc::proc_bsdinfo>() as libc::c_int;
    // SAFETY: proc_bsdinfo is plain data and the buffer is exactly its size.
    unsafe {
        let mut info: libc::proc_bsdinfo = std::mem::zeroed();
        let got = libc::proc_pidinfo(pid, libc::PROC_PIDTBSDINFO, 0, (&raw mut info).cast(), size);
        (got == size).then_some(info)
    }
}

/// The kernel's copy of a process's arguments. `None` for one that has exited or isn't the user's.
fn process_args(pid: u32) -> Option<Vec<u8>> {
    let mut name = [libc::CTL_KERN, libc::KERN_PROCARGS2, pid as libc::c_int];
    let mut len = 0usize;
    // SAFETY (both calls): `name` has three elements, and `len` is the size of the buffer passed.
    unsafe {
        if libc::sysctl(name.as_mut_ptr(), 3, std::ptr::null_mut(), &mut len, std::ptr::null_mut(), 0) != 0 {
            return None;
        }
        let mut buf = vec![0u8; len];
        if libc::sysctl(name.as_mut_ptr(), 3, buf.as_mut_ptr().cast(), &mut len, std::ptr::null_mut(), 0) != 0 {
            return None;
        }
        buf.truncate(len);
        Some(buf)
    }
}

/// `KERN_PROCARGS2` is the argument count, the executable's path, padding, the arguments, and then
/// the environment, which is never looked at.
fn parse_args(raw: &[u8]) -> Option<Program> {
    let count = u32::from_ne_bytes(raw.get(..4)?.try_into().ok()?) as usize;
    let rest = &raw[4..];
    let end = rest.iter().position(|b| *b == 0)?;
    let exe = String::from_utf8_lossy(&rest[..end]).into_owned();
    let start = end + rest[end..].iter().position(|b| *b != 0).unwrap_or(rest.len() - end);
    let args = rest[start..].split(|b| *b == 0).take(count).map(|a| String::from_utf8_lossy(a).into_owned());
    let name = exe.rsplit('/').next().unwrap_or(&exe).to_owned();
    Some(Program { name, args: std::iter::once(exe.clone()).chain(args).collect() })
}

/// Whether macOS lets this process read protected folders (Mail, Safari, the Trash, other apps'
/// data). Without Full Disk Access those read as empty.
pub fn full_disk_access() -> bool {
    // Folders macOS only opens to apps with Full Disk Access. A missing one says nothing either way.
    let denied = |e: &std::io::Error| e.kind() == std::io::ErrorKind::PermissionDenied;
    let home = home();
    ![home.join(".Trash"), home.join("Library/Safari"), home.join("Library/Mail")]
        .iter()
        .any(|probe| std::fs::read_dir(probe).is_err_and(|e| denied(&e)))
}

pub fn now() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0)
}

pub fn mtime(path: &Path) -> i64 {
    std::fs::symlink_metadata(path).map(|m| m.mtime()).unwrap_or(0)
}

pub fn uid() -> u32 {
    // SAFETY: getuid has no preconditions and can't fail.
    unsafe { libc::getuid() }
}

/// A per-user folder under /var/folders (`DARWIN_USER_TEMP_DIR` or `DARWIN_USER_CACHE_DIR`), canonical and
/// without a trailing slash.
pub fn darwin_dir(name: &str) -> Option<PathBuf> {
    let mut cmd = Command::new("getconf");
    cmd.arg(name);
    let out = run(cmd, Some(Duration::from_secs(5))).filter(|o| o.ok)?;
    std::fs::canonicalize(out.stdout.trim()).ok()
}

/// The Xcode that `xcode-select` points to (`/Applications/Xcode.app`), if it's a full Xcode and not
/// just the Command Line Tools. Uses `xcode-select`, which never shows the "install tools" dialog.
pub fn xcode_app() -> Option<PathBuf> {
    let dev = std::env::var_os("DEVELOPER_DIR").map(PathBuf::from).or_else(|| {
        let mut cmd = Command::new("/usr/bin/xcode-select");
        cmd.arg("-p");
        run(cmd, Some(Duration::from_secs(5))).filter(|o| o.ok).map(|o| PathBuf::from(o.stdout.trim()))
    })?;
    let app = dev.ancestors().find(|p| p.extension().is_some_and(|e| e == "app"))?;
    std::fs::canonicalize(app).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn controlled_commands_refuse_partial_output_on_either_stream() {
        use std::sync::atomic::AtomicBool;
        let cancel = AtomicBool::new(false);
        for script in ["printf '%0512d' 0", "printf '%0512d' 0 >&2"] {
            let mut cmd = Command::new("/bin/sh");
            cmd.args(["-c", script]);
            assert!(run_controlled(cmd, Duration::from_secs(2), &cancel, 128).is_none());
        }
        let mut cmd = Command::new("/bin/sh");
        cmd.args(["-c", "printf complete"]);
        let output = run_controlled(cmd, Duration::from_secs(2), &cancel, 128).unwrap();
        assert!(output.ok);
        assert_eq!(output.stdout, "complete");
    }

    #[test]
    fn cancelled_collector_never_starts_its_command() {
        use std::sync::atomic::AtomicBool;
        let marker = std::env::temp_dir().join(format!("storage-cancelled-command-{}", std::process::id()));
        let mut cmd = Command::new("/bin/sh");
        cmd.args(["-c", "printf started > \"$1\"", "test"]).arg(&marker);
        assert!(run_controlled(cmd, Duration::from_secs(1), &AtomicBool::new(true), 128).is_none());
        assert!(!marker.exists(), "an already cancelled operation must never spawn its command");
    }

    #[test]
    fn controlled_command_stops_after_the_child_actually_starts() {
        use std::sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        };
        let marker = std::env::temp_dir().join(format!("storage-active-command-{}", std::process::id()));
        let cancel = Arc::new(AtomicBool::new(false));
        let mut cmd = Command::new("/bin/sh");
        cmd.args(["-c", "printf started > \"$1\"; exec /bin/sleep 30", "test"]).arg(&marker);
        let worker_cancel = cancel.clone();
        let worker = thread::spawn(move || run_controlled(cmd, Duration::from_secs(5), &worker_cancel, 128));
        let deadline = Instant::now() + Duration::from_secs(3);
        while !marker.exists() && Instant::now() < deadline {
            thread::yield_now(); // synchronise with the actual child milestone; no settling sleep
        }
        let started = marker.exists();
        let stopped_at = Instant::now();
        cancel.store(true, Ordering::Release);
        assert!(worker.join().unwrap().is_none());
        assert!(started, "the child must have run before cancellation");
        assert!(stopped_at.elapsed() < Duration::from_secs(2), "cancellation must not wait for the command timeout");
        std::fs::remove_file(marker).unwrap();
    }

    #[test]
    fn a_time_limit_covers_reading_the_output() {
        // The shell exits at once, but the `sleep` it leaves behind keeps the output pipe open.
        let mut cmd = Command::new("/bin/sh");
        cmd.args(["-c", "sleep 5 & echo started"]);
        let started = Instant::now();
        let out = run(cmd, Some(Duration::from_millis(300))).expect("the command itself finished");
        assert!(started.elapsed() < Duration::from_secs(2), "took {:?}", started.elapsed());
        assert!(out.ok && out.stdout.contains("started"));

        let mut cmd = Command::new("/bin/sh");
        cmd.args(["-c", "sleep 5"]);
        let started = Instant::now();
        assert!(run(cmd, Some(Duration::from_millis(200))).is_none(), "a command that overruns is stopped");
        assert!(started.elapsed() < Duration::from_secs(2));

        // A helper that left the process group can't be stopped, and keeps the pipe. The output
        // never fully arrived, so there is no answer: an empty one would read as "nothing changed".
        // The shell waits for the helper to have left before it answers, however slow the machine.
        let left = std::env::temp_dir().join(format!("storage-left-{}", std::process::id()));
        let _ = std::fs::remove_file(&left);
        let script = "perl -MPOSIX -e 'POSIX::setsid(); open(F, \">\", $ARGV[0]); close(F); sleep 3' \"$0\" & \
                      while [ ! -e \"$0\" ]; do sleep 0.01; done; echo ' M dirty.txt'";
        let mut cmd = Command::new("/bin/sh");
        cmd.arg("-c").arg(script).arg(&left);
        let started = Instant::now();
        assert!(run(cmd, Some(Duration::from_millis(300))).is_none());
        assert!(started.elapsed() < Duration::from_secs(2));
        let _ = std::fs::remove_file(&left);
    }

    #[test]
    fn our_own_commands_are_not_someone_working_in_a_folder() {
        // 100 is this process. 200 is a `git` it started in a worktree, 201 a helper of that git;
        // 300 is the user's shell in another worktree, 301 an editor it started.
        let list = "p100\ng90\nR1\nfcwd\nn/\n\
                    p200\ng200\nR100\nfcwd\nn/w/ours\n\
                    p201\ng200\nR200\nfcwd\nn/w/ours/sub\n\
                    p300\ng300\nR1\nfcwd\nn/w/theirs\n\
                    p301\ng301\nR300\nfcwd\nn/w/theirs/src\n";
        let cwds = parse_cwds(list, 100).unwrap();
        assert_eq!(cwds, ["/w/theirs", "/w/theirs/src"].map(PathBuf::from));
        // Seen from 300, only the editor it started is its own.
        let cwds = parse_cwds(list, 300).unwrap();
        assert_eq!(cwds, ["/w/ours", "/w/ours/sub", "/w/theirs"].map(PathBuf::from));
        assert!(parse_cwds("", 100).is_none(), "no answer isn't \"nothing is running\"");

        // For real: a command of ours sitting in a folder isn't listed, a stranger's is.
        let dir = std::env::temp_dir().join(format!("storage-cwd-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("ours")).unwrap();
        std::fs::create_dir_all(dir.join("theirs")).unwrap();
        let dir = std::fs::canonicalize(&dir).unwrap();
        let mut ours = Command::new("sleep").arg("20").current_dir(dir.join("ours")).spawn().unwrap();
        // The shell exits at once, so the `sleep` it leaves behind is nobody's child.
        let theirs = Command::new("/bin/sh")
            .args(["-c", "sleep 20 >/dev/null 2>&1 & echo $!"])
            .current_dir(dir.join("theirs"))
            .output()
            .unwrap();
        let cwds = process_cwds();
        let _ = ours.kill();
        let _ = ours.wait();
        let _ = Command::new("kill").arg(String::from_utf8_lossy(&theirs.stdout).trim()).status();
        let cwds = cwds.expect("lsof answered");
        assert!(!cwds.iter().any(|c| c.starts_with(dir.join("ours"))), "{cwds:?}");
        assert!(cwds.iter().any(|c| c.starts_with(dir.join("theirs"))), "{cwds:?}");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn programs_are_matched_to_the_folder_they_run_from() {
        let mut raw = 3u32.to_ne_bytes().to_vec();
        raw.extend(b"/opt/bin/node\0\0\0\0node\0/h/.npm/_npx/ab/cli.js\0--dir=/h/work\0SECRET=/h/env\0");
        let node = parse_args(&raw).unwrap();
        assert_eq!(node.name, "node");
        assert_eq!(node.args, ["/opt/bin/node", "node", "/h/.npm/_npx/ab/cli.js", "--dir=/h/work"]);
        let list = [node];
        let by = |dir: &str| running_from(&list, Path::new(dir));
        assert_eq!(by("/h/.npm/_npx/ab"), Some("node"));
        assert_eq!(by("/h/work"), Some("node"), "the folder itself, at the end of an argument");
        assert_eq!(by("/h/.npm/_npx/a"), None, "only whole names");
        assert_eq!(by("/h/env"), None, "the environment isn't read");
        assert!(parse_args(&[]).is_none() && parse_args(&raw[..6]).is_none());

        // For real: this test's own process is listed, with the executable it runs from.
        let exe = std::env::current_exe().unwrap();
        assert!(running_from(&programs(), exe.parent().unwrap()).is_some());
    }

    #[test]
    fn capacity_adds_up() {
        let d = capacity(Path::new("/"));
        assert!(d.total > 0 && d.free + d.held <= d.total, "{d:?}");
        assert_eq!(d.used(), d.total - d.free - d.held);
        assert_eq!(disk(Path::new("/nonexistent/path")).total, 0);
    }

    #[test]
    fn what_snapshots_hold_is_counted_until_macos_counts_it() {
        let gb = 1_000_000_000;
        let read = |free: u64, held: u64| Disk { total: 500 * gb, free: free * gb, held: held * gb };
        let snaps = ["com.apple.a", "com.apple.b"].map(String::from);
        let new = |bytes: u64, disk: Disk, snapshots: &[String], earlier: Option<&Pinned>| {
            Pinned::new(bytes, &Baseline { disk, earlier: earlier.cloned(), snapshots: snapshots.to_vec() })
        };
        assert_eq!(new(4 * gb, read(10, 20), &[], None), None, "nothing holds it");
        assert_eq!(new(0, read(10, 20), &snaps, None), None);

        // Deleting 4 GB moved neither figure, but it is available.
        let mut p = new(4 * gb, read(10, 20), &snaps, None).unwrap();
        assert!(p.update(&read(10, 20), &snaps));
        assert_eq!(p.applied(read(10, 20)).held, 24 * gb);
        // Writing 2 GB more is still use.
        assert_eq!(p.applied(read(8, 20)).used(), read(10, 20).used() - 2 * gb);
        // macOS has noticed 3 GB of it. That stays noticed when another snapshot expires.
        assert!(p.update(&read(10, 23), &snaps));
        assert_eq!(p.applied(read(10, 23)).held, 24 * gb);
        assert!(p.update(&read(13, 20), &snaps));
        assert_eq!(p.applied(read(13, 20)).held, 21 * gb);
        // A second cleanup carries what's left of the first.
        let q = new(2 * gb, read(13, 20), &snaps, Some(&p)).unwrap();
        assert_eq!(q.applied(read(13, 20)).held, 23 * gb);
        let none = new(0, read(13, 20), &snaps, Some(&p)).unwrap();
        assert_eq!(none.applied(read(13, 20)), p.applied(read(13, 20)), "one that deleted nothing changes nothing");
        // What macOS noticed of the first before the second isn't carried over.
        let first = new(4 * gb, read(10, 20), &snaps, None).unwrap();
        let r = new(2 * gb, read(10, 23), &snaps, Some(&first)).unwrap();
        assert_eq!(r.applied(read(10, 23)).held, 26 * gb);
        assert_eq!(new(0, read(10, 24), &snaps, Some(&first)), None);
        // What it noticed of either while the second ran is seen in the reading after it.
        let mut during = new(2 * gb, read(10, 20), &snaps, Some(&first)).unwrap();
        assert!(during.update(&read(10, 23), &snaps));
        assert_eq!(during.applied(read(10, 23)).held, 26 * gb);
        assert!(!during.update(&read(10, 26), &snaps));
        // What the snapshot that has since gone was holding isn't carried over either.
        let later = ["com.apple.c".to_owned()];
        assert_eq!(new(2 * gb, read(13, 20), &later, Some(&p)).unwrap().applied(read(13, 20)).held, 22 * gb);
        assert!(!p.clone().update(&read(13, 30), &snaps), "all of it noticed");
        assert!(!p.update(&read(13, 20), &["com.apple.c".into()]), "the snapshot that held it is gone");

        // Never more than there is.
        let full = new(900 * gb, read(10, 20), &snaps, None).unwrap();
        assert_eq!(full.applied(read(10, 20)).used(), 0);
    }

    #[test]
    fn running_apps_from_lsappinfo() {
        let list = r#" 1) "loginwindow" ASN:0x0-0x2002: (in front)
    bundleID="com.apple.loginwindow"
    bundle path="/System/Library/CoreServices/loginwindow.app"
 2) "universalaccessd" ASN:0x0-0xb00b:
    bundleID=[ NULL ]
 14) "Visual Studio Code" ASN:0x0-0x1c01c:
    bundleID="com.microsoft.VSCode"
"#;
        let apps = parse_running(list);
        assert!(apps.contains("com.microsoft.vscode") && apps.contains("visual studio code"));
        assert!(apps.contains("universalaccessd") && apps.contains("com.apple.loginwindow"));
        assert_eq!(apps.len(), 5);
    }
}
