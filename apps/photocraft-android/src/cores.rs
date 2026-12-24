//! Keeps the interface's thread on the fast cores and ahead of the app's other threads. After a rest Android starts a
//! thread on a slow core and moves it only once it has fallen behind, which shows as a stutter when a drag begins.

/// The cores faster than the slowest kind, from each core's number and highest frequency; none when they are all alike.
fn fast(speeds: &[(usize, u64)]) -> Vec<usize> {
    let slowest = speeds.iter().map(|&(_, speed)| speed).min().unwrap_or(0);
    speeds.iter().filter(|&&(_, speed)| speed > slowest).map(|&(core, _)| core).collect()
}

#[cfg(target_os = "android")]
pub(crate) use held::Cores;

#[cfg(target_os = "android")]
mod held {
    use std::time::{Duration, Instant};

    use rustix::process::setpriority_process;
    use rustix::thread::{CpuSet, Pid, gettid, sched_getaffinity, sched_setaffinity};

    /// The priority Android gives the thread that draws an app's window.
    const AHEAD: i32 = -10;

    pub(crate) struct Cores {
        /// The interface's thread.
        thread: Pid,
        fast: CpuSet,
        /// Every core the app may run on, which its other threads keep.
        all: CpuSet,
        looked: Instant,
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
            let claimed = Self { thread: gettid(), fast, all, looked: Instant::now() };
            match claimed.hold() {
                Ok(()) => log::info!("the interface runs on cores {cores:?} of {speeds:?} (number, kHz)"),
                Err(error) => log::warn!("the interface runs on any core: {error}"),
            }
            Some(claimed)
        }

        fn hold(&self) -> rustix::io::Result<()> {
            sched_setaffinity(Some(self.thread), &self.fast)?;
            setpriority_process(Some(self.thread), AHEAD)
        }

        /// Once a second, while frames are drawn: claims the cores again, which Android forgets when the app leaves the
        /// screen, and gives the threads the interface has started since, which begin with its cores and priority, every
        /// core and the usual priority.
        pub(crate) fn tick(&mut self, now: Instant) {
            if now.duration_since(self.looked) < Duration::from_secs(1) {
                return;
            }
            self.looked = now;
            if self.hold().is_err() {
                return;
            }
            let Ok(threads) = std::fs::read_dir("/proc/self/task") else { return };
            let threads = threads.filter_map(|entry| Pid::from_raw(entry.ok()?.file_name().to_str()?.parse().ok()?));
            for thread in threads.filter(|&thread| thread != self.thread) {
                if sched_getaffinity(Some(thread)).is_ok_and(|cores| cores == self.fast) {
                    // A thread that has ended meanwhile needs neither.
                    let _ = sched_setaffinity(Some(thread), &self.all).and_then(|()| setpriority_process(Some(thread), 0));
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::fast;

    #[test]
    fn the_slowest_kind_of_core_is_left_out() {
        let four_slow_three_fast_one_faster = [(0, 1785), (1, 1785), (2, 1785), (3, 1785), (4, 2496), (5, 2496), (6, 2496), (7, 2995)];
        assert_eq!(fast(&four_slow_three_fast_one_faster), [4, 5, 6, 7]);
        assert!(fast(&[(0, 2000), (1, 2000)]).is_empty());
        assert!(fast(&[]).is_empty());
    }
}
