//! Keeps the interface's thread on the fast cores and ahead of the app's other threads. After a rest Android starts a
//! thread on a slow core and moves it only once it has fallen behind, which shows as a stutter when a drag begins.

/// The cores faster than the slowest kind, from each core's number and highest frequency; none when they are all alike.
fn fast(speeds: &[(usize, u64)]) -> Vec<usize> {
    let slowest = speeds.iter().map(|&(_, speed)| speed).min().unwrap_or(0);
    speeds.iter().filter(|&&(_, speed)| speed > slowest).map(|&(core, _)| core).collect()
}

/// The mid-tier fast cores for warm thermal states: faster than the efficiency cluster, excluding the hottest prime
/// core (e.g. Cortex-X2 on Snapdragon 8 Gen 1) when there are multiple fast tiers so the tablet stays cool without
/// dropping onto efficiency cores.
fn warm_fast(speeds: &[(usize, u64)]) -> Vec<usize> {
    let fastest = speeds.iter().map(|&(_, speed)| speed).max().unwrap_or(0);
    let slowest = speeds.iter().map(|&(_, speed)| speed).min().unwrap_or(0);
    let mid: Vec<usize> = speeds.iter().filter(|&&(_, speed)| speed > slowest && speed < fastest).map(|&(core, _)| core).collect();
    if mid.is_empty() { fast(speeds) } else { mid }
}

#[cfg(target_os = "android")]
pub(crate) use held::Cores;

#[cfg(target_os = "android")]
mod held {
    use std::collections::BTreeSet;
    use std::time::{Duration, Instant};

    use rustix::process::{getpriority_process, setpriority_process};
    use rustix::thread::{CpuSet, Pid, gettid, sched_getaffinity, sched_setaffinity};

    /// The priority Android gives the thread that draws an app's window when cool.
    const AHEAD: i32 = -10;
    /// Gentler priority under thermal load so the scheduler avoids boosting voltage unnecessarily.
    const WARM_AHEAD: i32 = -4;

    pub(crate) struct Cores {
        /// The interface's thread.
        thread: Pid,
        fast: CpuSet,
        warm: CpuSet,
        /// Every core the app may run on, which its other threads keep.
        all: CpuSet,
        is_warm: bool,
        /// The threads that need nothing more: those from before the claim, and those `tick` has looked at.
        known: BTreeSet<i32>,
        looked: Instant,
    }

    fn threads() -> BTreeSet<i32> {
        let Ok(threads) = std::fs::read_dir("/proc/self/task") else { return BTreeSet::new() };
        threads.filter_map(|entry| entry.ok()?.file_name().to_str()?.parse().ok()).collect()
    }

    impl Cores {
        /// Puts the calling thread on the fast cores; none where the system does not say which they are.
        pub(crate) fn claim() -> Option<Self> {
            let all = sched_getaffinity(None).ok()?;
            let speed = |core: usize| {
                let text = std::fs::read_to_string(format!("/sys/devices/system/cpu/cpu{core}/cpufreq/cpuinfo_max_freq")).ok()?;
                Some((core, text.trim().parse::<u64>().ok()?))
            };
            let speeds: Vec<_> = (0..CpuSet::MAX_CPU).filter(|&core| all.is_set(core)).filter_map(speed).collect();
            let cores = super::fast(&speeds);
            if cores.is_empty() {
                return None;
            }
            let mut fast = CpuSet::new();
            cores.iter().for_each(|&core| fast.set(core));
            let warm_cores = super::warm_fast(&speeds);
            let mut warm = CpuSet::new();
            warm_cores.iter().for_each(|&core| warm.set(core));
            let claimed = Self { thread: gettid(), fast, warm, all, is_warm: false, known: threads(), looked: Instant::now() };
            match claimed.hold() {
                Ok(()) => log::info!("the interface runs on cores {cores:?} (warm: {warm_cores:?}) of {speeds:?} (number, kHz)"),
                Err(error) => log::warn!("the interface runs on any core: {error}"),
            }
            Some(claimed)
        }

        pub(crate) fn set_warm(&mut self, warm: bool) {
            if self.is_warm != warm {
                self.is_warm = warm;
                let _ = self.hold();
            }
        }

        fn active_set(&self) -> &CpuSet {
            if self.is_warm { &self.warm } else { &self.fast }
        }

        fn active_priority(&self) -> i32 {
            if self.is_warm { WARM_AHEAD } else { AHEAD }
        }

        fn hold(&self) -> rustix::io::Result<()> {
            sched_setaffinity(Some(self.thread), self.active_set())?;
            setpriority_process(Some(self.thread), self.active_priority())
        }

        /// Once a second, while frames are drawn: claims the cores again, which Android forgets when the app leaves the
        /// screen, and gives the threads the interface has started since, which begin with its cores and priority, every
        /// core and the usual priority. Android may have given them the cores by then, but not the priority.
        pub(crate) fn tick(&mut self, now: Instant) {
            if now.duration_since(self.looked) < Duration::from_secs(1) {
                return;
            }
            self.looked = now;
            if self.hold().is_err() {
                return;
            }
            let threads = threads();
            for thread in threads.difference(&self.known).filter_map(|&thread| Pid::from_raw(thread)) {
                // A thread that has ended meanwhile needs neither.
                if sched_getaffinity(Some(thread)).is_ok_and(|cores| cores == self.fast || cores == self.warm) {
                    let _ = sched_setaffinity(Some(thread), &self.all);
                }
                if getpriority_process(Some(thread)).is_ok_and(|priority| priority == AHEAD || priority == WARM_AHEAD) {
                    let _ = setpriority_process(Some(thread), 0);
                }
            }
            self.known = threads;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{fast, warm_fast};

    #[test]
    fn the_slowest_kind_of_core_is_left_out() {
        let four_slow_three_fast_one_faster = [(0, 1785), (1, 1785), (2, 1785), (3, 1785), (4, 2496), (5, 2496), (6, 2496), (7, 2995)];
        assert_eq!(fast(&four_slow_three_fast_one_faster), [4, 5, 6, 7]);
        assert_eq!(warm_fast(&four_slow_three_fast_one_faster), [4, 5, 6]);
        assert!(fast(&[(0, 2000), (1, 2000)]).is_empty());
        assert!(warm_fast(&[(0, 2000), (1, 2000)]).is_empty());
        assert!(fast(&[]).is_empty());
    }
}
