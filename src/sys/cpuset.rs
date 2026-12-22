//! CPU topology and the "background cores": the logical processors background apps are steered
//! to while a game runs, so they stop interrupting the cores the game uses.
//!
//! Steering uses CPU sets (`SetProcessDefaultCpuSets`), the mechanism Windows Game Mode was built
//! on. It is a scheduling preference, not a hard affinity: nothing is ever prevented from running,
//! an app's own affinity still wins, and clearing it puts things back exactly.

use windows_sys::Win32::System::SystemInformation::{GetSystemCpuSetInformation, SYSTEM_CPU_SET_INFORMATION};
use windows_sys::Win32::System::Threading::GetCurrentProcess;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Cpu {
    /// CPU set ID (what `SetProcessDefaultCpuSets` takes).
    pub id: u32,
    pub group: u16,
    pub logical: u8,
    /// Index of the first logical processor of the same physical core.
    pub core: u8,
    /// 0 = the most efficient (slowest) kind of core; higher = faster. All equal on most CPUs.
    pub efficiency: u8,
}

/// Every logical processor Windows schedules on.
pub fn cpus() -> Vec<Cpu> {
    let mut out = Vec::new();
    unsafe {
        let mut need = 0u32;
        GetSystemCpuSetInformation(std::ptr::null_mut(), 0, &mut need, GetCurrentProcess(), 0);
        if need == 0 {
            return out;
        }
        let mut buf = vec![0u64; need as usize / 8 + 1];
        let p = buf.as_mut_ptr() as *mut SYSTEM_CPU_SET_INFORMATION;
        if GetSystemCpuSetInformation(p, need, &mut need, GetCurrentProcess(), 0) == 0 {
            return out;
        }
        let base = p as *const u8;
        let mut off = 0usize;
        while off + std::mem::size_of::<u32>() * 2 <= need as usize {
            let e = &*(base.add(off) as *const SYSTEM_CPU_SET_INFORMATION);
            if e.Size == 0 {
                break;
            }
            // Type 0 = CpuSetInformation, the only kind there is so far.
            if e.Type == 0 {
                let c = &e.Anonymous.CpuSet;
                out.push(Cpu { id: c.Id, group: c.Group, logical: c.LogicalProcessorIndex, core: c.CoreIndex, efficiency: c.EfficiencyClass });
            }
            off += e.Size as usize;
        }
    }
    out
}

/// What the background cores are, in words (for the dashboard and the log).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BackgroundSet {
    pub ids: Vec<u32>,
    /// Logical processors in the set / in the PC.
    pub logical: usize,
    pub total: usize,
    /// True when the set is the CPU's efficiency cores (Intel P/E, AMD compact cores).
    pub efficiency_cores: bool,
}

/// Choose the background cores, or None when the CPU is too small for it to be a clear win.
///
/// - CPUs with two kinds of core: the efficiency cores, as long as at least 4 fast logical
///   processors are left for the game.
/// - Other CPUs with 6 or more physical cores: the last quarter of the cores (at least 2), with
///   both hyperthreads of each. Games get the rest to themselves.
/// - Fewer than 6 cores, or more than one processor group: no steering.
pub fn background_set(cpus: &[Cpu]) -> Option<BackgroundSet> {
    if cpus.is_empty() || cpus.iter().any(|c| c.group != cpus[0].group) {
        return None;
    }
    let total = cpus.len();
    let slowest = cpus.iter().map(|c| c.efficiency).min()?;
    let fastest = cpus.iter().map(|c| c.efficiency).max()?;
    if slowest != fastest {
        let ids: Vec<u32> = cpus.iter().filter(|c| c.efficiency == slowest).map(|c| c.id).collect();
        let fast = total - ids.len();
        return (ids.len() >= 2 && fast >= 4).then_some(BackgroundSet { logical: ids.len(), ids, total, efficiency_cores: true });
    }
    let mut cores: Vec<u8> = cpus.iter().map(|c| c.core).collect();
    cores.sort_unstable();
    cores.dedup();
    if cores.len() < 6 {
        return None;
    }
    let n = (cores.len() / 4).max(2);
    let chosen = &cores[cores.len() - n..];
    let ids: Vec<u32> = cpus.iter().filter(|c| chosen.contains(&c.core)).map(|c| c.id).collect();
    Some(BackgroundSet { logical: ids.len(), ids, total, efficiency_cores: false })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn smt(cores: u8) -> Vec<Cpu> {
        (0..cores * 2).map(|i| Cpu { id: 256 + u32::from(i), group: 0, logical: i, core: i / 2 * 2, efficiency: 0 }).collect()
    }

    #[test]
    fn eight_cores_with_smt_keep_six_for_the_game() {
        let s = background_set(&smt(8)).unwrap();
        assert_eq!(s.ids, vec![268, 269, 270, 271], "the last two physical cores, both threads");
        assert_eq!((s.logical, s.total, s.efficiency_cores), (4, 16, false));
    }

    #[test]
    fn six_cores_give_up_two_and_sixteen_give_up_four() {
        assert_eq!(background_set(&smt(6)).unwrap().logical, 4);
        assert_eq!(background_set(&smt(16)).unwrap().logical, 8);
        // no hyperthreading: one logical processor per core
        let six: Vec<Cpu> = (0..6).map(|i| Cpu { id: u32::from(i), group: 0, logical: i, core: i, efficiency: 0 }).collect();
        assert_eq!(background_set(&six).unwrap().ids, vec![4, 5]);
    }

    #[test]
    fn small_cpus_are_left_alone() {
        assert_eq!(background_set(&smt(4)), None);
        assert_eq!(background_set(&[]), None);
    }

    #[test]
    fn hybrid_cpus_use_the_efficiency_cores() {
        // 6 P-cores with hyperthreading + 8 E-cores (e.g. i5-13600K)
        let mut v: Vec<Cpu> = (0..12).map(|i| Cpu { id: u32::from(i), group: 0, logical: i, core: i / 2 * 2, efficiency: 1 }).collect();
        v.extend((12..20).map(|i| Cpu { id: u32::from(i), group: 0, logical: i, core: i, efficiency: 0 }));
        let s = background_set(&v).unwrap();
        assert_eq!(s.ids, (12..20).collect::<Vec<u32>>());
        assert!(s.efficiency_cores);
        // 2 P-cores + 8 E-cores: too few fast cores would be left... they all stay shared
        let mut small: Vec<Cpu> = (0..2).map(|i| Cpu { id: u32::from(i), group: 0, logical: i, core: i, efficiency: 1 }).collect();
        small.extend((2..10).map(|i| Cpu { id: u32::from(i), group: 0, logical: i, core: i, efficiency: 0 }));
        assert_eq!(background_set(&small), None);
    }

    #[test]
    fn more_than_one_processor_group_is_left_alone() {
        let mut v = smt(8);
        v[15].group = 1;
        assert_eq!(background_set(&v), None);
    }

    #[test]
    fn this_pc_reports_its_processors() {
        let c = cpus();
        assert_eq!(c.len(), crate::sys::process::logical_cpus(), "one entry per logical processor");
    }
}
