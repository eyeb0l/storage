#!/usr/bin/env python3
"""Exercise the external drive UI and its real IPC with a throwaway home and a disk image.

Build storage-app first. Requires an active macOS GUI session. The image is mounted hidden from
Finder, in a temp folder, and unplugged part of the way through.
"""
import argparse
import json
import os
from pathlib import Path
import shutil
import subprocess
import tempfile
import time

ROOT = Path(__file__).resolve().parents[1]


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--fs", choices=["APFS", "ExFAT"], default="APFS", help="File system of the drive")
    parser.add_argument("--width", type=int, default=920)
    parser.add_argument("--height", type=int, default=900)
    parser.add_argument("--visual-state", choices=["mac", "access", "drive", "explore", "result"], default="drive")
    parser.add_argument("--snapshot", type=Path, help="Save a PNG of the window in that state")
    args = parser.parse_args()
    base = Path(tempfile.mkdtemp(prefix="storage-drive-ui-")).resolve()
    home, mount = base / "home", base / "SSD"
    (home / ".Trash").mkdir(parents=True)
    mount.mkdir()

    def write(path, size=1_200_000):
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_bytes(size if isinstance(size, bytes) else b"\xab" * size)

    subprocess.run(["hdiutil", "create", "-quiet", "-size", "2g", "-type", "SPARSE", "-volname", "SSD", "-fs", args.fs, str(base / "image")], check=True)
    attached = subprocess.run(["hdiutil", "attach", "-nobrowse", "-noverify", "-mountpoint", str(mount), str(base / "image.sparseimage")], check=True, capture_output=True, text=True)
    device = attached.stdout.split()[0]
    detach = lambda: subprocess.run(["hdiutil", "detach", "-force", device], capture_output=True)
    process = tool = None
    try:
        write(mount / "Projects/web/package.json", b"{}")
        write(mount / "Projects/web/node_modules/pkg/index.js", 60_000_000)
        write(mount / "Projects/rs/Cargo.toml", b"[package]")
        write(mount / "Projects/rs/target/debug/app", 90_000_000)
        write(mount / "Installers/Tool.dmg", 40_000_000)
        write(mount / "Footage/clip.mov", 120_000_000)
        write(mount / ".pnpm-store/v3/files/aa", 30_000_000)

        write(home / "Library/Containers/com.docker.docker/Data/vms/0/data/Docker.raw", 12_000_000)
        write(home / "Library/Caches/Yarn/v6/pkg.tgz", 14_000_000)
        now = int(time.time())
        log = "".join(f"{now - ago}\tdelete\tyarn\t14000000\t{home}/Library/Caches/Yarn\n" for ago in (90_000, 7_200))
        write(home / "Library/Logs/Storage/cleanup.log", log.encode())
        # Something left running from an npx folder, as an MCP server is.
        write(home / ".npm/_npx/live/node_modules/server/data", 11_000_000)
        write(home / ".npm/_npx/live/package.json", b'{"dependencies":{"server":"1"}}')
        script = home / ".npm/_npx/live/node_modules/server/run.sh"
        write(script, b"sleep 120\n")
        tool = subprocess.Popen(["/bin/sh", str(script)])

        test = base / "ui-test.js"
        test.write_text(f"const VISUAL_STATE={json.dumps(args.visual_state if args.snapshot else '')};\n" + (ROOT / "scripts/drive-ui-test.js").read_text())
        report = base / "report.json"
        env = {**os.environ, "HOME": str(home), "STORAGE_UI_SCRIPT": str(test), "STORAGE_UI_REPORT": str(report),
               "STORAGE_UI_DRIVE": str(mount), "STORAGE_UI_SIZE": f"{args.width}x{args.height}",
               "STORAGE_UI_SNAPSHOT": str(base / "native.tiff")}
        with (base / "native.log").open("w") as log_file:
            process = subprocess.Popen([str(ROOT / "target/debug/storage")], env=env, stdout=log_file, stderr=log_file)
            deadline = time.monotonic() + 120
            while True:
                if process.poll() is not None or time.monotonic() >= deadline:
                    raise RuntimeError("The app stopped or timed out:\n" + (base / "native.log").read_text())
                try:
                    result = json.loads(report.read_text())
                except (FileNotFoundError, json.JSONDecodeError):  # not there yet, or half written
                    time.sleep(0.05)
                    continue
                if result["status"] != "unplug":
                    break
                report.unlink()
                detach()
        print(json.dumps(result, indent=2, ensure_ascii=False))
        if result["status"] != "passed":
            raise SystemExit(1)
        if args.snapshot:
            args.snapshot.parent.mkdir(parents=True, exist_ok=True)
            subprocess.run(["/usr/bin/sips", "-s", "format", "png", str(base / "native.tiff"), "--out", str(args.snapshot.resolve())], check=True, capture_output=True)
        assert not list((home / ".Trash").iterdir()), "nothing from the drive may reach the home folder's Trash"
    finally:
        for running in (process, tool):
            if running and running.poll() is None:
                running.terminate()
                running.wait(timeout=10)
        detach()
        shutil.rmtree(base, ignore_errors=True)


if __name__ == "__main__":
    main()
