//! Cheap, handle-free health signals the engine samples while a game runs: how much CPU time
//! drivers take (DPC / interrupt time), whether the CPU's speed is being capped (heat or power
//! limits), and whether ordinary apps are being starved of CPU time.

use super::ntdll;
use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

// ------------------------------------------------------------------ DPC / interrupt time

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct ProcessorPerformance {
    idle: i64,
    kernel: i64,
    user: i64,
    dpc: i64,
    interrupt: i64,
    interrupt_count: u32,
}

/// Share of CPU time spent in driver code (DPCs + interrupts) since the last sample.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct DriverLoad {
    /// Percent of the whole machine's CPU time.
    pub total: f32,
    /// Percent of the busiest single logical processor's time. One core stuck in a driver is
    /// what a game feels, even when the machine-wide figure looks small.
    pub worst_cpu: f32,
}

#[derive(Default)]
pub struct DriverLoadSampler {
    prev: Vec<ProcessorPerformance>,
}

impl DriverLoadSampler {
    pub fn sample(&mut self) -> Option<DriverLoad> {
        let query = ntdll::get().query_system_information?;
        let n = super::process::logical_cpus().clamp(1, 1024);
        let mut cur = vec![ProcessorPerformance::default(); n];
        let mut ret = 0u32;
        let st = unsafe {
            query(
                ntdll::SYSTEM_PROCESSOR_PERFORMANCE_INFORMATION,
                cur.as_mut_ptr() as *mut c_void,
                (n * std::mem::size_of::<ProcessorPerformance>()) as u32,
                &mut ret,
            )
        };
        if st < 0 {
            return None;
        }
        cur.truncate(ret as usize / std::mem::size_of::<ProcessorPerformance>());
        let out = (self.prev.len() == cur.len()).then(|| driver_load(&self.prev, &cur));
        self.prev = cur;
        out.flatten()
    }
}

fn driver_load(prev: &[ProcessorPerformance], cur: &[ProcessorPerformance]) -> Option<DriverLoad> {
    let (mut all, mut drv, mut worst) = (0i64, 0i64, 0f32);
    for (p, c) in prev.iter().zip(cur) {
        // kernel time already includes idle, DPC and interrupt time
        let t = (c.kernel - p.kernel) + (c.user - p.user);
        let d = (c.dpc - p.dpc) + (c.interrupt - p.interrupt);
        if t <= 0 || d < 0 {
            continue;
        }
        all += t;
        drv += d;
        worst = worst.max(d as f32 / t as f32 * 100.0);
    }
    (all > 0).then(|| DriverLoad { total: drv as f32 / all as f32 * 100.0, worst_cpu: worst.min(100.0) })
}

// ------------------------------------------------------------------ CPU speed limit

/// The lowest speed cap on any core, as a percent of its full speed. Below 100 means Windows or
/// the firmware is holding the CPU back: usually heat, sometimes a power limit or battery.
/// (Firmware that throttles without telling Windows doesn't show up here.)
pub fn cpu_speed_limit() -> Option<u32> {
    use windows_sys::Win32::System::Power::{CallNtPowerInformation, ProcessorInformation, PROCESSOR_POWER_INFORMATION};
    let n = super::process::logical_cpus().clamp(1, 1024);
    let mut buf: Vec<PROCESSOR_POWER_INFORMATION> = vec![unsafe { std::mem::zeroed() }; n];
    let st = unsafe {
        CallNtPowerInformation(
            ProcessorInformation,
            std::ptr::null(),
            0,
            buf.as_mut_ptr() as *mut c_void,
            (n * std::mem::size_of::<PROCESSOR_POWER_INFORMATION>()) as u32,
        )
    };
    if st < 0 {
        return None;
    }
    buf.iter().filter(|c| c.MaxMhz > 0 && c.MhzLimit > 0).map(|c| (u64::from(c.MhzLimit) * 100 / u64::from(c.MaxMhz)).min(100) as u32).min()
}

// ------------------------------------------------------------------ CPU starvation canary

/// A normal-priority thread that asks to sleep 100 ms and measures how late it wakes up. When a
/// game at High priority saturates the CPU, ordinary apps (the ones that handle your hotkeys,
/// voice chat and peripherals) wait in line exactly like this thread does, so its lateness is a
/// direct reading of what they're going through. Costs ten wake-ups a second while it runs.
pub struct Canary {
    stop: Arc<AtomicBool>,
    /// Worst lateness since the last `take`, in milliseconds.
    worst_ms: Arc<AtomicU32>,
}

const CANARY_SLEEP: Duration = Duration::from_millis(100);

impl Canary {
    pub fn start() -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let worst_ms = Arc::new(AtomicU32::new(0));
        let (s, w) = (stop.clone(), worst_ms.clone());
        let _ = std::thread::Builder::new().name("avix-canary".into()).stack_size(64 * 1024).spawn(move || {
            while !s.load(Ordering::Relaxed) {
                let t = Instant::now();
                std::thread::sleep(CANARY_SLEEP);
                let late = t.elapsed().saturating_sub(CANARY_SLEEP).as_millis().min(u128::from(u32::MAX)) as u32;
                w.fetch_max(late, Ordering::Relaxed);
            }
        });
        Self { stop, worst_ms }
    }

    /// Worst lateness (ms) since the previous call.
    pub fn take(&self) -> u32 {
        self.worst_ms.swap(0, Ordering::Relaxed)
    }
}

impl Drop for Canary {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cpu(kernel: i64, user: i64, dpc: i64, interrupt: i64) -> ProcessorPerformance {
        ProcessorPerformance { idle: 0, kernel, user, dpc, interrupt, interrupt_count: 0 }
    }

    #[test]
    fn driver_time_is_a_share_of_all_cpu_time() {
        let prev = [cpu(0, 0, 0, 0), cpu(0, 0, 0, 0)];
        // cpu 0: 100 units, 30 of them in drivers; cpu 1: 100 units, none
        let cur = [cpu(60, 40, 20, 10), cpu(50, 50, 0, 0)];
        let l = driver_load(&prev, &cur).unwrap();
        assert!((l.total - 15.0).abs() < 0.01);
        assert!((l.worst_cpu - 30.0).abs() < 0.01);
        assert_eq!(driver_load(&prev, &prev), None, "no time passed");
    }

    #[test]
    fn layout_matches_windows() {
        assert_eq!(std::mem::size_of::<ProcessorPerformance>(), 48);
    }

    #[test]
    fn live_samples_are_sane() {
        let mut s = DriverLoadSampler::default();
        assert!(s.sample().is_none(), "the first sample only primes it");
        std::thread::sleep(Duration::from_millis(120));
        let l = s.sample().expect("second sample");
        assert!((0.0..=100.0).contains(&l.total) && (0.0..=100.0).contains(&l.worst_cpu) && l.worst_cpu + 0.01 >= l.total);
        if let Some(p) = cpu_speed_limit() {
            assert!((1..=100).contains(&p));
        }
    }

    #[test]
    fn canary_reports_lateness_and_resets() {
        let c = Canary::start();
        std::thread::sleep(Duration::from_millis(350));
        assert!(c.take() < 5_000);
        assert_eq!(c.take(), 0, "taking resets it until the next wake-up");
    }
}
