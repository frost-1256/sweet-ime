//! Lightweight, cross-platform system CPU and memory load monitor.
//!
//! Samples OS counters at most once every [`SAMPLE_INTERVAL`] and applies
//! hysteresis so IME components (`zenz`, typo correction, candidate window
//! animations) can automatically back off when the PC is under heavy load.

use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

/// Minimum interval between OS load counter samples.
const SAMPLE_INTERVAL: Duration = Duration::from_secs(2);

/// Hysteresis thresholds (percentages 0..=100).
const CPU_HIGH_ENTER: u8 = 85;
const CPU_HIGH_EXIT: u8 = 70;
const MEM_HIGH_ENTER: u8 = 90;
const MEM_HIGH_EXIT: u8 = 80;

const FLAG_HIGH_CPU: u8 = 1 << 0;
const FLAG_HIGH_MEM: u8 = 1 << 1;

/// Current system load classification.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LoadState {
    /// System-wide CPU usage is high.
    pub high_cpu: bool,
    /// System-wide physical memory usage is high.
    pub high_memory: bool,
}

impl LoadState {
    pub const NORMAL: Self = Self {
        high_cpu: false,
        high_memory: false,
    };

    /// Whether either CPU or memory pressure triggers low-load mode.
    #[inline]
    pub const fn is_low_load(self) -> bool {
        self.high_cpu || self.high_memory
    }

    #[inline]
    const fn to_bits(self) -> u8 {
        (if self.high_cpu { FLAG_HIGH_CPU } else { 0 })
            | (if self.high_memory { FLAG_HIGH_MEM } else { 0 })
    }

    #[inline]
    const fn from_bits(bits: u8) -> Self {
        Self {
            high_cpu: bits & FLAG_HIGH_CPU != 0,
            high_memory: bits & FLAG_HIGH_MEM != 0,
        }
    }
}

static ENABLED: AtomicBool = AtomicBool::new(true);
static CACHED_BITS: AtomicU8 = AtomicU8::new(0);

struct Sampler {
    last_sample: Option<Instant>,
    prev_cpu: Option<CpuCounters>,
    state: LoadState,
}

static SAMPLER: OnceLock<Mutex<Sampler>> = OnceLock::new();

fn sampler() -> &'static Mutex<Sampler> {
    SAMPLER.get_or_init(|| {
        Mutex::new(Sampler {
            last_sample: None,
            prev_cpu: None,
            state: LoadState::NORMAL,
        })
    })
}

/// Enables or disables automatic low-load detection.
/// When disabled, [`state`] always returns [`LoadState::NORMAL`].
pub fn set_enabled(on: bool) {
    ENABLED.store(on, Ordering::Relaxed);
    if !on {
        CACHED_BITS.store(0, Ordering::Relaxed);
    }
}

/// Whether automatic low-load detection is enabled.
#[inline]
pub fn is_enabled() -> bool {
    ENABLED.load(Ordering::Relaxed)
}

/// Returns the current system load state, refreshing OS counters at most once
/// every [`SAMPLE_INTERVAL`].
pub fn state() -> LoadState {
    if !is_enabled() {
        return LoadState::NORMAL;
    }
    let Ok(mut s) = sampler().try_lock() else {
        return LoadState::from_bits(CACHED_BITS.load(Ordering::Relaxed));
    };
    let now = Instant::now();
    if let Some(last) = s.last_sample
        && now.saturating_duration_since(last) < SAMPLE_INTERVAL
    {
        return s.state;
    }
    s.last_sample = Some(now);
    let cpu_pct = sample_cpu_counters().and_then(|cur| {
        let prev = s.prev_cpu.replace(cur)?;
        cpu_percent(prev, cur)
    });
    let mem_pct = sample_memory_percent();
    s.state = update_hysteresis(s.state, cpu_pct, mem_pct);
    CACHED_BITS.store(s.state.to_bits(), Ordering::Relaxed);
    s.state
}

fn update_hysteresis(prev: LoadState, cpu_pct: Option<u8>, mem_pct: Option<u8>) -> LoadState {
    let high_cpu = match cpu_pct {
        Some(pct) if prev.high_cpu => pct > CPU_HIGH_EXIT,
        Some(pct) => pct >= CPU_HIGH_ENTER,
        None => prev.high_cpu,
    };
    let high_memory = match mem_pct {
        Some(pct) if prev.high_memory => pct > MEM_HIGH_EXIT,
        Some(pct) => pct >= MEM_HIGH_ENTER,
        None => prev.high_memory,
    };
    LoadState {
        high_cpu,
        high_memory,
    }
}

#[derive(Clone, Copy)]
struct CpuCounters {
    busy: u64,
    total: u64,
}

fn cpu_percent(prev: CpuCounters, cur: CpuCounters) -> Option<u8> {
    let d_total = cur.total.saturating_sub(prev.total);
    if d_total == 0 {
        return None;
    }
    let d_busy = cur.busy.saturating_sub(prev.busy).min(d_total);
    Some(((d_busy.saturating_mul(100)) / d_total).min(100) as u8)
}

#[cfg(windows)]
fn sample_cpu_counters() -> Option<CpuCounters> {
    #[repr(C)]
    #[derive(Default)]
    struct FileTime {
        low: u32,
        high: u32,
    }
    impl FileTime {
        fn ticks(self) -> u64 {
            (u64::from(self.high) << 32) | u64::from(self.low)
        }
    }
    unsafe extern "system" {
        fn GetSystemTimes(idle: *mut FileTime, kernel: *mut FileTime, user: *mut FileTime) -> i32;
        fn GetCurrentProcess() -> isize;
        fn GetProcessTimes(
            process: isize,
            creation: *mut FileTime,
            exit: *mut FileTime,
            kernel: *mut FileTime,
            user: *mut FileTime,
        ) -> i32;
    }
    let (mut idle, mut kernel, mut user) = (
        FileTime::default(),
        FileTime::default(),
        FileTime::default(),
    );
    // SAFETY: valid pointers to stack-allocated FILETIME structs.
    let ok = unsafe { GetSystemTimes(&mut idle, &mut kernel, &mut user) };
    if ok == 0 {
        return None;
    }
    let (mut create, mut exit, mut p_kernel, mut p_user) = (
        FileTime::default(),
        FileTime::default(),
        FileTime::default(),
        FileTime::default(),
    );
    // Subtract our own process's CPU ticks so Sweet IME's own conversion
    // threads do not trigger external-load CPU throttling against themselves.
    let self_busy = if unsafe {
        GetProcessTimes(
            GetCurrentProcess(),
            &mut create,
            &mut exit,
            &mut p_kernel,
            &mut p_user,
        )
    } != 0
    {
        p_kernel.ticks().saturating_add(p_user.ticks())
    } else {
        0
    };
    let idle = idle.ticks();
    // On Windows, `kernel` includes `idle`.
    let total = kernel.ticks().saturating_add(user.ticks());
    let busy = total.saturating_sub(idle).saturating_sub(self_busy);
    Some(CpuCounters { busy, total })
}

#[cfg(windows)]
fn sample_memory_percent() -> Option<u8> {
    #[repr(C)]
    struct MemoryStatusEx {
        length: u32,
        memory_load: u32,
        total_phys: u64,
        avail_phys: u64,
        total_page_file: u64,
        avail_page_file: u64,
        total_virtual: u64,
        avail_virtual: u64,
        avail_extended_virtual: u64,
    }
    unsafe extern "system" {
        fn GlobalMemoryStatusEx(buf: *mut MemoryStatusEx) -> i32;
    }
    let mut status = MemoryStatusEx {
        length: std::mem::size_of::<MemoryStatusEx>() as u32,
        memory_load: 0,
        total_phys: 0,
        avail_phys: 0,
        total_page_file: 0,
        avail_page_file: 0,
        total_virtual: 0,
        avail_virtual: 0,
        avail_extended_virtual: 0,
    };
    // SAFETY: `status.length` is set to the exact struct size.
    let ok = unsafe { GlobalMemoryStatusEx(&mut status) };
    (ok != 0).then(|| status.memory_load.min(100) as u8)
}

#[cfg(target_os = "linux")]
fn sample_cpu_counters() -> Option<CpuCounters> {
    let text = std::fs::read_to_string("/proc/stat").ok()?;
    let mut sys = parse_proc_stat_cpu(&text)?;
    if let Ok(self_stat) = std::fs::read_to_string("/proc/self/stat")
        && let Some(self_ticks) = parse_proc_self_ticks(&self_stat)
    {
        sys.busy = sys.busy.saturating_sub(self_ticks);
    }
    Some(sys)
}

#[cfg(any(target_os = "linux", test))]
fn parse_proc_self_ticks(text: &str) -> Option<u64> {
    let after_comm = text.rsplit_once(") ")?.1;
    let mut fields = after_comm.split_whitespace();
    // After `(comm)`, field 12 (0-indexed: 11) is `utime` and 13 (`12`) is `stime`.
    let utime: u64 = fields.nth(11)?.parse().ok()?;
    let stime: u64 = fields.next()?.parse().ok()?;
    Some(utime.saturating_add(stime))
}

#[cfg(target_os = "linux")]
fn sample_memory_percent() -> Option<u8> {
    let text = std::fs::read_to_string("/proc/meminfo").ok()?;
    parse_proc_meminfo(&text)
}

#[cfg(any(target_os = "linux", test))]
fn parse_proc_stat_cpu(text: &str) -> Option<CpuCounters> {
    let line = text.lines().next()?;
    let mut fields = line.split_whitespace();
    if fields.next()? != "cpu" {
        return None;
    }
    let mut vals = [0u64; 10];
    let mut count = 0;
    for field in fields.take(vals.len()) {
        vals[count] = field.parse().ok()?;
        count += 1;
    }
    if count < 4 {
        return None;
    }
    let idle = vals[3].saturating_add(vals[4]); // idle + iowait
    // guest and guest_nice (fields 9 and 10) are already counted in user and nice.
    let total: u64 = vals[..count.min(8)].iter().copied().sum();
    let busy = total.saturating_sub(idle);
    Some(CpuCounters { busy, total })
}

#[cfg(any(target_os = "linux", test))]
fn parse_proc_meminfo(text: &str) -> Option<u8> {
    let mut total = None;
    let mut avail = None;
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix("MemTotal:") {
            total = rest.split_whitespace().next()?.parse::<u64>().ok();
        } else if let Some(rest) = line.strip_prefix("MemAvailable:") {
            avail = rest.split_whitespace().next()?.parse::<u64>().ok();
        }
        if total.is_some() && avail.is_some() {
            break;
        }
    }
    let total = total.filter(|&t| t > 0)?;
    let avail = avail?.min(total);
    let used = total - avail;
    Some(((used.saturating_mul(100)) / total).min(100) as u8)
}

#[cfg(target_os = "macos")]
fn mach_host() -> u32 {
    unsafe extern "C" {
        fn mach_host_self() -> u32;
    }
    static HOST: OnceLock<u32> = OnceLock::new();
    // SAFETY: `mach_host_self()` returns a send right for the current host
    // port; caching it avoids leaking a new reference on every sample.
    *HOST.get_or_init(|| unsafe { mach_host_self() })
}

#[cfg(target_os = "macos")]
fn sample_cpu_counters() -> Option<CpuCounters> {
    const HOST_CPU_LOAD_INFO: i32 = 3;
    const HOST_CPU_LOAD_INFO_COUNT: u32 = 4;
    unsafe extern "C" {
        fn host_statistics(
            host_priv: u32,
            flavor: i32,
            host_info_out: *mut u32,
            host_info_out_cnt: *mut u32,
        ) -> i32;
    }
    let mut ticks = [0u32; 4]; // user, system, idle, nice
    let mut count = HOST_CPU_LOAD_INFO_COUNT;
    // SAFETY: `ticks` has 4 u32 elements matching HOST_CPU_LOAD_INFO_COUNT.
    let kr = unsafe {
        host_statistics(
            mach_host(),
            HOST_CPU_LOAD_INFO,
            ticks.as_mut_ptr(),
            &mut count,
        )
    };
    if kr != 0 {
        return None;
    }
    let user = u64::from(ticks[0]);
    let sys = u64::from(ticks[1]);
    let idle = u64::from(ticks[2]);
    let nice = u64::from(ticks[3]);
    let busy = user + sys + nice;
    Some(CpuCounters {
        busy,
        total: busy + idle,
    })
}

#[cfg(target_os = "macos")]
fn sample_memory_percent() -> Option<u8> {
    const HOST_VM_INFO64: i32 = 4;
    const CTL_HW: i32 = 6;
    const HW_MEMSIZE: i32 = 24;
    const HW_PAGESIZE: i32 = 7;

    #[repr(C)]
    #[derive(Default)]
    struct VmStatistics64 {
        free_count: u32,
        active_count: u32,
        inactive_count: u32,
        wire_count: u32,
        zero_fill_count: u64,
        reactivations: u64,
        pageins: u64,
        pageouts: u64,
        faults: u64,
        cow_faults: u64,
        lookups: u64,
        hits: u64,
        purges: u64,
        purgeable_count: u32,
        speculative_count: u32,
        decompressions: u64,
        compressions: u64,
        swapins: u64,
        swapouts: u64,
        compressor_page_count: u32,
        throttled_count: u32,
        external_page_count: u32,
        internal_page_count: u32,
        total_uncompressed_pages_in_compressor: u64,
    }
    unsafe extern "C" {
        fn host_statistics64(
            host_priv: u32,
            flavor: i32,
            host_info_out: *mut VmStatistics64,
            host_info_out_cnt: *mut u32,
        ) -> i32;
        fn sysctl(
            name: *const i32,
            namelen: u32,
            oldp: *mut std::ffi::c_void,
            oldlenp: *mut usize,
            newp: *const std::ffi::c_void,
            newlen: usize,
        ) -> i32;
    }
    let mut memsize: u64 = 0;
    let mut len = std::mem::size_of::<u64>();
    let mib_mem = [CTL_HW, HW_MEMSIZE];
    // SAFETY: valid sysctl call into stack-allocated u64.
    if unsafe {
        sysctl(
            mib_mem.as_ptr(),
            2,
            (&mut memsize as *mut u64).cast(),
            &mut len,
            std::ptr::null(),
            0,
        )
    } != 0
        || memsize == 0
    {
        return None;
    }
    let mut pagesize: u32 = 0;
    let mut plen = std::mem::size_of::<u32>();
    let mib_page = [CTL_HW, HW_PAGESIZE];
    // SAFETY: valid sysctl call into stack-allocated u32.
    if unsafe {
        sysctl(
            mib_page.as_ptr(),
            2,
            (&mut pagesize as *mut u32).cast(),
            &mut plen,
            std::ptr::null(),
            0,
        )
    } != 0
        || pagesize == 0
    {
        return None;
    }
    let mut vm = VmStatistics64::default();
    let mut count = (std::mem::size_of::<VmStatistics64>() / std::mem::size_of::<u32>()) as u32;
    // SAFETY: `vm` size matches `count` in natural_t (u32) units.
    if unsafe { host_statistics64(mach_host(), HOST_VM_INFO64, &mut vm, &mut count) } != 0 {
        return None;
    }
    // Pressure-bearing memory on macOS: internal (anonymous) + wired + compressed.
    let used_pages = u64::from(vm.internal_page_count)
        .saturating_add(u64::from(vm.wire_count))
        .saturating_add(u64::from(vm.compressor_page_count));
    let used_bytes = used_pages.saturating_mul(u64::from(pagesize));
    Some(((used_bytes.saturating_mul(100)) / memsize).min(100) as u8)
}

#[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
fn sample_cpu_counters() -> Option<CpuCounters> {
    None
}

#[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
fn sample_memory_percent() -> Option<u8> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hysteresis_prevents_flapping() {
        let mut s = LoadState::NORMAL;
        s = update_hysteresis(s, Some(80), Some(50));
        assert!(!s.is_low_load());
        s = update_hysteresis(s, Some(85), Some(50));
        assert!(s.high_cpu && !s.high_memory && s.is_low_load());
        // Stays high above exit threshold.
        s = update_hysteresis(s, Some(75), Some(50));
        assert!(s.high_cpu);
        // Drops back to normal at or below exit threshold.
        s = update_hysteresis(s, Some(70), Some(50));
        assert!(!s.is_low_load());

        // Memory pressure hysteresis.
        s = update_hysteresis(s, Some(20), Some(90));
        assert!(s.high_memory && !s.high_cpu);
        s = update_hysteresis(s, Some(20), Some(85));
        assert!(s.high_memory);
        s = update_hysteresis(s, Some(20), Some(80));
        assert!(!s.is_low_load());
    }

    #[test]
    fn parses_linux_proc_files() {
        let stat1 = "cpu  100 0 50 850 0 0 0 0 0 0\n";
        let stat2 = "cpu  180 0 60 860 0 0 0 0 0 0\n";
        let c1 = parse_proc_stat_cpu(stat1).unwrap();
        let c2 = parse_proc_stat_cpu(stat2).unwrap();
        assert_eq!(cpu_percent(c1, c2), Some(90));

        let mem =
            "MemTotal:       16000000 kB\nMemFree:         500000 kB\nMemAvailable:   1600000 kB\n";
        assert_eq!(parse_proc_meminfo(mem), Some(90));

        // 1234 (sweet-core (1)) S 1 1 1 0 -1 0 0 0 0 0 42 8 0 0
        let self_stat = "1234 (sweet-core (1)) S 1 1 1 0 -1 0 0 0 0 0 42 8 0 0\n";
        assert_eq!(parse_proc_self_ticks(self_stat), Some(50));
    }

    #[test]
    fn disabled_monitor_reports_normal() {
        let prev = is_enabled();
        set_enabled(false);
        assert_eq!(state(), LoadState::NORMAL);
        set_enabled(prev);
    }
}
