//! The background engine: decides when to boost, applies the boost, keeps it
//! applied to newly started apps, and restores everything exactly afterwards.

pub mod journal;
mod session;
mod tray;

use crate::config::{self, Config, PowerPlan, Profile, TargetPriority};
use crate::icon::IconState;
use crate::ipc::{self, ActiveInfo, Event, EventKind, Mode, Request, Response, Status};
use crate::logging::log;
use crate::sys::process::{self, ProcHandle, ProcInfo, Snapshotter, SystemCpu};
use crate::sys::games::{self, KnownGame, LibraryRoot};
use crate::sys::gpu::{GpuMonitor, GpuSample};
use crate::sys::cpuset::{self, BackgroundSet};
use crate::sys::{self, memory, ntdll, power, services, window};
use session::{Alert, Session};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::AtomicUsize;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};
use windows_sys::core::GUID;

/// Title of the dashboard window (used to bring it to the front).
pub const UI_TITLE: &str = "Avix Optimizer";

const BUSY_GRACE: Duration = Duration::from_secs(45);
/// The standby list is emptied at most this often. Every purge throws away cached game files,
/// so a short interval causes the stutter it is meant to cure.
const PURGE_COOLDOWN: Duration = Duration::from_secs(300);
/// Background apps' memory is freed at most this often (only while RAM is short).
const TRIM_COOLDOWN: Duration = Duration::from_secs(120);
/// The same app isn't trimmed again for this long: it pages back in what it really uses.
const TRIM_AGAIN: Duration = Duration::from_secs(600);
/// Apps smaller than this aren't worth trimming (and small helpers are often the ones that
/// answer hotkeys).
const TRIM_MIN_WORKING_SET: u64 = 128 * 1024 * 1024;
/// At most this many apps are trimmed in one pass, biggest first.
const TRIM_MAX_APPS: usize = 8;
/// A background app counts as busy from this much CPU: averaged over a few ticks, or in one
/// tick (percent of one core), or this much disk / network traffic (MB per second).
const BUSY_CPU_AVERAGE: f32 = 2.0;
const BUSY_CPU_NOW: f32 = 10.0;
const BUSY_IO_MB_S: f32 = 2.0;
/// A throttled app that has been quiet this long gets its normal priority back (it stays on the
/// background cores). One busy moment shouldn't cost an app the whole session.
const RELEASE_AFTER: Duration = Duration::from_secs(30);
/// How often Windows' game list and the store libraries are re-read (new installs, first launches).
const KNOWN_GAMES_REFRESH: Duration = Duration::from_secs(30);
/// 3D-engine use (% of the GPU) that marks the app you're using as a game...
const GPU_BUSY_PERCENT: f32 = 20.0;
/// ...and below which a GPU-detected game counts as idle.
const GPU_IDLE_PERCENT: f32 = 5.0;
/// A GPU-detected game that stays idle this long stops being boosted.
const GPU_IDLE_END: Duration = Duration::from_secs(120);
/// An app that wasn't busy enough is re-checked after this long.
const GPU_RETRY: Duration = Duration::from_secs(120);
/// The GPU counters are closed again when unused this long (keeps the engine tiny).
const GPU_RELEASE: Duration = Duration::from_secs(60);

/// How a game that isn't in any profile was recognised.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum GameSource {
    WindowsList,
    Library(&'static str),
    Gpu,
}

impl GameSource {
    fn reason(self, name: &str) -> String {
        match self {
            GameSource::WindowsList => format!("{name} is running — Windows recognises it as a game"),
            GameSource::Library(s) if s.starts_with("a ") => format!("{name} is running from {s}"),
            GameSource::Library(s) => format!("{name} is running — installed from {s}"),
            GameSource::Gpu => format!("{name} is keeping the GPU busy like a game"),
        }
    }
}

#[derive(Clone, Copy)]
struct GpuProbe {
    pid: u32,
    create: i64,
    samples: u8,
    busy: u8,
}

// ------------------------------------------------------------ single instance

pub struct SingleInstance(#[allow(dead_code)] sys::OwnedHandle);

impl SingleInstance {
    pub fn acquire() -> Option<Self> {
        use windows_sys::Win32::Foundation::ERROR_ALREADY_EXISTS;
        use windows_sys::Win32::System::Threading::CreateMutexW;
        let name = sys::wide(&format!("Local\\Avix.Engine.v1{}", ipc::instance_suffix()));
        let h = unsafe { CreateMutexW(std::ptr::null(), 0, name.as_ptr()) };
        let err = sys::last_error();
        let h = sys::OwnedHandle::new(h)?;
        (err != ERROR_ALREADY_EXISTS).then_some(Self(h))
    }
}

// ------------------------------------------------------------ shared with IPC

pub enum Command {
    SetMode(Mode, Option<String>),
    ReloadConfig,
    PurgeStandby,
    OpenUi,
    Shutdown,
    CheckUpdate,
    InstallUpdate,
}

#[derive(Default)]
pub struct Shared {
    pub status: Mutex<Status>,
    pub commands: Mutex<Vec<Command>>,
    pub hwnd: AtomicUsize,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

pub fn run(guard: SingleInstance, open_ui: bool, paused: bool) {
    journal::restore_from_disk();
    crate::update::cleanup();
    // a trace session left by a crashed engine would run, unread, until the next reboot
    sys::etw::stop_by_name(&sys::etw::session_name());
    let shared = Arc::new(Shared::default());
    let mut engine = Engine::new(shared.clone());
    if paused {
        engine.mode = Mode::Off;
    }
    let s2 = shared.clone();
    ipc::start_server(move |req| handle_request(&s2, req));
    tray::run(engine, open_ui);
    drop(guard);
    log("Engine stopped");
}

fn handle_request(shared: &Shared, req: Request) -> Response {
    let cmd = match req {
        Request::Status => {
            return Response::Status { status: Box::new(lock(&shared.status).clone()) };
        }
        Request::SetMode { mode, profile } => Command::SetMode(mode, profile),
        Request::ReloadConfig => Command::ReloadConfig,
        Request::PurgeStandby => Command::PurgeStandby,
        Request::OpenUi => Command::OpenUi,
        Request::Shutdown => Command::Shutdown,
        Request::CheckUpdate => Command::CheckUpdate,
        Request::InstallUpdate => Command::InstallUpdate,
    };
    lock(&shared.commands).push(cmd);
    tray::wake(shared);
    Response::Ok
}

pub fn spawn_ui() -> Option<std::process::Child> {
    let exe = std::env::current_exe().ok()?;
    std::process::Command::new(exe).args(["--ui", "--no-elevate"]).spawn().ok()
}

// ------------------------------------------------------------ touched processes

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Role {
    Background,
    Target,
    Companion,
}

/// Original settings of a process Avix modified, so it can be put back exactly.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Touched {
    pub pid: u32,
    pub create_time: i64,
    pub name: String,
    pub role: Role,
    pub priority: Option<u32>,
    pub throttle: Option<(u32, u32)>,
    pub mem_priority: Option<u32>,
    pub io_priority: Option<u32>,
    /// Avix put it on the background cores (it had no CPU sets of its own before).
    #[serde(default)]
    pub steered: bool,
    /// Throttling was refused once (access denied): don't try again every tick.
    #[serde(skip)]
    pub no_throttle: bool,
    /// Since when a throttled app has been quiet.
    #[serde(skip)]
    pub quiet_since: Option<Instant>,
}

impl Touched {
    fn new(pid: u32, create_time: i64, name: &str, role: Role) -> Self {
        Self {
            pid,
            create_time,
            name: name.to_string(),
            role,
            priority: None,
            throttle: None,
            mem_priority: None,
            io_priority: None,
            steered: false,
            no_throttle: false,
            quiet_since: None,
        }
    }

    /// Give a throttled app its original priorities back, keeping it on the background cores.
    fn unthrottle(&mut self) -> bool {
        let Some(h) = ProcHandle::open_rw(self.pid).filter(|h| h.create_time() == Some(self.create_time)) else { return false };
        if let Some(p) = self.priority.take() {
            h.set_priority_class(p);
        }
        if let Some((c, s)) = self.throttle.take() {
            h.set_power_throttling(c, s);
        }
        if let Some(m) = self.mem_priority.take() {
            h.set_memory_priority(m);
        }
        if let Some(io) = self.io_priority.take() {
            h.set_io_priority(io);
        }
        true
    }

    /// Priority, EcoQoS, memory or I/O priority was lowered (not only steered).
    fn throttled(&self) -> bool {
        self.priority.is_some() || self.throttle.is_some() || self.mem_priority.is_some() || self.io_priority.is_some()
    }

    fn is_empty(&self) -> bool {
        !self.throttled() && !self.steered
    }

    /// Restore original settings. Skips silently if the PID now belongs to another process.
    pub fn restore(&self) -> bool {
        let Some(h) = ProcHandle::open_rw(self.pid) else { return false };
        if h.create_time() != Some(self.create_time) {
            return false;
        }
        if let Some(p) = self.priority {
            h.set_priority_class(p);
        }
        if let Some((c, s)) = self.throttle {
            h.set_power_throttling(c, s);
        }
        if let Some(m) = self.mem_priority {
            h.set_memory_priority(m);
        }
        if let Some(io) = self.io_priority {
            h.set_io_priority(io);
        }
        if self.steered {
            h.set_default_cpu_sets(&[]);
        }
        true
    }
}

/// Everything needed to undo a boost, as it stands.
fn journal_of(a: &Active) -> journal::Journal {
    let mut touched: Vec<Touched> = a.touched.values().cloned().collect();
    if let Some(t) = &a.target_touched {
        touched.push(t.clone());
    }
    journal::Journal {
        prev_plan: a.prev_plan.as_ref().map(power::to_string),
        plan_applied: a.plan_applied.as_ref().map(power::to_string),
        stopped_services: a.stopped_services.clone(),
        touched,
        timer: a.timer_set,
    }
}

/// Lower a background app's CPU priority, QoS, memory and I/O priority, recording the originals.
fn throttle(h: &ProcHandle, t: &mut Touched, profile: &Profile) {
    if let Some(c) = h.priority_class() {
        if (c == process::PRIO_NORMAL || c == process::PRIO_ABOVE_NORMAL) && h.set_priority_class(process::PRIO_BELOW_NORMAL) {
            t.priority = Some(c);
        }
    }
    if profile.efficiency_mode {
        let orig = h.power_throttling().unwrap_or((0, 0));
        if h.set_efficiency_mode(true) {
            t.throttle = Some(orig);
        }
    }
    if let Some(m) = h.memory_priority() {
        if m > process::MEMORY_PRIORITY_BELOW_NORMAL && h.set_memory_priority(process::MEMORY_PRIORITY_BELOW_NORMAL) {
            t.mem_priority = Some(m);
        }
    }
    if profile.lower_io_priority {
        if let Some(io) = h.io_priority() {
            if io >= process::IO_PRIORITY_NORMAL && h.set_io_priority(process::IO_PRIORITY_LOW) {
                t.io_priority = Some(io);
            }
        }
    }
}

/// Hold a background app back: keep it on the background cores (`steer`), and throttle it when
/// asked. An app that already has CPU sets of its own keeps them.
fn hold_back(p: &ProcInfo, profile: &Profile, steer: Option<&[u32]>, throttle_it: bool) -> Option<Touched> {
    let h = ProcHandle::open_rw(p.pid)?;
    let mut t = Touched::new(p.pid, h.create_time()?, &p.name, Role::Background);
    if let Some(ids) = steer {
        if h.default_cpu_sets().is_some_and(|cur| cur.is_empty()) && h.set_default_cpu_sets(ids) {
            t.steered = true;
        }
    }
    if throttle_it {
        throttle(&h, &mut t, profile);
    }
    (!t.is_empty()).then_some(t)
}

/// Throttle an app that was only steered so far (it became busy).
fn throttle_more(t: &mut Touched, profile: &Profile) -> bool {
    let ok = ProcHandle::open_rw(t.pid).filter(|h| h.create_time() == Some(t.create_time)).is_some_and(|h| {
        throttle(&h, t, profile);
        t.throttled()
    });
    t.no_throttle = !ok;
    ok
}

/// CPU and I/O use of one process, from successive snapshots.
#[derive(Clone, Copy, Default)]
struct Usage {
    create: i64,
    cpu_time: u64,
    io_bytes: u64,
    hard_faults: u32,
    /// Percent of one core over the last tick.
    cpu: f32,
    /// The same, smoothed over a few ticks.
    cpu_avg: f32,
    io_mb_s: f32,
}

impl Usage {
    /// Using enough CPU or disk to compete with a game.
    fn busy(&self) -> bool {
        self.cpu_avg >= BUSY_CPU_AVERAGE || self.cpu >= BUSY_CPU_NOW || self.io_mb_s >= BUSY_IO_MB_S
    }

    /// Clearly idle (well under the busy thresholds, so apps don't flip back and forth).
    fn quiet(&self) -> bool {
        self.cpu_avg < BUSY_CPU_AVERAGE / 2.0 && self.cpu < BUSY_CPU_NOW / 2.0 && self.io_mb_s < BUSY_IO_MB_S / 4.0
    }

    fn next(prev: Option<&Usage>, p: &ProcInfo, secs: f64) -> Usage {
        let mut u = Usage { create: p.create_time, cpu_time: p.cpu_time, io_bytes: p.io_bytes, hard_faults: p.hard_faults, ..Default::default() };
        if let Some(prev) = prev.filter(|x| x.create == p.create_time && secs > 0.0) {
            u.cpu = (p.cpu_time.saturating_sub(prev.cpu_time) as f64 / 1e7 / secs * 100.0) as f32;
            u.io_mb_s = (p.io_bytes.saturating_sub(prev.io_bytes) as f64 / 1048576.0 / secs) as f32;
            u.cpu_avg = prev.cpu_avg + (u.cpu - prev.cpu_avg) * 0.3;
        }
        u
    }
}

/// RAM is genuinely short: under 7 % available, or under 1 GB on small PCs. (Windows keeps
/// "available" high on purpose, so 80 % "in use" is normal and not a reason to act.)
fn memory_is_short(m: &memory::MemStatus) -> bool {
    m.total > 0 && m.avail < (m.total / 100 * 7).max(1024 * 1024 * 1024).min(m.total / 2)
}

/// Make a process snappy: given priority class + never EcoQoS (and honour its timer requests).
fn raise_process(pid: u32, name: &str, class: Option<u32>, role: Role) -> Option<Touched> {
    let h = ProcHandle::open_rw(pid)?;
    let mut t = Touched::new(pid, h.create_time()?, name, role);
    if let Some(class) = class {
        if let Some(orig) = h.priority_class() {
            if orig != class && orig != process::PRIO_HIGH && h.set_priority_class(class) {
                t.priority = Some(orig);
            }
        }
    }
    let orig = h.power_throttling().unwrap_or((0, 0));
    if h.set_power_throttling(process::THROTTLE_EXECUTION_SPEED | process::THROTTLE_IGNORE_TIMER_RESOLUTION, 0) {
        t.throttle = Some(orig);
    }
    Some(t)
}

// ------------------------------------------------------------ engine

#[derive(Clone)]
struct Desired {
    profile: Profile,
    pid: u32,
    name: String,
    create: i64,
    reason: String,
    from_fullscreen: bool,
    manual: bool,
}

struct Active {
    profile: Profile,
    manual: bool,
    from_fullscreen: bool,
    target_pid: u32,
    target_name: String,
    target_create: i64,
    target_touched: Option<Touched>,
    protected_target: bool,
    reason: String,
    since: Instant,
    prev_plan: Option<GUID>,
    plan_applied: Option<GUID>,
    plan_name: String,
    prev_plan_name: String,
    touched: HashMap<u32, Touched>,
    skip: HashSet<u32>,
    /// Background apps that may be held back but are idle so far: left alone and watched.
    watch: HashSet<u32>,
    /// When each app's memory was last trimmed.
    trimmed: HashMap<u32, Instant>,
    session: Session,
    /// The Avix plan was relaxed (idle cores may slow down) because the CPU was speed-limited.
    plan_relaxed: bool,
    fg_exempt: Option<u32>,
    stopped_services: Vec<String>,
    timer_set: bool,
    purges: u32,
    closed: u32,
    journal_dirty: bool,
}

/// A game being measured while Avix is paused. Nothing about it or the PC is changed.
struct Observed {
    pid: u32,
    create: i64,
    name: String,
    profile: String,
    since: Instant,
    session: Session,
}

pub struct Engine {
    pub shared: Arc<Shared>,
    cfg: Config,
    mode: Mode,
    forced_profile: Option<String>,
    snap: Snapshotter,
    procs: Vec<ProcInfo>,
    own_pid: u32,
    own_session: u32,
    elevated: bool,
    active: Option<Active>,
    events: VecDeque<Event>,
    fg_pid: u32,
    fg_name: String,
    fs_candidate: Option<(u32, u8)>,
    trigger_cpu: HashMap<u32, (u64, Instant)>,
    last_busy: HashMap<u32, Instant>,
    windows: Vec<window::AppWindow>,
    known_games: Vec<KnownGame>,
    library_roots: Vec<LibraryRoot>,
    lists_at: Option<Instant>,
    /// pid -> (create time, lowercase exe path if readable); each process is looked up once
    paths: HashMap<u32, (i64, Option<String>)>,
    /// Running games that aren't in a profile: pid -> (create time, how we know)
    games: HashMap<u32, (i64, GameSource)>,
    gpu: Option<GpuMonitor>,
    gpu_sampled: Option<Instant>,
    gpu_probe: Option<GpuProbe>,
    gpu_rejected: HashMap<u32, (i64, Instant)>,
    gpu_busy: HashMap<u32, Instant>,
    sys_cpu: SystemCpu,
    cpu_percent: f32,
    own_cpu: Option<(u64, Instant)>,
    own_cpu_percent: f32,
    lists: Option<(u64, u64)>,
    started: Instant,
    ui_child: Option<std::process::Child>,
    detected: Vec<String>,
    warned_protected: HashSet<String>,
    last_purge: Option<Instant>,
    last_tick: Option<Instant>,
    balloon: Option<(String, String)>,
    updater: crate::update::Checker,
    /// integrated + dedicated GPU (laptops): games get the dedicated one
    hybrid_gpu: bool,
    last_trim: Option<Instant>,
    update_force: bool,
    /// a found update waiting to be announced (not mid-game)
    update_pending: Option<ipc::UpdateInfo>,
    tick_n: u64,
    shut_down: bool,
    /// An update was installed: leave the message loop so the new Avix can take over.
    exit: bool,
    /// Per-process CPU / disk use between ticks: decides which background apps are busy.
    usage: HashMap<u32, Usage>,
    usage_at: Option<Instant>,
    /// The logical processors background apps are steered to (None = this CPU is too small).
    background_cores: Option<BackgroundSet>,
    /// Finished sessions, newest last (sessions.json).
    history: Vec<ipc::SessionRecord>,
    observed: Option<Observed>,
}

impl Engine {
    pub fn new(shared: Arc<Shared>) -> Self {
        let elevated = sys::elevation::is_elevated();
        if elevated {
            memory::enable_privilege("SeDebugPrivilege");
            memory::enable_privilege("SeProfileSingleProcessPrivilege");
        }
        let cfg = Config::load();
        let own_pid = std::process::id();
        let mut snap = Snapshotter::new();
        let procs = snap.take();
        let own_session = procs.iter().find(|p| p.pid == own_pid).map(|p| p.session).unwrap_or(1);
        let mut e = Self {
            shared,
            cfg,
            mode: Mode::Auto,
            forced_profile: None,
            snap,
            procs,
            own_pid,
            own_session,
            elevated,
            active: None,
            events: VecDeque::new(),
            fg_pid: 0,
            fg_name: String::new(),
            fs_candidate: None,
            trigger_cpu: HashMap::new(),
            last_busy: HashMap::new(),
            windows: Vec::new(),
            known_games: Vec::new(),
            library_roots: Vec::new(),
            lists_at: None,
            paths: HashMap::new(),
            games: HashMap::new(),
            gpu: None,
            gpu_sampled: None,
            gpu_probe: None,
            gpu_rejected: HashMap::new(),
            gpu_busy: HashMap::new(),
            sys_cpu: SystemCpu::default(),
            cpu_percent: 0.0,
            own_cpu: None,
            own_cpu_percent: 0.0,
            lists: None,
            started: Instant::now(),
            ui_child: None,
            detected: Vec::new(),
            warned_protected: HashSet::new(),
            last_purge: None,
            last_tick: None,
            balloon: None,
            tick_n: 0,
            shut_down: false,
            updater: crate::update::Checker::new(),
            hybrid_gpu: sys::hardware::is_hybrid(&sys::hardware::gpus()) || cfg!(debug_assertions) && std::env::var_os("AVIX_FAKE_HYBRID").is_some(),
            last_trim: None,
            update_force: false,
            update_pending: None,
            exit: false,
            usage: HashMap::new(),
            usage_at: None,
            background_cores: cpuset::background_set(&cpuset::cpus()),
            history: session::load_history(),
            observed: None,
        };
        e.sys_cpu.sample();
        for note in std::mem::take(&mut e.cfg.migration_notes) {
            e.event(EventKind::Info, note);
        }
        if elevated {
            e.event(EventKind::Info, "Engine started — watching for games & heavy apps".into());
        } else {
            e.event(
                EventKind::Warn,
                "Engine started without admin rights: services, the standby cleaner and system processes are off".into(),
            );
        }
        e
    }

    pub fn poll_ms(&self) -> u64 {
        self.cfg.poll_interval_ms
    }

    pub fn hotkey_enabled(&self) -> bool {
        self.cfg.hotkey
    }

    fn event(&mut self, kind: EventKind, text: String) {
        log(&text);
        self.events.push_back(Event { time: sys::local_time(), kind, text });
        while self.events.len() > 80 {
            self.events.pop_front();
        }
    }

    fn proc_by_pid(&self, pid: u32) -> Option<&ProcInfo> {
        self.procs.iter().find(|p| p.pid == pid)
    }

    // -------------------------------------------------------- main loop

    pub fn tick(&mut self) {
        if self.shut_down {
            return;
        }
        self.tick_n += 1;
        self.last_tick = Some(Instant::now());
        self.procs = self.snap.take();
        self.update_usage();
        self.windows = window::app_windows();
        self.update_foreground();
        self.update_trigger_cpu();
        self.update_games();
        self.cpu_percent = self.sys_cpu.sample();

        let desired = self.compute_desired();
        let action = match (&self.active, &desired) {
            (None, None) => 0,
            (None, Some(_)) => 1,
            (Some(_), None) => 2,
            (Some(a), Some(d)) => {
                if a.profile.name != d.profile.name || a.manual != d.manual {
                    3
                } else if a.target_pid != d.pid {
                    4
                } else {
                    0
                }
            }
        };
        match (action, desired) {
            (1, Some(d)) => self.activate(d),
            (2, _) => self.deactivate(),
            (3, Some(d)) => {
                self.deactivate();
                self.activate(d);
            }
            (4, Some(d)) => self.retarget(d),
            _ => {}
        }
        if self.active.is_some() {
            self.maintain();
        }
        self.observe();
        self.update_tick();
        self.publish();
    }

    /// While Avix is paused, the game that would have been boosted is still measured (frame
    /// rate, hitches, system signals) and nothing is changed. Those sessions are the baseline
    /// boosted sessions get compared with.
    fn observe(&mut self) {
        let want = if self.mode == Mode::Off && self.cfg.frame_stats && self.active.is_none() {
            self.auto_desired().filter(|d| d.pid != 0)
        } else {
            None
        };
        let same = matches!((&self.observed, &want), (Some(o), Some(d)) if o.pid == d.pid && o.create == d.create);
        if !same {
            if let Some(o) = self.observed.take() {
                if let Some(r) = o.session.record(&o.name, &o.profile, o.since.elapsed().as_secs() / 60, false) {
                    self.event(EventKind::Info, format!("{} session (Avix paused, measured only): {}", r.game, session::describe(&r)));
                    self.history.push(r);
                    session::save_history(&mut self.history);
                }
            }
            if let Some(d) = want {
                self.observed = Some(Observed {
                    pid: d.pid,
                    create: d.create,
                    name: d.name,
                    profile: d.profile.name,
                    since: Instant::now(),
                    session: Session::start(true, self.elevated),
                });
            }
        }
        let seen = self.observed.as_ref().map(|o| (self.in_focus(o.pid), self.top_background(o.pid)));
        if let (Some(o), Some((in_focus, top))) = (self.observed.as_mut(), seen) {
            let hard_faults = self.usage.get(&o.pid).map(|u| u.hard_faults);
            // alerts are for the guards, which don't act while paused
            let _ = o.session.tick(o.pid, in_focus, hard_faults, top);
        }
    }

    /// Per-process CPU and disk use since the last look (at most twice a second, so a burst of
    /// foreground-change ticks doesn't turn into noisy readings).
    fn update_usage(&mut self) {
        let now = Instant::now();
        let secs = self.usage_at.map(|t| now.duration_since(t).as_secs_f64());
        if secs.is_some_and(|s| s < 0.5) {
            return;
        }
        let secs = secs.unwrap_or(0.0);
        let mut next = HashMap::with_capacity(self.procs.len());
        for p in &self.procs {
            next.insert(p.pid, Usage::next(self.usage.get(&p.pid), p, secs));
        }
        self.usage = next;
        self.usage_at = Some(now);
    }

    /// Is this app the one the user is looking at? Its frames are only counted then (games slow
    /// themselves down in the background). Store / Game Pass games have their window owned by
    /// Windows' frame host, and some games by a child process, so those count as in focus too.
    fn in_focus(&self, pid: u32) -> bool {
        pid != 0
            && (self.fg_pid == pid
                || self.fg_name.eq_ignore_ascii_case("applicationframehost.exe")
                || self.proc_by_pid(self.fg_pid).is_some_and(|p| p.ppid == pid))
    }

    /// The busiest app other than the boosted one: (name, percent of one core).
    fn top_background(&self, target: u32) -> Option<(String, f32)> {
        self.procs
            .iter()
            .filter(|p| p.pid != 0 && p.pid != target && p.pid != self.own_pid)
            .filter_map(|p| self.usage.get(&p.pid).map(|u| (p, u.cpu)))
            .max_by(|a, b| a.1.total_cmp(&b.1))
            .map(|(p, cpu)| (p.name.clone(), cpu))
    }

    /// Daily update check; a new version is announced once, and never in the middle of a game.
    fn update_tick(&mut self) {
        let force = std::mem::take(&mut self.update_force);
        // only after the user said yes on the first-run screen
        if let Some(info) = self.updater.tick(self.cfg.check_updates && self.cfg.welcomed, force) {
            self.event(
                EventKind::Info,
                format!("Avix {} is available (you have {}) — get it from the tray menu or the dashboard", info.version, crate::update::current_version()),
            );
            self.update_pending = Some(info);
        }
        if self.active.is_none() && self.updater.has_staged() {
            self.apply_update();
            return;
        }
        if self.active.is_none() {
            if let Some(info) = self.update_pending.take() {
                // test instances (debug AVIX_INSTANCE) stay quiet
                if ipc::instance_suffix().is_empty() {
                    self.balloon = Some((format!("Avix {} is available", info.version), "Click here to open Avix and update".into()));
                }
            }
        }
    }

    pub fn update_available(&self) -> Option<ipc::UpdateInfo> {
        self.updater.available()
    }

    /// The user asked for the update: download and verify it in the background. It is swapped in
    /// by `apply_update` once it's ready and no boost is running.
    pub fn install_update(&mut self) {
        if let Some(u) = self.updater.available() {
            self.event(EventKind::Info, format!("Downloading Avix {}…", u.version));
            self.updater.start_install();
            self.publish();
        }
    }

    /// Replace Avix.exe with the verified download and start it. Everything a boost changed is
    /// restored first; the new engine takes over as soon as this one exits.
    fn apply_update(&mut self) {
        let Some(new) = self.updater.take_staged() else { return };
        let exe = match crate::update::swap_in(&new) {
            Ok(exe) => exe,
            Err(e) => {
                let _ = std::fs::remove_file(&new);
                self.event(EventKind::Warn, format!("Update not installed: {e}"));
                self.updater.install_failed(e);
                return;
            }
        };
        let ui_open = self.ui_child.as_mut().is_some_and(|c| matches!(c.try_wait(), Ok(None)));
        self.event(EventKind::Info, "Update installed — restarting Avix".into());
        self.shutdown();
        if !(cfg!(debug_assertions) && std::env::var_os("AVIX_UPDATE_NO_RESTART").is_some()) {
            let mut cmd = std::process::Command::new(exe);
            // the new engine waits for this one to exit before it takes over
            cmd.arg("--wait-pid").arg(self.own_pid.to_string());
            if !ui_open {
                cmd.arg("--tray");
            }
            if !self.elevated {
                // limited mode was the user's choice: don't greet them with a UAC prompt
                cmd.arg("--no-elevate");
            }
            if let Err(e) = cmd.spawn() {
                log(&format!("Couldn't start the updated Avix: {e}"));
            }
        }
        self.exit = true;
    }

    /// Set after an update was installed: the message loop should end.
    pub fn wants_exit(&self) -> bool {
        self.exit
    }

    /// Foreground changed (WinEvent hook) - react quickly, but not more than 4x/second.
    pub fn on_foreground(&mut self) {
        if self.last_tick.is_some_and(|t| t.elapsed() < Duration::from_millis(250)) {
            return;
        }
        self.tick();
    }

    fn update_foreground(&mut self) {
        let fg = window::foreground();
        self.fg_pid = fg.map(|(_, pid)| pid).unwrap_or(0);
        self.fg_name = self.proc_by_pid(self.fg_pid).map(|p| p.name.clone()).unwrap_or_default();

        // Fullscreen candidate: the focused window first, otherwise any fullscreen app window
        // (e.g. a game behind the dashboard, or on another monitor). Needs two sightings in a row.
        let ok = |pid: u32| {
            self.proc_by_pid(pid).is_some_and(|p| {
                pid != self.own_pid
                    && p.session == self.own_session
                    && !games::is_not_game(&p.name_lc)
                    && !config::contains(&self.cfg.fullscreen_ignore, &p.name_lc)
                    && !config::contains(&self.cfg.never_touch, &p.name_lc)
            })
        };
        let cand = fg
            .filter(|(h, _)| window::is_fullscreen(*h))
            .map(|(_, pid)| pid)
            .filter(|&pid| ok(pid))
            .or_else(|| self.windows.iter().filter(|w| w.fullscreen).map(|w| w.pid).find(|&pid| ok(pid)));
        self.fs_candidate = match (cand, self.fs_candidate) {
            (Some(p), Some((q, n))) if p == q => Some((p, n.saturating_add(1))),
            (Some(p), _) => Some((p, 1)),
            (None, _) => None,
        };
    }

    /// Track CPU use of trigger processes for profiles that only boost while busy.
    fn update_trigger_cpu(&mut self) {
        let now = Instant::now();
        let watched: Vec<(&Vec<String>, f32)> = self
            .cfg
            .profiles
            .iter()
            .filter(|p| p.enabled && p.min_cpu_core_percent > 0.0)
            .map(|p| (&p.triggers, p.min_cpu_core_percent))
            .collect();
        if watched.is_empty() {
            self.trigger_cpu.clear();
            return;
        }
        let mut seen = HashSet::new();
        for p in &self.procs {
            let Some(threshold) = watched
                .iter()
                .filter(|(t, _)| config::contains(t, &p.name_lc))
                .map(|(_, th)| *th)
                .reduce(f32::min)
            else {
                continue;
            };
            seen.insert(p.pid);
            if let Some((cpu, at)) = self.trigger_cpu.insert(p.pid, (p.cpu_time, now)) {
                let secs = now.duration_since(at).as_secs_f64();
                if secs > 0.1 {
                    let core_pct = p.cpu_time.saturating_sub(cpu) as f64 / 1e7 / secs * 100.0;
                    if core_pct >= threshold as f64 {
                        self.last_busy.insert(p.pid, now);
                    }
                }
            }
        }
        self.trigger_cpu.retain(|pid, _| seen.contains(pid));
        self.last_busy.retain(|pid, t| seen.contains(pid) && now.duration_since(*t) < BUSY_GRACE);
    }

    /// Could this process be a game nobody put in a profile? (Cheap checks only.)
    fn detectable(&self, p: &ProcInfo) -> bool {
        p.pid > 4
            && p.pid != self.own_pid
            && p.session == self.own_session
            && !games::is_not_game(&p.name_lc)
            && !config::contains(&self.cfg.never_touch, &p.name_lc)
            && !config::is_input_path(&p.name_lc)
            && !config::contains(&self.cfg.fullscreen_ignore, &p.name_lc)
            // apps named in a profile follow that profile's rules (e.g. AI apps boost only while busy)
            && !self.cfg.profiles.iter().any(|pr| config::contains(&pr.triggers, &p.name_lc))
    }

    /// Find running games that aren't in any profile - whether they started before or after
    /// Avix, fullscreen or windowed - from Windows' own game list, the game stores' install
    /// folders, and (for the app you're using) how hard it drives the GPU's 3D engine.
    fn update_games(&mut self) {
        let now = Instant::now();
        let (use_list, use_libs, use_gpu) = (self.cfg.windows_games, self.cfg.library_games, self.cfg.gpu_games);
        if !use_list {
            self.known_games.clear();
        }
        if !use_libs {
            self.library_roots.clear();
        }
        if (use_list || use_libs) && self.lists_at.map_or(true, |t| now.duration_since(t) >= KNOWN_GAMES_REFRESH) {
            if use_list {
                self.known_games = games::windows_known();
            }
            if use_libs {
                self.library_roots = games::library_roots();
            }
            self.lists_at = Some(now);
        }

        // forget processes that exited (or whose pid was reused)
        let alive: HashMap<u32, i64> = self.procs.iter().map(|p| (p.pid, p.create_time)).collect();
        self.paths.retain(|pid, (ct, _)| alive.get(pid) == Some(ct));
        self.gpu_rejected.retain(|pid, (ct, _)| alive.get(pid) == Some(ct));
        self.gpu_busy.retain(|pid, _| alive.contains_key(pid));
        self.games.retain(|pid, (ct, src)| {
            alive.get(pid) == Some(ct)
                && match src {
                    GameSource::WindowsList => use_list,
                    GameSource::Library(_) => use_libs,
                    GameSource::Gpu => use_gpu,
                }
        });

        // a store-installed app counts once it shows a real window (skips helpers and installers)
        let windowed: HashSet<u32> =
            self.windows.iter().filter(|w| w.width >= 400 && w.height >= 300).map(|w| w.pid).collect();
        let mut found = Vec::new();
        for p in &self.procs {
            if self.games.contains_key(&p.pid) {
                continue;
            }
            let known: Vec<&KnownGame> = self.known_games.iter().filter(|g| g.name_lc == p.name_lc).collect();
            let has_window = use_libs && windowed.contains(&p.pid);
            if (known.is_empty() && !has_window) || !self.detectable(p) {
                continue;
            }
            // kernel anti-cheat: never open a handle to the game, its name has to do
            let protected = config::contains(&self.cfg.anticheat_protected, &p.name_lc);
            let path = match self.paths.get(&p.pid) {
                Some((_, path)) => path.clone(),
                None => {
                    let path = if protected { None } else { process::image_path(p.pid).map(|s| s.to_lowercase()) };
                    self.paths.insert(p.pid, (p.create_time, path.clone()));
                    path
                }
            };
            let listed = !known.is_empty()
                && match &path {
                    Some(lc) => known.iter().any(|g| &g.path_lc == lc),
                    None => protected || known.iter().any(|g| g.name_is_distinctive()),
                };
            let src = if listed {
                Some(GameSource::WindowsList)
            } else if has_window {
                path.as_deref().and_then(|lc| games::library_of(lc, &self.library_roots)).map(GameSource::Library)
            } else {
                None
            };
            if let Some(src) = src {
                found.push((p.pid, p.create_time, src));
            }
        }
        for (pid, ct, src) in found {
            self.games.insert(pid, (ct, src));
        }
        self.update_gpu_games(now);
    }

    /// The app you're using, if it's a candidate for the GPU check: big window, not known yet.
    fn gpu_candidate(&self) -> Option<(u32, i64)> {
        let p = self.proc_by_pid(self.fg_pid)?;
        if self.games.contains_key(&p.pid) || !self.detectable(p) {
            return None;
        }
        if self.gpu_rejected.get(&p.pid).is_some_and(|(ct, at)| *ct == p.create_time && at.elapsed() < GPU_RETRY) {
            return None;
        }
        let big = self.windows.iter().any(|w| w.pid == p.pid && (w.fullscreen || (w.width >= 800 && w.height >= 500)));
        big.then_some((p.pid, p.create_time))
    }

    /// One GPU sample, at most every 1.5 s. The counters are opened on first use (that first
    /// collection only primes them) and closed again once unused for a minute.
    fn gpu_sample(&mut self, now: Instant) -> Option<GpuSample> {
        if self.gpu_sampled.is_some_and(|t| now.duration_since(t) < Duration::from_millis(1500)) {
            return None;
        }
        self.gpu_sampled = Some(now);
        match self.gpu.as_mut() {
            Some(g) => Some(g.sample()),
            None => {
                let mut g = GpuMonitor::new()?;
                g.sample();
                self.gpu = Some(g);
                None
            }
        }
    }

    /// Games from anywhere (no store, no list, windowed): the app you're using counts as a game
    /// once its 3D-engine use stays high, and stops counting after it idles for a while.
    fn update_gpu_games(&mut self, now: Instant) {
        let auto = self.cfg.gpu_games && self.mode == Mode::Auto;
        let target = self
            .active
            .as_ref()
            .filter(|a| auto && !a.manual)
            .map(|a| a.target_pid)
            .filter(|pid| matches!(self.games.get(pid), Some((_, GameSource::Gpu))));
        let probe = if auto && self.active.is_none() { self.gpu_candidate() } else { None };
        if probe.is_none() {
            self.gpu_probe = None;
        }
        // a boosted GPU game only needs a check every ~10 s
        let due = probe.is_some()
            || (target.is_some() && self.gpu_sampled.map_or(true, |t| now.duration_since(t) >= Duration::from_secs(10)));
        if !due {
            if self.gpu.is_some() && self.gpu_sampled.map_or(true, |t| now.duration_since(t) >= GPU_RELEASE) {
                self.gpu = None;
            }
            return;
        }
        let Some(sample) = self.gpu_sample(now) else { return };
        let use_of = |pid: u32| sample.per_pid_3d.get(&pid).copied().unwrap_or(0.0);

        if let Some(pid) = target {
            if use_of(pid) >= GPU_IDLE_PERCENT {
                self.gpu_busy.insert(pid, now);
            }
            if self.gpu_busy.get(&pid).map_or(true, |t| now.duration_since(*t) >= GPU_IDLE_END) {
                self.games.remove(&pid);
                let name = self.proc_by_pid(pid).map(|p| p.name.clone()).unwrap_or_default();
                self.event(EventKind::Info, format!("{name} stopped using the GPU — no longer boosting it"));
            }
        }
        if let Some((pid, create)) = probe {
            let mut pr = match self.gpu_probe {
                Some(pr) if pr.pid == pid && pr.create == create => pr,
                _ => GpuProbe { pid, create, samples: 0, busy: 0 },
            };
            pr.samples += 1;
            if use_of(pid) >= GPU_BUSY_PERCENT {
                pr.busy += 1;
            }
            self.gpu_probe = None;
            if pr.busy >= 3 {
                self.games.insert(pid, (create, GameSource::Gpu));
                self.gpu_busy.insert(pid, now);
                let name = self.proc_by_pid(pid).map(|p| p.name.clone()).unwrap_or_default();
                if !self.detected.iter().any(|x| x.eq_ignore_ascii_case(&name)) {
                    self.detected.push(name.clone());
                    self.event(
                        EventKind::Info,
                        format!("{name} keeps the GPU busy, so Avix treats it as a game — add it to a profile so it boosts instantly"),
                    );
                }
            } else if pr.samples >= 6 {
                self.gpu_rejected.insert(pid, (create, now));
            } else {
                self.gpu_probe = Some(pr);
            }
        }
    }

    fn eligible_fg_target(&self) -> Option<&ProcInfo> {
        let p = self.proc_by_pid(self.fg_pid)?;
        let bad = p.pid == self.own_pid
            || p.pid <= 4
            || config::contains(&self.cfg.never_touch, &p.name_lc)
            || config::contains(&self.cfg.fullscreen_ignore, &p.name_lc);
        (!bad).then_some(p)
    }

    fn compute_desired(&mut self) -> Option<Desired> {
        match self.mode {
            Mode::Off => None,
            Mode::On => {
                let profile = self
                    .forced_profile
                    .as_ref()
                    .and_then(|n| self.cfg.profile(n))
                    .or_else(|| self.cfg.profiles.iter().find(|p| p.enabled))
                    .cloned()
                    .unwrap_or_default();
                // target follows the foreground app; otherwise keep the previous target while alive
                let target = self.eligible_fg_target().map(|p| (p.pid, p.name.clone(), p.create_time)).or_else(|| {
                    let a = self.active.as_ref().filter(|a| a.manual && a.target_pid != 0)?;
                    let p = self.procs.iter().find(|p| p.pid == a.target_pid && p.create_time == a.target_create)?;
                    Some((p.pid, p.name.clone(), p.create_time))
                });
                let (pid, name, create) = target.unwrap_or((0, String::new(), 0));
                Some(Desired {
                    profile,
                    pid,
                    name,
                    create,
                    reason: "Manual boost".into(),
                    from_fullscreen: false,
                    manual: true,
                })
            }
            Mode::Auto => self.auto_desired(),
        }
    }

    fn auto_desired(&mut self) -> Option<Desired> {
        let now = Instant::now();
        let mut best: Option<(usize, Desired)> = None;

        for (i, prof) in self.cfg.profiles.iter().enumerate() {
            // the profile for detected games also picks up games Windows has recognised
            let games_profile = !self.games.is_empty() && prof.name.eq_ignore_ascii_case(&self.cfg.fullscreen_profile);
            if !prof.enabled || (prof.triggers.is_empty() && !games_profile) {
                continue;
            }
            let mut cands: Vec<&ProcInfo> = self
                .procs
                .iter()
                .filter(|x| {
                    config::contains(&prof.triggers, &x.name_lc) || (games_profile && self.games.contains_key(&x.pid))
                })
                .collect();
            if prof.min_cpu_core_percent > 0.0 {
                cands.retain(|x| self.last_busy.get(&x.pid).is_some_and(|t| now.duration_since(*t) < BUSY_GRACE));
            }
            if cands.is_empty() {
                continue;
            }
            let current = self.active.as_ref().map(|a| a.target_pid).unwrap_or(0);
            let pick = cands
                .iter()
                .find(|x| x.pid == current)
                .or_else(|| cands.iter().find(|x| x.pid == self.fg_pid))
                .or_else(|| cands.iter().max_by_key(|x| x.working_set))
                .copied()
                .expect("non-empty");
            let reason = match self.games.get(&pick.pid) {
                Some((_, src)) if !config::contains(&prof.triggers, &pick.name_lc) => src.reason(&pick.name),
                _ => format!("{} is running", pick.name),
            };
            best = Some((
                i,
                Desired {
                    profile: prof.clone(),
                    pid: pick.pid,
                    name: pick.name.clone(),
                    create: pick.create_time,
                    reason,
                    from_fullscreen: false,
                    manual: false,
                },
            ));
            break;
        }

        if self.cfg.auto_fullscreen {
            let fs_idx = self
                .cfg
                .profiles
                .iter()
                .position(|p| p.enabled && p.name.eq_ignore_ascii_case(&self.cfg.fullscreen_profile));
            if let Some(fi) = fs_idx {
                // sticky: keep a fullscreen-detected game boosted while it runs (even alt-tabbed)
                let sticky = self.active.as_ref().filter(|a| a.from_fullscreen && !a.manual).and_then(|a| {
                    self.procs.iter().find(|x| x.pid == a.target_pid && x.create_time == a.target_create)
                });
                let fresh = self
                    .fs_candidate
                    .filter(|(_, n)| *n >= 2)
                    .and_then(|(pid, _)| self.proc_by_pid(pid));
                if let Some(c) = sticky.or(fresh) {
                    if best.as_ref().map_or(true, |(bi, _)| fi < *bi) {
                        let in_profile = self.cfg.profiles.iter().any(|p| config::contains(&p.triggers, &c.name_lc));
                        let name = c.name.clone();
                        let d = Desired {
                            profile: self.cfg.profiles[fi].clone(),
                            pid: c.pid,
                            name: name.clone(),
                            create: c.create_time,
                            reason: format!("{name} is fullscreen"),
                            from_fullscreen: true,
                            manual: false,
                        };
                        if !in_profile && !self.detected.iter().any(|x| x.eq_ignore_ascii_case(&name)) {
                            self.detected.push(name.clone());
                            self.event(
                                EventKind::Info,
                                format!("Detected fullscreen app {name} — add it to a profile so it boosts instantly"),
                            );
                        }
                        best = Some((fi, d));
                    }
                }
            }
        }
        best.map(|(_, d)| d)
    }

    // -------------------------------------------------------- boost on / off

    fn activate(&mut self, d: Desired) {
        let mut a = Active {
            profile: d.profile.clone(),
            manual: d.manual,
            from_fullscreen: d.from_fullscreen,
            target_pid: d.pid,
            target_name: d.name.clone(),
            target_create: d.create,
            target_touched: None,
            protected_target: false,
            reason: d.reason.clone(),
            since: Instant::now(),
            prev_plan: None,
            plan_applied: None,
            plan_name: String::new(),
            prev_plan_name: String::new(),
            touched: HashMap::new(),
            skip: HashSet::new(),
            watch: HashSet::new(),
            trimmed: HashMap::new(),
            session: Session::start(self.cfg.frame_stats, self.elevated),
            plan_relaxed: false,
            fg_exempt: None,
            stopped_services: Vec::new(),
            timer_set: false,
            purges: 0,
            closed: 0,
            journal_dirty: true,
        };
        let mut warnings = Vec::new();

        // 1. power plan
        let plan = match d.profile.power_plan {
            PowerPlan::Keep => None,
            PowerPlan::HighPerformance => Some(Ok(power::HIGH_PERFORMANCE)),
            PowerPlan::AvixUltimate => Some(power::ensure_avix_plan()),
        };
        match plan {
            Some(Ok(g)) => {
                let prev = power::active();
                if prev.map_or(true, |p| !power::same(&p, &g)) {
                    // Write-ahead (see journal.rs): the plan outlives Avix, even a reboot.
                    let mut j = journal_of(&a);
                    j.prev_plan = prev.as_ref().map(power::to_string);
                    j.plan_applied = Some(power::to_string(&g));
                    journal::write(&j);
                    match power::set_active(&g) {
                        Ok(()) => {
                            a.prev_plan = prev;
                            a.prev_plan_name = prev.map(|p| power::name_of(&p)).unwrap_or_default();
                            a.plan_applied = Some(g);
                        }
                        Err(e) => warnings.push(format!("Power plan switch failed: {e}")),
                    }
                }
                a.plan_name = power::name_of(&g);
            }
            Some(Err(e)) => warnings.push(format!("Power plan unavailable: {e}")),
            None => a.plan_name = power::active().map(|g| power::name_of(&g)).unwrap_or_default(),
        }

        // 2. pause services (write-ahead: journaled before they stop)
        if self.elevated {
            let running: Vec<String> = d.profile.pause_services.iter().filter(|s| services::is_running(s)).cloned().collect();
            if !running.is_empty() {
                let mut j = journal_of(&a);
                j.stopped_services.extend(running.iter().cloned());
                journal::write(&j);
            }
            for s in running {
                match services::stop(&s) {
                    Ok(()) => a.stopped_services.push(s),
                    Err(e) => warnings.push(format!("Couldn't pause service {s}: {e}")),
                }
            }
        }

        // 3. timer resolution
        if d.profile.timer_resolution {
            a.timer_set = ntdll::request_timer_resolution(true);
        }

        self.active = Some(a);
        self.apply_target();
        self.prefer_dgpu_for_target();
        for w in warnings {
            self.event(EventKind::Warn, w);
        }

        let a = self.active.as_ref().expect("just set");
        let mut bits = Vec::new();
        if !a.plan_name.is_empty() && a.plan_applied.is_some() {
            bits.push(format!("power: {}", a.plan_name));
        }
        if !a.stopped_services.is_empty() {
            bits.push(format!("paused {}", a.stopped_services.join(", ")));
        }
        let target = if a.target_name.is_empty() { "system".to_string() } else { a.target_name.clone() };
        // the reason usually just restates the target ("x.exe is running"); only add it when it says more
        let reason = if a.reason.eq_ignore_ascii_case(&format!("{target} is running")) || a.reason.is_empty() {
            String::new()
        } else {
            format!(" ({})", a.reason)
        };
        let msg = format!(
            "Boost on: {} for {}{}{}",
            a.profile.name,
            target,
            reason,
            if bits.is_empty() { String::new() } else { format!(" · {}", bits.join(" · ")) }
        );
        let balloon = (format!("Boosting: {}", a.profile.name), format!("{target} — background apps throttled"));
        self.event(EventKind::Boost, msg);
        if self.cfg.notifications {
            self.balloon = Some(balloon);
        }
        self.write_journal();
    }

    /// Laptops with two GPUs: set Windows' graphics preference so the boosted game runs on the
    /// dedicated GPU (takes effect the next time the game starts). Never overrides a user choice.
    fn prefer_dgpu_for_target(&mut self) {
        if !self.cfg.prefer_dgpu || !self.hybrid_gpu {
            return;
        }
        let Some((pid, name)) = self.active.as_ref().filter(|a| a.target_pid != 0).map(|a| (a.target_pid, a.target_name.clone()))
        else {
            return;
        };
        let lc = name.to_lowercase();
        let path = if config::contains(&self.cfg.anticheat_protected, &lc) {
            // anti-cheat games: no handle to the game, take its path from Windows' game list
            games::windows_known().into_iter().find(|g| g.name_lc == lc).map(|g| g.path_lc)
        } else {
            process::image_path(pid)
        };
        if let Some(p) = path {
            if crate::tweaks::gpu_pref::prefer_dedicated(&p) {
                self.event(
                    EventKind::Info,
                    format!("{name} is set to run on the dedicated GPU from its next launch (Windows graphics setting)"),
                );
            }
        }
    }

    /// Apply target settings (priority + no EcoQoS) unless it's anti-cheat protected.
    fn apply_target(&mut self) {
        let Some(mut a) = self.active.take() else { return };
        if a.target_pid != 0 {
            if let Some(t) = a.touched.remove(&a.target_pid) {
                t.restore();
            }
            let lc = a.target_name.to_lowercase();
            a.protected_target = config::contains(&self.cfg.anticheat_protected, &lc);
            if a.protected_target {
                if self.warned_protected.insert(lc) {
                    self.event(
                        EventKind::Info,
                        format!(
                            "{} uses kernel anti-cheat — Avix won't touch the game process itself, only everything around it. Tip: set its launch priority in Profiles.",
                            a.target_name
                        ),
                    );
                }
            } else {
                let class = match a.profile.priority {
                    TargetPriority::Keep => None,
                    TargetPriority::AboveNormal => Some(process::PRIO_ABOVE_NORMAL),
                    TargetPriority::High => Some(process::PRIO_HIGH),
                };
                a.target_touched = raise_process(a.target_pid, &a.target_name, class, Role::Target);
                if a.target_touched.is_none() {
                    self.event(EventKind::Warn, format!("Couldn't adjust {} (access denied)", a.target_name));
                }
            }
        }
        a.journal_dirty = true;
        self.active = Some(a);
    }

    fn retarget(&mut self, d: Desired) {
        if let Some(a) = self.active.as_mut() {
            if let Some(t) = a.target_touched.take() {
                t.restore();
            }
            a.target_pid = d.pid;
            a.target_name = d.name.clone();
            a.target_create = d.create;
            a.reason = d.reason;
            a.from_fullscreen = d.from_fullscreen;
            a.protected_target = false;
        }
        self.apply_target();
        self.prefer_dgpu_for_target();
        if !d.name.is_empty() {
            self.event(EventKind::Boost, format!("Boost target -> {}", d.name));
        }
    }

    fn maintain(&mut self) {
        let Some(mut a) = self.active.take() else { return };
        let mut events: Vec<(EventKind, String)> = Vec::new();
        let alive: HashSet<u32> = self.procs.iter().map(|p| p.pid).collect();
        let before = a.touched.len();
        a.touched.retain(|pid, _| alive.contains(pid));
        a.skip.retain(|pid| alive.contains(pid));
        if a.touched.len() != before {
            a.journal_dirty = true;
        }

        // Foreground exemption: whatever you're looking at is never throttled.
        let fg = self.fg_pid;
        if a.fg_exempt != Some(fg) {
            if let Some(old) = a.fg_exempt.take() {
                a.skip.remove(&old);
            }
            if fg != 0 && fg != a.target_pid {
                if let Some(t) = a.touched.get(&fg).filter(|t| t.role == Role::Background).cloned() {
                    t.restore();
                    a.touched.remove(&fg);
                    a.journal_dirty = true;
                }
                if !a.touched.contains_key(&fg) {
                    a.fg_exempt = Some(fg);
                    a.skip.insert(fg);
                }
            }
        }

        a.watch.retain(|pid| alive.contains(pid));
        a.trimmed.retain(|pid, _| alive.contains(pid));

        let cfg = &self.cfg;
        let steer: Option<&[u32]> =
            if a.profile.steer_background { self.background_cores.as_ref().map(|b| b.ids.as_slice()) } else { None };
        let mut to_close = Vec::new();
        // apps released from throttling that aren't steered either: back to being watched
        let mut released: Vec<u32> = Vec::new();
        for p in &self.procs {
            if p.pid <= 4 || p.pid == self.own_pid || p.pid == a.target_pid || a.skip.contains(&p.pid) {
                continue;
            }
            let lc = &p.name_lc;
            // Busy = using enough CPU or disk to get in the game's way. Idle apps are only
            // steered (which costs them nothing) unless the profile says to throttle them too.
            let busy = a.profile.throttle_idle
                || config::contains(&cfg.background_hogs, lc)
                || self.usage.get(&p.pid).is_some_and(|u| u.busy());
            if let Some(t) = a.touched.get_mut(&p.pid) {
                if t.role != Role::Background || !a.profile.throttle_background {
                    continue;
                }
                if busy {
                    t.quiet_since = None;
                    if !t.throttled() && !t.no_throttle && throttle_more(t, &a.profile) {
                        a.journal_dirty = true;
                    }
                } else if t.throttled() {
                    if !self.usage.get(&p.pid).is_some_and(|u| u.quiet()) {
                        t.quiet_since = None;
                    } else if t.quiet_since.get_or_insert_with(Instant::now).elapsed() >= RELEASE_AFTER {
                        t.quiet_since = None;
                        if t.unthrottle() {
                            a.journal_dirty = true;
                            if t.is_empty() {
                                released.push(p.pid);
                            }
                        }
                    }
                }
                continue;
            }
            if a.watch.contains(&p.pid) {
                if busy {
                    a.watch.remove(&p.pid);
                    match hold_back(p, &a.profile, None, true) {
                        Some(t) => {
                            a.touched.insert(p.pid, t);
                            a.journal_dirty = true;
                        }
                        None => {
                            a.skip.insert(p.pid);
                        }
                    }
                }
                continue;
            }
            if config::contains(&cfg.never_touch, lc) || config::is_input_path(lc) || config::contains(&cfg.anticheat_protected, lc) {
                a.skip.insert(p.pid);
                continue;
            }
            if p.session == self.own_session && config::contains(&a.profile.close_apps, lc) {
                to_close.push((p.pid, p.name.clone()));
                a.skip.insert(p.pid);
                continue;
            }
            if config::contains(&a.profile.companions, lc) {
                match raise_process(p.pid, &p.name, Some(process::PRIO_ABOVE_NORMAL), Role::Companion) {
                    Some(t) => {
                        a.touched.insert(p.pid, t);
                        a.journal_dirty = true;
                    }
                    None => {
                        a.skip.insert(p.pid);
                    }
                }
                continue;
            }
            let eligible = (a.profile.throttle_background || steer.is_some())
                && !config::contains(&a.profile.triggers, lc)
                && !self.games.contains_key(&p.pid)
                && !(a.target_pid != 0 && p.ppid == a.target_pid)
                && (p.session == self.own_session || config::contains(&cfg.background_hogs, lc))
                // from Low up to Above normal; High and Realtime apps asked for it, leave them
                && (4..=10).contains(&p.base_priority);
            if !eligible {
                a.skip.insert(p.pid);
                continue;
            }
            let throttle_it = a.profile.throttle_background && busy;
            let held = if throttle_it || steer.is_some() { hold_back(p, &a.profile, steer, throttle_it) } else { None };
            match held {
                Some(t) => {
                    a.touched.insert(p.pid, t);
                    a.journal_dirty = true;
                }
                // nothing to do yet (idle, and no steering on this PC): watch it
                None if a.profile.throttle_background && !throttle_it => {
                    a.watch.insert(p.pid);
                }
                None => {
                    a.skip.insert(p.pid);
                }
            }
        }
        for pid in released {
            a.touched.remove(&pid);
            a.watch.insert(pid);
        }
        for (pid, name) in to_close {
            if process::kill(pid) {
                a.closed += 1;
                events.push((EventKind::Info, format!("Closed {name}")));
            }
        }

        // Every ~10 s: keep services paused and watch memory.
        let every = (10_000 / cfg.poll_interval_ms.max(500)).max(1);
        if self.tick_n % every == 0
            && a.profile.trim_memory
            && self.last_trim.map_or(true, |t| t.elapsed() >= TRIM_COOLDOWN)
        {
            let m = memory::status();
            if memory_is_short(&m) {
                // The biggest idle background apps hand their memory back first. Busy ones would
                // only page it straight back in, and small helpers aren't worth the disk reads.
                let mut idle: Vec<(u32, u64)> = self
                    .procs
                    .iter()
                    .filter(|p| a.watch.contains(&p.pid) || a.touched.get(&p.pid).is_some_and(|t| t.role == Role::Background))
                    .filter(|p| p.working_set >= TRIM_MIN_WORKING_SET && Some(p.pid) != a.fg_exempt)
                    .filter(|p| self.usage.get(&p.pid).is_some_and(|u| u.cpu_avg < 1.0))
                    .filter(|p| a.trimmed.get(&p.pid).map_or(true, |t| t.elapsed() >= TRIM_AGAIN))
                    .map(|p| (p.pid, p.working_set))
                    .collect();
                idle.sort_by(|x, y| y.1.cmp(&x.1));
                let mut n = 0;
                for (pid, _) in idle.into_iter().take(TRIM_MAX_APPS) {
                    if process::trim_working_set(pid) {
                        a.trimmed.insert(pid, Instant::now());
                        n += 1;
                    }
                }
                self.last_trim = Some(Instant::now());
                if n > 0 {
                    a.session.cleaned();
                    let freed = memory::status().avail.saturating_sub(m.avail);
                    if freed > 64 * 1024 * 1024 {
                        events.push((
                            EventKind::Info,
                            format!(
                                "RAM was nearly full ({} free) — {n} idle background apps handed back {} for the game",
                                sys::fmt_bytes(m.avail),
                                sys::fmt_bytes(freed)
                            ),
                        ));
                    }
                }
            }
        }
        if self.tick_n % every == 0 && self.elevated {
            for s in &a.profile.pause_services {
                if !services::is_running(s) {
                    continue;
                }
                // A service that wasn't running when the boost began: journal it before stopping.
                let new = !a.stopped_services.contains(s);
                if new {
                    a.stopped_services.push(s.clone());
                    journal::write(&journal_of(&a));
                }
                if services::stop(s).is_err() && new {
                    a.stopped_services.retain(|x| x != s);
                    a.journal_dirty = true;
                }
            }
            if a.profile.standby_cleaner && self.last_purge.map_or(true, |t| t.elapsed() > PURGE_COOLDOWN) {
                if let Some((standby, free)) = memory::lists() {
                    let mb = 1024 * 1024;
                    if standby >= cfg.standby_min_mb * mb && free < cfg.free_memory_below_mb * mb {
                        if memory::purge_standby().is_ok() {
                            a.purges += 1;
                            self.last_purge = Some(Instant::now());
                            a.session.cleaned();
                            events.push((
                                EventKind::Info,
                                format!("Freed {} of standby memory (free was {})", sys::fmt_bytes(standby), sys::fmt_bytes(free)),
                            ));
                        }
                    }
                }
            }
        }

        // Evidence: frame times and what the PC was doing, and the guards that act on it.
        let in_focus = self.in_focus(a.target_pid);
        let hard_faults = self.usage.get(&a.target_pid).map(|u| u.hard_faults);
        let top = self.top_background(a.target_pid);
        for alert in a.session.tick(a.target_pid, in_focus, hard_faults, top) {
            match alert {
                Alert::Starving => {
                    let raised_by_avix = a.profile.priority == TargetPriority::High && a.target_touched.is_some();
                    let launch_high = a.protected_target && crate::tweaks::launch_priority(&a.target_name) == Some(3);
                    if raised_by_avix && process::set_priority(a.target_pid, process::PRIO_ABOVE_NORMAL) {
                        events.push((
                            EventKind::Warn,
                            format!(
                                "Other apps were waiting for the CPU while {} ran at High priority (hotkeys, voice chat and peripherals can lag) — lowered it to Above normal for this session",
                                a.target_name
                            ),
                        ));
                    } else if launch_high {
                        events.push((
                            EventKind::Warn,
                            format!(
                                "Other apps are waiting for the CPU while {} runs at High launch priority (hotkeys, voice chat and peripherals can lag) — set its launch priority to Above normal in Profiles",
                                a.target_name
                            ),
                        ));
                    } else {
                        events.push((
                            EventKind::Warn,
                            "Every CPU core is busy: other apps are waiting for CPU time. Closing heavy background apps or lowering the game's settings will help more than any tweak".into(),
                        ));
                    }
                }
                Alert::SpeedLimited(pct) => {
                    let on_avix_plan = power::active().is_some_and(|g| power::name_of(&g) == power::AVIX_PLAN_NAME);
                    if on_avix_plan && !a.plan_relaxed && power::relax_avix_plan(true) {
                        a.plan_relaxed = true;
                        events.push((
                            EventKind::Warn,
                            format!("The CPU is being held to {pct}% of its speed (usually heat) — Avix let idle cores slow down to cool it. If this keeps happening, check the cooling: dust, fan curve, laptop on a soft surface"),
                        ));
                    } else {
                        events.push((
                            EventKind::Warn,
                            format!("The CPU is being held to {pct}% of its speed (usually heat, sometimes a power limit). Check the cooling: dust, fan curve, laptop on a soft surface"),
                        ));
                    }
                }
                Alert::DriverLatency => {
                    events.push((
                        EventKind::Warn,
                        "A driver keeps holding a CPU core (high DPC / interrupt time), which causes stutter and input lag no optimizer can fix. Update the graphics, network and audio drivers; the free tool LatencyMon names the driver".into(),
                    ));
                }
            }
        }

        let dirty = std::mem::take(&mut a.journal_dirty);
        self.active = Some(a);
        for (k, t) in events {
            self.event(k, t);
        }
        if dirty {
            self.write_journal();
        }
    }

    fn deactivate(&mut self) {
        let Some(a) = self.active.take() else { return };
        let mut restored = 0;
        for t in a.touched.values() {
            if t.restore() {
                restored += 1;
            }
        }
        if let Some(t) = &a.target_touched {
            t.restore();
        }
        let mut warnings = Vec::new();
        let mut not_restarted = Vec::new();
        for s in &a.stopped_services {
            if let Err(e) = services::start(s) {
                warnings.push(format!("Couldn't restart service {s}: {e}"));
                not_restarted.push(s.clone());
            }
        }
        if let (Some(prev), Some(applied)) = (a.prev_plan, a.plan_applied) {
            // only switch back if the user didn't pick another plan meanwhile
            if power::active().is_some_and(|cur| power::same(&cur, &applied)) {
                if let Err(e) = power::set_active(&prev) {
                    warnings.push(format!("Couldn't restore power plan: {e}"));
                }
            }
        }
        if a.plan_relaxed {
            power::relax_avix_plan(false);
        }
        if a.timer_set {
            ntdll::request_timer_resolution(false);
        }
        if not_restarted.is_empty() {
            journal::clear();
        } else {
            // Keep what failed, so the next start (or `--restore`) tries again.
            journal::write(&journal::Journal { stopped_services: not_restarted, ..Default::default() });
        }
        let mins = a.since.elapsed().as_secs() / 60;
        self.event(
            EventKind::Info,
            format!("Boost off: {} restored after {mins} min ({restored} apps back to normal)", a.profile.name),
        );
        if let Some(r) = a.session.record(&a.target_name, &a.profile.name, mins, true) {
            self.event(EventKind::Info, format!("{} session: {}", r.game, session::describe(&r)));
            self.history.push(r);
            session::save_history(&mut self.history);
        }
        for w in warnings {
            self.event(EventKind::Warn, w);
        }
        if self.cfg.notifications {
            self.balloon = Some(("Boost ended".into(), format!("{} — everything restored", a.profile.name)));
        }
    }

    fn write_journal(&self) {
        if let Some(a) = &self.active {
            journal::write(&journal_of(a));
        }
    }

    pub fn shutdown(&mut self) {
        if self.shut_down {
            return;
        }
        self.deactivate();
        // a paused session being measured ends here too
        self.mode = Mode::Auto;
        self.observe();
        self.shut_down = true;
        if let Some(mut c) = self.ui_child.take() {
            let _ = c.kill();
        }
    }

    // -------------------------------------------------------- commands

    pub fn handle_commands(&mut self) -> bool {
        let cmds = std::mem::take(&mut *lock(&self.shared.commands));
        let mut exit = false;
        for c in cmds {
            match c {
                Command::SetMode(m, p) => self.set_mode(m, p),
                Command::ReloadConfig => self.reload_config(),
                Command::PurgeStandby => self.purge_now(),
                Command::OpenUi => self.open_ui(),
                Command::Shutdown => exit = true,
                Command::CheckUpdate => {
                    self.update_force = true;
                    self.tick();
                }
                Command::InstallUpdate => self.install_update(),
            }
        }
        exit
    }

    pub fn set_mode(&mut self, mode: Mode, profile: Option<String>) {
        if self.mode == mode && self.forced_profile == profile {
            return;
        }
        self.mode = mode;
        self.forced_profile = profile;
        let text = match mode {
            Mode::Auto => "Mode: Auto-boost".to_string(),
            Mode::On => format!("Mode: Boost now ({})", self.forced_profile.clone().unwrap_or_else(|| "default profile".into())),
            Mode::Off => "Mode: Paused — Avix won't boost until you resume".to_string(),
        };
        self.event(EventKind::Info, text);
        self.last_tick = None;
        self.tick();
    }

    pub fn toggle_boost(&mut self) {
        if self.mode == Mode::On {
            self.set_mode(Mode::Auto, None);
        } else {
            self.set_mode(Mode::On, None);
        }
    }

    fn reload_config(&mut self) {
        self.cfg = Config::load();
        self.lists_at = None;
        self.hybrid_gpu = sys::hardware::is_hybrid(&sys::hardware::gpus());
        if !self.cfg.prefer_dgpu {
            let n = crate::tweaks::gpu_pref::remove_all();
            if n > 0 {
                self.event(EventKind::Info, format!("Removed the dedicated-GPU setting Avix made for {n} game(s)"));
            }
        }
        self.deactivate();
        self.event(EventKind::Info, "Settings reloaded".into());
        self.tick();
    }

    pub fn purge_now(&mut self) {
        let before = memory::lists();
        match memory::purge_standby() {
            Ok(()) => {
                self.last_purge = Some(Instant::now());
                if let Some(a) = self.active.as_mut() {
                    a.purges += 1;
                }
                let freed = before.map(|(s, _)| sys::fmt_bytes(s)).unwrap_or_else(|| "standby".into());
                self.event(EventKind::Info, format!("Freed {freed} of standby memory"));
            }
            Err(e) => self.event(EventKind::Warn, format!("Standby purge failed: {e}")),
        }
        self.publish();
    }

    pub fn open_ui(&mut self) {
        if let Some(c) = self.ui_child.as_mut() {
            if let Ok(None) = c.try_wait() {
                window::bring_to_front(UI_TITLE);
                return;
            }
        }
        if window::bring_to_front(UI_TITLE) {
            return;
        }
        self.ui_child = spawn_ui();
    }

    // -------------------------------------------------------- status

    fn publish(&mut self) {
        let mem = memory::status();
        if self.elevated && (self.lists.is_none() || self.tick_n % 3 == 0) {
            self.lists = memory::lists();
        }
        let (ws, cpu_time) = process::own_usage();
        // Report private working set (what Task Manager's "Memory" column shows).
        let ram = self.procs.iter().find(|p| p.pid == self.own_pid).map(|p| p.private_ws).filter(|&v| v > 0).unwrap_or(ws);
        let now = Instant::now();
        if let Some((prev, at)) = self.own_cpu {
            let secs = now.duration_since(at).as_secs_f64();
            if secs > 0.0 {
                self.own_cpu_percent =
                    (cpu_time.saturating_sub(prev) as f64 / 1e7 / secs / process::logical_cpus() as f64 * 100.0) as f32;
            }
        }
        self.own_cpu = Some((cpu_time, now));

        let active = self.active.as_ref().map(|a| ActiveInfo {
            profile: a.profile.name.clone(),
            target: a.target_name.clone(),
            target_pid: a.target_pid,
            reason: a.reason.clone(),
            since_secs: a.since.elapsed().as_secs(),
            power_plan: a.plan_name.clone(),
            prev_power_plan: if a.plan_applied.is_some() { a.prev_plan_name.clone() } else { String::new() },
            throttled: a.touched.values().filter(|t| t.role == Role::Background && t.throttled()).count() as u32,
            steered: a.touched.values().filter(|t| t.steered).count() as u32,
            idle: (a.watch.len() + a.touched.values().filter(|t| t.role == Role::Background && !t.throttled()).count()) as u32,
            plan_relaxed: a.plan_relaxed,
            session: Some(a.session.info(&match &self.background_cores {
                Some(b) if a.profile.steer_background => format!("{} of {}", b.logical, b.total),
                _ => String::new(),
            })),
            raised: a.touched.values().filter(|t| t.role == Role::Companion).count() as u32
                + a.target_touched.is_some() as u32,
            services_paused: a.stopped_services.clone(),
            apps_closed: a.closed,
            standby_purges: a.purges,
            timer_resolution: a.timer_set,
            protected_target: a.protected_target,
        });
        let st = Status {
            version: crate::VERSION.to_string(),
            elevated: self.elevated,
            mode: self.mode,
            forced_profile: self.forced_profile.clone(),
            active,
            foreground: self.fg_name.clone(),
            cpu_percent: self.cpu_percent,
            mem_used: mem.total.saturating_sub(mem.avail),
            mem_total: mem.total,
            standby: self.lists.map(|l| l.0),
            free: self.lists.map(|l| l.1),
            engine_ram: ram,
            engine_cpu_percent: self.own_cpu_percent,
            uptime_secs: self.started.elapsed().as_secs(),
            detected_games: self.detected.clone(),
            events: self.events.iter().cloned().collect(),
            update: self.updater.status(),
            history: self.history.clone(),
            observing: self.observed.as_ref().map(|o| ipc::ObservedInfo {
                target: o.name.clone(),
                since_secs: o.since.elapsed().as_secs(),
                session: o.session.info(""),
            }),
        };
        *lock(&self.shared.status) = st;
    }

    // -------------------------------------------------------- tray helpers

    pub fn icon_state(&self) -> IconState {
        match (self.mode, &self.active) {
            (_, Some(_)) => IconState::Boosting,
            (Mode::Off, None) => IconState::Paused,
            _ => IconState::Idle,
        }
    }

    pub fn status_line(&self) -> String {
        match (&self.active, self.mode) {
            (Some(a), _) if !a.target_name.is_empty() => format!("Boosting {} — {}", a.profile.name, a.target_name),
            (Some(a), _) => format!("Boosting {}", a.profile.name),
            (None, Mode::Off) => "Paused".into(),
            (None, _) => "Watching for games & heavy apps".into(),
        }
    }

    pub fn tooltip(&self) -> String {
        let mut t = format!("Avix — {}", self.status_line());
        if !self.elevated {
            t.push_str(" (limited)");
        }
        t
    }

    pub fn take_balloon(&mut self) -> Option<(String, String)> {
        self.balloon.take()
    }

    pub fn mode(&self) -> Mode {
        self.mode
    }

    pub fn forced_profile(&self) -> Option<String> {
        self.forced_profile.clone()
    }

    pub fn profile_names(&self) -> Vec<String> {
        self.cfg.profiles.iter().filter(|p| p.enabled).map(|p| p.name.clone()).collect()
    }
}
