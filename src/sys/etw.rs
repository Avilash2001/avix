//! Frame times of a game, measured from outside it.
//!
//! Windows' graphics stack announces every frame a program presents through Event Tracing for
//! Windows (ETW): the same stream the Xbox Game Bar's FPS counter, PresentMon and CapFrameX read.
//! Avix listens to that stream in its own process. Nothing is injected into the game, no handle to
//! it is opened and none of its memory is read, so it's as safe beside kernel anti-cheat as the
//! rest of Avix. Needs administrator rights (Windows' rule for starting a trace session).

use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use windows_sys::core::GUID;
use windows_sys::Win32::Foundation::{ERROR_ALREADY_EXISTS, ERROR_SUCCESS};
use windows_sys::Win32::System::Diagnostics::Etw::{
    CloseTrace, ControlTraceW, EnableTraceEx2, OpenTraceW, ProcessTrace, StartTraceW, CONTROLTRACE_HANDLE,
    ENABLE_TRACE_PARAMETERS, ENABLE_TRACE_PARAMETERS_VERSION_2, EVENT_CONTROL_CODE_ENABLE_PROVIDER,
    EVENT_FILTER_DESCRIPTOR, EVENT_FILTER_TYPE_EVENT_ID, EVENT_RECORD, EVENT_TRACE_CONTROL_STOP, EVENT_TRACE_LOGFILEW,
    EVENT_TRACE_PROPERTIES, EVENT_TRACE_REAL_TIME_MODE, PROCESSTRACE_HANDLE, PROCESS_TRACE_MODE_EVENT_RECORD,
    PROCESS_TRACE_MODE_RAW_TIMESTAMP, PROCESS_TRACE_MODE_REAL_TIME, TRACE_LEVEL_INFORMATION, WNODE_FLAG_TRACED_GUID,
};

pub const DXGI: GUID = GUID::from_u128(0xca11c036_0102_4a2d_a6ad_f03cfed5d3c9);
pub const D3D9: GUID = GUID::from_u128(0x783aca0a_790e_4d7f_8451_aa850511c6b9);
pub const DXGKRNL: GUID = GUID::from_u128(0x802ec45a_1e99_4b83_9920_87c98277ba9d);

/// DXGI `Present` start: one per frame for DirectX 10, 11 and 12 games.
pub const DXGI_PRESENT: u16 = 42;
/// Direct3D 9 `Present` start.
pub const D3D9_PRESENT: u16 = 1;
/// Graphics kernel `Present`: every API ends up here, so it covers Vulkan and OpenGL games, which
/// have no DXGI event. Used only for a game that sends neither of the two above. (Checked on
/// Windows 11 26H2: one per frame for an OpenGL app, and one per DXGI Present for a DirectX app.)
pub const KERNEL_PRESENT: u16 = 184;

fn same(a: &GUID, b: &GUID) -> bool {
    a.data1 == b.data1 && a.data2 == b.data2 && a.data3 == b.data3 && a.data4 == b.data4
}

// ------------------------------------------------------------------ a real-time trace session

/// One event, reduced to what Avix uses.
pub struct Event<'a> {
    pub provider: &'a GUID,
    pub id: u16,
    pub pid: u32,
    /// Raw performance-counter ticks.
    pub ts: i64,
    #[cfg(debug_assertions)]
    pub keyword: u64,
    #[cfg(debug_assertions)]
    pub level: u8,
}

type Sink = Box<dyn Fn(&Event) + Send + Sync>;

pub struct Provider<'a> {
    pub guid: GUID,
    /// Only events carrying one of these keyword bits are produced at all (0 = every keyword).
    /// Narrow it: a provider checks this before it builds an event, so it's what keeps the cost
    /// in the graphics stack down.
    pub keywords: u64,
    /// Of those, only these event IDs are delivered (empty = all of them).
    pub ids: &'a [u16],
}

/// DXGI's "events" keyword, which its Present event carries.
const DXGI_EVENTS: u64 = 0x2;
/// The graphics kernel's "present" keyword.
const DXGKRNL_PRESENT: u64 = 0x800_0000;

/// A running session. Dropping it stops the trace; the reader thread then ends by itself.
pub struct Session {
    handle: CONTROLTRACE_HANDLE,
    name: Vec<u16>,
}

fn properties(name: &[u16]) -> Vec<u64> {
    let size = std::mem::size_of::<EVENT_TRACE_PROPERTIES>() + name.len() * 2;
    let mut buf = vec![0u64; size.div_ceil(8) + 1];
    let p = buf.as_mut_ptr() as *mut EVENT_TRACE_PROPERTIES;
    unsafe {
        (*p).Wnode.BufferSize = (buf.len() * 8) as u32;
        (*p).Wnode.Flags = WNODE_FLAG_TRACED_GUID;
        (*p).Wnode.ClientContext = 1; // timestamps are performance-counter ticks
        (*p).LogFileMode = EVENT_TRACE_REAL_TIME_MODE;
        (*p).BufferSize = 64; // KB
        (*p).FlushTimer = 1; // seconds
        (*p).LoggerNameOffset = std::mem::size_of::<EVENT_TRACE_PROPERTIES>() as u32;
    }
    buf
}

/// Stop a session by name. Used for one a crashed Avix left behind: it would keep collecting
/// events nobody reads until the next reboot.
pub fn stop_by_name(name: &str) -> bool {
    let w = super::wide(name);
    let mut props = properties(&w);
    let rc = unsafe {
        ControlTraceW(CONTROLTRACE_HANDLE { Value: 0 }, w.as_ptr(), props.as_mut_ptr() as *mut EVENT_TRACE_PROPERTIES, EVENT_TRACE_CONTROL_STOP)
    };
    rc == ERROR_SUCCESS
}

unsafe extern "system" fn on_event(rec: *mut EVENT_RECORD) {
    let rec = &*rec;
    if rec.UserContext.is_null() {
        return;
    }
    let sink = &*(rec.UserContext as *const Sink);
    let h = &rec.EventHeader;
    let d = &h.EventDescriptor;
    sink(&Event {
        provider: &h.ProviderId,
        id: d.Id,
        pid: h.ProcessId,
        ts: h.TimeStamp,
        #[cfg(debug_assertions)]
        keyword: d.Keyword,
        #[cfg(debug_assertions)]
        level: d.Level,
    });
}

impl Session {
    pub fn start(name: &str, providers: &[Provider], sink: Sink) -> Result<Self, String> {
        let wname = super::wide(name);
        let mut handle = CONTROLTRACE_HANDLE { Value: 0 };
        let mut rc = ERROR_ALREADY_EXISTS;
        for _ in 0..2 {
            let mut props = properties(&wname);
            rc = unsafe { StartTraceW(&mut handle, wname.as_ptr(), props.as_mut_ptr() as *mut EVENT_TRACE_PROPERTIES) };
            if rc != ERROR_ALREADY_EXISTS {
                break;
            }
            stop_by_name(name);
        }
        if rc != ERROR_SUCCESS {
            return Err(format!("couldn't start the trace session: {}", super::error_text(rc)));
        }
        let session = Session { handle, name: wname };

        for p in providers {
            // EVENT_FILTER_EVENT_ID: FilterIn (u8) = 1, Reserved (u8), Count (u16), then the IDs
            let mut filter: Vec<u16> = vec![1, p.ids.len() as u16];
            filter.extend_from_slice(p.ids);
            let mut desc =
                EVENT_FILTER_DESCRIPTOR { Ptr: filter.as_ptr() as u64, Size: (filter.len() * 2) as u32, Type: EVENT_FILTER_TYPE_EVENT_ID };
            let mut params: ENABLE_TRACE_PARAMETERS = unsafe { std::mem::zeroed() };
            params.Version = ENABLE_TRACE_PARAMETERS_VERSION_2;
            if !p.ids.is_empty() {
                params.EnableFilterDesc = &mut desc;
                params.FilterDescCount = 1;
            }
            let rc = unsafe {
                EnableTraceEx2(session.handle, &p.guid, EVENT_CONTROL_CODE_ENABLE_PROVIDER, TRACE_LEVEL_INFORMATION as u8, p.keywords, 0, 0, &params)
            };
            if rc != ERROR_SUCCESS {
                return Err(format!("couldn't enable a graphics event provider: {}", super::error_text(rc)));
            }
        }

        // The reader thread owns the sink; events carry a pointer to it.
        let sink: Arc<Sink> = Arc::new(sink);
        let mut log: EVENT_TRACE_LOGFILEW = unsafe { std::mem::zeroed() };
        log.LoggerName = session.name.as_ptr() as *mut u16;
        log.Anonymous1.ProcessTraceMode = PROCESS_TRACE_MODE_REAL_TIME | PROCESS_TRACE_MODE_EVENT_RECORD | PROCESS_TRACE_MODE_RAW_TIMESTAMP;
        log.Anonymous2.EventRecordCallback = Some(on_event);
        log.Context = Arc::as_ptr(&sink) as *mut c_void;
        let trace = unsafe { OpenTraceW(&mut log) };
        if trace.Value == u64::MAX || trace.Value == 0xFFFF_FFFF {
            return Err(format!("couldn't open the trace session: {}", super::error_text(super::last_error())));
        }
        let value = trace.Value;
        let spawned = std::thread::Builder::new().name("avix-frames".into()).stack_size(256 * 1024).spawn(move || {
            let h = PROCESSTRACE_HANDLE { Value: value };
            // Blocks until the session is stopped (Session::drop), delivering events to on_event.
            unsafe {
                ProcessTrace(&h, 1, std::ptr::null(), std::ptr::null());
                CloseTrace(h);
            }
            drop(sink);
        });
        if spawned.is_err() {
            unsafe { CloseTrace(trace) };
            return Err("couldn't start the trace reader thread".into());
        }
        Ok(session)
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        let mut props = properties(&self.name);
        unsafe {
            ControlTraceW(self.handle, std::ptr::null(), props.as_mut_ptr() as *mut EVENT_TRACE_PROPERTIES, EVENT_TRACE_CONTROL_STOP);
        }
    }
}

// ------------------------------------------------------------------ frame statistics

/// Frame times up to 20 ms in 0.02 ms steps, then up to 200 ms in 0.5 ms steps, then one bucket.
const FINE_US: u32 = 20;
const FINE_N: usize = 1000;
const COARSE_US: u32 = 500;
const COARSE_N: usize = 360;
const BUCKETS: usize = FINE_N + COARSE_N + 1;
const FINE_END_US: u32 = FINE_US * FINE_N as u32;
const COARSE_END_US: u32 = FINE_END_US + COARSE_US * COARSE_N as u32;
/// A gap this long isn't a frame: a loading screen, alt-tab or a paused game.
const GAP_US: u64 = 1_000_000;

fn bucket(us: u32) -> usize {
    if us < FINE_END_US {
        (us / FINE_US) as usize
    } else if us < COARSE_END_US {
        FINE_N + ((us - FINE_END_US) / COARSE_US) as usize
    } else {
        BUCKETS - 1
    }
}

fn bucket_mid_us(i: usize) -> f64 {
    if i < FINE_N {
        (i as u32 * FINE_US) as f64 + FINE_US as f64 / 2.0
    } else {
        (FINE_END_US + (i - FINE_N) as u32 * COARSE_US) as f64 + COARSE_US as f64 / 2.0
    }
}

/// A frame counts as a hitch when it took at least three times as long as recent frames and at
/// least 8 ms: long enough to see. A run of slow frames is one hitch.
fn is_hitch(us: f64, usual_us: f64) -> bool {
    us >= usual_us * 3.0 && us >= 8_000.0
}

/// Everything since the capture started (or the target changed).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct FrameSummary {
    pub frames: u64,
    /// Seconds of gameplay measured (time the game was in focus and presenting).
    pub secs: f64,
    pub avg_fps: f32,
    /// Average FPS over the slowest 1% of frames.
    pub low1_fps: f32,
    pub hitches: u32,
    pub worst_ms: f32,
}

/// What happened since the last `take_window`.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct FrameWindow {
    pub frames: u32,
    pub avg_ms: f32,
    pub worst_ms: f32,
    pub hitches: u32,
}

struct Frames {
    last_ts: i64,
    /// 1 = the game's own DirectX events, 2 = graphics-kernel events (Vulkan / OpenGL)
    source: u8,
    usual_us: f64,
    in_hitch: bool,
    hist: Box<[u32; BUCKETS]>,
    frames: u64,
    sum_us: u64,
    over_sum_us: u64,
    hitches: u32,
    worst_us: u32,
    win_frames: u32,
    win_sum_us: u64,
    win_worst_us: u32,
    win_hitches: u32,
}

impl Frames {
    fn new() -> Self {
        Self {
            last_ts: 0,
            source: 0,
            usual_us: 0.0,
            in_hitch: false,
            hist: Box::new([0; BUCKETS]),
            frames: 0,
            sum_us: 0,
            over_sum_us: 0,
            hitches: 0,
            worst_us: 0,
            win_frames: 0,
            win_sum_us: 0,
            win_worst_us: 0,
            win_hitches: 0,
        }
    }

    fn frame(&mut self, us: u64) {
        if us == 0 || us >= GAP_US {
            self.in_hitch = false;
            return;
        }
        let us32 = us as u32;
        let b = bucket(us32);
        self.hist[b] += 1;
        if b == BUCKETS - 1 {
            self.over_sum_us += us;
        }
        self.frames += 1;
        self.sum_us += us;
        self.worst_us = self.worst_us.max(us32);
        self.win_frames += 1;
        self.win_sum_us += us;
        self.win_worst_us = self.win_worst_us.max(us32);

        let f = us as f64;
        if self.usual_us <= 0.0 {
            self.usual_us = f;
        }
        let hitch = self.frames > 30 && is_hitch(f, self.usual_us);
        if hitch && !self.in_hitch {
            self.hitches += 1;
            self.win_hitches += 1;
        }
        self.in_hitch = hitch;
        // Follow real changes of pace (a menu capped at 60 FPS) without letting one spike move it.
        self.usual_us += (f.min(self.usual_us * 2.0) - self.usual_us) * 0.05;
    }

    fn summary(&self) -> FrameSummary {
        if self.frames == 0 || self.sum_us == 0 {
            return FrameSummary::default();
        }
        // mean frame time of the slowest 1 %
        let want = (self.frames as f64 * 0.01).ceil().max(1.0);
        let (mut taken, mut sum) = (0f64, 0f64);
        for i in (0..BUCKETS).rev() {
            let n = self.hist[i] as f64;
            if n == 0.0 {
                continue;
            }
            let each = if i == BUCKETS - 1 { self.over_sum_us as f64 / n } else { bucket_mid_us(i) };
            let take = n.min(want - taken);
            sum += take * each;
            taken += take;
            if taken >= want {
                break;
            }
        }
        FrameSummary {
            frames: self.frames,
            secs: self.sum_us as f64 / 1e6,
            avg_fps: (self.frames as f64 * 1e6 / self.sum_us as f64) as f32,
            low1_fps: if taken > 0.0 && sum > 0.0 { (1e6 / (sum / taken)) as f32 } else { 0.0 },
            hitches: self.hitches,
            worst_ms: self.worst_us as f32 / 1000.0,
        }
    }

    fn take_window(&mut self) -> FrameWindow {
        let w = FrameWindow {
            frames: self.win_frames,
            avg_ms: if self.win_frames > 0 { (self.win_sum_us as f64 / self.win_frames as f64 / 1000.0) as f32 } else { 0.0 },
            worst_ms: self.win_worst_us as f32 / 1000.0,
            hitches: self.win_hitches,
        };
        self.win_frames = 0;
        self.win_sum_us = 0;
        self.win_worst_us = 0;
        self.win_hitches = 0;
        w
    }
}

struct Shared {
    pid: AtomicU32,
    /// Off while the game isn't the app in focus: games slow themselves down in the background,
    /// which would look like bad frame times.
    counting: AtomicBool,
    frames: Mutex<Frames>,
    /// Performance-counter ticks per second.
    qpf: f64,
}

impl Shared {
    fn on_event(&self, e: &Event) {
        let pid = self.pid.load(Ordering::Relaxed);
        if pid == 0 || e.pid != pid || !self.counting.load(Ordering::Relaxed) {
            return;
        }
        // Checked here as well as by the session's filter: a Windows version that ignored the
        // filter would otherwise hand over every graphics event as a "frame".
        let source = if same(e.provider, &DXGKRNL) && e.id == KERNEL_PRESENT {
            2
        } else if (same(e.provider, &DXGI) && e.id == DXGI_PRESENT) || (same(e.provider, &D3D9) && e.id == D3D9_PRESENT) {
            1
        } else {
            return;
        };
        let mut f = self.frames.lock().unwrap_or_else(|p| p.into_inner());
        if f.source != source {
            // A game with its own DirectX events is measured by those alone; kernel events are
            // the fallback for games that have none.
            if source == 2 && f.source == 1 {
                return;
            }
            f.source = source;
            f.last_ts = 0;
        }
        let prev = std::mem::replace(&mut f.last_ts, e.ts);
        if prev != 0 && e.ts > prev {
            f.frame(((e.ts - prev) as f64 / self.qpf * 1e6) as u64);
        }
    }
}

/// Measures one process's frame times while it runs.
pub struct FrameCapture {
    _session: Session,
    shared: Arc<Shared>,
}

pub fn session_name() -> String {
    format!("AvixFrames{}", crate::ipc::instance_suffix())
}

impl FrameCapture {
    pub fn start() -> Result<Self, String> {
        let mut qpf = 0i64;
        unsafe { windows_sys::Win32::System::Performance::QueryPerformanceFrequency(&mut qpf) };
        let shared = Arc::new(Shared {
            pid: AtomicU32::new(0),
            counting: AtomicBool::new(false),
            frames: Mutex::new(Frames::new()),
            qpf: (qpf.max(1)) as f64,
        });
        let s = shared.clone();
        let providers = [
            Provider { guid: DXGI, keywords: DXGI_EVENTS, ids: &[DXGI_PRESENT] },
            Provider { guid: D3D9, keywords: 0, ids: &[D3D9_PRESENT] },
            Provider { guid: DXGKRNL, keywords: DXGKRNL_PRESENT, ids: &[KERNEL_PRESENT] },
        ];
        let session = Session::start(&session_name(), &providers, Box::new(move |e| s.on_event(e)))?;
        Ok(Self { _session: session, shared })
    }

    /// Which process to measure, and whether it's the app in focus right now. A new process
    /// starts a new measurement.
    pub fn set_target(&self, pid: u32, in_focus: bool) {
        let was = self.shared.pid.swap(pid, Ordering::Relaxed);
        if was != pid {
            *self.shared.frames.lock().unwrap_or_else(|p| p.into_inner()) = Frames::new();
        }
        if self.shared.counting.swap(in_focus, Ordering::Relaxed) != in_focus {
            // don't count the pause as one very long frame
            self.shared.frames.lock().unwrap_or_else(|p| p.into_inner()).last_ts = 0;
        }
    }

    pub fn take_window(&self) -> FrameWindow {
        self.shared.frames.lock().unwrap_or_else(|p| p.into_inner()).take_window()
    }

    pub fn summary(&self) -> FrameSummary {
        self.shared.frames.lock().unwrap_or_else(|p| p.into_inner()).summary()
    }
}

/// Debug builds: count graphics events per process for a few seconds (`avix --frameprobe 5`).
/// Shows which events a game sends, and checks the capture on this PC.
#[cfg(debug_assertions)]
pub fn probe(secs: u64) -> String {
    use std::collections::BTreeMap;
    use std::fmt::Write as _;
    type Counts = BTreeMap<(u32, &'static str, u16), (u32, u64, u8)>;
    let counts: Arc<Mutex<Counts>> = Arc::new(Mutex::new(BTreeMap::new()));
    let c = counts.clone();
    // the same keyword masks the real capture uses, so this shows what it will see
    let providers = [
        Provider { guid: DXGI, keywords: DXGI_EVENTS, ids: &[42, 55] },
        Provider { guid: D3D9, keywords: 0, ids: &[1] },
        Provider { guid: DXGKRNL, keywords: DXGKRNL_PRESENT, ids: &[166, 168, 184, 252] },
    ];
    let session = Session::start(
        &format!("AvixFrameProbe{}", crate::ipc::instance_suffix()),
        &providers,
        Box::new(move |e| {
            let p = if same(e.provider, &DXGI) {
                "dxgi"
            } else if same(e.provider, &D3D9) {
                "d3d9"
            } else {
                "dxgkrnl"
            };
            let mut m = c.lock().unwrap_or_else(|p| p.into_inner());
            let v = m.entry((e.pid, p, e.id)).or_insert((0, e.keyword, e.level));
            v.0 += 1;
        }),
    );
    let mut out = String::new();
    match session {
        Err(e) => {
            let _ = writeln!(out, "probe failed: {e}");
        }
        Ok(s) => {
            std::thread::sleep(std::time::Duration::from_secs(secs));
            drop(s);
            std::thread::sleep(std::time::Duration::from_millis(300));
            let mut snap = super::process::Snapshotter::new();
            let procs = snap.take();
            let _ = writeln!(out, "graphics events in {secs} s (pid, provider, event id -> count, per second):");
            for ((pid, prov, id), (n, keyword, level)) in counts.lock().unwrap_or_else(|p| p.into_inner()).iter() {
                let name = procs.iter().find(|p| p.pid == *pid).map(|p| p.name.as_str()).unwrap_or("?");
                let _ = writeln!(
                    out,
                    "  {pid:>6} {name:<32} {prov:<8} {id:>4} -> {n:>7}  {:>8.1}/s  keyword {keyword:#018x} level {level}",
                    *n as f64 / secs as f64
                );
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(times_ms: &[f64]) -> Frames {
        let mut f = Frames::new();
        for t in times_ms {
            f.frame((t * 1000.0) as u64);
        }
        f
    }

    #[test]
    fn steady_frames_have_matching_average_and_low() {
        let f = run(&[4.0; 1000]);
        let s = f.summary();
        assert_eq!(s.frames, 1000);
        assert!((s.avg_fps - 250.0).abs() < 0.5, "{}", s.avg_fps);
        assert!((s.low1_fps - 250.0).abs() < 2.0, "{}", s.low1_fps);
        assert_eq!(s.hitches, 0);
        assert!((s.secs - 4.0).abs() < 0.01);
    }

    #[test]
    fn the_one_percent_low_is_the_mean_of_the_slowest_frames() {
        // 990 frames of 4 ms and 10 of 20 ms: the slowest 1 % are the ten 20 ms frames = 50 FPS
        let mut v = vec![4.0; 990];
        v.extend([20.0; 10]);
        let s = run(&v).summary();
        assert!((s.low1_fps - 50.0).abs() < 1.0, "{}", s.low1_fps);
        assert!((s.worst_ms - 20.0).abs() < 0.01);
    }

    #[test]
    fn a_run_of_slow_frames_is_one_hitch_and_small_wobble_is_none() {
        let mut v = vec![4.0; 200];
        v.extend([40.0, 45.0, 38.0]); // one freeze
        v.extend([4.0; 100]);
        v.push(30.0); // another
        v.extend([4.0; 100]);
        v.extend([6.0, 7.0, 5.0]); // normal variation
        let f = run(&v);
        assert_eq!(f.summary().hitches, 2);
    }

    #[test]
    fn a_change_of_pace_is_followed_not_counted_forever() {
        // 250 FPS gameplay, then a 60 FPS menu for a few seconds
        let mut v = vec![4.0; 500];
        v.extend([16.7; 300]);
        let f = run(&v);
        assert!(f.summary().hitches <= 1, "{}", f.summary().hitches);
        assert!((f.usual_us - 16_700.0).abs() < 500.0, "followed the new pace: {}", f.usual_us);
    }

    #[test]
    fn long_gaps_are_not_frames_and_windows_reset() {
        let mut f = run(&[5.0; 100]);
        f.frame(3_000_000); // loading screen
        assert_eq!(f.summary().frames, 100);
        let w = f.take_window();
        assert_eq!((w.frames, w.hitches), (100, 0));
        assert!((w.avg_ms - 5.0).abs() < 0.01);
        assert_eq!(f.take_window(), FrameWindow::default());
        assert_eq!(f.summary().frames, 100, "the session total is kept");
    }

    #[test]
    fn very_long_frames_keep_their_real_length() {
        let mut v = vec![4.0; 99];
        v.push(600.0);
        let s = run(&v).summary();
        assert!((s.low1_fps - 1000.0 / 600.0).abs() < 0.05, "{}", s.low1_fps);
    }

    #[test]
    fn buckets_cover_the_whole_range() {
        assert_eq!(bucket(0), 0);
        assert_eq!(bucket(19_999), FINE_N - 1);
        assert_eq!(bucket(20_000), FINE_N);
        assert_eq!(bucket(199_999), BUCKETS - 2);
        assert_eq!(bucket(200_000), BUCKETS - 1);
        assert!((bucket_mid_us(bucket(4_000)) - 4_010.0).abs() < 0.01);
    }
}
