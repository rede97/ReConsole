//! Host-wide Linux counters, independent of the service's CPU affinity and cgroup.
#[path = "linux/gpu.rs"]
mod gpu;

use reconsole_protocol::status::{CpuStatus, HostStatus, MemoryStatus};
use std::collections::HashSet;
use std::ffi::CStr;
use std::fs::{self, File};
use std::io::{BufRead, BufReader, Read};
use std::mem::MaybeUninit;

pub(super) struct Sampler {
    gpus: Option<gpu::Gpus>,
    previous: Option<CpuTicks>,
}

impl Sampler {
    pub(super) fn new() -> Self {
        Self {
            gpus: None,
            previous: None,
        }
    }

    pub(super) fn sample(&mut self, frame: &mut HostStatus) {
        let gpus = self.gpus.get_or_insert_with(|| {
            identify(frame);
            frame.cpu = cpu_info();
            gpu::Gpus::discover(&mut frame.gpus)
        });
        frame.uptime_seconds = uptime();
        let ticks = proc_lines("/proc/stat", &mut [0; 512]).and_then(cpu_ticks);
        frame.cpu.usage_percent = self.previous.zip(ticks).and_then(|(a, b)| cpu_usage(a, b));
        self.previous = ticks;
        frame.memory = proc_lines("/proc/meminfo", &mut [0; 4096])
            .map(memory)
            .unwrap_or_default();
        gpus.sample(&mut frame.gpus);
    }
}

fn identify(frame: &mut HostStatus) {
    frame.os = fs::read_to_string("/etc/os-release")
        .or_else(|_| fs::read_to_string("/usr/lib/os-release"))
        .ok()
        .and_then(|release| os_name(&release));

    let mut info = MaybeUninit::uninit();
    // SAFETY: uname initializes the structure on success, including NUL terminators.
    if unsafe { libc::uname(info.as_mut_ptr()) } == 0 {
        let info = unsafe { info.assume_init() };
        let text = |field: &[libc::c_char]| {
            unsafe { CStr::from_ptr(field.as_ptr()) }
                .to_str()
                .ok()
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
        };
        frame.hostname = text(&info.nodename);
        frame.arch = text(&info.machine);
        if frame.os.is_none() {
            frame.os = text(&info.sysname)
                .zip(text(&info.release))
                .map(|(name, release)| format!("{name} {release}"));
        }
    }
}

fn os_name(release: &str) -> Option<String> {
    let mut name = None;
    for line in release.lines() {
        let Some((key, value)) = line.trim().split_once('=') else {
            continue;
        };
        if !matches!(key, "PRETTY_NAME" | "NAME") {
            continue;
        }
        let value = value.trim();
        let value = if let Some(s) = value.strip_prefix('\'').and_then(|s| s.strip_suffix('\'')) {
            s.to_owned()
        } else {
            let quoted = value.starts_with('"');
            let s = if quoted {
                value.strip_prefix('"')?.strip_suffix('"')?
            } else {
                value
            };
            // os-release uses shell quoting, but no expansion or command execution.
            let mut unescaped = String::new();
            let mut chars = s.chars().peekable();
            while let Some(c) = chars.next() {
                if c == '\\' && (!quoted || matches!(chars.peek(), Some('"' | '\\' | '$' | '`'))) {
                    unescaped.push(chars.next()?);
                } else {
                    unescaped.push(c);
                }
            }
            unescaped
        };
        if !value.is_empty() {
            if key == "PRETTY_NAME" {
                return Some(value);
            }
            name = Some(value);
        }
    }
    name
}

fn uptime() -> Option<u64> {
    let mut ts = MaybeUninit::uninit();
    // SAFETY: CLOCK_BOOTTIME includes suspend time. Only read a successful result.
    if unsafe { libc::clock_gettime(libc::CLOCK_BOOTTIME, ts.as_mut_ptr()) } != 0 {
        return None;
    }
    unsafe { ts.assume_init() }.tv_sec.try_into().ok()
}

fn cpu_info() -> CpuStatus {
    let mut cpu = CpuStatus::default();
    if let Ok(file) = File::open("/proc/cpuinfo") {
        let _ = parse_cpu_info(BufReader::new(file), &mut cpu);
    }
    if cpu.logical_cores.is_none() {
        // SAFETY: sysconf takes a constant selector and no pointers.
        let n = unsafe { libc::sysconf(libc::_SC_NPROCESSORS_ONLN) };
        cpu.logical_cores = u32::try_from(n).ok().filter(|&n| n != 0);
    }
    cpu
}

fn parse_cpu_info(mut input: impl BufRead, cpu: &mut CpuStatus) -> std::io::Result<()> {
    let mut processors = Vec::new();
    let mut cores = HashSet::new();
    let (mut socket, mut core) = (None, None);
    let mut topology_entries = 0;
    let mut line = String::new();
    loop {
        line.clear();
        let eof = input.read_line(&mut line)? == 0;
        if line.trim().is_empty() {
            if let Some(pair) = socket.take().zip(core.take()) {
                cores.insert(pair);
                topology_entries += 1;
            }
            if eof {
                break;
            }
            continue;
        }
        let Some((key, value)) = line.split_once(':') else {
            continue;
        };
        let value = value.trim();
        if value.is_empty() {
            continue;
        }
        match key.trim() {
            "processor" => {
                if let Ok(id) = value.parse::<u32>() {
                    processors.push(id);
                }
            }
            "physical id" => socket = value.parse::<u32>().ok(),
            "core id" => core = value.parse::<u32>().ok(),
            "model name" | "cpu model" | "cpu" | "uarch" | "Processor" | "Hardware"
                if cpu.model.is_none() =>
            {
                cpu.model = Some(value.to_owned());
            }
            _ => {}
        }
    }
    if processors.is_empty() {
        return Ok(());
    }
    cpu.logical_cores = u32::try_from(processors.len()).ok();
    cpu.physical_cores = if topology_entries == processors.len() {
        u32::try_from(cores.len()).ok()
    } else {
        sibling_groups(&processors)
    };
    Ok(())
}

// ARM and other architectures may expose topology only through sysfs. Each
// hardware thread of the same core lists the same set of logical processors.
fn sibling_groups(processors: &[u32]) -> Option<u32> {
    let mut groups = HashSet::new();
    for id in processors {
        let path = format!("/sys/devices/system/cpu/cpu{id}/topology/thread_siblings_list");
        let group = fs::read_to_string(path).ok()?;
        if group.trim().is_empty() {
            return None;
        }
        groups.insert(group);
    }
    groups.len().try_into().ok()
}

// Only the leading lines matter; /proc/stat can be huge on many-core hosts.
// Discard a partial last line so a truncated number never becomes a reading.
fn proc_lines<'a>(path: &str, buf: &'a mut [u8]) -> Option<&'a str> {
    let n = File::open(path).ok()?.read(buf).ok()?;
    let (lines, _) = std::str::from_utf8(&buf[..n]).ok()?.rsplit_once('\n')?;
    Some(lines)
}

// user, nice, system, idle, iowait, irq, softirq, steal. The guest columns
// are already included in user and nice and must not be added again.
type CpuTicks = [u64; 8];

fn cpu_ticks(lines: &str) -> Option<CpuTicks> {
    let mut fields = lines.lines().next()?.split_ascii_whitespace();
    if fields.next()? != "cpu" {
        return None;
    }
    let mut ticks = [0; 8];
    for value in &mut ticks {
        *value = fields.next()?.parse().ok()?;
    }
    Some(ticks)
}

fn cpu_usage(previous: CpuTicks, current: CpuTicks) -> Option<f64> {
    let mut total = 0_u64;
    let mut idle = 0_u64;
    for (i, (before, after)) in previous.into_iter().zip(current).enumerate() {
        let delta = after.checked_sub(before)?;
        total = total.checked_add(delta)?;
        if matches!(i, 3 | 4) {
            idle += delta;
        }
    }
    (total != 0).then(|| (total - idle) as f64 / total as f64 * 100.0)
}

fn memory(lines: &str) -> MemoryStatus {
    fn bytes(field: &str) -> Option<u64> {
        let mut words = field.split_ascii_whitespace();
        let kib = words.next()?.parse::<u64>().ok()?;
        if words.next()? != "kB" {
            return None;
        }
        kib.checked_mul(1024)
    }

    let mut total = None;
    let mut available = None;
    for line in lines.lines() {
        if let Some(value) = line.strip_prefix("MemTotal:") {
            total = bytes(value).filter(|&n| n != 0);
        } else if let Some(value) = line.strip_prefix("MemAvailable:") {
            available = bytes(value);
        }
        if total.is_some() && available.is_some() {
            break;
        }
    }
    MemoryStatus {
        total_bytes: total,
        used_bytes: total.zip(available).and_then(|(t, a)| t.checked_sub(a)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn release_prefers_pretty_name_and_unquotes_without_expansion() {
        let release = "NAME='Plain'\nPRETTY_NAME=\"Linux \\\"Test\\\" \\$HOME\"\n";
        assert_eq!(os_name(release).as_deref(), Some("Linux \"Test\" $HOME"));
    }

    #[test]
    fn core_ids_are_local_to_a_socket_and_threads_share_cores() {
        let text = "processor: 0\nmodel name: CPU\nphysical id: 0\ncore id: 0\n\n\
                    processor: 1\nphysical id: 1\ncore id: 0\n\n\
                    processor: 2\nphysical id: 0\ncore id: 0";
        let mut cpu = CpuStatus::default();
        parse_cpu_info(text.as_bytes(), &mut cpu).unwrap();
        assert_eq!(cpu.logical_cores, Some(3));
        assert_eq!(cpu.physical_cores, Some(2));
    }

    #[test]
    fn usage_excludes_idle_wait_and_duplicated_guest_ticks() {
        let a = cpu_ticks("cpu 10 0 10 20 10 0 0 0 0 0").unwrap();
        let b = cpu_ticks("cpu 20 0 20 40 30 5 5 0 10 0\ncpu0 1 2 3 4").unwrap();
        assert_eq!(cpu_usage(a, b), Some(30.0 / 70.0 * 100.0));
        assert_eq!(cpu_usage(b, b), None);
        assert_eq!(cpu_usage(b, a), None);
        assert_eq!(cpu_ticks("cpu 1 2 3\ncpu0 4 5 6 7 8"), None);
    }

    #[test]
    fn free_is_not_available_and_inconsistent_memory_is_not_used() {
        let mem = memory("MemTotal: 100 kB\nMemFree: 0 kB\nMemAvailable: 60 kB");
        assert_eq!(mem.used_bytes, Some(40 * 1024));
        assert_eq!(memory("MemTotal: 100 kB\nMemFree: 0 kB").used_bytes, None);
        let mem = memory("MemTotal: 100 kB\nMemAvailable: 101 kB");
        assert_eq!(mem.total_bytes, Some(100 * 1024));
        assert_eq!(mem.used_bytes, None);
    }
}
