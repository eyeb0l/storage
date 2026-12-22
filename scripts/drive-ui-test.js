/* Injected into the native debug Tauri window by test-drive-ui.py. All IPC is real; the home folder
   is a throwaway one and the drive is a disk image, with a Trash of its own. */
(async () => {
  const checks = [];
  const errors = [];
  window.addEventListener("error", (e) => errors.push(e.message));
  window.addEventListener("unhandledrejection", (e) => errors.push(String(e.reason)));
  const assert = (condition, message) => {
    if (!condition) throw new Error(message);
    checks.push(message);
  };
  const wait = async (condition, what) => {
    const deadline = performance.now() + 20000;
    while (!condition()) {
      if (performance.now() > deadline) throw new Error("Timed out waiting for " + what);
      await new Promise((resolve) => setTimeout(resolve, 20));
    }
  };
  const chips = () => [...document.querySelectorAll("#drives .drive")];
  const entry = (rec) => [...S.entries.values()].find((e) => e.rec === rec);
  const box = (e) => document.querySelector(`#cleanView input[data-key="${CSS.escape(e.key)}"]`);
  const open = (rec) => { if (!S.open.has("rec:" + rec)) document.querySelector(`[data-open="rec:${rec}"] .chev`).click(); };
  const confirmed = async () => {
    await wait(() => $("#confirm").open, "the confirm dialog");
    const text = $("#confirm").innerText;
    const last = S.result;
    $("#confirmOk").click();
    await wait(() => S.result && S.result !== last && S.phase === "ready", "the cleanup");
    return text;
  };
  const capture = async (state) => {
    if (VISUAL_STATE !== state) return;
    window.scrollTo(0, 0);
    await new Promise((resolve) => setTimeout(resolve, 900)); // the bar and the figure ease to their values
    for (const a of document.getAnimations()) { try { a.finish(); } catch (_) { a.cancel(); } }
    await invoke("dev_snapshot");
  };
  try {
    await wait(() => S.phase === "ready" || S.intro, "the first scan");
    if (S.intro) await scan();
    await wait(() => chips().length === 2, "the drive to be listed");
    assert(S.phase === "ready" && !S.drive, "The Mac is scanned first, and the drive only listed");
    assert(chips()[0].getAttribute("aria-pressed") === "true" && chips()[1].textContent.includes("SSD"), "The Mac and the drive are shown to choose from");
    assert(usedNow() === S.disk.total - S.disk.free - S.disk.held, "Used is Finder's figure: purgeable space counts as available");
    const npx = [...S.entries.values()].find((e) => e.path === ".npm/_npx/live");
    assert(npx.hold.startsWith("in use by") && !autoOk(npx), "A cache a program runs from is held back");
    assert(!document.querySelector('[data-rec="docker"]') || document.querySelector('[data-rec="docker"]').disabled, "Docker's disk image can't be ticked");
    open("docker");
    assert(box(entry("docker")).disabled, "Not on its own either");
    const cache = entry("yarn");
    assert(cache.cleared && cache.cleared.times === 2 && entryMeta(cache).includes("2 times"), "The log says what came back since it was cleared");
    await capture("mac");
    // With the note about unreadable folders hidden, this line is all that leads back to it.
    const real = [S.report, S.disk, S.hideAccess];
    S.report = { ...S.report, files: 1131836, seconds: 18, unreadable: ["Library/Mail"], unreadable_total: 660, full_access: false };
    S.disk = { ...S.disk, held: 27.7e9 };
    S.hideAccess = true;
    renderStatus();
    const link = () => $('#status [data-act="showaccess"]');
    const inView = () => link().getBoundingClientRect().right <= $("#status").getBoundingClientRect().right;
    assert(link().textContent === "No Full Disk Access" && link().title.includes("660 folders") && inView(), "Missing access is said, and never cut off");
    await capture("access");
    link().click();
    assert(!$("#notice").hidden && $('#notice [data-act="privacy"]') && !link(), "It leads to the note that helps to grant it");
    S.report.full_access = true;
    S.hideAccess = true;
    renderStatus();
    assert(link().textContent === "660 unreadable folders" && inView(), "With access, only the folders are mentioned");
    [S.report, S.disk, S.hideAccess] = real;
    renderNotice();
    renderStatus();
    open("yarn");
    box(cache).click();
    assert(S.sel.size === 1, "Something is selected on the Mac");
    const mac = JSON.stringify([...S.entries.keys()]);

    chips()[1].click();
    await wait(() => S.phase === "ready" && S.report && S.report.drive, "the drive's scan");
    assert(S.drive.name === "SSD" && !S.sel.size, "The drive has its own results and an empty selection");
    assert([...S.entries.values()].every((e) => e.path.startsWith(S.drive.path)), "Everything listed is on the drive");
    assert(["node_modules", "build", "installers", "pnpm"].every(entry), "The same kinds of files are found on it");
    assert($('[data-tab="docker"]').hidden, "Docker Desktop is left out for a drive");
    assert(S.disk.total < 100e6 && $("#usedOf").textContent.includes("MB") || S.disk.total >= 1e9, "The capacity shown is the drive's");
    assert(!$("#cleanView").innerText.includes("~/" + S.drive.path), "Paths on a drive aren't shown as home folder paths");
    await capture("drive");

    document.querySelector('[data-tab="explore"]').click();
    assert(EX.root.n === "SSD" && EX.root.path === S.drive.path && document.querySelectorAll("#tm .tile").length > 0, "The map starts at the drive");
    await capture("explore");
    document.querySelector('[data-tab="clean"]').click();

    for (const rec of ["node_modules", "installers"]) { open(rec); box(entry(rec)).click(); }
    $("#reviewBtn").click();
    const asked = await confirmed();
    assert(asked.includes("Deleted") && asked.includes("Moved to the Trash"), "The dialog says how each item goes");
    assert(!S.result.errors.length && S.result.deleted > 1e6 && S.result.trashed > 2e7, "Both were cleared: " + JSON.stringify(S.result.errors));
    assert(!entry("node_modules") && !entry("installers"), "They are gone from the list");
    assert(S.entries.get(trashKey()).path.includes(".Trashes/"), "The Trash is the drive's own");
    assert(Math.abs(S.disk.total - S.disk.free - S.disk.held - usedNow()) < 1, "The figures are the drive's after the cleanup");
    assert(Math.abs(S.result.gained - S.result.deleted) < 4e6, "What was deleted is what became available: " + JSON.stringify(S.result));
    assert(chips()[1].textContent.includes(fmt(availableOn(S.disk))), "The drive's chip agrees with the figure under it");
    await capture("result");
    document.querySelector('[data-act="emptytrash"]').click();
    assert((await confirmed()).includes("SSD"), "Emptying names the drive");
    assert(!S.result.errors.length && Math.abs(S.result.gained - 40e6) < 4e6, "Emptying the drive's Trash gives the space back: " + JSON.stringify(S.result));

    chips()[0].click();
    assert(!S.drive && S.phase === "ready" && JSON.stringify([...S.entries.keys()]) === mac && S.sel.has(cache.key), "The Mac's results and selection are still there, without a rescan");
    assert(!$('[data-tab="docker"]').hidden, "And so is the Docker tab");
    chips()[1].click();
    assert(bar.shownUsed === usedNow(), "The figure doesn't count through from the other disk's");
    assert(S.phase === "ready" && S.report.drive && !entry("node_modules"), "So are the drive's, as they were after the cleanup");

    const gone = S.drive;
    await invoke("dev_report", { text: JSON.stringify({ status: "unplug" }) });
    await wait(() => !S.drive, "the drive to be noticed missing");
    assert($("#drives").hidden && $("#status").textContent.includes("“SSD” was disconnected"), "Unplugging it goes back to the Mac and says so");
    let refused = "";
    try { await invoke("scan", { drive: gone.id, onProgress: new TAURI.core.Channel() }); } catch (e) { refused = String(e); }
    assert(refused.includes("isn't connected"), "A drive that has gone can't be scanned");
    const ch = new TAURI.core.Channel();
    const events = [];
    ch.onmessage = (e) => events.push(e);
    const left = await invoke("clean", { drive: gone.id, keys: ["pnpm|" + gone.path + "/.pnpm-store"], onProgress: ch });
    assert(left.failed === 1 && left.deleted === 0, "Nor cleared: it isn't taken for already gone");

    assert(document.documentElement.scrollWidth <= innerWidth, "No horizontal overflow");
    assert(errors.length === 0, "No errors in the window: " + errors.join("; "));
    await invoke("dev_report", { text: JSON.stringify({ status: "passed", checks }) });
  } catch (error) {
    await invoke("dev_report", { text: JSON.stringify({ status: "failed", checks, errors, error: String(error), stack: error.stack, body: document.body.innerText.slice(0, 4000) }) });
  }
})();
