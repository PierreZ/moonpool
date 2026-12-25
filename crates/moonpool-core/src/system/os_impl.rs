//! Production [`SystemProvider`]s: `getrusage`, `/proc` and `statvfs`, shared by [`TokioSystemProvider`] (which adds Tokio's
//! runtime metrics) and [`CompioSystemProvider`].

use std::{io, time::Duration};

#[cfg(target_os = "linux")]
use super::mount::disk_counters;
use super::{DiskSpace, MachineMemory, SystemProvider, SystemSample};

/// Production system provider for Tokio.
///
/// - `process_cpu`: `getrusage(RUSAGE_SELF)`, user plus system (Unix).
/// - `machine_busy` / `machine_total`: the `cpu` line of `/proc/stat` (Linux).
/// - `process_resident_bytes`: `/proc/self/statm` (Linux).
/// - `machine_memory`: `/proc/meminfo` (Linux).
/// - `disk`: the `/proc/diskstats` line of the device that holds `data_dir`,
///   found by the major and minor numbers of its `stat()` (Linux), the
///   method FDB uses. When no line matches, the kernel names the device of a
///   btrfs filesystem, if it has exactly one, and the upper layer of an
///   overlay, if this process can see it and `data_dir` is in it (a directory
///   of a lower layer is, from its first write). A container cannot see the
///   layers of its own root, so `disk` is `None` there: put the data on a
///   volume.
/// - `space`: `statvfs()` of `data_dir` (Unix): `f_blocks` and `f_bavail`
///   times `f_frsize`.
/// - `run_loop_busy`: the busiest Tokio worker's busy time
///   (`RuntimeMetrics::worker_total_busy_duration`), on targets with 64-bit
///   atomics, when called from inside a Tokio runtime. Tokio adds a worker's
///   busy time when the worker parks, so a reader must clamp the ratio.
/// - `cores`: [`std::thread::available_parallelism`], which honours the
///   cgroup CPU quota and the affinity mask.
#[cfg(feature = "tokio-providers")]
#[derive(Debug, Clone)]
pub struct TokioSystemProvider {
    start: std::time::Instant,
}

#[cfg(feature = "tokio-providers")]
impl TokioSystemProvider {
    /// Create a system provider. Its [`SystemSample::at`] counts from now.
    #[must_use]
    pub fn new() -> Self {
        Self {
            start: std::time::Instant::now(),
        }
    }
}

#[cfg(feature = "tokio-providers")]
impl Default for TokioSystemProvider {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(feature = "tokio-providers")]
impl SystemProvider for TokioSystemProvider {
    fn sample(&self, data_dir: &str) -> io::Result<SystemSample> {
        sample(self.start, data_dir, run_loop_busy())
    }
}

/// Production system provider for compio: the same counters as
/// [`TokioSystemProvider`], except `run_loop_busy`.
///
/// Compio exposes no busy time for its run loop. But it runs one runtime
/// per thread, and a thread-per-core application samples from that
/// thread. Thus `run_loop_busy` is the CPU time of the calling thread
/// (`CLOCK_THREAD_CPUTIME_ID`, user plus system, Unix): the time its run
/// loop did not sleep. Sample from the runtime's thread; another thread
/// reads its own time. `None` on other targets.
///
/// It reads only process and kernel counters, so it is `Send` and needs no
/// runtime: it serves a thread-per-core application as it is.
#[cfg(feature = "compio-providers")]
#[derive(Debug, Clone)]
pub struct CompioSystemProvider {
    start: std::time::Instant,
}

#[cfg(feature = "compio-providers")]
impl CompioSystemProvider {
    /// Create a system provider. Its [`SystemSample::at`] counts from now.
    #[must_use]
    pub fn new() -> Self {
        Self {
            start: std::time::Instant::now(),
        }
    }
}

#[cfg(feature = "compio-providers")]
impl Default for CompioSystemProvider {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(feature = "compio-providers")]
impl SystemProvider for CompioSystemProvider {
    fn sample(&self, data_dir: &str) -> io::Result<SystemSample> {
        sample(self.start, data_dir, thread_cpu())
    }
}

/// The CPU time of the calling thread, user plus system.
#[cfg(all(feature = "compio-providers", unix))]
fn thread_cpu() -> Option<Duration> {
    // SAFETY: `clock_gettime` only writes into the zeroed struct we own.
    let mut now: libc::timespec = unsafe { std::mem::zeroed() };
    // SAFETY: valid pointer to a properly sized `timespec`.
    let rc = unsafe { libc::clock_gettime(libc::CLOCK_THREAD_CPUTIME_ID, &raw mut now) };
    if rc != 0 {
        return None;
    }
    Some(Duration::new(
        u64::try_from(now.tv_sec).ok()?,
        u32::try_from(now.tv_nsec).ok()?,
    ))
}

#[cfg(all(feature = "compio-providers", not(unix)))]
fn thread_cpu() -> Option<Duration> {
    None
}

/// One reading of the OS counters, with the run loop's busy time as the
/// runtime reports it.
fn sample(
    start: std::time::Instant,
    data_dir: &str,
    run_loop_busy: Option<Duration>,
) -> io::Result<SystemSample> {
    let at = start.elapsed();
    let process_cpu = process_cpu()?;
    let (machine_busy, machine_total) = machine_cpu().unwrap_or((Duration::ZERO, at));
    let cores = std::thread::available_parallelism()
        .ok()
        .and_then(|cores| u32::try_from(cores.get()).ok())
        .unwrap_or(1);
    Ok(SystemSample {
        at,
        process_cpu,
        cores,
        machine_busy,
        machine_total,
        run_loop_busy,
        process_resident_bytes: process_resident_bytes(),
        machine_memory: machine_memory(),
        disk: disk_counters(data_dir),
        space: disk_space(data_dir),
    })
}

#[cfg(unix)]
fn process_cpu() -> io::Result<Duration> {
    // SAFETY: `getrusage` only writes into the zeroed struct we own.
    let mut usage: libc::rusage = unsafe { std::mem::zeroed() };
    // SAFETY: valid pointer to a properly sized `rusage`.
    let rc = unsafe { libc::getrusage(libc::RUSAGE_SELF, &raw mut usage) };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(timeval(usage.ru_utime) + timeval(usage.ru_stime))
}

#[cfg(unix)]
fn timeval(value: libc::timeval) -> Duration {
    let secs = u64::try_from(value.tv_sec).unwrap_or(0);
    let micros = u64::try_from(value.tv_usec).unwrap_or(0);
    Duration::from_secs(secs) + Duration::from_micros(micros)
}

#[cfg(not(unix))]
fn process_cpu() -> io::Result<Duration> {
    Ok(Duration::ZERO)
}

#[cfg(target_os = "linux")]
fn machine_cpu() -> Option<(Duration, Duration)> {
    let text = std::fs::read_to_string("/proc/stat").ok()?;
    // SAFETY: `sysconf` has no preconditions.
    let ticks = unsafe { libc::sysconf(libc::_SC_CLK_TCK) };
    super::parse_proc_stat(&text, u64::try_from(ticks).ok()?)
}

#[cfg(not(target_os = "linux"))]
fn machine_cpu() -> Option<(Duration, Duration)> {
    None
}

#[cfg(target_os = "linux")]
fn process_resident_bytes() -> Option<u64> {
    let text = std::fs::read_to_string("/proc/self/statm").ok()?;
    // SAFETY: `sysconf` has no preconditions.
    let page_size = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
    super::parse_statm(&text, u64::try_from(page_size).ok()?)
}

#[cfg(not(target_os = "linux"))]
fn process_resident_bytes() -> Option<u64> {
    None
}

#[cfg(target_os = "linux")]
fn machine_memory() -> Option<MachineMemory> {
    super::parse_meminfo(&std::fs::read_to_string("/proc/meminfo").ok()?)
}

#[cfg(not(target_os = "linux"))]
fn machine_memory() -> Option<MachineMemory> {
    None
}

#[cfg(not(target_os = "linux"))]
fn disk_counters(_data_dir: &str) -> Option<super::DiskCounters> {
    None
}

#[cfg(unix)]
fn disk_space(data_dir: &str) -> Option<DiskSpace> {
    let path = std::ffi::CString::new(data_dir).ok()?;
    // SAFETY: `statvfs` only writes into the zeroed struct we own.
    let mut stat: libc::statvfs = unsafe { std::mem::zeroed() };
    // SAFETY: a valid NUL-terminated path and a properly sized `statvfs`.
    let rc = unsafe { libc::statvfs(path.as_ptr(), &raw mut stat) };
    if rc != 0 {
        return None;
    }
    let block = widen(stat.f_frsize);
    let (blocks, available) = (widen(stat.f_blocks), widen(stat.f_bavail));
    Some(DiskSpace {
        total_bytes: blocks.saturating_mul(block),
        free_bytes: available.saturating_mul(block),
    })
}

/// The `statvfs` field widths differ per target: widen each one to `u64`.
#[cfg(unix)]
fn widen(value: impl Into<u64>) -> u64 {
    value.into()
}

#[cfg(not(unix))]
fn disk_space(_data_dir: &str) -> Option<DiskSpace> {
    None
}

#[cfg(all(feature = "tokio-providers", target_has_atomic = "64"))]
fn run_loop_busy() -> Option<Duration> {
    let handle = tokio::runtime::Handle::try_current().ok()?;
    let metrics = handle.metrics();
    (0..metrics.num_workers())
        .map(|worker| metrics.worker_total_busy_duration(worker))
        .max()
}

#[cfg(all(feature = "tokio-providers", not(target_has_atomic = "64")))]
fn run_loop_busy() -> Option<Duration> {
    None
}

#[cfg(all(test, feature = "tokio-providers"))]
mod tests {
    use super::*;

    #[test]
    fn sample_reads_this_process() {
        let provider = TokioSystemProvider::new();
        let first = provider.sample(".").expect("sample");
        let mut spin = 0_u64;
        for i in 0..2_000_000_u64 {
            spin = spin.wrapping_add(i * i);
        }
        assert_ne!(spin, 1);
        let second = provider.sample(".").expect("sample");
        assert!(second.at >= first.at);
        assert!(second.process_cpu >= first.process_cpu);
        assert!(second.machine_total >= first.machine_total);
        assert!(second.cores >= 1);
        let space = second.space.expect("statvfs reads the current directory");
        assert!(space.free_bytes <= space.total_bytes);
        // Outside a Tokio runtime there is no run loop to read.
        assert_eq!(second.run_loop_busy, None);
        #[cfg(target_os = "linux")]
        {
            let machine = second.machine_memory.expect("/proc/meminfo");
            let resident = second.process_resident_bytes.expect("/proc/self/statm");
            assert!(machine.available_bytes <= machine.total_bytes);
            assert!(resident > 0 && resident < machine.total_bytes);
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn sample_reads_the_runtime_inside_tokio() {
        let provider = TokioSystemProvider::new();
        let sample = provider.sample(".").expect("sample");
        assert!(sample.run_loop_busy.is_some());
    }
}
