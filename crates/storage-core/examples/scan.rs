//! Scan the Mac from the terminal: `cargo run --release -p storage-core --example scan [-- --json]`,
//! or an external drive with `-- --drive /Volumes/<name>`. Read-only; nothing is deleted.

use std::io::Write;
use std::sync::Arc;
use std::time::Duration;
use storage_core::{Scanner, sys, volumes};

fn gb(n: u64) -> String {
    format!("{:.1} GB", n as f64 / 1e9)
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let json = args.iter().any(|a| a == "--json");
    let drive = args.iter().position(|a| a == "--drive").map(|i| args.get(i + 1).expect("--drive needs a path"));
    let scanner = match drive {
        Some(path) => {
            let path = std::fs::canonicalize(path).expect("no such folder");
            Scanner::drive(sys::home(), volumes::at(&path).expect("no drive is mounted there"))
        }
        None => Scanner::new(sys::home()),
    };
    let scanner = Arc::new(scanner.expect("can't read home folder"));
    let s = scanner.clone();
    let worker = std::thread::spawn(move || s.run());
    while !worker.is_finished() {
        let p = scanner.progress();
        eprint!("\r\x1b[K  {} files, {} · {}", p.files, gb(p.bytes), p.path.chars().take(60).collect::<String>());
        let _ = std::io::stderr().flush();
        std::thread::sleep(Duration::from_millis(200));
    }
    let report = worker.join().expect("scan panicked");
    eprintln!("\r\x1b[K");
    if let Some(problem) = scanner.problem() {
        eprintln!("{problem}");
        std::process::exit(1);
    }
    if json {
        println!("{}", serde_json::to_string_pretty(&report).unwrap());
        return;
    }
    let d = report.disk;
    println!("{}: {} in {} files ({} s)", report.tree.name, gb(report.scanned), report.files, report.seconds);
    println!(
        "{} of {} used, {} available, {} of that purgeable",
        gb(d.used()),
        gb(d.total),
        gb(d.free + d.held),
        gb(d.held)
    );
    for (cat, bytes) in &report.cats {
        println!("  {:<12} {:>10}", format!("{cat:?}"), gb(*bytes));
    }
    println!("\nWhere it is:");
    for n in &report.tree.children {
        println!("  {:<28} {:>10}", n.name, gb(n.size));
    }
    println!("\nLargest cleanup candidates:");
    for e in report.entries.iter().take(25) {
        let extra = match &e.worktree {
            Some(w) => format!(
                "  [{} {} dirty={} merged={} orphaned={}]",
                w.agent.unwrap_or("git"),
                w.branch.as_deref().unwrap_or("(detached)"),
                w.dirty,
                w.merged,
                w.orphaned
            ),
            None => String::new(),
        };
        let path = if e.path.starts_with('/') { e.path.clone() } else { format!("~/{}", e.path) };
        println!("  {:>9}  {:<12} {}{}", gb(e.size), e.rec, path, extra);
    }
    if !report.unreadable.is_empty() {
        println!("\n{} folders couldn't be read.", report.unreadable.len());
    }
}
