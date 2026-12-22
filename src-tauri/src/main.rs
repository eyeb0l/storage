//! Storage: the Tauri shell around `storage-core`.
//!
//! The UI never passes paths to act on. `clean` takes entry keys from the last scan, and the
//! backend looks the entries up itself, so the webview can't ask for anything a scan didn't find.
//! External drives are named by id the same way, from the list of connected ones.

use serde::Serialize;
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use storage_core::clean::{self, Method};
use storage_core::docker::{
    DockerCli,
    session::{ReviewView, Session as DockerSession, SnapshotView},
};
use storage_core::sys::{self, Disk};
use storage_core::{Cat, Entry, Progress, Report, Scanner, Volume, history, rules, volumes};
use tauri::ipc::Channel;
use tauri::{AppHandle, State};

mod access;
#[cfg(debug_assertions)]
mod snapshot;

#[derive(Default)]
struct AppState {
    /// The last report for each drive, by its id; the Mac's own is under "".
    reports: Mutex<HashMap<String, Report>>,
    busy: Arc<AtomicBool>,
    /// The scan in progress, so it can be cancelled.
    scanner: Mutex<Option<Arc<Scanner>>>,
    /// Set to stop a cleanup once the item it's on is done.
    stop_clean: Arc<AtomicBool>,
    docker: Mutex<DockerSession>,
    stop_docker: Arc<AtomicBool>,
}

/// What `scan` fails with when it was cancelled. The UI goes back to the previous results.
const CANCELLED: &str = "cancelled";

/// Marks the app busy for one scan or cleanup; refuses to start a second.
struct Busy(Arc<AtomicBool>);

impl Busy {
    fn take(flag: &Arc<AtomicBool>) -> Result<Self, String> {
        flag.compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .map(|_| Busy(flag.clone()))
            .map_err(|_| "Already working on a scan or cleanup.".to_owned())
    }
}

impl Drop for Busy {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

/// Progress while scanning, plus the entries found since the last one, so the list fills as it goes.
#[derive(Clone, Serialize)]
struct ScanEvent {
    #[serde(flatten)]
    progress: Progress,
    entries: Vec<Entry>,
}

/// The external drives that are connected and can be scanned. Off the main thread, like `disk`: a drive
/// that has stopped answering mustn't take the window with it.
#[tauri::command(async)]
fn drives() -> Vec<Volume> {
    let found = volumes::list(&sys::home());
    // A UI script brings its own drive: a disk image, mounted out of Finder's sight.
    #[cfg(debug_assertions)]
    if std::env::var_os("STORAGE_UI_SCRIPT").is_some() {
        return std::env::var_os("STORAGE_UI_DRIVE").and_then(|p| volumes::at(&PathBuf::from(p))).into_iter().collect();
    }
    found
}

fn drive(id: &str) -> Result<Volume, String> {
    drives().into_iter().find(|v| v.id == id).ok_or_else(|| "That drive isn't connected any more.".into())
}

/// Scans the Mac, or an external drive.
#[tauri::command]
async fn scan(
    state: State<'_, AppState>,
    drive: Option<String>,
    on_progress: Channel<ScanEvent>,
) -> Result<Report, String> {
    let busy = Busy::take(&state.busy)?;
    state.docker.lock().unwrap().invalidate();
    let volume = drive.as_deref().map(self::drive).transpose()?;
    let scanner = {
        // Held while the scanner is made, so a Stop pressed at once waits for it and isn't lost.
        let mut running = state.scanner.lock().unwrap();
        let made = match volume {
            Some(volume) => Scanner::drive(sys::home(), volume),
            None => Scanner::new(sys::home()),
        };
        let scanner = made.map_err(|e| format!("Can't read your home folder: {e}"))?;
        #[cfg(debug_assertions)]
        let scanner = if std::env::var_os("STORAGE_UI_SCRIPT").is_some() && drive.is_none() {
            scanner.home_only()
        } else {
            scanner
        };
        let scanner = Arc::new(scanner);
        *running = Some(scanner.clone());
        scanner
    };
    let worker = {
        let scanner = scanner.clone();
        tauri::async_runtime::spawn_blocking(move || scanner.run())
    };
    let ticker = {
        let scanner = scanner.clone();
        let done = Arc::new(AtomicBool::new(false));
        let stop = done.clone();
        let handle = std::thread::spawn(move || {
            let mut sent = 0;
            while !stop.load(Ordering::Acquire) {
                let entries = scanner.entries_from(sent);
                sent += entries.len();
                if on_progress.send(ScanEvent { progress: scanner.progress(), entries }).is_err() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(90));
            }
        });
        (done, handle)
    };
    let report = worker.await.map_err(|e| format!("The scan stopped unexpectedly: {e}"));
    ticker.0.store(true, Ordering::Release);
    let _ = ticker.1.join();
    *state.scanner.lock().unwrap() = None;
    let mut report = report?;
    if scanner.cancelled() {
        // The last full report stays, so what's on screen can still be acted on.
        return Err(CANCELLED.into());
    }
    if let Some(problem) = scanner.problem() {
        return Err(problem);
    }
    note_cleared(&mut report.entries);
    state.reports.lock().unwrap().insert(drive.unwrap_or_default(), report.clone());
    drop(busy);
    Ok(report)
}

/// Marks the entries Storage has cleared before: whatever is there now came back since.
fn note_cleared(entries: &mut [Entry]) {
    let log = std::fs::read(log_path()).unwrap_or_default();
    let log = String::from_utf8_lossy(&log);
    let cleared = history::cleared(&log);
    for e in entries {
        e.cleared = e.abs.to_str().and_then(|p| cleared.get(p)).copied();
    }
}

#[derive(Clone, Serialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
enum CleanEvent {
    Start { key: String },
    Done { key: String, method: Method },
    Failed { key: String, error: String },
}

#[derive(Serialize)]
struct CleanSummary {
    deleted: u64,
    trashed: u64,
    failed: usize,
    /// Stopped early; the items that weren't reached are untouched.
    stopped: bool,
    /// Capacity on either side of the cleanup.
    before: Disk,
    disk: Disk,
    /// Local Time Machine snapshots, which go on holding what was deleted until they expire.
    snapshots: usize,
}

/// Stops the scan or cleanup that's running. A cleanup finishes the item it's on first.
#[tauri::command]
fn cancel(state: State<'_, AppState>) {
    if let Some(scanner) = state.scanner.lock().unwrap().as_ref() {
        scanner.cancel();
    }
    state.stop_clean.store(true, Ordering::Release);
    state.stop_docker.store(true, Ordering::Release);
    state.docker.lock().unwrap().invalidate();
}

#[tauri::command]
async fn clean(
    state: State<'_, AppState>,
    drive: Option<String>,
    keys: Vec<String>,
    on_progress: Channel<CleanEvent>,
) -> Result<CleanSummary, String> {
    let _busy = Busy::take(&state.busy)?;
    state.docker.lock().unwrap().invalidate();
    let wanted: HashSet<String> = keys.into_iter().collect();
    let drive = drive.unwrap_or_default();
    let (volume, mut entries): (Option<Volume>, Vec<Entry>) = {
        let guard = state.reports.lock().unwrap();
        let report = guard.get(&drive).ok_or("Scan first.")?;
        // Skip anything inside a worktree that's going as a whole.
        let picked = |e: &&Entry| wanted.contains(&e.key) && !e.parent.as_ref().is_some_and(|p| wanted.contains(p));
        (report.drive.clone(), report.entries.iter().filter(picked).cloned().collect())
    };
    clean::plan(&mut entries);
    let home = sys::home();
    let root = volume.as_ref().map_or_else(|| home.clone(), |v| v.path.clone());
    let trash = volume.as_ref().map_or_else(|| home.join(".Trash"), Volume::trash);
    let before = sys::disk(&root);
    #[cfg(debug_assertions)]
    let scripted_trash = std::env::var_os("STORAGE_UI_SCRIPT").map(|_| trash.clone());
    let stop = state.stop_clean.clone();
    stop.store(false, Ordering::Release);
    let (results, moved, disk, snapshots) = tauri::async_runtime::spawn_blocking(move || {
        let mut results = Vec::new();
        let baseline = sys::baseline(&root);
        // What is deleted but stays on the disk until those expire.
        let mut pinned = 0;
        // Where what went to the Trash is now, for emptying it when the Trash can't be listed.
        let mut moved = Vec::new();
        for e in entries {
            if stop.load(Ordering::Acquire) {
                break;
            }
            let _ = on_progress.send(CleanEvent::Start { key: e.key.clone() });
            let kept = if baseline.snapshots.is_empty() { 0 } else { clean::pinned(&e) };
            // Driven by a UI script against a throwaway home (debug builds), the Trash is the one in
            // that home, or on its drive: the system's would be the real user's, whatever HOME says.
            #[cfg(debug_assertions)]
            let outcome = if let Some(trash) = &scripted_trash {
                let into_trash = |p: &std::path::Path| {
                    let name = p.file_name().ok_or("no name")?;
                    std::fs::create_dir_all(trash).map_err(|e| e.to_string())?;
                    std::fs::rename(p, trash.join(name)).map_err(|e| e.to_string())
                };
                clean::clean_noting(&home, &e, &into_trash, &mut moved)
            } else {
                clean::clean_noting(&home, &e, &clean::move_to_trash, &mut moved)
            };
            #[cfg(not(debug_assertions))]
            let outcome = clean::clean_noting(&home, &e, &clean::move_to_trash, &mut moved);
            log_cleanup(&e, &outcome);
            if outcome.as_ref().is_ok_and(|method| *method != Method::Gone) {
                pinned += kept;
            }
            let event = match &outcome {
                Ok(method) => CleanEvent::Done { key: e.key.clone(), method: *method },
                Err(error) => CleanEvent::Failed { key: e.key.clone(), error: error.clone() },
            };
            let _ = on_progress.send(event);
            results.push((e, outcome));
        }
        let disk = sys::disk_after(&root, pinned, &baseline);
        (results, moved, disk, baseline.snapshots.len())
    })
    .await
    .map_err(|e| format!("Cleanup stopped unexpectedly: {e}"))?;

    let stopped = state.stop_clean.load(Ordering::Acquire);
    let mut summary = CleanSummary { deleted: 0, trashed: 0, failed: 0, stopped, before, disk, snapshots };
    let mut gone = HashSet::new();
    // What went from inside a worktree that stays: it is that much smaller now.
    let mut shrunk: HashMap<&str, u64> = HashMap::new();
    for (e, outcome) in &results {
        if let (Ok(_), Some(parent)) = (outcome, &e.parent) {
            *shrunk.entry(parent).or_default() += e.size;
        }
        match outcome {
            Ok(Method::Gone) => {}
            Ok(Method::Trash) => summary.trashed += e.size,
            Ok(_) => summary.deleted += e.size,
            Err(_) => {
                summary.failed += 1;
                continue;
            }
        }
        gone.insert(e.key.clone());
    }
    if let Some(report) = state.reports.lock().unwrap().get_mut(&drive) {
        report.entries.retain(|e| !gone.contains(&e.key) && !e.parent.as_ref().is_some_and(|p| gone.contains(p)));
        for e in &mut report.entries {
            e.size = e.size.saturating_sub(shrunk.get(e.key.as_str()).copied().unwrap_or(0));
        }
        // What went to the Trash can now be emptied without a rescan. If the scan couldn't look
        // inside the Trash (no Full Disk Access), emptying it from here removes what Storage put there.
        if summary.trashed > 0 {
            let key = rules::key("trash", &report.trash);
            match report.entries.iter_mut().find(|e| e.key == key) {
                Some(t) => {
                    t.size += summary.trashed;
                    if let Some(items) = &mut t.trashed {
                        items.extend(moved);
                    }
                }
                None => report.entries.push(Entry {
                    key,
                    rec: "trash",
                    path: report.trash.clone(),
                    size: summary.trashed,
                    cat: Cat::Trash,
                    abs: trash,
                    trashed: (!report.trash_readable).then_some(moved),
                    drive: volume.map(Arc::new),
                    ..Default::default()
                }),
            }
        }
    }
    Ok(summary)
}

/// Where the record of what was cleared is kept.
fn log_path() -> PathBuf {
    sys::home().join("Library/Logs/Storage/cleanup.log")
}

/// One line per item: when, how, how big, where, and the error if it failed. Never fails the cleanup.
fn log_cleanup(e: &Entry, outcome: &Result<Method, String>) {
    use std::io::Write;
    let path = log_path();
    let _ = std::fs::create_dir_all(path.parent().unwrap_or(&path));
    let Ok(mut file) = std::fs::OpenOptions::new().create(true).append(true).open(&path) else { return };
    let what = e.cmd.as_ref().map(|c| c.join(" ")).unwrap_or_else(|| e.abs.display().to_string());
    let result = match outcome {
        Ok(method) => format!("{method:?}").to_lowercase(),
        Err(err) => format!("FAILED ({err})"),
    };
    let _ = writeln!(file, "{}\t{}\t{}\t{}\t{}", sys::now(), result, e.rec, e.size, what);
}

/// Shows the cleanup log in Finder.
#[tauri::command]
fn reveal_log() -> Result<(), String> {
    show_in_finder(log_path())
}

#[tauri::command(async)]
fn disk(drive: Option<String>) -> Result<Disk, String> {
    match drive {
        Some(id) => self::drive(&id).map(|v| sys::disk(&v.path)),
        None => Ok(sys::disk(&sys::home())),
    }
}

/// The recommendation table, so entries can be listed before the first report arrives.
#[tauri::command]
fn recs() -> &'static [rules::Rec] {
    rules::RECS
}

/// Whether Storage has Full Disk Access. Asked before the first scan, to explain what's missing.
#[tauri::command]
fn full_disk_access() -> bool {
    sys::full_disk_access()
}

fn docker_cli() -> Result<DockerCli, String> {
    let executable = PathBuf::from("/Applications/Docker.app/Contents/Resources/bin/docker");
    // The existing debug-only native UI harness must never reach the real installation.
    #[cfg(debug_assertions)]
    let executable = if std::env::var_os("STORAGE_UI_SCRIPT").is_some() {
        std::env::var_os("STORAGE_DOCKER_EXECUTABLE")
            .map(PathBuf::from)
            .ok_or("Mock Docker executable not configured")?
    } else {
        executable
    };
    DockerCli::new(executable, sys::home())
}

#[tauri::command]
async fn docker_inventory(state: State<'_, AppState>) -> Result<SnapshotView, String> {
    let _busy = Busy::take(&state.busy)?;
    state.docker.lock().unwrap().invalidate();
    state.stop_docker.store(false, Ordering::Release);
    let cli = docker_cli()?;
    let stop = state.stop_docker.clone();
    let inventory = tauri::async_runtime::spawn_blocking(move || cli.inventory_with_cancel(&stop))
        .await
        .map_err(|_| "Docker inventory stopped unexpectedly")??;
    let mut session = state.docker.lock().unwrap();
    if state.stop_docker.load(Ordering::Acquire) {
        return Err("Docker inventory cancelled".into());
    }
    session.install(inventory)
}

#[tauri::command]
fn docker_prepare_review(
    state: State<'_, AppState>,
    snapshot_id: String,
    keys: Vec<String>,
) -> Result<ReviewView, String> {
    let _busy = Busy::take(&state.busy)?;
    state.docker.lock().unwrap().prepare(&snapshot_id, &keys)
}

#[derive(Serialize)]
struct DockerReviewResult {
    cleanup_enabled: bool,
    removed: usize,
    message: &'static str,
}

/// A consumed token can only compare metadata. There is no Docker removal IPC or executor.
#[tauri::command]
async fn docker_check_review(state: State<'_, AppState>, token: String) -> Result<DockerReviewResult, String> {
    let _busy = Busy::take(&state.busy)?;
    let review = {
        let mut session = state.docker.lock().unwrap();
        let review = session.take(&token)?;
        session.invalidate();
        review
    };
    state.stop_docker.store(false, Ordering::Release);
    let stop = state.stop_docker.clone();
    let cli = docker_cli()?;
    tauri::async_runtime::spawn_blocking(move || {
        let current = cli.inventory_with_cancel(&stop)?;
        current.compare_review(&review)
    })
    .await
    .map_err(|_| "Docker review stopped unexpectedly")??;
    if state.stop_docker.load(Ordering::Acquire) {
        return Err("Docker review cancelled".into());
    }
    Ok(DockerReviewResult {
        cleanup_enabled: false,
        removed: 0,
        message: "The selected objects matched at revalidation. Nothing was removed. Cleanup remains disabled because Docker can change after this check.",
    })
}

#[tauri::command]
fn docker_discard_review(state: State<'_, AppState>, token: String) {
    state.docker.lock().unwrap().discard(&token);
}

/// Shows an entry in Finder.
#[tauri::command]
fn reveal(state: State<'_, AppState>, drive: Option<String>, key: String) -> Result<(), String> {
    let path = {
        let guard = state.reports.lock().unwrap();
        let report = guard.get(&drive.unwrap_or_default()).ok_or("Scan first.")?;
        report.entries.iter().find(|e| e.key == key).map(|e| e.abs.clone()).ok_or("Not found.")?
    };
    show_in_finder(path)
}

/// Shows a folder from the drill-down view in Finder: home-relative, or absolute outside home.
/// Only reveals, so any existing path is fine.
#[tauri::command]
fn reveal_path(path: String) -> Result<(), String> {
    let path = if path.starts_with('/') { PathBuf::from(path) } else { sys::home().join(path) };
    show_in_finder(path)
}

fn show_in_finder(path: PathBuf) -> Result<(), String> {
    let target = if path.exists() { path } else { path.parent().map(ToOwned::to_owned).unwrap_or(path) };
    Command::new("open").arg("-R").arg(target).spawn().map(drop).map_err(|e| e.to_string())
}

/// Opens Full Disk Access in System Settings, with a panel beside it that helps to add Storage.
/// The main window hears `full-disk-access` once it's granted.
#[tauri::command]
fn grant_access(app: AppHandle) -> Result<(), String> {
    access::open(&app)
}

/// Debug builds only: what a UI script (see `STORAGE_UI_SCRIPT`) found, written to the file named
/// by `STORAGE_UI_REPORT`. A release build ignores it.
#[tauri::command]
fn dev_report(text: String) {
    #[cfg(debug_assertions)]
    if let Some(path) = std::env::var_os("STORAGE_UI_REPORT") {
        let _ = std::fs::write(path, text);
    }
    #[cfg(not(debug_assertions))]
    drop(text);
}

#[tauri::command]
async fn dev_snapshot(window: tauri::WebviewWindow) -> Result<(), String> {
    #[cfg(debug_assertions)]
    {
        snapshot::capture(window).await
    }
    #[cfg(not(debug_assertions))]
    {
        let _ = window;
        Err("Native snapshot is unavailable in release builds".into())
    }
}

fn main() {
    let builder = tauri::Builder::default();
    // Debug builds can be driven end to end: `HOME=<a throwaway home> STORAGE_UI_SCRIPT=<file.js>`
    // runs that script in the window once the page has loaded, against the real backend.
    #[cfg(debug_assertions)]
    let builder = builder.on_page_load(|webview, payload| {
        if payload.event() == tauri::webview::PageLoadEvent::Finished
            && let Some(script) = std::env::var_os("STORAGE_UI_SCRIPT").and_then(|p| std::fs::read_to_string(p).ok())
        {
            let window = webview.window();
            // Test-only sizing and focus make native visual checks repeatable, including the
            // minimum supported window. Release builds ignore the entire UI harness.
            if let Some((width, height)) = std::env::var("STORAGE_UI_SIZE").ok().and_then(|size| {
                let (w, h) = size.split_once('x')?;
                Some((w.parse::<u32>().ok()?, h.parse::<u32>().ok()?))
            }) {
                let _ = window.set_size(tauri::LogicalSize::new(width.max(720), height.max(560)));
            }
            let _ = window.show();
            let _ = window.set_focus();
            let _ = webview.eval(script);
        }
    });
    builder
        .manage(AppState::default())
        .invoke_handler(tauri::generate_handler![
            scan,
            drives,
            clean,
            cancel,
            disk,
            recs,
            full_disk_access,
            reveal,
            reveal_path,
            reveal_log,
            dev_report,
            dev_snapshot,
            grant_access,
            docker_inventory,
            docker_prepare_review,
            docker_check_review,
            docker_discard_review
        ])
        .run(tauri::generate_context!())
        .expect("error while running Storage");
}
