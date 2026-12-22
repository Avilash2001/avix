//! What a boost session looked like from the game's side: frame rate, hitches, and what the PC
//! was doing each time one happened. This is the evidence that shows whether a boost is helping
//! and, when a game stutters anyway, where to look.
//!
//! Everything here is read from outside the game: Windows' graphics events for frame times, and
//! system-wide counters for the rest. Nothing opens or touches the game process.

use crate::ipc::{SessionInfo, SessionRecord};
use crate::sys::etw::{FrameCapture, FrameSummary, FrameWindow};
use crate::sys::perf::{Canary, DriverLoad, DriverLoadSampler};
use std::time::{Duration, Instant};

/// What a hitch coincided with. Ordered from the most certain explanation to the least.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Cause {
    /// Avix itself had just freed memory.
    Cleanup,
    /// The game had to read its own memory back from disk.
    Memory,
    /// The CPU's speed was capped (heat or a power limit).
    SpeedLimit,
    /// Every core was so busy that ordinary apps waited for CPU time.
    Starved,
    /// A driver held a core (DPC / interrupt time).
    Driver,
    /// A background app was using a lot of CPU.
    Background,
    /// Nothing on the system side stood out: the game itself, the GPU, or the network.
    Unknown,
}

impl Cause {
    pub const ALL: [Cause; 7] =
        [Cause::Cleanup, Cause::Memory, Cause::SpeedLimit, Cause::Starved, Cause::Driver, Cause::Background, Cause::Unknown];

    pub fn label(self) -> &'static str {
        match self {
            Cause::Cleanup => "right after Avix freed memory",
            Cause::Memory => "the game reading its memory back from disk",
            Cause::SpeedLimit => "the CPU being slowed down (heat or power limit)",
            Cause::Starved => "every CPU core being busy",
            Cause::Driver => "a driver holding a CPU core",
            Cause::Background => "a busy background app",
            Cause::Unknown => "no system cause seen (the game itself, the GPU or the network)",
        }
    }
}

/// One engine tick's worth of system signals.
#[derive(Clone, Debug, Default)]
pub struct Signals {
    /// Hard page faults the game took during the tick.
    pub game_faults: u32,
    pub driver: Option<DriverLoad>,
    /// Lowest CPU speed cap, percent of full speed.
    pub speed_limit: Option<u32>,
    /// How late a normal-priority thread woke up at worst, in ms.
    pub late_ms: u32,
    /// The busiest app other than the game: (name, percent of one core).
    pub top_background: Option<(String, f32)>,
    /// Avix trimmed or purged memory within the last few seconds.
    pub cleaned_recently: bool,
}

pub const FAULTS_PER_TICK: u32 = 30;
pub const SPEED_LIMITED_BELOW: u32 = 90;
pub const LATE_MS: u32 = 100;
pub const DRIVER_CORE_PERCENT: f32 = 25.0;
pub const BACKGROUND_CORE_PERCENT: f32 = 50.0;
/// Signals are read no more often than this.
const MIN_TICK: Duration = Duration::from_millis(900);

/// The most likely thing a hitch coincided with.
pub fn attribute(s: &Signals) -> Cause {
    if s.cleaned_recently {
        Cause::Cleanup
    } else if s.game_faults >= FAULTS_PER_TICK {
        Cause::Memory
    } else if s.speed_limit.is_some_and(|p| p < SPEED_LIMITED_BELOW) {
        Cause::SpeedLimit
    } else if s.late_ms >= LATE_MS {
        Cause::Starved
    } else if s.driver.is_some_and(|d| d.worst_cpu >= DRIVER_CORE_PERCENT) {
        Cause::Driver
    } else if s.top_background.as_ref().is_some_and(|(_, cpu)| *cpu >= BACKGROUND_CORE_PERCENT) {
        Cause::Background
    } else {
        Cause::Unknown
    }
}

/// Something the engine should act on or tell the user, decided from a run of ticks.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Alert {
    /// Ordinary apps keep waiting for the CPU: a High-priority game is starving them.
    Starving,
    /// The CPU has been speed-limited for a while.
    SpeedLimited(u32),
    /// A driver keeps holding a core.
    DriverLatency,
}

pub struct Session {
    frames: Option<FrameCapture>,
    /// Why frame times aren't being measured, if they aren't.
    frames_note: String,
    canary: Canary,
    driver: DriverLoadSampler,
    causes: [u32; Cause::ALL.len()],
    /// Background apps that were busy during a hitch, with how many hitches each.
    offenders: Vec<(String, u32)>,
    fps_now: f32,
    worst_late_ms: u32,
    game_faults: u64,
    last: Signals,
    cleaned_at: Option<Instant>,
    starved_ticks: u32,
    limited_ticks: u32,
    driver_ticks: u32,
    alerted: Vec<Alert>,
    target_pid: u32,
    ticked_at: Option<Instant>,
    /// The game's hard-fault counter at the last tick.
    faults_seen: Option<u32>,
}

impl Session {
    pub fn start(measure_frames: bool, elevated: bool) -> Self {
        let (frames, frames_note) = if !measure_frames {
            (None, "Frame-time measurement is off (Settings > Measurement)".to_string())
        } else if !elevated {
            (None, "Frame times need Avix to run as administrator".to_string())
        } else {
            match FrameCapture::start() {
                Ok(f) => (Some(f), String::new()),
                Err(e) => {
                    crate::logging::log(&format!("Frame-time measurement unavailable: {e}"));
                    (None, "Windows didn't let Avix read graphics events on this PC".to_string())
                }
            }
        };
        let mut driver = DriverLoadSampler::default();
        driver.sample();
        Self {
            frames,
            frames_note,
            canary: Canary::start(),
            driver,
            causes: [0; Cause::ALL.len()],
            offenders: Vec::new(),
            fps_now: 0.0,
            worst_late_ms: 0,
            game_faults: 0,
            last: Signals::default(),
            cleaned_at: None,
            starved_ticks: 0,
            limited_ticks: 0,
            driver_ticks: 0,
            alerted: Vec::new(),
            target_pid: 0,
            ticked_at: None,
            faults_seen: None,
        }
    }

    /// Avix just trimmed or purged memory: hitches in the next few seconds are on us.
    pub fn cleaned(&mut self) {
        self.cleaned_at = Some(Instant::now());
    }

    /// Once per engine tick. `hard_faults` is the game's running total (from the process list).
    /// Returns alerts that crossed their threshold on this tick (each kind at most once per
    /// session).
    pub fn tick(&mut self, target_pid: u32, in_focus: bool, hard_faults: Option<u32>, top_background: Option<(String, f32)>) -> Vec<Alert> {
        // The engine also ticks when the window in focus changes. Counters read over a fraction
        // of a second are mostly noise (one timer tick can look like "100 % driver time"), so
        // those extra ticks only pass the focus change on.
        if self.ticked_at.is_some_and(|t| t.elapsed() < MIN_TICK) && target_pid == self.target_pid {
            if let Some(f) = &self.frames {
                f.set_target(target_pid, in_focus);
            }
            return Vec::new();
        }
        self.ticked_at = Some(Instant::now());
        if target_pid != self.target_pid {
            // a new game: its numbers start from zero
            self.target_pid = target_pid;
            self.causes = [0; Cause::ALL.len()];
            self.offenders.clear();
            self.game_faults = 0;
            self.faults_seen = None;
        }
        let game_faults = match (self.faults_seen, hard_faults) {
            (Some(before), Some(now)) => now.saturating_sub(before),
            _ => 0,
        };
        self.faults_seen = hard_faults.or(self.faults_seen);
        let window = match &self.frames {
            Some(f) => {
                f.set_target(target_pid, in_focus);
                f.take_window()
            }
            None => FrameWindow::default(),
        };
        self.fps_now = if window.frames >= 5 && window.avg_ms > 0.0 { 1000.0 / window.avg_ms } else { 0.0 };

        let late_ms = self.canary.take();
        let signals = Signals {
            game_faults,
            driver: self.driver.sample(),
            speed_limit: crate::sys::perf::cpu_speed_limit(),
            late_ms,
            top_background,
            cleaned_recently: self.cleaned_at.is_some_and(|t| t.elapsed() < Duration::from_secs(6)),
        };
        self.worst_late_ms = self.worst_late_ms.max(late_ms);
        self.game_faults += u64::from(game_faults);

        if window.hitches > 0 {
            let cause = attribute(&signals);
            self.causes[cause as usize] += window.hitches;
            if cause == Cause::Background {
                if let Some((name, _)) = &signals.top_background {
                    match self.offenders.iter_mut().find(|(n, _)| n == name) {
                        Some((_, n)) => *n += window.hitches,
                        None => self.offenders.push((name.clone(), window.hitches)),
                    }
                }
            }
        }

        let mut alerts = Vec::new();
        let mut run = |on: bool, count: &mut u32, need: u32, alert: Alert, alerted: &mut Vec<Alert>| {
            *count = if on { *count + 1 } else { 0 };
            if *count >= need && !alerted.iter().any(|a| std::mem::discriminant(a) == std::mem::discriminant(&alert)) {
                alerted.push(alert.clone());
                alerts.push(alert);
            }
        };
        run(late_ms >= LATE_MS, &mut self.starved_ticks, 3, Alert::Starving, &mut self.alerted);
        let limit = signals.speed_limit.unwrap_or(100);
        run(limit < SPEED_LIMITED_BELOW, &mut self.limited_ticks, 5, Alert::SpeedLimited(limit), &mut self.alerted);
        run(
            signals.driver.is_some_and(|d| d.worst_cpu >= DRIVER_CORE_PERCENT),
            &mut self.driver_ticks,
            5,
            Alert::DriverLatency,
            &mut self.alerted,
        );
        self.last = signals;
        alerts
    }

    pub fn summary(&self) -> FrameSummary {
        self.frames.as_ref().map(|f| f.summary()).unwrap_or_default()
    }

    /// Hitch counts by cause, most common first. A busy background app is named.
    pub fn causes(&self) -> Vec<(String, u32)> {
        let mut out: Vec<(String, u32)> = Vec::new();
        for c in Cause::ALL {
            let n = self.causes[c as usize];
            if n == 0 {
                continue;
            }
            if c == Cause::Background && !self.offenders.is_empty() {
                let mut named: u32 = 0;
                for (name, k) in &self.offenders {
                    out.push((format!("while {name} was busy"), *k));
                    named += k;
                }
                if n > named {
                    out.push((c.label().to_string(), n - named));
                }
            } else {
                out.push((c.label().to_string(), n));
            }
        }
        out.sort_by(|a, b| b.1.cmp(&a.1));
        out
    }

    pub fn info(&self, background_cores: &str) -> SessionInfo {
        let s = self.summary();
        SessionInfo {
            frames_on: self.frames.is_some(),
            frames_note: self.frames_note.clone(),
            fps: self.fps_now,
            avg_fps: s.avg_fps,
            low1_fps: s.low1_fps,
            hitches: s.hitches,
            measured_secs: s.secs as u64,
            causes: self.causes(),
            driver_percent: self.last.driver.map(|d| d.worst_cpu).unwrap_or(0.0),
            speed_limit: self.last.speed_limit,
            worst_late_ms: self.worst_late_ms,
            game_faults: self.game_faults,
            background_cores: background_cores.to_string(),
        }
    }

    /// The finished session, for the history. None when too little was measured to mean anything.
    pub fn record(&self, game: &str, profile: &str, minutes: u64, boosted: bool) -> Option<SessionRecord> {
        let s = self.summary();
        if game.is_empty() || s.secs < 60.0 {
            return None;
        }
        Some(SessionRecord {
            game: game.to_string(),
            profile: profile.to_string(),
            when: crate::sys::local_datetime(),
            minutes: minutes as u32,
            measured_secs: s.secs as u64,
            avg_fps: s.avg_fps,
            low1_fps: s.low1_fps,
            hitches: s.hitches,
            worst_ms: s.worst_ms,
            causes: self.causes(),
            boosted,
        })
    }
}

/// "avg 287 FPS · 1% low 164 · 12 hitches (7 while chrome.exe was busy, 5 no system cause seen ...)"
pub fn describe(r: &SessionRecord) -> String {
    let mut out = format!("average {:.0} FPS · 1% low {:.0} · ", r.avg_fps, r.low1_fps);
    match r.hitches {
        0 => out.push_str("no hitches"),
        1 => out.push_str("1 hitch"),
        n => out.push_str(&format!("{n} hitches")),
    }
    if !r.causes.is_empty() {
        let parts: Vec<String> = r.causes.iter().take(3).map(|(label, n)| format!("{n} {label}")).collect();
        out.push_str(&format!(" ({})", parts.join(", ")));
    }
    out
}

// ------------------------------------------------------------------ history on disk

const KEEP: usize = 40;

fn path() -> std::path::PathBuf {
    crate::sys::data_dir().join("sessions.json")
}

pub fn load_history() -> Vec<SessionRecord> {
    std::fs::read_to_string(path()).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default()
}

pub fn save_history(h: &mut Vec<SessionRecord>) {
    if h.len() > KEEP {
        h.drain(..h.len() - KEEP);
    }
    if let Ok(t) = serde_json::to_string(h) {
        let _ = std::fs::write(path(), t);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn quiet() -> Signals {
        Signals { speed_limit: Some(100), driver: Some(DriverLoad { total: 0.4, worst_cpu: 2.0 }), ..Default::default() }
    }

    #[test]
    fn a_quiet_pc_means_the_cause_is_elsewhere() {
        assert_eq!(attribute(&quiet()), Cause::Unknown);
        assert_eq!(attribute(&Signals::default()), Cause::Unknown, "missing readings aren't evidence");
    }

    #[test]
    fn each_signal_is_recognised() {
        assert_eq!(attribute(&Signals { game_faults: 200, ..quiet() }), Cause::Memory);
        assert_eq!(attribute(&Signals { speed_limit: Some(71), ..quiet() }), Cause::SpeedLimit);
        assert_eq!(attribute(&Signals { late_ms: 240, ..quiet() }), Cause::Starved);
        assert_eq!(attribute(&Signals { driver: Some(DriverLoad { total: 4.0, worst_cpu: 61.0 }), ..quiet() }), Cause::Driver);
        assert_eq!(attribute(&Signals { top_background: Some(("chrome.exe".into(), 140.0)), ..quiet() }), Cause::Background);
        assert_eq!(attribute(&Signals { top_background: Some(("chrome.exe".into(), 12.0)), ..quiet() }), Cause::Unknown);
    }

    #[test]
    fn avix_blames_itself_first() {
        let s = Signals { cleaned_recently: true, game_faults: 500, top_background: Some(("x.exe".into(), 300.0)), ..quiet() };
        assert_eq!(attribute(&s), Cause::Cleanup);
    }

    #[test]
    fn a_session_summary_reads_plainly() {
        let r = SessionRecord {
            avg_fps: 286.6,
            low1_fps: 164.2,
            hitches: 12,
            causes: vec![("while chrome.exe was busy".into(), 7), ("no system cause seen".into(), 5)],
            ..Default::default()
        };
        let old: SessionRecord = serde_json::from_str(r#"{"game":"x.exe"}"#).unwrap();
        assert!(old.boosted, "records written before paused sessions were measured were all boosted");
        assert_eq!(describe(&r), "average 287 FPS · 1% low 164 · 12 hitches (7 while chrome.exe was busy, 5 no system cause seen)");
        assert_eq!(describe(&SessionRecord { avg_fps: 60.0, low1_fps: 55.0, ..Default::default() }), "average 60 FPS · 1% low 55 · no hitches");
    }
}
