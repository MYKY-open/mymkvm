//! egui control console: VM list + editor, pool/GC tab, QEMU build tab, preflight banner.
//! All blocking work (build, GC, fold, import/export, start/stop) runs on worker threads
//! and reports back through an mpsc channel polled in `update`.

use crate::guest_agent;
use crate::paths::Paths;
use crate::pool::fold::ResizeOutcome;
use crate::pool::img::resolve_qemu_img;
use crate::pool::{Pool, PoolStats, LiveVm};
use crate::preflight::{self, Check, Level, UiPrefs};
use crate::qemu::build::{self, BuildOptions};
use crate::qemu::firmware::{self, FirmwareState};
use crate::qemu::probe;
use crate::qemu::recipe::{self, Recipe, RefChoice};
use crate::qemu::run::{self, RunCtx};
use crate::qmp;
use crate::vm::{self, DiskCfg, DiskKind, VmMeta, VmState};
use eframe::egui;
use std::collections::HashMap;
use std::fs;
use std::sync::atomic::{AtomicI32, Ordering};
use std::sync::mpsc::{Receiver, Sender};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::Duration;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Tab {
    Vms,
    Pool,
    Build,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum IoMode {
    Import,
    Export,
}

struct IoDialog {
    disk_id: String,
    disk_name: String,
    mode: IoMode,
    path: String,
    qcow2: bool,
}

struct NewVmForm {
    name: String,
    arch: String,
    vcpus: u32,
    ram_mb: u64,
}

struct VmRuntime {
    state: VmState,
    exited: Arc<(Mutex<bool>, Condvar)>,
    pid: Arc<AtomicI32>,
    live: Option<LiveVm>,
    _lock: Option<crate::fsutil::PoolLock>,
}

enum Ev {
    Started { vmid: String, res: Result<Box<LiveVm>, String> },
    Stopped { vmid: String },
    VmExited { vmid: String, code: i32 },
    FoldDone { vmid: String, res: Result<String, String> },
    GcDone(Result<String, String>),
    StatsReady(PoolStats),
    BuildLog(String),
    BuildDone(Result<String, String>),
    FirmwareLog(String),
    FirmwareDone(Result<String, String>),
    ImportDone { disk: String, res: Result<(String, bool), String> },
    TrimDone { disk: String, res: Result<(String, Vec<String>), String> },
    UdevDone(Result<String, String>),
    ExportDone { res: Result<String, String> },
    ResizeDone { disk: String, res: Result<String, String> },
}

pub struct App {
    paths: Paths,
    pool: Pool,
    vms: Vec<VmMeta>,
    selected: Option<String>,
    draft: Option<VmMeta>,
    draft_dirty: bool,
    tab: Tab,
    runtimes: HashMap<String, VmRuntime>,
    stats: PoolStats,
    stats_busy: bool,
    tx: Sender<Ev>,
    rx: Receiver<Ev>,
    // build tab
    build_ref: RefChoice,
    build_arches: Vec<String>,
    build_log: Vec<String>,
    building: bool,
    firmware_state: Option<FirmwareState>,
    firmware_busy: bool,
    recipe: Option<Recipe>,
    /// arch -> `qemu-system-<arch> -machine help` parsed list (lazy).
    machine_cache: HashMap<String, Vec<(String, String)>>,
    build_opts: BuildOptions,
    autogc: crate::pool::AutoGcConfig,
    /// fresh pool (no manifest yet): ask which storage mode to use
    ask_pool_mode: bool,
    trim_busy: bool,
    /// Pool-level named disks (managed in the Pool tab).
    disks: Vec<crate::pool::PoolDisk>,
    new_disk_name: String,
    new_disk_gb: f64,
    disk_clone: Option<(String, String)>,
    disk_rename: Option<(String, String)>,
    disk_delete: Option<String>,
    disk_resize_draft: HashMap<String, f64>,
    usb_picker: bool,
    udev_busy: bool,
    // pool tab
    gc_busy: bool,
    // dialogs
    preflight: Vec<Check>,
    prefs: UiPrefs,
    show_preflight: bool,
    status: Vec<String>,
    error: Option<String>,
    new_vm: Option<NewVmForm>,
    snapshot_name: String,
    clone_of: Option<String>,
    clone_name: String,
    io_dialog: Option<IoDialog>,
    confirm_delete: Option<String>,
    confirm_rollback: Option<String>,
}

fn fmt_bytes(b: u64) -> String {
    const U: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    let mut v = b as f64;
    let mut i = 0;
    while v >= 1024.0 && i < U.len() - 1 {
        v /= 1024.0;
        i += 1;
    }
    if i == 0 {
        format!("{b} {}", U[0])
    } else {
        format!("{v:.2} {}", U[i])
    }
}

fn wait_exit(exited: &Arc<(Mutex<bool>, Condvar)>, dur: Duration) -> bool {
    let (m, cv) = &**exited;
    let guard = m.lock().unwrap();
    if *guard {
        return true;
    }
    let (guard, _) = cv.wait_timeout(guard, dur).unwrap();
    *guard
}

impl App {
    pub fn new(cc: &eframe::CreationContext<'_>, paths: Paths) -> Result<App, String> {
        paths.create_all().map_err(|e| format!("create data dirs: {e}"))?;
        let fresh_pool = !paths.pool().join("manifest").is_file();
        let pool = Pool::open_or_init(&paths.data)?;
        let (tx, rx) = std::sync::mpsc::channel();
        let prefs = preflight::load_prefs(&paths);
        let recipe = recipe::read_recipe(&paths);
        // no guest arch is preselected: the user must tick what to build
        let build_arches: Vec<String> = Vec::new();
        let arches_for_pre: Vec<String> = recipe.as_ref().map(|r| r.arches.clone()).unwrap_or_default();
        let preflight = preflight::run_checks(&paths, &arches_for_pre);
        let firmware_state = firmware::read_state(&paths);
        let build_opts = build::load_options(&paths);
        let autogc = crate::pool::load_auto_gc(&paths);
        let show_preflight = !preflight::visible_warnings(&preflight, &prefs).is_empty();
        let disks = pool.list_disks();

        let mut app = App {
            vms: pool.list_vms().unwrap_or_default(),
            selected: None,
            draft: None,
            draft_dirty: false,
            tab: Tab::Vms,
            runtimes: HashMap::new(),
            stats: PoolStats::default(),
            stats_busy: false,
            tx,
            rx,
            build_ref: if recipe.as_ref().map(|r| r.ref_kind == "main").unwrap_or(false) {
                RefChoice::GitMain
            } else {
                RefChoice::LatestRelease
            },
            build_arches,
            build_log: Vec::new(),
            building: false,
            firmware_state,
            firmware_busy: false,
            recipe,
            machine_cache: HashMap::new(),
            build_opts,
            autogc,
            ask_pool_mode: fresh_pool,
            trim_busy: false,
            disks,
            new_disk_name: String::new(),
            new_disk_gb: 20.0,
            disk_clone: None,
            disk_rename: None,
            disk_delete: None,
            disk_resize_draft: HashMap::new(),
            usb_picker: false,
            udev_busy: false,
            gc_busy: false,
            preflight,
            prefs,
            show_preflight,
            status: Vec::new(),
            error: None,
            new_vm: None,
            snapshot_name: String::new(),
            clone_of: None,
            clone_name: String::new(),
            io_dialog: None,
            confirm_delete: None,
            confirm_rollback: None,
            paths,
            pool,
        };
        cc.egui_ctx.set_visuals(egui::Visuals::dark());
        // kick off the initial pool stats scan so the Pool tab is populated right away
        app.refresh_stats_async();
        Ok(app)
    }

    fn msg(&mut self, s: impl Into<String>) {
        let s = s.into();
        self.status.push(s);
        if self.status.len() > 100 {
            let drop = self.status.len() - 100;
            self.status.drain(..drop);
        }
    }

    fn set_error(&mut self, s: impl Into<String>) {
        self.error = Some(s.into());
    }

    fn refresh_vms(&mut self) {
        self.vms = self.pool.list_vms().unwrap_or_default();
        self.disks = self.pool.list_disks();
        if let Some(sel) = &self.selected {
            if !self.vms.iter().any(|v| &v.id == sel) {
                self.selected = None;
                self.draft = None;
            }
        }
    }

    fn refresh_stats_async(&mut self) {
        if self.stats_busy {
            return;
        }
        self.stats_busy = true;
        let pool = self.pool.clone();
        let tx = self.tx.clone();
        thread::spawn(move || {
            let st = pool.stats().unwrap_or_default();
            let _ = tx.send(Ev::StatsReady(st));
        });
    }

    fn refresh_preflight(&mut self) {
        let arches = self.recipe.as_ref().map(|r| r.arches.clone()).unwrap_or_default();
        self.preflight = preflight::run_checks(&self.paths, &arches);
        self.show_preflight = !preflight::visible_warnings(&self.preflight, &self.prefs).is_empty();
    }

    fn vm_state(&self, vmid: &str) -> VmState {
        self.runtimes.get(vmid).map(|r| r.state).unwrap_or(VmState::Stopped)
    }

    fn any_vm_running(&self) -> bool {
        self.runtimes.values().any(|r| r.state.is_running())
    }

    fn select_vm(&mut self, vmid: &str) {
        self.selected = Some(vmid.to_string());
        self.draft = self.pool.read_meta(vmid).ok();
        self.draft_dirty = false;
        self.snapshot_name.clear();
    }

    // ---------- lifecycle ----------

    fn start_vm(&mut self, vmid: &str) {
        if self.vm_state(vmid).is_running() {
            return;
        }
        // Start what the user sees: persist pending editor changes (ISO path, boot order, ...) first.
        if self.draft.as_ref().map(|d| d.id == vmid).unwrap_or(false) && self.draft_dirty {
            if let Err(e) = self.save_draft() {
                return self.set_error(e);
            }
        }
        let meta = match self.pool.read_meta(vmid) {
            Ok(m) => m,
            Err(e) => return self.set_error(e),
        };
        let ctx = RunCtx::for_vm(&self.paths, vmid);
        let argv = match run::build_argv(&self.paths, &meta, &ctx) {
            Ok(a) => a,
            Err(e) => return self.set_error(format!("cannot start VM: {e}")),
        };
        let pin = run::pin_plan(&meta);
        let mut qenv: Vec<(String, String)> = Vec::new();
        match meta.window_scale.trim() {
            "pixel" => qenv.push(("MYMKVM_SDL_SCALE".into(), "pixel".into())),
            "integer" => qenv.push(("MYMKVM_SDL_SCALE".into(), "integer".into())),
            _ => {}
        }
        let _ = fs::create_dir_all(self.paths.logs());
        let _ = fs::remove_file(&ctx.qmp_socket);
        let _ = fs::remove_file(&ctx.qga_socket);
        let lock = match crate::fsutil::PoolLock::try_shared(&self.paths.data) {
            Ok(l) => l,
            Err(e) => return self.set_error(format!("pool lock: {e}")),
        };
        let exited = Arc::new((Mutex::new(false), Condvar::new()));
        let pid = Arc::new(AtomicI32::new(0));
        self.runtimes.insert(
            vmid.to_string(),
            VmRuntime { state: VmState::Starting, exited: exited.clone(), pid: pid.clone(), live: None, _lock: Some(lock) },
        );
        let pool = self.pool.clone();
        let tx = self.tx.clone();
        let vmid_s = vmid.to_string();
        let pid2 = pid.clone();
        let exited2 = exited.clone();
        thread::spawn(move || {
            let live = match pool.start_live(&vmid_s) {
                Ok(l) => l,
                Err(e) => {
                    let _ = tx.send(Ev::Started { vmid: vmid_s, res: Err(e) });
                    return;
                }
            };
            let mut child = match run::spawn_qemu_with_env(&argv, &qenv) {
                Ok(c) => c,
                Err(e) => {
                    live.stop();
                    let _ = tx.send(Ev::Started { vmid: vmid_s, res: Err(e) });
                    return;
                }
            };
            pid2.store(child.id() as i32, Ordering::SeqCst);
            if !pin.is_empty() {
                run::pin_vcpu_threads(child.id() as i32, pin);
            }
            let _ = tx.send(Ev::Started { vmid: vmid_s.clone(), res: Ok(Box::new(live)) });
            let code = child.wait().ok().and_then(|s| s.code()).unwrap_or(-1);
            {
                let (m, cv) = &*exited2;
                *m.lock().unwrap() = true;
                cv.notify_all();
            }
            let _ = tx.send(Ev::VmExited { vmid: vmid_s, code });
        });
        self.msg(format!("starting {}...", meta.name));
    }

    fn stop_vm(&mut self, vmid: &str, force: bool) {
        let Some(rt) = self.runtimes.get_mut(vmid) else { return };
        if rt.state != VmState::Running {
            return;
        }
        rt.state = VmState::Stopping;
        let pid = rt.pid.load(Ordering::SeqCst);
        let exited = rt.exited.clone();
        let meta = self.pool.read_meta(vmid).ok();
        let qga = guest_agent::socket_path(&self.paths.data, vmid);
        let qmp_sock = self.paths.run().join(format!("{vmid}.qmp"));
        let tx = self.tx.clone();
        let vmid_s = vmid.to_string();
        thread::spawn(move || {
            if force {
                unsafe {
                    libc::kill(pid, libc::SIGKILL);
                }
            } else {
                let mut asked = false;
                if meta.as_ref().map(|m| m.guest_agent).unwrap_or(false) && guest_agent::ping(&qga) {
                    if guest_agent::shutdown(&qga).is_ok() {
                        asked = true;
                    }
                }
                if !asked {
                    let _ = qmp::system_powerdown(&qmp_sock, Duration::from_secs(5));
                }
                if !wait_exit(&exited, Duration::from_secs(20)) {
                    unsafe {
                        libc::kill(pid, libc::SIGTERM);
                    }
                    if !wait_exit(&exited, Duration::from_secs(5)) {
                        unsafe {
                            libc::kill(pid, libc::SIGKILL);
                        }
                        wait_exit(&exited, Duration::from_secs(5));
                    }
                }
            }
            let _ = tx.send(Ev::Stopped { vmid: vmid_s });
        });
    }

    fn on_vm_exited(&mut self, vmid: String, code: i32) {
        if let Some(rt) = self.runtimes.get_mut(&vmid) {
            rt.state = VmState::Folding;
            if let Some(live) = rt.live.take() {
                live.stop();
            }
            rt._lock = None;
        }
        self.msg(format!("vm {vmid} exited (code {code}); folding delta"));
        let pool = self.pool.clone();
        let tx = self.tx.clone();
        let vmid2 = vmid.clone();
        let agcfg = self.autogc.clone();
        thread::spawn(move || {
            let res = pool.fold_vm(&vmid2).map(|r| {
                let mut m = format!(
                    "folded {} disk(s): {} records, {} new objects, {} rechunked",
                    r.disks.len(),
                    r.disks.iter().map(|d| d.records).sum::<u64>(),
                    r.new_objects,
                    fmt_bytes(r.bytes_rechunked)
                );
                match pool.auto_gc_if_needed(&agcfg) {
                    Ok(Some(g)) => m.push_str(&format!(
                        " · auto-GC swept {} objects ({})",
                        g.swept_objects,
                        fmt_bytes(g.swept_bytes)
                    )),
                    Ok(None) => {}
                    Err(e) => m.push_str(&format!(" · auto-GC failed: {e}")),
                }
                m
            });
            let _ = tx.send(Ev::FoldDone { vmid: vmid2, res });
        });
    }

    // ---------- actions ----------

    fn save_draft(&mut self) -> Result<(), String> {
        let Some(mut draft) = self.draft.clone() else { return Ok(()) };
        if draft.name.trim().is_empty() {
            return Err("VM name must not be empty".into());
        }
        match crate::net::validate_all(&draft.hostfwd) {
            Ok(h) => draft.hostfwd = h,
            Err(e) => return Err(format!("hostfwd: {e}")),
        }
        for d in &draft.disks {
            if d.kind == DiskKind::Image && d.path.trim().is_empty() {
                return Err("image disk needs a path".into());
            }
        }
        self.pool.validate_attachments(&draft)?;
        if self.vm_state(&draft.id).is_running() {
            return Err("stop the VM before changing its config".into());
        }
        // pool disk sizes are owned by the pool disk meta; mirror them for display
        self.pool.sync_attach_sizes(&mut draft);
        self.pool.save_meta(&draft)?;
        self.draft = Some(draft);
        self.draft_dirty = false;
        self.refresh_vms();
        self.refresh_stats_async();
        self.msg("saved VM config".to_string());
        Ok(())
    }

    fn run_gc(&mut self) {
        if self.gc_busy {
            return;
        }
        if self.any_vm_running() {
            self.set_error("GC is offline only: stop all VMs first");
            return;
        }
        self.gc_busy = true;
        self.msg("GC started (fold + mark + sweep)...");
        let pool = self.pool.clone();
        let tx = self.tx.clone();
        thread::spawn(move || {
            let res = pool.gc().map(|g| {
                format!(
                    "GC done: folded {} disk(s), swept {} objects ({}) / kept {} objects ({}), manifest generation {}",
                    g.fold.disks.len(),
                    g.swept_objects,
                    fmt_bytes(g.swept_bytes),
                    g.kept_objects,
                    fmt_bytes(g.kept_bytes),
                    g.generation
                )
            });
            let _ = tx.send(Ev::GcDone(res));
        });
    }

    fn start_build(&mut self) {
        if self.building {
            return;
        }
        let arches: Vec<String> = vm::ARCHES
            .iter()
            .filter(|(a, _, _)| self.build_arches.iter().any(|x| x == a))
            .map(|(a, _, _)| a.to_string())
            .collect();
        if arches.is_empty() {
            return self.set_error("tick at least one guest arch to build");
        }
        self.building = true;
        self.build_log.clear();
        self.tab = Tab::Build;
        let paths = self.paths.clone();
        let tx = self.tx.clone();
        let choice = self.build_ref;
        thread::spawn(move || {
            let log_tx = tx.clone();
            let log = move |s: String| {
                let _ = log_tx.send(Ev::BuildLog(s));
            };
            let res = (|| -> Result<String, String> {
                let r = recipe::ensure_recipe(&paths, choice, &arches, true, &log)?;
                let r2 = crate::qemu::build::build_all(&paths, &r, &log)?;
                Ok(format!("QEMU {} installed ({})", r2.git_ref, r2.arches.join(", ")))
            })();
            let _ = tx.send(Ev::BuildDone(res));
        });
    }

    fn start_firmware_fetch(&mut self) {
        if self.firmware_busy {
            return;
        }
        self.firmware_busy = true;
        let paths = self.paths.clone();
        let tx = self.tx.clone();
        thread::spawn(move || {
            let log_tx = tx.clone();
            let log = move |s: String| {
                let _ = log_tx.send(Ev::FirmwareLog(s));
            };
            let res = firmware::fetch_edk2(&paths, &log).map(|s| {
                format!("edk2 {}: {} arch blobs installed", s.edk2_release, s.blobs.len())
            });
            let _ = tx.send(Ev::FirmwareDone(res));
        });
    }

    fn create_snapshot(&mut self, vmid: &str) {
        if self.vm_state(vmid).is_running() {
            return self.set_error("snapshots only when the VM is stopped");
        }
        let name = self.snapshot_name.trim().to_string();
        if name.is_empty() {
            return self.set_error("snapshot name required");
        }
        match self.pool.snapshot_create(vmid, &name) {
            Ok(info) => {
                self.msg(format!("snapshot '{name}' created ({} logical)", fmt_bytes(info.size)));
                self.snapshot_name.clear();
            }
            Err(e) => self.set_error(e),
        }
    }

    // ---------- events ----------

    fn poll_events(&mut self, ctx: &egui::Context) {
        let mut got_any = false;
        while let Ok(ev) = self.rx.try_recv() {
            got_any = true;
            match ev {
                Ev::Started { vmid, res } => {
                    if let Some(rt) = self.runtimes.get_mut(&vmid) {
                        match res {
                            Ok(live) => {
                                rt.live = Some(*live);
                                rt.state = VmState::Running;
                                self.msg(format!("vm {vmid} running"));
                            }
                            Err(e) => {
                                self.runtimes.remove(&vmid);
                                self.set_error(format!("start failed: {e}"));
                            }
                        }
                    }
                }
                Ev::Stopped { vmid } => {
                    self.msg(format!("vm {vmid} stop requested/finished"));
                }
                Ev::VmExited { vmid, code } => self.on_vm_exited(vmid, code),
                Ev::FoldDone { vmid, res } => {
                    self.runtimes.remove(&vmid);
                    match res {
                        Ok(m) => self.msg(format!("vm {vmid}: {m}")),
                        Err(e) => self.set_error(format!("fold failed: {e}")),
                    }
                    self.refresh_stats_async();
                }
                Ev::GcDone(res) => {
                    self.gc_busy = false;
                    match res {
                        Ok(m) => self.msg(m),
                        Err(e) => self.set_error(format!("GC failed: {e}")),
                    }
                    if let Ok(p) = Pool::open_or_init(&self.paths.data) {
                        self.pool = p;
                    }
                    self.refresh_stats_async();
                }
                Ev::StatsReady(st) => {
                    self.stats = st;
                    self.stats_busy = false;
                }
                Ev::BuildLog(line) => {
                    self.build_log.push(line);
                    if self.build_log.len() > 4000 {
                        let drop = self.build_log.len() - 4000;
                        self.build_log.drain(..drop);
                    }
                }
                Ev::BuildDone(res) => {
                    self.building = false;
                    // qemu binaries changed: re-probe machine lists
                    self.machine_cache.clear();
                    match res {
                        Ok(m) => self.msg(m),
                        Err(e) => self.set_error(format!("QEMU build failed: {e}")),
                    }
                    self.recipe = recipe::read_recipe(&self.paths);
                    self.refresh_preflight();
                    self.refresh_stats_async();
                }
                Ev::FirmwareLog(line) => {
                    self.build_log.push(line);
                }
                Ev::FirmwareDone(res) => {
                    self.firmware_busy = false;
                    match res {
                        Ok(m) => self.msg(m),
                        Err(e) => self.set_error(format!("firmware fetch failed: {e}")),
                    }
                    self.firmware_state = firmware::read_state(&self.paths);
                    self.refresh_preflight();
                }
                Ev::ImportDone { disk, res } => {
                    match res {
                        Ok((m, resized)) => {
                            self.msg(format!("import into '{disk}': {m}"));
                            if resized {
                                self.msg("pool disk size changed (attachments updated on next save/start)".to_string());
                            }
                        }
                        Err(e) => self.set_error(format!("import failed: {e}")),
                    }
                    self.refresh_vms();
                    if let Some(sel) = self.selected.clone() {
                        // refresh attachment size display
                        if let Some(d) = self.draft.as_mut() {
                            self.pool.sync_attach_sizes(d);
                        }
                        let _ = sel;
                    }
                    self.refresh_stats_async();
                }
                Ev::ExportDone { res } => match res {
                    Ok(m) => self.msg(m),
                    Err(e) => self.set_error(format!("export failed: {e}")),
                },
                Ev::UdevDone(res) => {
                    self.udev_busy = false;
                    match res {
                        Ok(m) => self.msg(m),
                        Err(e) => self.set_error(e),
                    }
                }
                Ev::TrimDone { disk, res } => {
                    self.trim_busy = false;
                    match res {
                        Ok((m, warns)) => {
                            self.msg(format!("trim '{disk}': {m}"));
                            for w in warns {
                                self.msg(format!("  trim warning: {w}"));
                            }
                            self.refresh_stats_async();
                        }
                        Err(e) => self.set_error(format!("trim '{disk}' failed: {e}")),
                    }
                }
                Ev::ResizeDone { disk, res } => {
                    match res {
                        Ok(m) => {
                            self.msg(format!("resize '{disk}': {m}"));
                            self.disk_resize_draft.remove(&disk);
                        }
                        Err(e) => self.set_error(format!("resize failed: {e}")),
                    }
                    self.refresh_vms();
                    self.refresh_stats_async();
                }
            }
        }
        if got_any {
            ctx.request_repaint();
        } else {
            ctx.request_repaint_after(Duration::from_millis(250));
        }
    }

    // ---------- UI: top bar ----------

    fn ui_top(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            ui.heading("mymkvm");
            ui.separator();
            ui.selectable_value(&mut self.tab, Tab::Vms, "VMs");
            ui.selectable_value(&mut self.tab, Tab::Pool, "Pool");
            ui.selectable_value(&mut self.tab, Tab::Build, "QEMU Build");
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                // GC stats indicator (top right)
                let rec = self.stats.gc_recommended();
                let dead_txt = format!("dead {}", fmt_bytes(self.stats.dead_bytes));
                if rec {
                    ui.colored_label(
                        egui::Color32::from_rgb(235, 80, 80),
                        format!("GC needed · {dead_txt}"),
                    )
                    .on_hover_text("Dead objects in the pool. Run GC (Pool tab) while all VMs are stopped.");
                } else {
                    ui.colored_label(egui::Color32::from_rgb(110, 200, 120), format!("GC ok · {dead_txt}"));
                }
                ui.separator();
                ui.label(format!(
                    "pool {phys} / {log} logical · {r:.1}x · {n} obj",
                    phys = fmt_bytes(self.stats.physical),
                    log = fmt_bytes(self.stats.logical),
                    r = self.stats.ratio(),
                    n = self.stats.object_count
                ));
            });
        });
    }

    fn ui_preflight_banner(&mut self, ui: &mut egui::Ui) {
        let warnings = preflight::visible_warnings(&self.preflight, &self.prefs);
        if warnings.is_empty() {
            return;
        }
        egui::Frame::group(ui.style()).fill(egui::Color32::from_rgb(60, 48, 20)).show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.strong("Preflight warnings");
                if ui.button("Re-check").clicked() {
                    self.refresh_preflight();
                }
                if ui.button("Don't show these again").clicked() {
                    for w in &warnings {
                        if !self.prefs.dismissed_preflight.iter().any(|d| d == w.id) {
                            self.prefs.dismissed_preflight.push(w.id.to_string());
                        }
                    }
                    let _ = preflight::save_prefs(&self.paths, &self.prefs);
                    self.show_preflight = false;
                }
                if ui.button("Hide").clicked() {
                    self.show_preflight = false;
                }
            });
            for w in warnings {
                let col = match w.level {
                    Level::Warn => egui::Color32::from_rgb(240, 200, 120),
                    Level::Block => egui::Color32::from_rgb(240, 110, 110),
                    Level::Ok => egui::Color32::from_rgb(140, 220, 150),
                };
                ui.colored_label(col, format!("• {}: {}", w.label, w.detail));
            }
        });
    }

    // ---------- UI: VMs tab ----------

    fn ui_vms(&mut self, ui: &mut egui::Ui) {
        egui::Panel::left("vm_list").resizable(true).default_size(230.0).show(ui, |ui| {
            ui.horizontal(|ui| {
                if ui.button("+ New VM").clicked() {
                    let installed = probe::installed_arches(&self.paths);
                    let arch = installed.first().cloned().unwrap_or_else(|| "x86_64".into());
                    self.new_vm = Some(NewVmForm {
                        name: format!("vm-{}", self.vms.len() + 1),
                        arch,
                        vcpus: vm::host_cpu_topology().0.clamp(1, 64) as u32,
                        ram_mb: 2048,
                    });
                }
                if ui.button("Refresh").clicked() {
                    self.refresh_vms();
                    self.refresh_stats_async();
                }
            });
            ui.separator();
            egui::ScrollArea::vertical().show(ui, |ui| {
                let vms = self.vms.clone();
                for m in vms {
                    let state = self.vm_state(&m.id);
                    let color = match state {
                        VmState::Running => egui::Color32::from_rgb(110, 220, 130),
                        VmState::Stopped => egui::Color32::from_gray(160),
                        _ => egui::Color32::from_rgb(240, 200, 120),
                    };
                    let sel = self.selected.as_deref() == Some(m.id.as_str());
                    ui.horizontal(|ui| {
                        let label = format!("{}  ({})", m.name, m.arch);
                        if ui.selectable_label(sel, egui::RichText::new(label).color(color)).clicked() {
                            self.select_vm(&m.id);
                        }
                    });
                    ui.label(egui::RichText::new(format!("   {} · {}", m.id, state.label())).small().color(color));
                }
            });
        });

        egui::CentralPanel::default_margins().show(ui, |ui| {
            let Some(draft) = self.draft.clone() else {
                ui.label("No VM selected. Create one with '+ New VM'.");
                return;
            };
            let vmid = draft.id.clone();
            let state = self.vm_state(&vmid);
            let running = state.is_running();
            let installed: Vec<String> = probe::installed_arches(&self.paths);

            ui.horizontal(|ui| {
                ui.heading(&draft.name);
                ui.label(format!("id {}", draft.id));
                ui.colored_label(if running { egui::Color32::from_rgb(110, 220, 130) } else { egui::Color32::from_gray(160) }, state.label());
            });
            ui.horizontal(|ui| {
                match state {
                    VmState::Stopped => {
                        if ui.button("Start").clicked() {
                            self.start_vm(&vmid);
                        }
                    }
                    VmState::Running => {
                        if ui.button("Stop").clicked() {
                            self.stop_vm(&vmid, false);
                        }
                        if ui.button("Force stop").clicked() {
                            self.stop_vm(&vmid, true);
                        }
                    }
                    _ => {
                        ui.spinner();
                        ui.label("working...");
                    }
                }
                if ui.add_enabled(!running, egui::Button::new("Save config")).clicked() {
                    if let Err(e) = self.save_draft() {
                        self.set_error(e);
                    }
                }
                if ui
                    .add(egui::Button::new("Create desktop shortcut"))
                    .on_hover_text("writes a .desktop launcher (runs 'mymkvm start <id>') to the applications menu and your desktop")
                    .clicked()
                {
                    if let Some(m) = self.draft.clone() {
                        match crate::desktop::create_shortcut(&self.paths, &m) {
                            Ok(msg) => self.msg(msg),
                            Err(e) => self.set_error(format!("shortcut failed: {e}")),
                        }
                    }
                }
                if ui.add_enabled(!running, egui::Button::new("Delete VM")).clicked() {
                    self.confirm_delete = Some(vmid.clone());
                }
            });
            ui.separator();

            egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
                // probe machine list for the arch shown in the editor (cached)
                let cur_arch = self.draft.as_ref().map(|d| d.arch.clone()).unwrap_or_default();
                if !cur_arch.is_empty() && !self.machine_cache.contains_key(&cur_arch) {
                    let list = probe::machine_types(&self.paths, &cur_arch);
                    self.machine_cache.insert(cur_arch.clone(), list);
                }
                let machines: Vec<(String, String)> = self.machine_cache.get(&cur_arch).cloned().unwrap_or_default();
                // --- draft fields (need mut) ---
                if let Some(d) = self.draft.as_mut() {
                    egui::Grid::new("vm_config").num_columns(2).spacing([12.0, 6.0]).show(ui, |ui| {
                        ui.label("Name");
                        if ui.add_enabled(!running, egui::TextEdit::singleline(&mut d.name)).changed() {
                            self.draft_dirty = true;
                        }
                        ui.end_row();

                        ui.label("Guest arch");
                        ui.horizontal(|ui| {
                            ui.add_enabled_ui(!running, |ui| {
                                egui::ComboBox::from_id_salt("arch_combo")
                                    .selected_text(d.arch.clone())
                                    .show_ui(ui, |ui| {
                                        for a in &installed {
                                            ui.selectable_value(&mut d.arch, a.clone(), a);
                                        }
                                        if installed.is_empty() || !installed.contains(&d.arch) {
                                            let cur = d.arch.clone();
                                            ui.selectable_value(&mut d.arch, cur.clone(), format!("{cur} (not built)"));
                                        }
                                    });
                            });
                            if installed.is_empty() {
                                ui.small("no QEMU built yet — QEMU Build tab");
                            }
                        });
                        ui.end_row();

                        ui.label("Machine");
                        ui.horizontal(|ui| {
                            let def = vm::default_machine(&d.arch);
                            let sel = if d.machine.trim().is_empty() {
                                format!("default ({def})")
                            } else {
                                d.machine.clone()
                            };
                            ui.add_enabled_ui(!running, |ui| {
                                egui::ComboBox::from_id_salt("machine_combo")
                                    .selected_text(sel)
                                    .width(380.0)
                                    .show_ui(ui, |ui| {
                                        ui.selectable_value(&mut d.machine, String::new(), format!("default ({def})"));
                                        for (name, desc) in &machines {
                                            ui.selectable_value(&mut d.machine, name.clone(), format!("{name} — {desc}"));
                                        }
                                    });
                            });
                            if machines.is_empty() {
                                ui.small(format!("default: {def}"));
                            }
                        });
                        ui.end_row();

                        ui.label("CPU model");
                        ui.add_enabled(!running, egui::TextEdit::singleline(&mut d.cpu).hint_text("auto (host on kvm / max)"));
                        ui.end_row();

                        ui.label("RAM (MiB)");
                        ui.add_enabled(!running, egui::DragValue::new(&mut d.ram_mb).range(64..=1 << 20));
                        ui.end_row();

                        ui.label("vCPUs");
                        ui.horizontal(|ui| {
                            ui.add_enabled(!running, egui::DragValue::new(&mut d.vcpus).range(1..=128));
                            ui.add_enabled(!running, egui::Checkbox::new(&mut d.pin_vcpus, "pin to physical cores"));
                            let (cores, threads) = vm::host_cpu_topology();
                            ui.small(format!("host: {cores} cores / {threads} threads"));
                            if d.vcpus as usize > cores && d.vcpus as usize <= threads {
                                ui.colored_label(egui::Color32::from_rgb(240, 200, 120), "> physical cores (uses SMT)");
                            } else if d.vcpus as usize > threads {
                                ui.colored_label(egui::Color32::from_rgb(240, 110, 110), "overcommitted: more vCPUs than host threads");
                            }
                            if d.pin_vcpus {
                                if d.vcpus as usize <= cores {
                                    ui.small(format!("pinned: cpu {:?}", &vm::host_physical_cpus()[..d.vcpus as usize]));
                                } else {
                                    ui.small("not pinned (vCPUs > physical cores)");
                                }
                            }
                        });
                        if !matches!(d.arch.as_str(), "x86_64" | "i386") {
                            ui.small("TCG emulation (no KVM for this arch): 1-2 vCPUs recommended; CPU-bound work is ~10x+ slower than native");
                        }
                        ui.end_row();

                        ui.label("Firmware");
                        ui.horizontal(|ui| {
                            let fw = d.firmware.trim().to_string();
                            let preset = matches!(fw.as_str(), "" | "auto" | "seabios" | "bios" | "ovmf" | "uefi");
                            ui.add_enabled_ui(!running, |ui| {
                                if preset {
                                    let sel = match fw.as_str() {
                                        "seabios" | "bios" => "seabios (BIOS)",
                                        "ovmf" | "uefi" => "ovmf (UEFI, edk2 pflash)",
                                        _ => "auto",
                                    };
                                    egui::ComboBox::from_id_salt("fw_combo").selected_text(sel).show_ui(ui, |ui| {
                                        ui.selectable_value(&mut d.firmware, "auto".into(), "auto (SeaBIOS on x86 / edk2 on arm)");
                                        ui.selectable_value(&mut d.firmware, "seabios".into(), "seabios (BIOS)");
                                        ui.selectable_value(&mut d.firmware, "ovmf".into(), "ovmf (UEFI, edk2 pflash)");
                                        if ui.selectable_value(&mut d.firmware, "/path/to/blob.fd".into(), "custom firmware blob path…").clicked() {
                                            d.firmware = "/path/to/blob.fd".into();
                                        }
                                    });
                                } else {
                                    ui.add(egui::TextEdit::singleline(&mut d.firmware).desired_width(320.0).hint_text("custom firmware blob path (.fd)"));
                                    if ui.button("use preset").clicked() {
                                        d.firmware = "auto".into();
                                    }
                                }
                            });
                            ui.small(firmware_hint(&self.paths, &d));
                        });
                        ui.end_row();

                        ui.label("Disk bus");
                        ui.horizontal(|ui| {
                            ui.add_enabled_ui(!running, |ui| {
                                egui::ComboBox::from_id_salt("disk_bus_combo")
                                    .selected_text(disk_bus_label(&d.disk_bus))
                                    .show_ui(ui, |ui| {
                                        ui.selectable_value(&mut d.disk_bus, "sata".into(), "SATA/AHCI — works out-of-the-box (default on x86)");
                                        ui.selectable_value(&mut d.disk_bus, "virtio".into(), "virtio-blk — fast, needs guest drivers");
                                    });
                            });
                            if d.disk_bus == "sata" && !matches!(d.arch.as_str(), "x86_64" | "i386") {
                                ui.small("sata is x86-only here — virtio is used for other arches");
                            }
                        });
                        ui.end_row();

                        ui.label("Disk flush");
                        ui.horizontal(|ui| {
                            ui.add_enabled_ui(!running, |ui| {
                                egui::ComboBox::from_id_salt("disk_flush_combo")
                                    .selected_text(flush_label(&d.disk_flush))
                                    .show_ui(ui, |ui| {
                                        ui.selectable_value(&mut d.disk_flush, "safe".into(), "safe — fdatasync on every guest flush");
                                        ui.selectable_value(&mut d.disk_flush, "lazy".into(), "lazy — ignore guest flushes (fastest on USB)");
                                        ui.selectable_value(&mut d.disk_flush, "debounce".into(), "debounce — sync at most every 5 s");
                                    });
                            });
                            match d.disk_flush.trim() {
                                "lazy" => {
                                    ui.colored_label(
                                        egui::Color32::from_rgb(240, 200, 120),
                                        "risk: power loss / unplug can lose recently flushed data (guest FS damage possible)",
                                    );
                                }
                                "debounce" => {
                                    ui.colored_label(
                                        egui::Color32::from_rgb(240, 200, 120),
                                        "risk: up to ~5 s of flushed data can be lost on power loss / unplug",
                                    );
                                }
                                _ => {
                                    ui.small("default: durable, but guest flushes stall on slow USB");
                                }
                            }
                        });
                        ui.end_row();

                        ui.label("CD-ROM ISO");
                        ui.horizontal(|ui| {
                            let mut iso = d.cdrom.clone().unwrap_or_default();
                            if ui.add_enabled(!running, egui::TextEdit::singleline(&mut iso).desired_width(300.0).hint_text("path to .iso (optional)")).changed() {
                                d.cdrom = if iso.trim().is_empty() { None } else { Some(iso) };
                            }
                            ui.add_enabled(!running, egui::Checkbox::new(&mut d.boot_cdrom_first, "boot from CD first"));
                        });
                        ui.end_row();

                        ui.label("NIC model");
                        ui.horizontal(|ui| {
                            ui.add_enabled_ui(!running, |ui| {
                                egui::ComboBox::from_id_salt("nic_combo")
                                    .selected_text(nic_model_label(&d.nic_model))
                                    .show_ui(ui, |ui| {
                                        ui.selectable_value(&mut d.nic_model, "e1000e".into(), "e1000e — inbox driver everywhere (default)");
                                        ui.selectable_value(&mut d.nic_model, "e1000".into(), "e1000 — legacy Intel");
                                        ui.selectable_value(&mut d.nic_model, "rtl8139".into(), "rtl8139 — legacy, slowest");
                                        ui.selectable_value(&mut d.nic_model, "virtio".into(), "virtio-net — fastest, needs guest drivers");
                                    });
                            });
                            if d.nic_model == "virtio" {
                                ui.small("Windows has no in-box virtio-net driver -> e1000e");
                            }
                        });
                        ui.end_row();

                        ui.label("Network");
                        ui.horizontal(|ui| {
                            ui.small("slirp NIC (10.0.2.15), hostfwd rules:");
                        });
                        ui.end_row();

                        ui.label("");
                        ui.vertical(|ui| {
                            let mut remove_at: Option<usize> = None;
                            for (i, r) in d.hostfwd.iter_mut().enumerate() {
                                ui.horizontal(|ui| {
                                    ui.add_enabled(!running, egui::TextEdit::singleline(r).desired_width(220.0).hint_text("tcp::2222-:22"));
                                    if ui.add_enabled(!running, egui::Button::new("Remove")).clicked() {
                                        remove_at = Some(i);
                                    }
                                });
                            }
                            if let Some(i) = remove_at {
                                d.hostfwd.remove(i);
                                self.draft_dirty = true;
                            }
                            if ui.add_enabled(!running, egui::Button::new("+ hostfwd")).clicked() {
                                d.hostfwd.push("tcp::2222-:22".into());
                                self.draft_dirty = true;
                            }
                        });
                        ui.end_row();

                        ui.label("USB passthrough");
                        ui.vertical(|ui| {
                            let host = crate::usb::list_devices();
                            let mut remove_at: Option<usize> = None;
                            for (i, r) in d.usb_hosts.iter().enumerate() {
                                ui.horizontal(|ui| {
                                    match crate::qemu::run::parse_usb_spec(r) {
                                        Ok((v, p)) => {
                                            let found = host.iter().find(|h| h.vendor_id == v && h.product_id == p);
                                            match found {
                                                Some(h) => {
                                                    ui.label(format!("{} ({:04x}:{:04x})", h.short_name(), v, p));
                                                    if h.accessible {
                                                        ui.colored_label(egui::Color32::from_rgb(110, 200, 120), "ready");
                                                    } else {
                                                        ui.colored_label(
                                                            egui::Color32::from_rgb(240, 200, 120),
                                                            "no access — install udev rule",
                                                        );
                                                    }
                                                    let note = h.driver_note();
                                                    if !note.is_empty() {
                                                        ui.small(note);
                                                    }
                                                }
                                                None => {
                                                    ui.label(format!("{:04x}:{:04x}", v, p));
                                                    ui.small("not plugged in");
                                                }
                                            }
                                        }
                                        Err(_) => {
                                            ui.colored_label(egui::Color32::from_rgb(240, 110, 110), format!("invalid entry '{r}'"));
                                        }
                                    }
                                    if ui.add_enabled(!running, egui::Button::new("Remove")).clicked() {
                                        remove_at = Some(i);
                                    }
                                });
                            }
                            if let Some(i) = remove_at {
                                d.usb_hosts.remove(i);
                                self.draft_dirty = true;
                            }
                            ui.horizontal(|ui| {
                                if ui.add_enabled(!running, egui::Button::new("+ add usb device")).clicked() {
                                    self.usb_picker = true;
                                }
                                let pairs: Vec<(u16, u16)> =
                                    d.usb_hosts.iter().filter_map(|s| crate::qemu::run::parse_usb_spec(s).ok()).collect();
                                if ui
                                    .add_enabled(!pairs.is_empty() && !self.udev_busy, egui::Button::new("Install udev rule"))
                                    .on_hover_text("one-time: grant your user rw access to these USB devices (asks for admin via pkexec)")
                                    .clicked()
                                {
                                    self.udev_busy = true;
                                    let paths = self.paths.clone();
                                    let tx = self.tx.clone();
                                    thread::spawn(move || {
                                        let res = crate::usb::install_udev_rules(&paths, &pairs);
                                        let _ = tx.send(Ev::UdevDone(res));
                                    });
                                }
                                if self.udev_busy {
                                    ui.spinner();
                                }
                            });
                            ui.small("usb-host on a USB3 controller; udev rule grants the session user access to /dev/bus/usb/...");
                        });
                        ui.end_row();

                        ui.label("Extra QEMU args");
                        ui.vertical(|ui| {
                            let mut remove_at: Option<usize> = None;
                            for (i, r) in d.extra_args.iter_mut().enumerate() {
                                ui.horizontal(|ui| {
                                    ui.add_enabled(!running, egui::TextEdit::singleline(r).desired_width(260.0).hint_text("-no-reboot"));
                                    if ui.add_enabled(!running, egui::Button::new("Remove")).clicked() {
                                        remove_at = Some(i);
                                    }
                                });
                            }
                            if let Some(i) = remove_at {
                                d.extra_args.remove(i);
                                self.draft_dirty = true;
                            }
                            if ui.add_enabled(!running, egui::Button::new("+ arg")).clicked() {
                                d.extra_args.push(String::new());
                                self.draft_dirty = true;
                            }
                            ui.small("appended verbatim to the qemu command line");
                        });
                        ui.end_row();

                        ui.label("GPU");
                        ui.horizontal(|ui| {
                            ui.add_enabled_ui(!running, |ui| {
                                egui::ComboBox::from_id_salt("gpu_combo")
                                    .selected_text(gpu_label(&d.gpu))
                                    .show_ui(ui, |ui| {
                                        ui.selectable_value(&mut d.gpu, "std".into(), "std VGA — works everywhere, best for Windows");
                                        ui.selectable_value(&mut d.gpu, "virtio".into(), "virtio-gpu(-vga) — Linux drivers, faster 2D");
                                        ui.selectable_value(&mut d.gpu, "virtio-gl".into(), "virtio-gpu-gl — virgl 3D (Linux + OpenGL)");
                                        ui.selectable_value(&mut d.gpu, "vmware".into(), "VMware SVGA — needs guest driver");
                                        ui.selectable_value(&mut d.gpu, "ramfb".into(), "ramfb — simple framebuffer");
                                        ui.selectable_value(&mut d.gpu, "none".into(), "none — no display device");
                                    });
                            });
                            if d.gpu == "virtio-gl" {
                                ui.small("forces OpenGL display (gl=on)");
                            }
                        });
                        ui.end_row();

                        ui.label("Display");
                        ui.horizontal(|ui| {
                            ui.add_enabled_ui(!running, |ui| {
                                egui::ComboBox::from_id_salt("display_combo")
                                    .selected_text(display_label(&d.display))
                                    .show_ui(ui, |ui| {
                                        ui.selectable_value(&mut d.display, "sdl".into(), "SDL window (Wayland)");
                                        ui.selectable_value(&mut d.display, "sdl-gl".into(), "SDL window + OpenGL (virgl)");
                                        ui.selectable_value(&mut d.display, "none".into(), "none (headless — use serial log)");
                                    });
                            });
                            if d.display == "none" && !d.serial {
                                ui.small("tick Serial console to see output");
                            }
                        });
                        ui.end_row();

                        ui.label("Window scale");
                        ui.horizontal(|ui| {
                            ui.add_enabled_ui(!running, |ui| {
                                egui::ComboBox::from_id_salt("win_scale_combo")
                                    .selected_text(window_scale_label(&d.window_scale))
                                    .show_ui(ui, |ui| {
                                        ui.selectable_value(&mut d.window_scale, "fit".into(), "fit window (stretch / letterbox)");
                                        ui.selectable_value(&mut d.window_scale, "pixel".into(), "pixel perfect 1:1 (centred, no scaling)");
                                        ui.selectable_value(&mut d.window_scale, "integer".into(), "integer scaling (1x/2x/3x, centred)");
                                    });
                            });
                            if d.window_scale != "fit" {
                                ui.small("works on both SDL 2D and SDL+OpenGL (virgl) displays; needs the patched QEMU (rebuilt by Build/Update QEMU)");
                            }
                        });
                        ui.end_row();

                        ui.label("Audio");
                        ui.add_enabled(!running, egui::Checkbox::new(&mut d.audio, "SDL audio (default off)"));
                        ui.end_row();

                        ui.label("Input");
                        ui.horizontal(|ui| {
                            ui.add_enabled_ui(!running, |ui| {
                                egui::ComboBox::from_id_salt("input_combo")
                                    .selected_text(input_label(&d.input))
                                    .show_ui(ui, |ui| {
                                        ui.selectable_value(&mut d.input, "auto".into(), "auto (PS/2 on x86, USB kbd+tablet elsewhere)");
                                        ui.selectable_value(&mut d.input, "ps2".into(), "PS/2 / machine default only");
                                        ui.selectable_value(&mut d.input, "usb".into(), "USB keyboard + tablet");
                                    });
                            });
                            if d.input.trim() == "ps2" && !matches!(d.arch.as_str(), "x86_64" | "i386") {
                                ui.colored_label(
                                    egui::Color32::from_rgb(240, 200, 120),
                                    "this machine has no PS/2 — firmware/GRUB menus may not be usable",
                                );
                            }
                        });
                        ui.end_row();

                        ui.label("Serial console");
                        ui.horizontal(|ui| {
                            ui.add_enabled_ui(!running, |ui| {
                                egui::ComboBox::from_id_salt("serial_mode_combo")
                                    .selected_text(serial_mode_label(d.serial_mode()))
                                    .show_ui(ui, |ui| {
                                        ui.selectable_value(&mut d.serial_mode, "off".into(), "off");
                                        ui.selectable_value(&mut d.serial_mode, "file".into(), "log to file");
                                        ui.selectable_value(&mut d.serial_mode, "window".into(), "QEMU text-console window (vc)");
                                    });
                            });
                            match d.serial_mode() {
                                "file" => {
                                    ui.small(self.paths.logs().join(format!("{vmid}-serial.log")).display().to_string());
                                }
                                "window" => {
                                    ui.small("opens a second QEMU window with the serial console");
                                }
                                _ => {}
                            }
                        });
                        ui.end_row();

                        ui.label("Guest agent");
                        ui.add_enabled(!running, egui::Checkbox::new(&mut d.guest_agent, "virtio-serial channel (needs an agent in the guest)"));
                        ui.end_row();
                    });
                }
                // Any field changed (name, RAM, ISO path, boot order, ...) counts as pending edits.
                if let Some(d) = &self.draft {
                    self.draft_dirty = self.pool.read_meta(&d.id).map(|saved| &saved != d).unwrap_or(true);
                }

                ui.separator();
                ui.strong("Disks");

                // disks table: editing sizes only while stopped
                let mut disk_action: Option<(usize, DiskAction)> = None;
                let disk_count = self.draft.as_ref().map(|d| d.disks.len()).unwrap_or(0);
                let pool_disks = self.disks.clone();
                for i in 0..disk_count {
                    let dcfg = self.draft.as_ref().unwrap().disks[i].clone();
                    ui.horizontal(|ui| match dcfg.kind.clone() {
                        DiskKind::Pool => {
                            ui.label(format!("disk{i}"));
                            let cur = pool_disks.iter().find(|p| p.id == dcfg.disk);
                            let sel_text = match cur {
                                Some(p) => format!("{} · {} GiB", p.name, (p.size_mb as f64 / 1024.0).round()),
                                None => "(pick a pool disk)".to_string(),
                            };
                            egui::ComboBox::from_id_salt(format!("disk_pick_{i}"))
                                .selected_text(egui::RichText::new(sel_text).color(if cur.is_some() { ui.visuals().text_color() } else { egui::Color32::from_rgb(240, 200, 120) }))
                                .width(240.0)
                                .show_ui(ui, |ui| {
                                    if pool_disks.is_empty() {
                                        ui.label("no pool disks yet — create one in the Pool tab");
                                    }
                                    for p in &pool_disks {
                                        let used_elsewhere = dcfg.disk != p.id
                                            && self.draft.as_ref().map(|d| d.disks.iter().any(|x| x.kind == DiskKind::Pool && x.disk == p.id)).unwrap_or(false);
                                        let lbl = format!("{} · {} GiB{}", p.name, (p.size_mb as f64 / 1024.0).round(), if p.cloned_from.is_empty() { String::new() } else { format!(" · clone of {}", p.cloned_from) });
                                        if ui.add_enabled(!used_elsewhere, egui::Button::selectable(dcfg.disk == p.id, lbl)).clicked() {
                                            if let Some(d) = self.draft.as_mut() {
                                                d.disks[i].disk = p.id.clone();
                                                d.disks[i].size_mb = p.size_mb;
                                            }
                                        }
                                    }
                                });
                            if dcfg.readonly {
                                ui.label("read-only");
                            } else if let Some(p) = cur {
                                let users = self.pool.disk_attached_by(&p.id);
                                let others = users.iter().filter(|(v, k, _)| !(v.as_str() == vmid.as_str() && *k == i)).count();
                                if others > 0 {
                                    ui.colored_label(egui::Color32::from_rgb(240, 200, 120), format!("shared with {} other VM attachment(s)", others));
                                }
                            }
                            let mut ro = dcfg.readonly;
                            if ui.add_enabled(!running && cur.is_some(), egui::Checkbox::new(&mut ro, "ro")).on_hover_text("Attach read-only: several running VMs may attach this disk at the same time; the guest cannot write it.").changed() {
                                if let Some(d) = self.draft.as_mut() {
                                    d.disks[i].readonly = ro;
                                }
                            }
                            if cur.is_some() && !running && !dcfg.disk.is_empty() {
                                if ui.button("Import image…").on_hover_text("Replace this pool disk's content from a raw/qcow2 image (offline; changes the disk for every VM attaching it)").clicked() {
                                    disk_action = Some((i, DiskAction::Import));
                                }
                                if ui.button("Export…").on_hover_text("Write this pool disk out to a raw/qcow2 file").clicked() {
                                    disk_action = Some((i, DiskAction::Export));
                                }
                            }
                            if i == disk_count - 1 && ui.add_enabled(!running, egui::Button::new("Remove")).clicked() {
                                disk_action = Some((i, DiskAction::Remove));
                            }
                        }
                        DiskKind::Image => {
                            ui.label(format!("disk{i} [image file]"));
                            if let Some(d) = self.draft.as_mut() {
                                ui.add_enabled(!running, egui::TextEdit::singleline(&mut d.disks[i].path).desired_width(320.0).hint_text("path to raw/qcow2"));
                            }
                            if i == disk_count - 1 && ui.add_enabled(!running, egui::Button::new("Remove")).clicked() {
                                disk_action = Some((i, DiskAction::Remove));
                            }
                        }
                    });
                    let dnow = self.draft.as_ref().unwrap().disks[i].clone();
                    if dnow.disk != dcfg.disk || dnow.readonly != dcfg.readonly || dnow.path != dcfg.path {
                        self.draft_dirty = true;
                    }
                    if dnow.kind == DiskKind::Pool && dnow.disk.is_empty() {
                        ui.horizontal(|ui| {
                            ui.add_space(8.0);
                            ui.colored_label(egui::Color32::from_rgb(240, 200, 120), "no pool disk selected — create one in the Pool tab, then pick it here");
                        });
                    } else if dnow.kind == DiskKind::Pool && dnow.readonly {
                        ui.horizontal(|ui| {
                            ui.add_space(8.0);
                            ui.small("read-only view: several VMs may attach it at once; writes are rejected");
                        });
                    }
                }
                match disk_action {
                    Some((i, DiskAction::Import)) => {
                        let d = self.draft.as_ref().unwrap().disks[i].clone();
                        let name = self.disks.iter().find(|p| p.id == d.disk).map(|p| p.name.clone()).unwrap_or_else(|| d.disk.clone());
                        self.io_dialog = Some(IoDialog { disk_id: d.disk, disk_name: name, mode: IoMode::Import, path: String::new(), qcow2: true });
                    }
                    Some((i, DiskAction::Export)) => {
                        let d = self.draft.as_ref().unwrap().disks[i].clone();
                        let name = self.disks.iter().find(|p| p.id == d.disk).map(|p| p.name.clone()).unwrap_or_else(|| d.disk.clone());
                        self.io_dialog = Some(IoDialog {
                            disk_id: d.disk,
                            disk_name: name.clone(),
                            mode: IoMode::Export,
                            path: format!("{name}.raw"),
                            qcow2: true,
                        });
                    }
                    Some((i, DiskAction::Remove)) => {
                        if let Some(d) = self.draft.as_mut() {
                            d.disks.remove(i);
                            self.draft_dirty = true;
                            self.msg("disk detached from draft (save to apply; the pool disk itself stays)");
                        }
                    }
                    None => {}
                }
                ui.horizontal(|ui| {
                    let first_free = self.disks.iter().find(|p| self.draft.as_ref().map(|d| !d.disks.iter().any(|x| x.kind == DiskKind::Pool && x.disk == p.id)).unwrap_or(true));
                    let can_attach = !running && first_free.is_some();
                    if ui.add_enabled(can_attach, egui::Button::new("+ attach pool disk")).clicked() {
                        if let Some(p) = first_free {
                            let pid = p.id.clone();
                            let sz = p.size_mb;
                            if let Some(d) = self.draft.as_mut() {
                                let mut c = DiskCfg::attach(pid);
                                c.size_mb = sz;
                                d.disks.push(c);
                            }
                            self.draft_dirty = true;
                        }
                    }
                    if ui.add_enabled(!running, egui::Button::new("+ image disk")).clicked() {
                        if let Some(d) = self.draft.as_mut() {
                            d.disks.push(DiskCfg::image("images/disk.qcow2"));
                            self.draft_dirty = true;
                        }
                    }
                    if self.disks.is_empty() {
                        ui.small("no pool disks exist yet — create one in the Pool tab");
                    } else {
                        ui.small("only the last disk can be detached");
                    }
                });

                ui.separator();
                ui.strong("Snapshots (stopped VMs only)");
                ui.horizontal(|ui| {
                    ui.add_enabled(!running, egui::TextEdit::singleline(&mut self.snapshot_name).desired_width(180.0).hint_text("snapshot name"));
                    if ui.add_enabled(!running, egui::Button::new("Create snapshot")).clicked() {
                        self.create_snapshot(&vmid);
                    }
                    if running {
                        ui.small("stop the VM first (greyed)");
                    }
                });
                let snaps = self.pool.snapshot_list(&vmid);
                if snaps.is_empty() {
                    ui.small("no snapshots");
                }
                for s in snaps {
                    ui.horizontal(|ui| {
                        ui.label(format!("{}  ({}, {} disk(s))", s.name, fmt_bytes(s.size), s.disks));
                        if ui.add_enabled(!running, egui::Button::new("Rollback")).clicked() {
                            self.confirm_rollback = Some(s.name.clone());
                        }
                        if ui.add_enabled(!running, egui::Button::new("Clone to new VM")).clicked() {
                            self.clone_of = Some(s.name.clone());
                            self.clone_name = format!("{}-clone", draft.name);
                        }
                        if ui.add_enabled(!running, egui::Button::new("Delete")).clicked() {
                            match self.pool.snapshot_delete(&vmid, &s.name) {
                                Ok(_) => {
                                    self.msg(format!("snapshot '{}' deleted", s.name));
                                    self.refresh_stats_async();
                                }
                                Err(e) => self.set_error(e),
                            }
                        }
                    });
                }
            });
        });
    }

    // ---------- UI: Pool tab ----------

    fn ui_pool(&mut self, ui: &mut egui::Ui) {
        let st = self.stats.clone();
        ui.heading("Storage pool");
        ui.label(format!(
            "pool id {} · mode {} · generation {} · CDC min {} / avg {} / max {} · {}",
            self.pool.manifest.pool_id,
            self.pool.manifest.mode,
            self.pool.manifest.generation,
            self.pool.manifest.cdc.min,
            self.pool.manifest.cdc.avg,
            self.pool.manifest.cdc.max,
            self.pool.manifest.algo
        ));
        if self.pool.is_flat() {
            ui.small("flat mode: append-only segment records (no dedup, ~1x write); GC = compaction");
        }
        ui.add_space(8.0);
        egui::Grid::new("pool_stats").num_columns(2).spacing([16.0, 4.0]).show(ui, |ui| {
            ui.label("Logical (sum of guest disks)");
            ui.label(fmt_bytes(st.logical));
            ui.end_row();
            ui.label("Physical (objects + deltas)");
            ui.label(format!("{} (objects {}, deltas {})", fmt_bytes(st.physical), fmt_bytes(st.objects_bytes), fmt_bytes(st.delta_bytes)));
            ui.end_row();
            ui.label("Dedup + compression ratio");
            ui.label(format!("{:.2}x", st.ratio()));
            ui.end_row();
            ui.label("Dead space (unreferenced objects)");
            ui.colored_label(
                if st.gc_recommended() { egui::Color32::from_rgb(235, 80, 80) } else { egui::Color32::from_gray(200) },
                format!("{} ({} objects)", fmt_bytes(st.dead_bytes), st.dead_count),
            );
            ui.end_row();
            ui.label("Objects");
            ui.label(format!("{} total, {} unique raw", st.object_count, fmt_bytes(st.unique_raw_bytes)));
            ui.end_row();
            ui.label("VMs");
            ui.label(st.vm_count.to_string());
            ui.end_row();
        });
        ui.add_space(8.0);
        ui.horizontal(|ui| {
            let can_gc = !self.any_vm_running() && !self.gc_busy;
            if ui.add_enabled(can_gc, egui::Button::new("Run GC (offline)")).clicked() {
                self.run_gc();
            }
            if self.gc_busy {
                ui.spinner();
                ui.label("GC running...");
            } else if self.any_vm_running() {
                ui.small("stop all VMs to run GC");
            } else if st.gc_recommended() {
                ui.colored_label(egui::Color32::from_rgb(235, 80, 80), "GC recommended");
            }
            if ui.button("Refresh stats").clicked() {
                self.refresh_stats_async();
            }
        });
        ui.horizontal(|ui| {
            let mut changed = false;
            changed |= ui.checkbox(&mut self.autogc.auto_gc, "auto-GC after a VM stops & folds").changed();
            if self.autogc.auto_gc {
                ui.label("when dead >");
                changed |= ui
                    .add(egui::DragValue::new(&mut self.autogc.threshold_mb).range(1..=1 << 20).suffix(" MiB"))
                    .changed();
            }
            if changed {
                let _ = crate::pool::save_auto_gc(&self.paths, &self.autogc);
            }
            ui.small("skipped automatically while another VM is running");
        });
        ui.separator();
        ui.strong("Pool usage per disk");
        {
            const COLORS: [egui::Color32; 8] = [
                egui::Color32::from_rgb(86, 156, 214),
                egui::Color32::from_rgb(106, 190, 126),
                egui::Color32::from_rgb(220, 160, 90),
                egui::Color32::from_rgb(180, 120, 220),
                egui::Color32::from_rgb(220, 110, 130),
                egui::Color32::from_rgb(110, 190, 200),
                egui::Color32::from_rgb(200, 200, 100),
                egui::Color32::from_rgb(150, 150, 160),
            ];
            let max_phys = st.per_disk.iter().map(|d| d.physical).max().unwrap_or(0).max(1);
            if st.per_disk.is_empty() {
                ui.small("no pool disks");
            }
            for (i, d) in st.per_disk.iter().enumerate() {
                ui.horizontal(|ui| {
                    ui.add_sized(
                        [220.0, 18.0],
                        egui::Label::new(format!("{}  ({})", d.name, d.disk_id)).truncate(),
                    );
                    let (rect, resp) = ui.allocate_exact_size(egui::vec2(310.0, 14.0), egui::Sense::hover());
                    let painter = ui.painter_at(rect);
                    painter.rect_filled(rect, 2.0, egui::Color32::from_rgb(36, 36, 42));
                    let frac = (d.physical as f64 / max_phys as f64).clamp(0.0, 1.0) as f32;
                    if d.physical > 0 {
                        let fill = egui::Rect::from_min_size(
                            rect.min,
                            egui::vec2((rect.width() * frac).max(2.0), rect.height()),
                        );
                        painter.rect_filled(fill, 2.0, COLORS[i % COLORS.len()]);
                    }
                    let users = if d.attached_by.is_empty() { "unattached".to_string() } else { d.attached_by.join(", ") };
                    resp.on_hover_text(format!(
                        "pool bytes (attributed): {}\nunique raw: {}\nthrough map (with repeats): {}\nlogical disk: {}\n{} extents, {} snapshot(s)\nattached: {}",
                        fmt_bytes(d.physical),
                        fmt_bytes(d.unique_raw),
                        fmt_bytes(d.referenced_raw),
                        fmt_bytes(d.logical),
                        d.extents,
                        d.snapshots,
                        users
                    ));
                    ui.small(format!("{} pool · {} logical · {}", fmt_bytes(d.physical), fmt_bytes(d.logical), users));
                });
            }
            ui.add_space(6.0);
            // stacked composition of the object store
            let total = st.objects_bytes.max(1) as f64;
            ui.horizontal(|ui| {
                ui.label("Objects:");
                let (rect, resp) = ui.allocate_exact_size(egui::vec2(340.0, 16.0), egui::Sense::hover());
                let painter = ui.painter_at(rect);
                painter.rect_filled(rect, 2.0, egui::Color32::from_rgb(36, 36, 42));
                let mut x = rect.min.x;
                let segs = [
                    (st.exclusive_bytes, egui::Color32::from_rgb(86, 156, 214)),
                    (st.shared_bytes, egui::Color32::from_rgb(106, 190, 126)),
                    (st.dead_bytes, egui::Color32::from_rgb(220, 90, 90)),
                ];
                for (bytes, col) in segs {
                    let w = (bytes as f64 / total * rect.width() as f64) as f32;
                    if w > 0.0 {
                        painter.rect_filled(
                            egui::Rect::from_min_size(egui::pos2(x, rect.min.y), egui::vec2(w, rect.height())),
                            1.0,
                            col,
                        );
                        x += w;
                    }
                }
                resp.on_hover_text(format!(
                    "exclusive {} · shared {} · dead {}",
                    fmt_bytes(st.exclusive_bytes),
                    fmt_bytes(st.shared_bytes),
                    fmt_bytes(st.dead_bytes)
                ));
                ui.colored_label(egui::Color32::from_rgb(86, 156, 214), format!("exclusive {}", fmt_bytes(st.exclusive_bytes)));
                ui.colored_label(egui::Color32::from_rgb(106, 190, 126), format!("shared {}", fmt_bytes(st.shared_bytes)));
                ui.colored_label(egui::Color32::from_rgb(220, 90, 90), format!("dead {}", fmt_bytes(st.dead_bytes)));
            });
            ui.horizontal(|ui| {
                ui.label(format!("Dedup {:.2}x", st.dedup_ratio()));
                ui.small(format!(
                    "({} through maps -> {} unique)",
                    fmt_bytes(st.referenced_raw_bytes),
                    fmt_bytes(st.unique_raw_bytes)
                ));
                ui.separator();
                ui.label(format!("Compression {:.2}x", st.compression_ratio()));
                ui.small(format!(
                    "({} unique -> {} stored)",
                    fmt_bytes(st.unique_raw_bytes),
                    fmt_bytes(st.objects_bytes.saturating_sub(st.dead_bytes))
                ));
            });
        }
        ui.separator();
        ui.strong("Pool disks");
        ui.small("Disks are named pool-level objects. Create them here; VMs attach them by id (attach read-only to share a disk between running VMs, read-write attachments are exclusive while running).");
        ui.horizontal(|ui| {
            ui.label("New disk");
            ui.add(egui::TextEdit::singleline(&mut self.new_disk_name).desired_width(160.0).hint_text("name (e.g. alpine-root)"));
            ui.add(egui::DragValue::new(&mut self.new_disk_gb).speed(0.25).range(0.01..=65536.0).suffix(" GiB"));
            if ui.button("Create").clicked() {
                match self.pool.create_disk(&self.new_disk_name, (self.new_disk_gb * 1024.0).round().max(1.0) as u64) {
                    Ok(d) => {
                        self.msg(format!("pool disk '{}' created ({} GiB, id {})", d.name, d.size_mb / 1024, d.id));
                        self.new_disk_name.clear();
                        self.refresh_vms();
                        self.refresh_stats_async();
                    }
                    Err(e) => self.set_error(e),
                }
            }
        });
        if self.disks.is_empty() {
            ui.small("no pool disks yet — create one above, then attach it in the VM editor");
        }
        let disks = self.disks.clone();
        let any_running = self.any_vm_running();
        egui::ScrollArea::vertical().max_height(340.0).show(ui, |ui| {
            for pd in &disks {
                let users = self.pool.disk_attached_by(&pd.id);
                let (extents, map_size) = match self.pool.load_disk_map(&pd.id) {
                    Ok(m) => (m.extents.len(), m.size),
                    Err(_) => (0, 0),
                };
                let delta_bytes: u64 = self.pool.disk_deltas(&pd.id).iter().filter_map(|(_, p)| fs::metadata(p).ok()).map(|md| md.len()).sum();
                let busy = users.iter().any(|(v, _, _)| self.vm_state(v).is_running());
                ui.horizontal(|ui| {
                    ui.strong(pd.name.clone());
                    ui.label(format!("({})", pd.id));
                    if !pd.cloned_from.is_empty() {
                        ui.small(format!("clone of {}", pd.cloned_from));
                    }
                    ui.label(fmt_bytes(map_size));
                    ui.label(format!("{extents} extents"));
                    if delta_bytes > 0 {
                        ui.colored_label(egui::Color32::from_rgb(240, 200, 120), format!("unfolded delta {}", fmt_bytes(delta_bytes)));
                    }
                });
                ui.horizontal(|ui| {
                    ui.add_space(8.0);
                    if users.is_empty() {
                        ui.small("unattached");
                    } else {
                        let list: Vec<String> = users
                            .iter()
                            .map(|(v, i, ro)| {
                                let nm = self.vms.iter().find(|m| &m.id == v).map(|m| m.name.clone()).unwrap_or_else(|| v.clone());
                                format!("{nm}:disk{i}{}", if *ro { " (ro)" } else { "" })
                            })
                            .collect();
                        ui.small(format!("attached to {}", list.join(", ")));
                    }
                    if ui.add_enabled(!any_running, egui::Button::new("Clone…")).clicked() {
                        self.disk_clone = Some((pd.id.clone(), format!("{}-clone", pd.name)));
                    }
                    if ui.add_enabled(!any_running, egui::Button::new("Rename…")).clicked() {
                        self.disk_rename = Some((pd.id.clone(), pd.name.clone()));
                    }
                    if ui.add_enabled(!any_running && !busy, egui::Button::new("Import…")).clicked() {
                        self.io_dialog = Some(IoDialog { disk_id: pd.id.clone(), disk_name: pd.name.clone(), mode: IoMode::Import, path: String::new(), qcow2: true });
                    }
                    if ui.add_enabled(!any_running && !busy, egui::Button::new("Export…")).clicked() {
                        self.io_dialog = Some(IoDialog { disk_id: pd.id.clone(), disk_name: pd.name.clone(), mode: IoMode::Export, path: format!("{}.raw", pd.name), qcow2: true });
                    }
                    let can_trim = !any_running && !self.trim_busy && !busy;
                    if ui
                        .add_enabled(can_trim, egui::Button::new("Trim free space"))
                        .on_hover_text("offline host-side TRIM: read the guest filesystem's own free-space bitmap (NTFS / ext2-4 / FAT / exFAT, inside MBR/GPT), zero those ranges, fold. Run GC afterwards.")
                        .clicked()
                    {
                        self.trim_busy = true;
                        let pool = self.pool.clone();
                        let tx = self.tx.clone();
                        let did = pd.id.clone();
                        let nm = pd.name.clone();
                        thread::spawn(move || {
                            let res = pool.trim_disk_id(&did).map(|r| {
                                let parts: Vec<String> = r
                                    .parts
                                    .iter()
                                    .map(|(off, fs, fb)| format!("{fs} @{}: {}", fmt_bytes(*off), fmt_bytes(*fb)))
                                    .collect();
                                (
                                    format!(
                                        "trimmed {} free space ({} ranges; {}); {} extents left — run GC to reclaim objects",
                                        fmt_bytes(r.free_bytes),
                                        r.ranges,
                                        if parts.is_empty() { "no volume".to_string() } else { parts.join(", ") },
                                        r.extents_after
                                    ),
                                    r.warnings,
                                )
                            });
                            let _ = tx.send(Ev::TrimDone { disk: nm, res });
                        });
                        self.msg(format!("trimming free space on '{}'...", pd.name));
                    }
                    if self.trim_busy {
                        ui.spinner();
                    }
                    if ui.add_enabled(!any_running && users.is_empty(), egui::Button::new("Delete")).on_hover_text("Detach the disk from every VM first").clicked() {
                        self.disk_delete = Some(pd.id.clone());
                    }
                });
                // resize row
                ui.horizontal(|ui| {
                    ui.add_space(8.0);
                    let cur_gb = pd.size_mb as f64 / 1024.0;
                    let mut gb = *self.disk_resize_draft.get(&pd.id).unwrap_or(&cur_gb);
                    ui.label("size");
                    let changed = ui.add_enabled(!any_running && !busy, egui::DragValue::new(&mut gb).speed(0.25).range(0.01..=65536.0).suffix(" GiB")).changed();
                    if changed {
                        self.disk_resize_draft.insert(pd.id.clone(), gb);
                    }
                    let dirty = (gb - cur_gb).abs() > 0.004;
                    if dirty {
                        if ui.add_enabled(!any_running && !busy, egui::Button::new("Apply resize")).on_hover_text("Grow = extend map instantly; shrink = full repack (may take a while)").clicked() {
                            let pool = self.pool.clone();
                            let tx = self.tx.clone();
                            let did = pd.id.clone();
                            let nm = pd.name.clone();
                            let bytes = (gb * 1024.0 * 1024.0).round().max(4096.0) as u64;
                            if bytes > map_size {
                                self.msg(format!("growing '{}'...", pd.name));
                            } else {
                                self.msg(format!("shrinking '{}': full repack running...", pd.name));
                            }
                            self.disk_resize_draft.remove(&pd.id);
                            thread::spawn(move || {
                                let res = pool.resize_disk_id(&did, bytes).map(|o| match o {
                                    ResizeOutcome::Grown { to, .. } => format!("resized to {}", fmt_bytes(to)),
                                    ResizeOutcome::Repacked { to, objects_written, .. } => {
                                        format!("shrunk (full repack) to {} ({} objects)", fmt_bytes(to), objects_written)
                                    }
                                });
                                let _ = tx.send(Ev::ResizeDone { disk: nm, res });
                            });
                        }
                        if ui.button("Reset").clicked() {
                            self.disk_resize_draft.remove(&pd.id);
                        }
                    }
                });
                ui.add_space(4.0);
            }
        });
        ui.separator();
    }

    // ---------- UI: Build tab ----------

    fn ui_build(&mut self, ui: &mut egui::Ui) {
        ui.heading("QEMU build");
        let installed = probe::installed_arches(&self.paths);
        match &self.recipe {
            Some(r) => {
                ui.label(format!(
                    "Recipe: {} ({}) · sha256 {} · arches {} · built: {}",
                    r.git_ref,
                    r.ref_kind,
                    if r.sha256.is_empty() { "(pinned at fetch)" } else { &r.sha256[..16] },
                    r.arches.join(", "),
                    if r.arches.iter().all(|a| installed.contains(a)) { "yes" } else { "no" }
                ));
            }
            None => {
                ui.label("No recipe yet — pick a ref + guest arches and press Build.");
            }
        }
        ui.add_space(6.0);
        ui.horizontal(|ui| {
            ui.label("Source:");
            ui.add_enabled_ui(!self.building, |ui| {
                ui.radio_value(&mut self.build_ref, RefChoice::LatestRelease, "latest release tag");
                ui.radio_value(&mut self.build_ref, RefChoice::GitMain, "git main (master)");
            });
            ui.small("ref + hash pinned in data/recipe.toml; only an explicit Build/Update changes it");
        });
        ui.horizontal_wrapped(|ui| {
            ui.label("Guest arches:");
            for (a, _target, label) in vm::ARCHES {
                let mut on = self.build_arches.iter().any(|x| x == a);
                if ui.add_enabled(!self.building, egui::Checkbox::new(&mut on, *label)).changed() {
                    if on {
                        self.build_arches.push(a.to_string());
                    } else {
                        self.build_arches.retain(|x| x != a);
                    }
                }
            }
        });
        if self.build_arches.is_empty() && !self.building {
            ui.colored_label(egui::Color32::from_rgb(240, 200, 120), "pick at least one guest arch to build");
        }
        ui.horizontal(|ui| {
            ui.label("Compiler:");
            let mut changed = false;
            ui.add_enabled_ui(!self.building, |ui| {
                egui::ComboBox::from_id_salt("builder_compiler")
                    .selected_text(compiler_label(&self.build_opts.compiler))
                    .show_ui(ui, |ui| {
                        if ui.selectable_value(&mut self.build_opts.compiler, "auto".into(), "auto (clang+lld if installed)").clicked() {
                            changed = true;
                        }
                        if ui.selectable_value(&mut self.build_opts.compiler, "gcc".into(), "gcc").clicked() {
                            changed = true;
                        }
                        if ui.selectable_value(&mut self.build_opts.compiler, "clang".into(), "clang + lld").clicked() {
                            changed = true;
                        }
                    });
            });
            if !build::compiler_available(&self.build_opts.compiler) {
                ui.colored_label(egui::Color32::from_rgb(240, 200, 120), "compiler not installed");
            }
            if changed {
                let _ = build::save_options(&self.paths, &self.build_opts);
            }
        });
        ui.horizontal(|ui| {
            let mut changed = false;
            changed |= ui.add_enabled(!self.building, egui::Checkbox::new(&mut self.build_opts.lto, "LTO")).changed();
            changed |= ui.add_enabled(!self.building, egui::Checkbox::new(&mut self.build_opts.native, "-march=native")).changed();
            changed |= ui.add_enabled(!self.building, egui::Checkbox::new(&mut self.build_opts.delete_source, "delete source after build")).changed();
            if changed {
                let _ = build::save_options(&self.paths, &self.build_opts);
            }
            ui.small("-O3 always on; -march=native off = portable binary; applies on next Build/Update");
        });
        ui.horizontal(|ui| {
            if ui
                .add_enabled(!self.building && !self.build_arches.is_empty(), egui::Button::new("Build / Update QEMU"))
                .on_disabled_hover_text("select guest arches first")
                .clicked()
            {
                self.start_build();
            }
            if self.building {
                ui.spinner();
                ui.label("building (fetch -> configure -> ninja -> install)...");
            }
            ui.small(format!("installed: {}", if installed.is_empty() { "none".to_string() } else { installed.join(", ") }));
        });
        ui.separator();
        ui.horizontal(|ui| {
            ui.strong("Firmware (prebuilt edk2 blobs)");
            let fw_ok = firmware::is_fetched(&self.paths);
            if fw_ok {
                let st = self.firmware_state.clone().unwrap_or_default();
                ui.label(format!("{} installed ({} arches)", st.edk2_release, st.blobs.len()));
            } else {
                ui.label(format!("not fetched (pinned {}, aarch64/riscv64/loongarch64/x86_64 UEFI)", firmware::EDK2_RELEASE));
            }
            if ui.add_enabled(!self.firmware_busy, egui::Button::new("Fetch edk2 blobs")).clicked() {
                self.start_firmware_fetch();
            }
            if self.firmware_busy {
                ui.spinner();
            }
        });
        ui.small("SeaBIOS (x86 legacy) ships inside the QEMU build. Per-VM override: firmware path field in VM config.");
        ui.separator();
        ui.strong("Build log");
        egui::ScrollArea::vertical().stick_to_bottom(true).auto_shrink([false, false]).max_height(300.0).show(ui, |ui| {
            for l in &self.build_log {
                ui.small(l);
            }
        });
    }
}

enum DiskAction {
    Import,
    Export,
    Remove,
}

fn compiler_label(c: &str) -> &'static str {
    match c.trim() {
        "gcc" => "gcc",
        "clang" => "clang + lld",
        _ => "auto (clang+lld if installed)",
    }
}

fn nic_model_label(s: &str) -> &'static str {
    match s.trim() {
        "e1000e" => "e1000e (Windows inbox)",
        "e1000" => "e1000 (legacy Intel)",
        "rtl8139" => "rtl8139 (legacy)",
        _ => "virtio-net",
    }
}

fn input_label(i: &str) -> &'static str {
    match i.trim() {
        "ps2" => "PS/2 / machine default",
        "usb" => "USB keyboard + tablet",
        _ => "auto",
    }
}

fn serial_mode_label(m: &str) -> &'static str {
    match m {
        "file" => "log to file",
        "window" => "window (vc)",
        _ => "off",
    }
}

fn flush_label(f: &str) -> &'static str {
    match f.trim() {
        "lazy" => "lazy (no flush sync)",
        "debounce" => "debounce (5 s)",
        _ => "safe (fdatasync)",
    }
}

fn disk_bus_label(s: &str) -> &'static str {
    match s.trim() {
        "sata" => "SATA/AHCI (IDE)",
        _ => "virtio-blk",
    }
}

fn firmware_hint(paths: &Paths, d: &VmMeta) -> String {
    let fw_arch = match d.arch.as_str() {
        "x86_64" | "i386" => "x86_64",
        a => a,
    };
    let blobs = || firmware::code_fd(paths, fw_arch).is_file() && firmware::vars_fd(paths, fw_arch).is_file();
    match d.firmware.trim() {
        "" | "auto" => match d.arch.as_str() {
            "x86_64" | "i386" => "SeaBIOS (built-in)".into(),
            "ppc64" | "s390x" => "QEMU built-in machine firmware".into(),
            "arm" => "no default firmware for arm — set a custom blob path".into(),
            a => {
                if blobs() {
                    format!("edk2 {a} pflash")
                } else {
                    format!("edk2 {a} pflash — blobs missing: press 'Fetch edk2 blobs'")
                }
            }
        },
        "ovmf" | "uefi" => {
            if !firmware::edk2_arches().iter().any(|e| *e == fw_arch) {
                format!("no prebuilt edk2 blob for {fw_arch} — use a custom blob path")
            } else if blobs() {
                "UEFI: edk2 pflash + per-VM vars".into()
            } else {
                format!("UEFI: edk2 pflash — {fw_arch} blobs missing: press 'Fetch edk2 blobs'")
            }
        }
        "seabios" | "bios" => "legacy BIOS (SeaBIOS)".into(),
        _ => "custom firmware blob (-bios)".into(),
    }
}

fn gpu_label(g: &str) -> &'static str {
    match g.trim() {
        "virtio" => "virtio-gpu",
        "virtio-gl" => "virtio-gpu-gl (virgl 3D)",
        "vmware" => "VMware SVGA",
        "ramfb" => "ramfb",
        "none" => "none (no GPU)",
        _ => "std VGA",
    }
}

fn window_scale_label(w: &str) -> &'static str {
    match w.trim() {
        "pixel" => "pixel perfect 1:1",
        "integer" => "integer scaling",
        _ => "fit window",
    }
}

fn display_label(d: &str) -> &'static str {
    match d.trim() {
        "sdl-gl" => "SDL window + OpenGL",
        "none" => "none (headless)",
        _ => "SDL window (Wayland)",
    }
}

impl eframe::App for App {
    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.poll_events(ctx);
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();

        egui::Panel::top("top").show(ui, |ui| self.ui_top(ui));
        if self.show_preflight {
            egui::Panel::top("preflight").show(ui, |ui| self.ui_preflight_banner(ui));
        }
        egui::Panel::bottom("status").show(ui, |ui| {
            ui.horizontal(|ui| {
                if let Some(e) = &self.error {
                    ui.colored_label(egui::Color32::from_rgb(240, 110, 110), format!("ERROR: {e}"));
                    if ui.small_button("dismiss").clicked() {
                        self.error = None;
                    }
                } else if let Some(last) = self.status.last() {
                    ui.small(last.clone());
                }
            });
        });

        egui::CentralPanel::default_margins().show(ui, |ui| match self.tab {
            Tab::Vms => self.ui_vms(ui),
            Tab::Pool => self.ui_pool(ui),
            Tab::Build => self.ui_build(ui),
        });

        self.ui_dialogs(&ctx);

        // keep UI alive for background events
        ctx.request_repaint_after(Duration::from_millis(250));
    }
}

impl App {
    fn ui_dialogs(&mut self, ctx: &egui::Context) {
        // --- New VM ---
        let mut create = false;
        let mut open_new = self.new_vm.is_some();
        if let Some(form) = self.new_vm.as_mut() {
            egui::Window::new("New VM").collapsible(false).resizable(false).show(ctx, |ui| {
                egui::Grid::new("new_vm_grid").num_columns(2).show(ui, |ui| {
                    ui.label("Name");
                    ui.text_edit_singleline(&mut form.name);
                    ui.end_row();
                    ui.label("Guest arch");
                    let installed = probe::installed_arches(&self.paths);
                    let mut opts = installed.clone();
                    if opts.is_empty() {
                        opts.push("x86_64".into());
                    }
                    egui::ComboBox::from_id_salt("new_vm_arch").selected_text(form.arch.clone()).show_ui(ui, |ui| {
                        for a in &opts {
                            ui.selectable_value(&mut form.arch, a.clone(), a);
                        }
                    });
                    ui.end_row();
                    ui.label("vCPUs");
                    ui.add(egui::DragValue::new(&mut form.vcpus).range(1..=128));
                    ui.end_row();
                    ui.label("RAM (MiB)");
                    ui.add(egui::DragValue::new(&mut form.ram_mb).range(64..=1 << 20));
                    ui.end_row();
                });
                ui.small("New VMs start without disks: create named disks in the Pool tab, then attach them in the VM editor.");
                if installed_arches_empty(&self.paths) {
                    ui.colored_label(egui::Color32::from_rgb(240, 200, 120), "no QEMU built yet — build one in the QEMU Build tab");
                }
                ui.horizontal(|ui| {
                    if ui.button("Create").clicked() {
                        create = true;
                    }
                    if ui.button("Cancel").clicked() {
                        open_new = false;
                    }
                });
            });
        }
        if create {
            if let Some(form) = self.new_vm.take() {
                let existing: Vec<String> = self.vms.iter().map(|v| v.id.clone()).collect();
                let id = vm::random_vm_id(&existing);
                let mut m = VmMeta::new_default(id.clone(), form.name.trim().to_string(), form.arch.clone());
                m.vcpus = form.vcpus;
                m.ram_mb = form.ram_mb;
                // no disks by default: attach named pool disks in the editor
                match self.pool.create_vm(&m) {
                    Ok(()) => {
                        self.refresh_vms();
                        self.select_vm(&id);
                        self.msg(format!("VM '{}' created (id {id})", m.name));
                        self.refresh_stats_async();
                    }
                    Err(e) => self.set_error(e),
                }
            }
        } else if !open_new {
            self.new_vm = None;
        }

        // --- Delete confirm ---
        if let Some(vmid) = self.confirm_delete.clone() {
            egui::Window::new("Delete VM").collapsible(false).resizable(false).show(ctx, |ui| {
                ui.label(format!("Delete VM {vmid} and its maps + snapshots? Objects are reclaimed by GC."));
                ui.horizontal(|ui| {
                    if ui.button("Delete").clicked() {
                        match self.pool.delete_vm(&vmid) {
                            Ok(()) => {
                                self.msg(format!("VM {vmid} deleted (run GC to reclaim space)"));
                                if self.selected.as_deref() == Some(vmid.as_str()) {
                                    self.selected = None;
                                    self.draft = None;
                                }
                                self.refresh_vms();
                                self.refresh_stats_async();
                            }
                            Err(e) => self.set_error(e),
                        }
                        self.confirm_delete = None;
                    }
                    if ui.button("Cancel").clicked() {
                        self.confirm_delete = None;
                    }
                });
            });
        }

        // --- Rollback confirm ---
        if let Some((vmid, snap)) = self.confirm_rollback.clone().and_then(|s| self.selected.clone().map(|v| (v, s))) {
            egui::Window::new("Rollback snapshot").collapsible(false).resizable(false).show(ctx, |ui| {
                ui.label(format!("Roll back disk maps to snapshot '{snap}'? Current content since then is lost (delta dropped)."));
                ui.horizontal(|ui| {
                    if ui.button("Rollback").clicked() {
                        match self.pool.snapshot_rollback(&vmid, &snap) {
                            Ok(()) => {
                                self.msg(format!("rolled back to '{snap}'"));
                                self.select_vm(&vmid);
                                self.refresh_stats_async();
                            }
                            Err(e) => self.set_error(e),
                        }
                        self.confirm_rollback = None;
                    }
                    if ui.button("Cancel").clicked() {
                        self.confirm_rollback = None;
                    }
                });
            });
        }

        // --- Clone snapshot dialog ---
        if let Some(snap) = self.clone_of.clone() {
            egui::Window::new("Clone snapshot").collapsible(false).resizable(false).show(ctx, |ui| {
                ui.label(format!("Clone snapshot '{snap}' into a new VM"));
                ui.horizontal(|ui| {
                    ui.label("New VM name");
                    ui.text_edit_singleline(&mut self.clone_name);
                });
                ui.horizontal(|ui| {
                    if ui.button("Clone").clicked() {
                        if let Some(vmid) = self.selected.clone() {
                            let existing: Vec<String> = self.vms.iter().map(|v| v.id.clone()).collect();
                            let new_id = vm::random_vm_id(&existing);
                            let name = self.clone_name.trim().to_string();
                            match self.pool.snapshot_clone(&vmid, &snap, &new_id, if name.is_empty() { "clone" } else { &name }) {
                                Ok(m) => {
                                    self.msg(format!("cloned '{snap}' into VM {} ({})", m.name, m.id));
                                    self.refresh_vms();
                                    self.select_vm(&m.id);
                                    self.refresh_stats_async();
                                }
                                Err(e) => self.set_error(e),
                            }
                        }
                        self.clone_of = None;
                    }
                    if ui.button("Cancel").clicked() {
                        self.clone_of = None;
                    }
                });
            });
        }

        // --- Import / export dialog ---
        if let Some(dlg) = self.io_dialog.as_mut() {
            let title = match dlg.mode {
                IoMode::Import => format!("Import image into '{}'", dlg.disk_name),
                IoMode::Export => format!("Export '{}'", dlg.disk_name),
            };
            let mut go = false;
            let mut cancel = false;
            egui::Window::new(title).collapsible(false).resizable(false).show(ctx, |ui| {
                ui.horizontal(|ui| {
                    ui.label("Path");
                    ui.text_edit_singleline(&mut dlg.path);
                });
                if dlg.mode == IoMode::Export {
                    ui.checkbox(&mut dlg.qcow2, "qcow2 output (unchecked = raw)");
                } else {
                    ui.small("raw or qcow2 (auto-detected); replaces disk content for every VM attaching it");
                }
                ui.horizontal(|ui| {
                    if ui.button(if dlg.mode == IoMode::Import { "Import" } else { "Export" }).clicked() {
                        go = true;
                    }
                    if ui.button("Cancel").clicked() {
                        cancel = true;
                    }
                });
            });
            if go {
                let d = self.io_dialog.take().unwrap();
                if d.path.trim().is_empty() {
                    self.set_error("path required");
                } else {
                    let pool = self.pool.clone();
                    let tx = self.tx.clone();
                    let qimg = resolve_qemu_img(&self.paths.data);
                    let raw_path = run::resolve_vm_path(&self.paths, d.path.trim());
                    match d.mode {
                        IoMode::Import => {
                            let id = d.disk_id.clone();
                            let name = d.disk_name.clone();
                            self.msg(format!("importing {} ...", raw_path.display()));
                            thread::spawn(move || {
                                let res = pool
                                    .import_disk_id(&id, &raw_path, &qimg)
                                    .map(|r| (format!("imported {} ({} chunks)", fmt_bytes(r.size), r.chunks), r.disk_size_changed));
                                let _ = tx.send(Ev::ImportDone { disk: name, res });
                            });
                        }
                        IoMode::Export => {
                            self.msg("export running...");
                            thread::spawn(move || {
                                let res = pool
                                    .export_disk_id(&d.disk_id, &raw_path, d.qcow2, &qimg)
                                    .map(|size| {
                                        let p = raw_path.display().to_string();
                                        format!("exported {p} ({})", fmt_bytes(size))
                                    });
                                let _ = tx.send(Ev::ExportDone { res });
                            });
                        }
                    }
                }
            } else if cancel {
                self.io_dialog = None;
            }
        }

        // --- Pool disk dialogs: clone / rename / delete ---
        if let Some((src_id, mut name)) = self.disk_clone.clone() {
            let mut open = true;
            let mut go = false;
            let mut cancel = false;
            egui::Window::new("Clone pool disk").collapsible(false).resizable(false).show(ctx, |ui| {
                ui.label(format!("Create a new pool disk as an instant copy-on-write clone of '{src_id}'"));
                ui.horizontal(|ui| {
                    ui.label("New name");
                    ui.text_edit_singleline(&mut name);
                });
                ui.small("The map is copied; chunks/segments are shared until one side changes. Independent afterwards.");
                ui.horizontal(|ui| {
                    if ui.button("Clone").clicked() {
                        go = true;
                    }
                    if ui.button("Cancel").clicked() {
                        cancel = true;
                    }
                });
            });
            if go {
                match self.pool.clone_disk(&src_id, &name) {
                    Ok(d) => {
                        self.msg(format!("cloned to '{}' ({} GiB, id {})", d.name, d.size_mb / 1024, d.id));
                        self.refresh_vms();
                        self.refresh_stats_async();
                    }
                    Err(e) => self.set_error(e),
                }
                self.disk_clone = None;
            } else if cancel || !open {
                self.disk_clone = None;
            } else {
                self.disk_clone = Some((src_id, name));
            }
            let _ = &mut open;
        }
        if let Some((id, mut name)) = self.disk_rename.clone() {
            let mut go = false;
            let mut cancel = false;
            egui::Window::new("Rename pool disk").collapsible(false).resizable(false).show(ctx, |ui| {
                ui.horizontal(|ui| {
                    ui.label("Name");
                    ui.text_edit_singleline(&mut name);
                });
                ui.horizontal(|ui| {
                    if ui.button("Rename").clicked() {
                        go = true;
                    }
                    if ui.button("Cancel").clicked() {
                        cancel = true;
                    }
                });
            });
            if go {
                match self.pool.rename_disk(&id, &name) {
                    Ok(()) => {
                        self.msg(format!("renamed to '{name}'"));
                        self.refresh_vms();
                    }
                    Err(e) => self.set_error(e),
                }
                self.disk_rename = None;
            } else if cancel {
                self.disk_rename = None;
            } else {
                self.disk_rename = Some((id, name));
            }
        }
        if let Some(id) = self.disk_delete.clone() {
            let nm = self.disks.iter().find(|p| p.id == id).map(|p| p.name.clone()).unwrap_or_else(|| id.clone());
            egui::Window::new("Delete pool disk").collapsible(false).resizable(false).show(ctx, |ui| {
                ui.label(format!("Delete pool disk '{nm}' ({id})? Its chunks become unreferenced and are reclaimed by GC."));
                ui.horizontal(|ui| {
                    if ui.button("Delete").clicked() {
                        match self.pool.delete_disk(&id) {
                            Ok(()) => {
                                self.msg(format!("pool disk '{nm}' deleted (run GC to reclaim space)"));
                                self.refresh_vms();
                                self.refresh_stats_async();
                            }
                            Err(e) => self.set_error(e),
                        }
                        self.disk_delete = None;
                    }
                    if ui.button("Cancel").clicked() {
                        self.disk_delete = None;
                    }
                });
            });
        }

        // --- USB device picker ---
        if self.usb_picker {
            let mut open = true;
            egui::Window::new("Add USB device")
                .open(&mut open)
                .collapsible(false)
                .resizable(true)
                .default_width(620.0)
                .show(ctx, |ui| {
                    let devs = crate::usb::list_devices();
                    if devs.is_empty() {
                        ui.label("No USB devices found under /sys/bus/usb/devices");
                    } else {
                        ui.small("host USB devices (hubs skipped) — click Add to pass one through to this VM");
                        egui::ScrollArea::vertical().max_height(360.0).show(ui, |ui| {
                            for dev in &devs {
                                ui.horizontal(|ui| {
                                    ui.label(format!(
                                        "{} — {} ({:04x}:{:04x})",
                                        dev.short_name(),
                                        dev.vendor,
                                        dev.vendor_id,
                                        dev.product_id
                                    ));
                                    ui.small(format!("bus {} dev {}", dev.bus, dev.dev));
                                    if dev.accessible {
                                        ui.colored_label(egui::Color32::from_rgb(110, 200, 120), "ready");
                                    } else {
                                        ui.colored_label(egui::Color32::from_rgb(240, 200, 120), "no access");
                                    }
                                    let note = dev.driver_note();
                                    if !note.is_empty() {
                                        ui.small(note);
                                    }
                                    let spec = dev.spec();
                                    let already = self
                                        .draft
                                        .as_ref()
                                        .map(|d| d.usb_hosts.iter().any(|s| s.eq_ignore_ascii_case(&spec)))
                                        .unwrap_or(false);
                                    if already {
                                        ui.label("added");
                                    } else if ui.add_enabled(self.draft.is_some(), egui::Button::new("Add")).clicked() {
                                        if let Some(d) = self.draft.as_mut() {
                                            d.usb_hosts.push(spec);
                                            self.draft_dirty = true;
                                        }
                                    }
                                });
                            }
                        });
                    }
                    ui.separator();
                    ui.small("No access? Add the device, then press 'Install udev rule' in the VM editor (one-time, pkexec prompt).");
                });
            if !open {
                self.usb_picker = false;
            }
        }

        // --- First-run pool mode chooser ---
        if self.ask_pool_mode {
            let mut pick: Option<&'static str> = None;
            egui::Window::new("Choose pool storage mode")
                .collapsible(false)
                .resizable(false)
                .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
                .default_width(820.0)
                .show(ctx, |ui| {
                    ui.label("This pool is empty. Pick how all VM disk data will be stored in it.");
                    ui.colored_label(
                        egui::Color32::from_rgb(240, 200, 120),
                        "The choice is permanent: it is written into the pool manifest and cannot be changed later without a new pool.",
                    );
                    ui.add_space(8.0);
                    let cols = [
                        (
                            "chunked",
                            "chunked — content-addressed with dedup",
                            [
                                "Guest writes are split into content-defined chunks, hashed, zstd-compressed and stored once per unique chunk.",
                                "Dedup: identical data across different disks, clones and snapshots is stored only once.",
                                "Snapshots and disk clones stay cheap; only changed chunks exist on disk.",
                                "Fold re-chunks the changed regions and writes new objects: roughly 1.5-2x bytes written per guest byte.",
                                "GC sweeps objects no map references anymore; free space returns to the filesystem.",
                                "Best fit: SSD/HDD storage, several VMs or clones of similar systems, frequent snapshots.",
                            ],
                            "Use chunked mode",
                        ),
                        (
                            "flat",
                            "flat — append-only, write once",
                            [
                                "Guest writes are appended as zstd-compressed records to segment files; nothing is re-chunked or rewritten.",
                                "Fold only commits the map, so writes land about once (lowest write amplification).",
                                "No dedup: the same data written by two disks is stored twice (compression still applies per record).",
                                "No chunk-level reclaim: GC compacts segments by copying still-live records into fresh files.",
                                "Snapshots still work (maps are copied); clones copy the map and then share nothing.",
                                "Best fit: USB sticks / write-sensitive or slow storage, one-off OS installs.",
                            ],
                            "Use flat mode",
                        ),
                    ];
                    ui.columns(2, |cols_ui| {
                        for (slot, (mode, title, bullets, button)) in cols_ui.iter_mut().zip(cols.iter()) {
                            egui::Frame::group(slot.style()).show(slot, |ui| {
                                ui.set_min_width(370.0);
                                ui.heading(*title);
                                ui.add_space(4.0);
                                for b in bullets {
                                    ui.horizontal_wrapped(|ui| {
                                        ui.label("-");
                                        ui.label(*b);
                                    });
                                    ui.add_space(2.0);
                                }
                                ui.add_space(4.0);
                                if ui.button(*button).clicked() {
                                    pick = Some(*mode);
                                }
                            });
                        }
                    });
                });
            if let Some(mode) = pick {
                match self.pool.set_mode_if_empty(mode) {
                    Ok(()) => self.msg(format!("pool mode: {mode}")),
                    Err(e) => self.set_error(e),
                }
                self.ask_pool_mode = false;
                self.refresh_stats_async();
            }
        }

        // --- Delete confirm ---
        if let Some(vmid) = self.confirm_delete.clone() {
            egui::Window::new("Delete VM").collapsible(false).resizable(false).show(ctx, |ui| {
                ui.label(format!("Delete VM {vmid} and its maps + snapshots? Objects are reclaimed by GC."));
                ui.horizontal(|ui| {
                    if ui.button("Delete").clicked() {
                        match self.pool.delete_vm(&vmid) {
                            Ok(()) => {
                                self.msg(format!("VM {vmid} deleted (run GC to reclaim space)"));
                                if self.selected.as_deref() == Some(vmid.as_str()) {
                                    self.selected = None;
                                    self.draft = None;
                                }
                                self.refresh_vms();
                                self.refresh_stats_async();
                            }
                            Err(e) => self.set_error(e),
                        }
                        self.confirm_delete = None;
                    }
                    if ui.button("Cancel").clicked() {
                        self.confirm_delete = None;
                    }
                });
            });
        }

        // --- Rollback confirm ---
        if let Some((vmid, snap)) = self.confirm_rollback.clone().and_then(|s| self.selected.clone().map(|v| (v, s))) {
            egui::Window::new("Rollback snapshot").collapsible(false).resizable(false).show(ctx, |ui| {
                ui.label(format!("Roll back disk maps to snapshot '{snap}'? Current content since then is lost (delta dropped)."));
                ui.horizontal(|ui| {
                    if ui.button("Rollback").clicked() {
                        match self.pool.snapshot_rollback(&vmid, &snap) {
                            Ok(()) => {
                                self.msg(format!("rolled back to '{snap}'"));
                                self.select_vm(&vmid);
                                self.refresh_stats_async();
                            }
                            Err(e) => self.set_error(e),
                        }
                        self.confirm_rollback = None;
                    }
                    if ui.button("Cancel").clicked() {
                        self.confirm_rollback = None;
                    }
                });
            });
        }

        // --- Clone snapshot dialog ---
        if let Some(snap) = self.clone_of.clone() {
            egui::Window::new("Clone snapshot").collapsible(false).resizable(false).show(ctx, |ui| {
                ui.label(format!("Clone snapshot '{snap}' into a new VM"));
                ui.horizontal(|ui| {
                    ui.label("New VM name");
                    ui.text_edit_singleline(&mut self.clone_name);
                });
                ui.horizontal(|ui| {
                    if ui.button("Clone").clicked() {
                        if let Some(vmid) = self.selected.clone() {
                            let existing: Vec<String> = self.vms.iter().map(|v| v.id.clone()).collect();
                            let new_id = vm::random_vm_id(&existing);
                            let name = self.clone_name.trim().to_string();
                            match self.pool.snapshot_clone(&vmid, &snap, &new_id, if name.is_empty() { "clone" } else { &name }) {
                                Ok(m) => {
                                    self.msg(format!("cloned '{snap}' into VM {} ({})", m.name, m.id));
                                    self.refresh_vms();
                                    self.select_vm(&m.id);
                                    self.refresh_stats_async();
                                }
                                Err(e) => self.set_error(e),
                            }
                        }
                        self.clone_of = None;
                    }
                    if ui.button("Cancel").clicked() {
                        self.clone_of = None;
                    }
                });
            });
        }

        // --- Import / export dialog ---
        if let Some(dlg) = self.io_dialog.as_mut() {
            let title = match dlg.mode {
                IoMode::Import => format!("Import image into '{}'", dlg.disk_name),
                IoMode::Export => format!("Export '{}'", dlg.disk_name),
            };
            let mut go = false;
            let mut cancel = false;
            egui::Window::new(title).collapsible(false).resizable(false).show(ctx, |ui| {
                ui.horizontal(|ui| {
                    ui.label("Path");
                    ui.text_edit_singleline(&mut dlg.path);
                });
                if dlg.mode == IoMode::Export {
                    ui.checkbox(&mut dlg.qcow2, "qcow2 output (unchecked = raw)");
                } else {
                    ui.small("raw or qcow2 (auto-detected); replaces disk content for every VM attaching it");
                }
                ui.horizontal(|ui| {
                    if ui.button(if dlg.mode == IoMode::Import { "Import" } else { "Export" }).clicked() {
                        go = true;
                    }
                    if ui.button("Cancel").clicked() {
                        cancel = true;
                    }
                });
            });
            if go {
                let d = self.io_dialog.take().unwrap();
                if d.path.trim().is_empty() {
                    self.set_error("path required");
                } else {
                    let pool = self.pool.clone();
                    let tx = self.tx.clone();
                    let qimg = resolve_qemu_img(&self.paths.data);
                    let raw_path = run::resolve_vm_path(&self.paths, d.path.trim());
                    match d.mode {
                        IoMode::Import => {
                            let id = d.disk_id.clone();
                            let name = d.disk_name.clone();
                            self.msg(format!("importing {} ...", raw_path.display()));
                            thread::spawn(move || {
                                let res = pool
                                    .import_disk_id(&id, &raw_path, &qimg)
                                    .map(|r| (format!("imported {} ({} chunks)", fmt_bytes(r.size), r.chunks), r.disk_size_changed));
                                let _ = tx.send(Ev::ImportDone { disk: name, res });
                            });
                        }
                        IoMode::Export => {
                            self.msg("export running...");
                            thread::spawn(move || {
                                let res = pool
                                    .export_disk_id(&d.disk_id, &raw_path, d.qcow2, &qimg)
                                    .map(|size| {
                                        let p = raw_path.display().to_string();
                                        format!("exported {p} ({})", fmt_bytes(size))
                                    });
                                let _ = tx.send(Ev::ExportDone { res });
                            });
                        }
                    }
                }
            } else if cancel {
                self.io_dialog = None;
            }
        }

        // --- Pool disk dialogs: clone / rename / delete ---
        if let Some((src_id, mut name)) = self.disk_clone.clone() {
            let mut open = true;
            let mut go = false;
            let mut cancel = false;
            egui::Window::new("Clone pool disk").collapsible(false).resizable(false).show(ctx, |ui| {
                ui.label(format!("Create a new pool disk as an instant copy-on-write clone of '{src_id}'"));
                ui.horizontal(|ui| {
                    ui.label("New name");
                    ui.text_edit_singleline(&mut name);
                });
                ui.small("The map is copied; chunks/segments are shared until one side changes. Independent afterwards.");
                ui.horizontal(|ui| {
                    if ui.button("Clone").clicked() {
                        go = true;
                    }
                    if ui.button("Cancel").clicked() {
                        cancel = true;
                    }
                });
            });
            if go {
                match self.pool.clone_disk(&src_id, &name) {
                    Ok(d) => {
                        self.msg(format!("cloned to '{}' ({} GiB, id {})", d.name, d.size_mb / 1024, d.id));
                        self.refresh_vms();
                        self.refresh_stats_async();
                    }
                    Err(e) => self.set_error(e),
                }
                self.disk_clone = None;
            } else if cancel || !open {
                self.disk_clone = None;
            } else {
                self.disk_clone = Some((src_id, name));
            }
            let _ = &mut open;
        }
        if let Some((id, mut name)) = self.disk_rename.clone() {
            let mut go = false;
            let mut cancel = false;
            egui::Window::new("Rename pool disk").collapsible(false).resizable(false).show(ctx, |ui| {
                ui.horizontal(|ui| {
                    ui.label("Name");
                    ui.text_edit_singleline(&mut name);
                });
                ui.horizontal(|ui| {
                    if ui.button("Rename").clicked() {
                        go = true;
                    }
                    if ui.button("Cancel").clicked() {
                        cancel = true;
                    }
                });
            });
            if go {
                match self.pool.rename_disk(&id, &name) {
                    Ok(()) => {
                        self.msg(format!("renamed to '{name}'"));
                        self.refresh_vms();
                    }
                    Err(e) => self.set_error(e),
                }
                self.disk_rename = None;
            } else if cancel {
                self.disk_rename = None;
            } else {
                self.disk_rename = Some((id, name));
            }
        }
        if let Some(id) = self.disk_delete.clone() {
            let nm = self.disks.iter().find(|p| p.id == id).map(|p| p.name.clone()).unwrap_or_else(|| id.clone());
            egui::Window::new("Delete pool disk").collapsible(false).resizable(false).show(ctx, |ui| {
                ui.label(format!("Delete pool disk '{nm}' ({id})? Its chunks become unreferenced and are reclaimed by GC."));
                ui.horizontal(|ui| {
                    if ui.button("Delete").clicked() {
                        match self.pool.delete_disk(&id) {
                            Ok(()) => {
                                self.msg(format!("pool disk '{nm}' deleted (run GC to reclaim space)"));
                                self.refresh_vms();
                                self.refresh_stats_async();
                            }
                            Err(e) => self.set_error(e),
                        }
                        self.disk_delete = None;
                    }
                    if ui.button("Cancel").clicked() {
                        self.disk_delete = None;
                    }
                });
            });
        }

        // --- USB device picker ---
        if self.usb_picker {
            let mut open = true;
            egui::Window::new("Add USB device")
                .open(&mut open)
                .collapsible(false)
                .resizable(true)
                .default_width(620.0)
                .show(ctx, |ui| {
                    let devs = crate::usb::list_devices();
                    if devs.is_empty() {
                        ui.label("No USB devices found under /sys/bus/usb/devices");
                    } else {
                        ui.small("host USB devices (hubs skipped) — click Add to pass one through to this VM");
                        egui::ScrollArea::vertical().max_height(360.0).show(ui, |ui| {
                            for dev in &devs {
                                ui.horizontal(|ui| {
                                    ui.label(format!(
                                        "{} — {} ({:04x}:{:04x})",
                                        dev.short_name(),
                                        dev.vendor,
                                        dev.vendor_id,
                                        dev.product_id
                                    ));
                                    ui.small(format!("bus {} dev {}", dev.bus, dev.dev));
                                    if dev.accessible {
                                        ui.colored_label(egui::Color32::from_rgb(110, 200, 120), "ready");
                                    } else {
                                        ui.colored_label(egui::Color32::from_rgb(240, 200, 120), "no access");
                                    }
                                    let note = dev.driver_note();
                                    if !note.is_empty() {
                                        ui.small(note);
                                    }
                                    let spec = dev.spec();
                                    let already = self
                                        .draft
                                        .as_ref()
                                        .map(|d| d.usb_hosts.iter().any(|s| s.eq_ignore_ascii_case(&spec)))
                                        .unwrap_or(false);
                                    if already {
                                        ui.label("added");
                                    } else if ui.add_enabled(self.draft.is_some(), egui::Button::new("Add")).clicked() {
                                        if let Some(d) = self.draft.as_mut() {
                                            d.usb_hosts.push(spec);
                                            self.draft_dirty = true;
                                        }
                                    }
                                });
                            }
                        });
                    }
                    ui.separator();
                    ui.small("No access? Add the device, then press 'Install udev rule' in the VM editor (one-time, pkexec prompt).");
                });
            if !open {
                self.usb_picker = false;
            }
        }

        // --- First-run pool mode chooser ---
        if self.ask_pool_mode {
            let mut close = false;
            egui::Window::new("Choose pool storage mode")
                .collapsible(false)
                .resizable(false)
                .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
                .show(ctx, |ui| {
                    ui.label("This is a new, empty pool. Pick how VM disks are stored (fixed after creation):");
                    ui.add_space(6.0);
                    if ui
                        .add(egui::Button::new("chunked — content-addressed chunks, dedup + compression (default)"))
                        .on_hover_text(
                            "Good for similar/cloned VMs and snapshots on normal SSD/HDD storage.\nFold re-chunks + compresses into objects: ~1.5-2x writes per guest byte.",
                        )
                        .clicked()
                    {
                        match self.pool.set_mode_if_empty("chunked") {
                            Ok(()) => self.msg("pool mode: chunked"),
                            Err(e) => self.set_error(e),
                        }
                        close = true;
                    }
                    if ui
                        .add(egui::Button::new("flat — append-only segments, no dedup, ~1x writes"))
                        .on_hover_text(
                            "Recommended for USB sticks / write-sensitive storage and one-off OS installs.\nRecords are written once (zstd-compressed), fold only commits the map, GC = compaction.",
                        )
                        .clicked()
                    {
                        match self.pool.set_mode_if_empty("flat") {
                            Ok(()) => self.msg("pool mode: flat"),
                            Err(e) => self.set_error(e),
                        }
                        close = true;
                    }
                    ui.add_space(4.0);
                    ui.small("Choose one to continue — the mode cannot be changed later.");
                });
            if close {
                self.ask_pool_mode = false;
                self.refresh_stats_async();
            }
        }

        // --- Error dialog ---
        if let Some(err) = self.error.clone() {
            // show long errors in a modal too
            if err.len() > 80 {
                egui::Window::new("Error").collapsible(false).resizable(false).show(ctx, |ui| {
                    ui.label(&err);
                    if ui.button("OK").clicked() {
                        self.error = None;
                    }
                });
            }
        }
    }
}

fn installed_arches_empty(paths: &Paths) -> bool {
    probe::installed_arches(paths).is_empty()
}

/// Launch the GUI.
pub fn run_gui(paths: Paths) -> eframe::Result<()> {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default().with_inner_size([1200.0, 780.0]).with_title("mymkvm"),
        ..Default::default()
    };
    eframe::run_native(
        "mymkvm",
        options,
        Box::new(move |cc| {
            let app = App::new(cc, paths).map_err(|e| -> Box<dyn std::error::Error + Send + Sync> { e.into() })?;
            Ok(Box::new(app))
        }),
    )
}
