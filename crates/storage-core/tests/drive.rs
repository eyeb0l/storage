//! End-to-end checks of external drives, on real volumes: disk images mounted in a temp folder,
//! hidden from Finder. APFS is what a Mac formats a drive as, exFAT what most are sold with.

use std::fs;
use std::os::unix::fs::{MetadataExt, symlink};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;
use storage_core::{Cat, Entry, Report, Scanner, Volume, clean, volumes};

/// A mounted disk image, and an empty home folder beside it.
struct Drive {
    dir: PathBuf,
    device: String,
    root: PathBuf,
}

impl Drive {
    fn new(tag: &str, fs_type: &str) -> Self {
        // Tests run in parallel and macOS clocks only resolve microseconds, so add a counter.
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        let dir = std::env::temp_dir().join(format!("storage-drive-{tag}-{}-{n}-{nanos}", std::process::id()));
        fs::create_dir_all(dir.join("home")).unwrap();
        let dir = fs::canonicalize(dir).unwrap();
        create(&dir.join("a"), fs_type);
        let mut drive = Drive { root: dir.join("mnt/SSD"), dir, device: String::new() };
        drive.attach("a.dmg");
        drive
    }
    fn attach(&mut self, image: &str) {
        let mount = self.dir.join("mnt/SSD");
        fs::create_dir_all(&mount).unwrap();
        let out = run(Command::new("hdiutil")
            .args(["attach", "-nobrowse", "-noverify", "-mountpoint"])
            .arg(&mount)
            .arg(self.dir.join(image)));
        self.device = out.split_whitespace().next().unwrap().to_owned();
    }
    fn detach(&self) {
        run(Command::new("hdiutil").args(["detach", "-force", &self.device]));
    }
    fn home(&self) -> PathBuf {
        self.dir.join("home")
    }
    fn volume(&self) -> Volume {
        volumes::at(&self.root).expect("the image is mounted")
    }
    fn file(&self, rel: &str, size: usize) {
        let p = self.root.join(rel);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, vec![0xAB; size]).unwrap();
    }
    fn big(&self, rel: &str) {
        self.file(rel, 1_200_000);
    }
    fn scanner(&self) -> Scanner {
        Scanner::drive(self.home(), self.volume()).unwrap()
    }
    fn scan(&self) -> Report {
        let s = self.scanner();
        let r = s.run();
        assert_eq!(s.problem(), None);
        r
    }
    fn path(&self, rel: &str) -> String {
        self.root.join(rel).display().to_string()
    }
    fn entry<'a>(&self, r: &'a Report, rec: &str, rel: &str) -> &'a Entry {
        r.entries.iter().find(|e| e.rec == rec && e.path == self.path(rel)).unwrap_or_else(|| {
            let got: Vec<_> = r.entries.iter().map(|e| (e.rec, &e.path)).collect();
            panic!("no {rec} entry for {rel}; got {got:#?}")
        })
    }
    /// The drive's own Trash, standing in for the system's.
    fn trash(&self) -> impl Fn(&Path) -> Result<(), String> + use<> {
        let trash = self.volume().trash();
        move |p: &Path| {
            fs::create_dir_all(&trash).map_err(|e| e.to_string())?;
            fs::rename(p, trash.join(p.file_name().unwrap())).map_err(|e| e.to_string())
        }
    }
    fn clean(&self, e: &Entry) -> Result<clean::Method, String> {
        clean::clean_with(&self.home(), e, &self.trash())
    }
}

impl Drop for Drive {
    fn drop(&mut self) {
        let _ = Command::new("hdiutil").args(["detach", "-force", &self.device]).output();
        let _ = fs::remove_dir_all(&self.dir);
    }
}

fn run(cmd: &mut Command) -> String {
    let out = cmd.output().unwrap();
    assert!(out.status.success(), "{cmd:?}: {}", String::from_utf8_lossy(&out.stderr));
    String::from_utf8_lossy(&out.stdout).into_owned()
}

/// Makes a disk image. Now and then that fails as "Resource busy" on CI's runners, so it's asked again.
fn create(image: &Path, fs_type: &str) {
    let mut cmd = Command::new("hdiutil");
    cmd.args(["create", "-ov", "-size", "64m", "-volname", "SSD", "-fs", fs_type]).arg(image);
    for _ in 0..5 {
        let out = cmd.output().unwrap();
        if out.status.success() {
            return;
        }
        if !String::from_utf8_lossy(&out.stderr).contains("Resource busy") {
            break;
        }
        std::thread::sleep(Duration::from_secs(1));
    }
    run(&mut cmd);
}

fn scan_and_clear(fs_type: &str) {
    let d = Drive::new("clear", fs_type);
    d.file("Projects/web/package.json", 2);
    d.big("Projects/web/node_modules/pkg/index.js");
    d.file("Projects/rs/Cargo.toml", 9);
    d.big("Projects/rs/target/debug/app");
    d.big("Projects/rs/src/data.rs");
    d.file("Projects/py/.venv/pyvenv.cfg", 9);
    d.big("Projects/py/.venv/lib/site.py");
    d.big(".pnpm-store/v3/files/00/aa");
    d.big("old mac/Users/me/.npm/_cacache/blob");
    d.big("hf/hub/models--org--name/blobs/aa");
    d.big("Build/DerivedData/ModuleCache.noindex/x.pcm");
    d.file("Installers/Tool.dmg", 21_000_000);
    d.big("Photos/holiday.jpg");
    let r = d.scan();

    assert_eq!(r.scanned, r.cats.values().sum::<u64>(), "every scanned byte has exactly one category");
    assert_eq!(r.drive.as_ref().unwrap().name, "SSD");
    assert_eq!((r.tree.name.as_str(), r.tree.path.as_deref()), ("SSD", Some(d.root.to_str().unwrap())));
    assert!(r.tree.children.iter().any(|n| n.name == "Installers" && n.path.is_none()));
    assert_eq!(d.entry(&r, "node_modules", "Projects/web/node_modules").cat, Cat::Deps);
    assert!(r.cats[&Cat::Code] >= 1_200_000, "a project's own files");
    d.entry(&r, "venv", "Projects/py/.venv");
    d.entry(&r, "pnpm", ".pnpm-store");
    d.entry(&r, "npm", "old mac/Users/me/.npm/_cacache");
    d.entry(&r, "mlmodels", "hf/hub/models--org--name");
    d.entry(&r, "xcode_dd", "Build/DerivedData");
    assert!(r.entries.iter().all(|e| !e.path.contains("Photos") && !e.path.contains("/src")));
    assert_eq!(r.entries.len(), 8);

    // Rebuildable: deleted. Yours to decide: to the drive's own Trash, which can then be emptied.
    assert_eq!(d.clean(d.entry(&r, "build", "Projects/rs/target")), Ok(clean::Method::Delete), "{fs_type}");
    assert_eq!(d.clean(d.entry(&r, "node_modules", "Projects/web/node_modules")), Ok(clean::Method::Delete));
    assert_eq!(d.clean(d.entry(&r, "installers", "Installers/Tool.dmg")), Ok(clean::Method::Trash));
    assert!(d.root.join("Projects/rs/src/data.rs").exists() && !d.root.join("Projects/rs/target").exists());
    let again = d.scan();
    let trash = again.entries.iter().find(|e| e.rec == "trash").expect("the drive's Trash is found");
    assert_eq!((trash.path.as_str(), trash.size >= 21_000_000), (again.trash.as_str(), true));
    let node = again.tree.children.iter().find(|n| n.cat == Cat::Trash).unwrap();
    assert_eq!((node.name.as_str(), node.path.as_deref()), ("Trash", Some(again.trash.as_str())));
    assert_eq!(d.clean(trash), Ok(clean::Method::Empty));
    assert_eq!(fs::read_dir(&again.trash).unwrap().count(), 0);
    assert_eq!(fs::read_dir(d.home()).unwrap().count(), 0, "nothing on a drive touches the home folder");
}

#[test]
fn an_apfs_drive_is_scanned_and_cleared() {
    scan_and_clear("APFS");
}

/// exFAT has no owners, no links and no way to rename without replacing.
#[test]
fn an_exfat_drive_is_scanned_and_cleared() {
    scan_and_clear("ExFAT");
}

#[test]
fn exfat_leaves_a_file_in_place_when_it_cannot_be_set_aside_safely() {
    let d = Drive::new("aside", "ExFAT");
    d.file("cache/item", 42);
    let path = d.root.join("cache/item");
    let before = fs::read_dir(d.root.join("cache")).unwrap().count();
    let seen = fs::metadata(&path).unwrap();
    let err = storage_core::remove::remove_under(&d.root, &path, Some((seen.dev(), seen.ino()))).unwrap_err();
    assert_eq!(err.kind(), std::io::ErrorKind::Unsupported);
    assert_eq!(fs::read(path).unwrap(), [0xAB; 42]);
    assert_eq!(fs::read_dir(d.root.join("cache")).unwrap().count(), before);
}

#[test]
fn exfat_leaves_transcripts_in_place_when_they_cannot_be_gathered_safely() {
    let d = Drive::new("gather", "ExFAT");
    d.big("projects/app/session.jsonl");
    d.file("projects/app/memory/MEMORY.md", 42);
    fs::create_dir(d.home().join(".claude")).unwrap();
    symlink(d.root.join("projects"), d.home().join(".claude/projects")).unwrap();
    let r = d.scan();
    let entry = d.entry(&r, "agentlogs", "projects/app");
    let before = fs::read_dir(d.root.join("projects")).unwrap().count();
    let err = clean::clean_with(&d.home(), entry, &|_| panic!("nothing may be trashed")).unwrap_err();
    assert!(err.contains("overwrite"), "{err}");
    assert_eq!(fs::metadata(d.root.join("projects/app/session.jsonl")).unwrap().len(), 1_200_000);
    assert_eq!(fs::read(d.root.join("projects/app/memory/MEMORY.md")).unwrap(), [0xAB; 42]);
    assert_eq!(fs::read_dir(d.root.join("projects")).unwrap().count(), before, "no holding folder left behind");
}

#[test]
fn a_drive_that_was_unplugged_or_swapped_is_left_alone() {
    let mut d = Drive::new("swap", "APFS");
    d.file("app/package.json", 2);
    d.big("app/node_modules/pkg/index.js");
    d.file("Tool.dmg", 21_000_000);
    let r = d.scan();
    let (scanner, volume) = (d.scanner(), d.volume());
    d.detach();
    for (rec, rel) in [("node_modules", "app/node_modules"), ("installers", "Tool.dmg")] {
        let err = d.clean_on(&volume, d.entry(&r, rec, rel)).unwrap_err();
        assert!(err.contains("isn't connected"), "not \"already gone\": {err}");
    }
    scanner.run();
    assert!(scanner.problem().unwrap().contains("isn't connected"));

    // Another drive with the same name, and the same folders on it, at the same place.
    create(&d.dir.join("b"), "APFS");
    d.attach("b.dmg");
    d.file("app/package.json", 2);
    d.big("app/node_modules/pkg/index.js");
    let err = d.clean(d.entry(&r, "node_modules", "app/node_modules")).unwrap_err();
    assert!(err.contains("another drive"), "{err}");
    assert!(d.root.join("app/node_modules/pkg/index.js").exists());

    // The first one back: what was offered can go.
    d.detach();
    d.attach("a.dmg");
    if d.volume().dev == volume.dev {
        assert_eq!(d.clean(d.entry(&r, "node_modules", "app/node_modules")), Ok(clean::Method::Delete));
    }
}

#[test]
fn only_what_is_inside_the_drive_can_be_removed() {
    let d = Drive::new("guard", "APFS");
    let volume = d.volume();
    d.big("Users/me/file");
    d.big("ok/file");
    fs::write(d.dir.join("outside"), b"x").unwrap();
    symlink(&d.dir, d.root.join("link")).unwrap();
    for bad in
        ["", "Users", ".Trashes/501", ".Trashes", ".Spotlight-V100/x", "ok/../ok", "link/outside", "link", "gone"]
    {
        assert!(clean::guard_drive(&volume, &d.root.join(bad)).is_err(), "{bad:?}");
    }
    assert!(clean::guard_drive(&volume, &d.dir.join("outside")).is_err());
    assert_eq!(clean::guard_drive(&volume, &d.root.join("ok/file")), Ok(d.root.clone()));
    assert_eq!(clean::guard_drive(&volume, &d.root.join("Users/me/file")), Ok(d.root.clone()));
}

#[test]
fn folders_moved_from_the_home_folder_keep_their_rules() {
    let d = Drive::new("moved", "APFS");
    d.big("Xcode stuff/DerivedData/App-x/Build/a.o");
    d.big("node/v20.1.0/bin/node");
    d.big("node/v22.1.0/bin/node");
    d.big("ollama/blobs/sha256-aa");
    fs::create_dir_all(d.root.join("ollama/manifests/registry.ollama.ai/library/llama3")).unwrap();
    fs::write(
        d.root.join("ollama/manifests/registry.ollama.ai/library/llama3/latest"),
        br#"{"layers":[{"digest":"sha256:aa","size":1200000}]}"#,
    )
    .unwrap();
    let link = |rel: &str, to: &str| {
        let from = d.home().join(rel);
        fs::create_dir_all(from.parent().unwrap()).unwrap();
        symlink(d.root.join(to), from).unwrap();
    };
    link("Library/Developer/Xcode/DerivedData", "Xcode stuff/DerivedData");
    link(".nvm/versions/node", "node");
    link(".ollama/models", "ollama");
    fs::create_dir_all(d.home().join(".nvm/alias")).unwrap();
    fs::write(d.home().join(".nvm/alias/default"), "20\n").unwrap();

    let r = d.scan();
    assert_eq!(d.entry(&r, "xcode_dd", "Xcode stuff/DerivedData").cat, Cat::Build);
    let v20 = d.entry(&r, "toolchains", "node/v20.1.0");
    assert_eq!((v20.label.as_deref(), v20.hold.as_deref()), (Some("Node v20.1.0"), Some("default version")));
    let v22 = d.entry(&r, "toolchains", "node/v22.1.0");
    assert_eq!(v22.hold, None);
    let model = d.entry(&r, "ollama", "ollama/blobs/sha256-aa");
    assert_eq!(model.cmd.as_ref().unwrap().join(" "), "ollama rm llama3:latest");
    assert!(r.cats[&Cat::Models] >= 1_200_000);

    // The default changes after the scan: the version that is now in use stays.
    fs::write(d.home().join(".nvm/alias/default"), "22\n").unwrap();
    let err = d.clean(v22).unwrap_err();
    assert!(err.contains("became the default version"), "{err}");
    assert_eq!(d.clean(d.entry(&r, "xcode_dd", "Xcode stuff/DerivedData")), Ok(clean::Method::Delete));

    // From the Mac's side the same models weigh nothing here, so they aren't offered twice.
    let mac = Scanner::new(d.home()).unwrap().home_only().run();
    assert!(mac.entries.iter().all(|e| e.rec != "ollama"), "{:?}", mac.entries);
}

#[test]
fn a_worktree_on_a_drive_is_inspected_and_trashed() {
    let d = Drive::new("worktree", "APFS");
    let git = |dir: &Path, args: &[&str]| {
        run(Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(["-c", "user.name=t", "-c", "user.email=t@example.com", "-c", "init.defaultBranch=main"])
            .args(args))
    };
    // The repository stays on the Mac; its worktree is on the drive, in an agent's dot folder.
    let repo = d.home().join("repo");
    fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init", "-q"]);
    git(&repo, &["commit", "-q", "--allow-empty", "-m", "init"]);
    let wt = d.root.join(".codex/worktrees/a1/repo");
    git(&repo, &["worktree", "add", "-q", "-b", "task", wt.to_str().unwrap()]);
    d.big(".codex/worktrees/a1/repo/.next/cache/pack");
    let r = d.scan();
    let e = d.entry(&r, "worktrees", ".codex/worktrees/a1/repo");
    let info = e.worktree.as_ref().unwrap();
    assert_eq!((info.agent, info.branch.as_deref(), info.merged), (Some("Codex"), Some("task"), true));
    assert_eq!(d.entry(&r, "build", ".codex/worktrees/a1/repo/.next").parent.as_deref(), Some(e.key.as_str()));
    assert_eq!(d.clean(e), Ok(clean::Method::Trash));
    assert!(!wt.exists() && d.volume().trash().join("repo/.next/cache/pack").exists());
}

#[test]
fn a_time_machine_drive_is_not_scanned() {
    let d = Drive::new("backup", "APFS");
    d.file("Backups.backupdb/mac/2026/app/package.json", 2);
    d.big("Backups.backupdb/mac/2026/app/node_modules/pkg/index.js");
    let s = d.scanner();
    let r = s.run();
    assert!(s.problem().unwrap().contains("Time Machine"));
    assert!(r.entries.is_empty() && r.files == 0);
}

/// What Docker, macOS and other users keep on a drive.
#[test]
fn what_is_not_ours_to_clear_on_a_drive() {
    let d = Drive::new("not-ours", "APFS");
    d.big("DockerDesktop/Docker.raw");
    d.file("Library/Tool/package.json", 2);
    d.big("Library/Tool/node_modules/a/index.js");
    d.file("usr/lib/package.json", 2);
    d.big("usr/lib/node_modules/npm/index.js");
    d.big("project/.yarn/cache/dep.zip");
    // A tool installed in a copied home folder, in an environment of its own.
    d.file("old mac/Users/me/.local/pipx/venvs/black/pyvenv.cfg", 9);
    d.big("old mac/Users/me/.local/pipx/venvs/black/lib/site.py");
    // What an app ships is part of it, whatever its folders are called.
    let app = "Tool.app/Contents/Resources";
    d.big(&format!("{app}/DerivedData/ModuleCache.noindex/x.pcm"));
    d.big(&format!("{app}/.pnpm-store/v3/files/00/aa"));
    d.big(&format!("{app}/.npm/_cacache/blob"));
    d.big(&format!("{app}/hub/models--org--name/blobs/aa"));
    d.file(&format!("{app}/python/pyvenv.cfg"), 9);
    d.big(&format!("{app}/python/lib/site.py"));
    let r = d.scan();
    let docker = d.entry(&r, "docker", "DockerDesktop/Docker.raw");
    assert!(docker.hold.is_some());
    assert!(d.clean(docker).unwrap_err().contains("Docker cleanup is unavailable"));
    assert_eq!(r.entries.len(), 1, "{:?}", r.entries);
    assert_eq!(fs::metadata(d.root.join("DockerDesktop/Docker.raw")).unwrap().size(), 1_200_000);
}

impl Drive {
    /// `clean` when the drive isn't there to ask for its Trash.
    fn clean_on(&self, _volume: &Volume, e: &Entry) -> Result<clean::Method, String> {
        clean::clean_with(&self.home(), e, &|_| panic!("nothing may be moved"))
    }
}
