//! System counters provider: CPU, memory and disk activity of the running
//! process and its machine.
//!
//! A [`SystemProvider`] reads **cumulative** counters, the way the kernel
//! exposes them (`getrusage`, `/proc/stat`, `/proc/diskstats`). It does no
//! arithmetic: a caller takes two [`SystemSample`]s and divides the
//! differences by the elapsed time to get busyness ratios, as FDB's
//! `getSystemStatistics` does (`flow/Platform.cpp`). Memory and disk space are
//! the exception: they say how much is used now.
//!
//! In simulation the counters are deterministic: the simulated disk counts
//! the time it has at least one operation in flight, per process, so a disk
//! stall or throttle episode makes it rise. FDB turns its system
//! monitor off in simulation; moonpool does not, so the code that reads the
//! counters runs under simulation too.

use std::{io, time::Duration};

#[cfg(any(feature = "tokio-providers", feature = "compio-providers"))]
mod os_impl;

#[cfg(all(
    target_os = "linux",
    any(feature = "tokio-providers", feature = "compio-providers")
))]
mod mount;

#[cfg(feature = "compio-providers")]
pub use os_impl::CompioSystemProvider;
#[cfg(feature = "tokio-providers")]
pub use os_impl::TokioSystemProvider;

/// Provider of cumulative CPU and disk counters, and of the memory in use.
///
/// Every counter in a [`SystemSample`] only grows while the process lives.
/// A counter that goes back (a process reboot, a wrapped kernel counter)
/// tells the caller that the window between two samples is not valid.
pub trait SystemProvider: Clone + Send + Sync + 'static {
    /// Read the counters now.
    ///
    /// `data_dir` selects the disk: the counters are those of the block
    /// device that takes the writes to this directory. The simulation has one
    /// disk per process and ignores the path.
    ///
    /// # Errors
    ///
    /// Returns an error when a process counter cannot be read. A disk that
    /// cannot be resolved is not an error: [`SystemSample::disk`] is `None`.
    fn sample(&self, data_dir: &str) -> io::Result<SystemSample>;
}

/// One reading of the counters.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SystemSample {
    /// Monotonic instant of the reading. Only differences have a meaning.
    pub at: Duration,
    /// CPU time of this process, user plus system.
    ///
    /// Off Unix the OS backend cannot read it and reports zero: read zero as
    /// "unknown", not as "idle".
    pub process_cpu: Duration,
    /// Logical cores this process may use (cgroup quota and affinity).
    pub cores: u32,
    /// Busy CPU time of the whole machine, summed over its cores
    /// (`/proc/stat`: total minus idle minus iowait).
    ///
    /// Off Linux there is no `/proc/stat`: the OS backend reports zero here
    /// and the wall time in [`machine_total`](Self::machine_total), so the
    /// ratio reads as 0%. Read a zero `machine_busy` as "unknown" there.
    pub machine_busy: Duration,
    /// Total CPU time of the whole machine, summed over its cores. Off Linux,
    /// the wall time since the provider started (see
    /// [`machine_busy`](Self::machine_busy)).
    pub machine_total: Duration,
    /// Busy time of the run loop: the busiest worker thread under Tokio, the
    /// sampling thread's CPU time under compio, the process's CPU under
    /// simulation. `None` when the runtime does not expose it.
    pub run_loop_busy: Option<Duration>,
    /// Memory of this process that is in RAM (its resident set). `None` when it
    /// is not known: off Linux, and in simulation, which has no model of
    /// memory.
    pub process_resident_bytes: Option<u64>,
    /// Memory of the whole machine. `None` when it is not known, as
    /// [`process_resident_bytes`](Self::process_resident_bytes) is. FDB reads
    /// the same file, and also subtracts the used swap from the available
    /// memory.
    ///
    /// In a container these are still the numbers of the machine, as
    /// [`machine_busy`](Self::machine_busy) is: the memory limit of the
    /// container can be far below them, and the kernel stops the process at
    /// that limit.
    pub machine_memory: Option<MachineMemory>,
    /// Counters of the disk that takes the writes to the data directory. `None`
    /// when no single device is known to: a filesystem on many devices, on the
    /// network or in memory, the own overlay of a container, another OS.
    pub disk: Option<DiskCounters>,
    /// Space on the filesystem that holds the data directory. `None` when it
    /// cannot be read (another OS), or, in simulation, when the disk has no
    /// capacity limit.
    pub space: Option<DiskSpace>,
}

/// Memory of a machine, as `/proc/meminfo` reports it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MachineMemory {
    /// Usable RAM (`MemTotal`).
    pub total_bytes: u64,
    /// What programs may still take without swapping (`MemAvailable`): the
    /// free RAM and the caches that the kernel can drop.
    pub available_bytes: u64,
}

/// Space on the filesystem that holds a directory, as `statvfs` reports it.
///
/// `free_bytes` is the space an unprivileged writer may still use
/// (`f_bavail`), so a disk with only its reserved blocks left reads as full.
/// A write that needs more than `free_bytes` fails with
/// [`io::ErrorKind::StorageFull`] (`ENOSPC`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DiskSpace {
    /// Size of the filesystem.
    pub total_bytes: u64,
    /// Bytes a write may still use.
    pub free_bytes: u64,
}

/// Cumulative counters of one disk, as in `/proc/diskstats`.
///
/// `io_ticks` is the time with at least one I/O in flight, which is iostat's
/// `%util` once divided by the elapsed time. On flash and RAID devices it
/// reaches 100% long before the device reaches its throughput limit, and
/// since Linux 5.0 the kernel only approximates it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiskCounters {
    /// Name of the resolved device, for example `nvme0n1p1`.
    pub device: String,
    /// Time with at least one I/O in flight.
    pub io_ticks: Duration,
    /// I/Os in flight now.
    pub in_flight: u64,
    /// Completed reads.
    pub reads: u64,
    /// Completed writes.
    pub writes: u64,
    /// Bytes read by completed reads.
    pub read_bytes: u64,
    /// Bytes written by completed writes.
    pub write_bytes: u64,
    /// Sum of the durations of the completed reads.
    pub read_time: Duration,
    /// Sum of the durations of the completed writes.
    pub write_time: Duration,
}

/// Bytes in one `/proc/diskstats` sector (always 512, whatever the device).
const DISKSTATS_SECTOR: u64 = 512;

/// Parse the aggregate `cpu` line of `/proc/stat` into `(busy, total)`.
///
/// `ticks_per_second` is `sysconf(_SC_CLK_TCK)`. Busy is total minus idle
/// minus iowait, as FDB computes it. The guest fields are already
/// counted in user and nice, so they are left out of the total.
#[must_use]
pub fn parse_proc_stat(text: &str, ticks_per_second: u64) -> Option<(Duration, Duration)> {
    if ticks_per_second == 0 {
        return None;
    }
    let line = text.lines().find(|line| line.starts_with("cpu "))?;
    let fields = line
        .split_whitespace()
        .skip(1)
        .take(8)
        .map(str::parse::<u64>)
        .collect::<Result<Vec<_>, _>>()
        .ok()?;
    // user nice system idle iowait irq softirq steal: kernels since 2.6.11.
    if fields.len() < 5 {
        return None;
    }
    let total: u64 = fields.iter().sum();
    let idle = fields[3].saturating_add(fields[4]);
    let busy = total.saturating_sub(idle);
    let to_duration = |ticks: u64| {
        Duration::from_secs(ticks / ticks_per_second)
            + Duration::from_nanos((ticks % ticks_per_second) * 1_000_000_000 / ticks_per_second)
    };
    Some((to_duration(busy), to_duration(total)))
}

/// Parse `/proc/self/statm` into the resident bytes of the process.
///
/// `page_size` is `sysconf(_SC_PAGESIZE)`.
#[must_use]
pub fn parse_statm(text: &str, page_size: u64) -> Option<u64> {
    // size resident shared text lib data dt, in pages.
    let pages = text.split_whitespace().nth(1)?.parse::<u64>().ok()?;
    pages.checked_mul(page_size)
}

/// Parse `/proc/meminfo`. `None` without `MemAvailable`, which kernels before
/// 3.14 do not report.
#[must_use]
pub fn parse_meminfo(text: &str) -> Option<MachineMemory> {
    let bytes = |name: &str| {
        let value = text.lines().find_map(|line| line.strip_prefix(name))?;
        let kilobytes = value.trim().strip_suffix("kB")?.trim_end();
        kilobytes.parse::<u64>().ok()?.checked_mul(1024)
    };
    Some(MachineMemory {
        total_bytes: bytes("MemTotal:")?,
        available_bytes: bytes("MemAvailable:")?,
    })
}

/// Parse the `/proc/diskstats` line of the device `major:minor`.
#[must_use]
pub fn parse_diskstats(text: &str, major: u64, minor: u64) -> Option<DiskCounters> {
    (text.lines().filter_map(diskstats_line))
        .find(|(device, _)| *device == (major, minor))
        .map(|(_, disk)| disk)
}

/// Parse one line of `/proc/diskstats`: the major and minor numbers of the
/// device, and its counters.
fn diskstats_line(line: &str) -> Option<((u64, u64), DiskCounters)> {
    let mut fields = line.split_whitespace();
    let major = fields.next()?.parse().ok()?;
    let minor = fields.next()?.parse().ok()?;
    let device = fields.next()?.to_string();
    let values = fields
        .take(10)
        .map(str::parse::<u64>)
        .collect::<Result<Vec<_>, _>>()
        .ok()?;
    if values.len() < 10 {
        return None;
    }
    // Fields 1..=10 after the name: reads, reads merged, sectors read,
    // ms reading, writes, writes merged, sectors written, ms writing,
    // I/Os in flight, ms with I/O in flight (io_ticks).
    let disk = DiskCounters {
        device,
        reads: values[0],
        read_bytes: values[2].saturating_mul(DISKSTATS_SECTOR),
        read_time: Duration::from_millis(values[3]),
        writes: values[4],
        write_bytes: values[6].saturating_mul(DISKSTATS_SECTOR),
        write_time: Duration::from_millis(values[7]),
        in_flight: values[8],
        io_ticks: Duration::from_millis(values[9]),
    };
    Some(((major, minor), disk))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn proc_stat_busy_excludes_idle_and_iowait() {
        let text = "cpu  100 20 30 400 50 6 4 0 7 0\ncpu0 1 2 3 4 5 6 7 0 0 0\n";
        let (busy, total) = parse_proc_stat(text, 100).expect("parsed");
        assert_eq!(total, Duration::from_millis(6100));
        assert_eq!(busy, Duration::from_millis(1600));
    }

    #[test]
    fn proc_stat_refuses_garbage() {
        assert_eq!(parse_proc_stat("cpu  a b c", 100), None);
        assert_eq!(parse_proc_stat("intr 1 2 3", 100), None);
        assert_eq!(parse_proc_stat("cpu  1 2 3 4 5", 0), None);
    }

    #[test]
    fn statm_gives_the_resident_pages() {
        assert_eq!(
            parse_statm("716 408 378 5 0 127 0\n", 4096),
            Some(1_671_168)
        );
        assert_eq!(parse_statm("716", 4096), None);
        assert_eq!(parse_statm("716 x 378", 4096), None);
        assert_eq!(parse_statm("716 408", u64::MAX), None);
    }

    #[test]
    fn meminfo_gives_the_total_and_the_available_memory() {
        let text = "MemTotal:       16473148 kB\nMemFree:        15922064 kB\n\
                    MemAvailable:   16119272 kB\nBuffers:           12048 kB\n";
        let memory = MachineMemory {
            total_bytes: 16_473_148 * 1024,
            available_bytes: 16_119_272 * 1024,
        };
        assert_eq!(parse_meminfo(text), Some(memory));
        // A kernel before 3.14.
        assert_eq!(
            parse_meminfo("MemTotal: 16473148 kB\nMemFree: 1 kB\n"),
            None
        );
        assert_eq!(
            parse_meminfo("MemTotal: 1 kB\nMemAvailable: many kB\n"),
            None
        );
    }

    #[test]
    fn diskstats_selects_the_device() {
        let text = "   8       0 sda 10 0 80 5 20 0 160 9 1 30 40 0 0 0 0\n \
                    259       1 nvme0n1p1 1200 3 9600 400 3400 7 104000 900 14 4800 5300 0 0 0 0\n";
        let disk = parse_diskstats(text, 259, 1).expect("found");
        assert_eq!(disk.device, "nvme0n1p1");
        assert_eq!(disk.reads, 1200);
        assert_eq!(disk.read_bytes, 9600 * 512);
        assert_eq!(disk.read_time, Duration::from_millis(400));
        assert_eq!(disk.writes, 3400);
        assert_eq!(disk.write_bytes, 104_000 * 512);
        assert_eq!(disk.write_time, Duration::from_millis(900));
        assert_eq!(disk.in_flight, 14);
        assert_eq!(disk.io_ticks, Duration::from_millis(4800));
        assert_eq!(parse_diskstats(text, 8, 1), None);
    }
}
