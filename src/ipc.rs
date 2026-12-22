//! Engine <-> dashboard protocol over a local named pipe (JSON lines).
//! The pipe rejects remote clients; with the default pipe DACL only the same
//! (elevated) user can write to it, so only the owner can control the engine.

use crate::sys::{wide, OwnedHandle};
use serde::{Deserialize, Serialize};
use std::fs::{File, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::os::windows::io::FromRawHandle;

pub const PIPE_NAME: &str = r"\\.\pipe\avix.engine.v1";

/// Debug builds only: AVIX_INSTANCE=name runs a separate engine (own pipe + single-instance lock),
/// so tests can run next to a real Avix without touching it.
pub fn instance_suffix() -> String {
    #[cfg(debug_assertions)]
    if let Ok(v) = std::env::var("AVIX_INSTANCE") {
        let v: String = v.chars().filter(|c| c.is_ascii_alphanumeric()).collect();
        if !v.is_empty() {
            return format!(".{v}");
        }
    }
    String::new()
}

pub fn pipe_name() -> String {
    format!("{PIPE_NAME}{}", instance_suffix())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum Mode {
    /// Boost automatically when a profile's app is running.
    #[default]
    Auto,
    /// Boost right now regardless of what's running.
    On,
    /// Never boost (paused).
    Off,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub enum EventKind {
    Info,
    Boost,
    Warn,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Event {
    pub time: String,
    pub kind: EventKind,
    pub text: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, Default)]
pub struct ActiveInfo {
    pub profile: String,
    pub target: String,
    pub target_pid: u32,
    pub reason: String,
    pub since_secs: u64,
    pub power_plan: String,
    /// The plan that was active before the boost switched it (empty when the plan was kept).
    #[serde(default)]
    pub prev_power_plan: String,
    pub throttled: u32,
    pub raised: u32,
    pub services_paused: Vec<String>,
    pub apps_closed: u32,
    pub standby_purges: u32,
    pub timer_resolution: bool,
    pub protected_target: bool,
    /// Background apps kept on the background cores.
    #[serde(default)]
    pub steered: u32,
    /// Background apps Avix is leaving alone because they're idle.
    #[serde(default)]
    pub idle: u32,
    /// The power plan was relaxed because the CPU was being speed-limited (heat).
    #[serde(default)]
    pub plan_relaxed: bool,
    #[serde(default)]
    pub session: Option<SessionInfo>,
}

/// Live evidence for the boost in progress.
#[derive(Clone, Debug, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct SessionInfo {
    /// Frame times are being measured.
    pub frames_on: bool,
    /// Why not, when they aren't.
    pub frames_note: String,
    /// FPS over the last engine tick (0 = no frames seen, e.g. the game isn't in focus).
    pub fps: f32,
    pub avg_fps: f32,
    pub low1_fps: f32,
    pub hitches: u32,
    pub measured_secs: u64,
    /// (what the hitches coincided with, how many), most common first.
    pub causes: Vec<(String, u32)>,
    /// Share of the busiest core's time spent in drivers, latest tick.
    pub driver_percent: f32,
    /// Lowest CPU speed cap, percent of full speed.
    pub speed_limit: Option<u32>,
    /// Longest a normal-priority thread had to wait for the CPU this session, ms.
    pub worst_late_ms: u32,
    /// Hard page faults the game took this session.
    pub game_faults: u64,
    /// "4 of 16" when background apps are steered, else empty.
    pub background_cores: String,
}

/// A finished session, kept in sessions.json.
#[derive(Clone, Debug, Serialize, Deserialize, Default, PartialEq)]
#[serde(default)]
pub struct SessionRecord {
    pub game: String,
    pub profile: String,
    /// "YYYY-MM-DD HH:MM:SS", local time, when the session ended.
    pub when: String,
    pub minutes: u32,
    pub measured_secs: u64,
    pub avg_fps: f32,
    pub low1_fps: f32,
    pub hitches: u32,
    pub worst_ms: f32,
    pub causes: Vec<(String, u32)>,
    /// False for a session played while Avix was paused: measured, nothing changed. These are
    /// what boosted sessions get compared against.
    #[serde(default = "yes")]
    pub boosted: bool,
}

fn yes() -> bool {
    true
}

/// A game being measured while Avix is paused (nothing is changed).
#[derive(Clone, Debug, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct ObservedInfo {
    pub target: String,
    pub since_secs: u64,
    pub session: SessionInfo,
}

#[derive(Clone, Debug, Serialize, Deserialize, Default)]
pub struct Status {
    pub version: String,
    pub elevated: bool,
    pub mode: Mode,
    pub forced_profile: Option<String>,
    pub active: Option<ActiveInfo>,
    pub foreground: String,
    pub cpu_percent: f32,
    pub mem_used: u64,
    pub mem_total: u64,
    pub standby: Option<u64>,
    pub free: Option<u64>,
    pub engine_ram: u64,
    pub engine_cpu_percent: f32,
    pub uptime_secs: u64,
    pub detected_games: Vec<String>,
    pub events: Vec<Event>,
    #[serde(default)]
    pub update: UpdateStatus,
    /// Finished sessions, newest last.
    #[serde(default)]
    pub history: Vec<SessionRecord>,
    #[serde(default)]
    pub observing: Option<ObservedInfo>,
}

#[derive(Clone, Debug, Serialize, Deserialize, Default, PartialEq, Eq)]
pub struct UpdateInfo {
    pub version: String,
    /// GitHub release page
    pub url: String,
}

/// Where a one-click update stands.
#[derive(Clone, Debug, Serialize, Deserialize, Default, PartialEq, Eq)]
pub enum InstallState {
    #[default]
    Idle,
    Downloading,
    /// Downloaded and verified; installs as soon as no boost is running.
    Ready,
    Failed(String),
}

#[derive(Clone, Debug, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct UpdateStatus {
    pub current: String,
    pub available: Option<UpdateInfo>,
    pub checked_secs_ago: Option<u64>,
    pub checking: bool,
    pub error: Option<String>,
    pub install: InstallState,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "cmd", rename_all = "snake_case")]
pub enum Request {
    Status,
    SetMode { mode: Mode, profile: Option<String> },
    ReloadConfig,
    PurgeStandby,
    OpenUi,
    Shutdown,
    CheckUpdate,
    /// Download the available version, verify it, replace Avix.exe and restart.
    InstallUpdate,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Response {
    Status { status: Box<Status> },
    Ok,
    Error { message: String },
}

// ---------------------------------------------------------------- server

pub fn start_server<F>(handler: F)
where
    F: Fn(Request) -> Response + Send + Sync + Clone + 'static,
{
    use windows_sys::Win32::Foundation::{GetLastError, ERROR_PIPE_CONNECTED};
    use windows_sys::Win32::Storage::FileSystem::PIPE_ACCESS_DUPLEX;
    use windows_sys::Win32::System::Pipes::{
        ConnectNamedPipe, CreateNamedPipeW, PIPE_READMODE_BYTE, PIPE_REJECT_REMOTE_CLIENTS,
        PIPE_TYPE_BYTE, PIPE_UNLIMITED_INSTANCES, PIPE_WAIT,
    };

    std::thread::Builder::new()
        .name("avix-ipc".into())
        .stack_size(256 * 1024)
        .spawn(move || {
            let name = wide(&pipe_name());
            loop {
                let h = unsafe {
                    CreateNamedPipeW(
                        name.as_ptr(),
                        PIPE_ACCESS_DUPLEX,
                        PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
                        PIPE_UNLIMITED_INSTANCES,
                        64 * 1024,
                        64 * 1024,
                        0,
                        std::ptr::null(),
                    )
                };
                let Some(owned) = OwnedHandle::new(h) else {
                    std::thread::sleep(std::time::Duration::from_secs(1));
                    continue;
                };
                let connected = unsafe {
                    ConnectNamedPipe(owned.0, std::ptr::null_mut()) != 0 || GetLastError() == ERROR_PIPE_CONNECTED
                };
                if !connected {
                    continue;
                }
                let raw = owned.0;
                std::mem::forget(owned); // ownership moves to File
                let file = unsafe { File::from_raw_handle(raw as _) };
                let handler = handler.clone();
                let _ = std::thread::Builder::new()
                    .name("avix-ipc-client".into())
                    .stack_size(256 * 1024)
                    .spawn(move || serve(file, handler));
            }
        })
        .expect("spawn ipc thread");
}

fn serve<F: Fn(Request) -> Response>(file: File, handler: F) {
    let Ok(mut writer) = file.try_clone() else { return };
    let reader = BufReader::new(file);
    for line in reader.lines() {
        let Ok(line) = line else { break };
        let resp = match serde_json::from_str::<Request>(&line) {
            Ok(req) => handler(req),
            Err(e) => Response::Error { message: format!("bad request: {e}") },
        };
        let Ok(text) = serde_json::to_string(&resp) else { break };
        if writeln!(writer, "{text}").is_err() || writer.flush().is_err() {
            break;
        }
    }
}

// ---------------------------------------------------------------- client

pub struct Client {
    reader: BufReader<File>,
    writer: File,
}

impl Client {
    pub fn connect() -> Option<Self> {
        let f = OpenOptions::new().read(true).write(true).open(pipe_name()).ok()?;
        let writer = f.try_clone().ok()?;
        Some(Self { reader: BufReader::new(f), writer })
    }

    pub fn request(&mut self, req: &Request) -> Option<Response> {
        let text = serde_json::to_string(req).ok()?;
        writeln!(self.writer, "{text}").ok()?;
        self.writer.flush().ok()?;
        let mut line = String::new();
        if self.reader.read_line(&mut line).ok()? == 0 {
            return None;
        }
        serde_json::from_str(&line).ok()
    }

    pub fn send_once(req: &Request) -> bool {
        Self::connect().and_then(|mut c| c.request(req)).is_some()
    }
}
