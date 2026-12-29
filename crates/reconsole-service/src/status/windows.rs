//! Machine-wide readings for the lifetime of one status subscription group.
#[path = "windows/gpu.rs"]
mod gpu;
#[path = "windows/pdh.rs"]
mod pdh;

use reconsole_protocol::status::{HostStatus, MemoryStatus};
use std::ptr::null_mut;
use windows_sys::Win32::Foundation::FILETIME;
use windows_sys::Win32::System::Registry::{
    HKEY_LOCAL_MACHINE, RRF_RT_REG_DWORD, RRF_RT_REG_SZ, RRF_SUBKEY_WOW6464KEY, RegGetValueW,
};
use windows_sys::Win32::System::SystemInformation::{
    ComputerNamePhysicalDnsHostname, GetComputerNameExW, GetLogicalProcessorInformationEx,
    GetTickCount64, GlobalMemoryStatusEx, IMAGE_FILE_MACHINE_AMD64, IMAGE_FILE_MACHINE_ARM64,
    IMAGE_FILE_MACHINE_I386, MEMORYSTATUSEX, RelationProcessorCore,
};
use windows_sys::Win32::System::Threading::{
    ALL_PROCESSOR_GROUPS, GetActiveProcessorCount, GetActiveProcessorGroupCount, GetCurrentProcess,
    GetSystemTimes, IsWow64Process2,
};
use windows_sys::core::{PCWSTR, w};

pub(super) struct Sampler(Option<State>);

struct State {
    previous: Option<CpuTimes>,
    multiple_groups: bool,
    adapters: Vec<gpu::Adapter>,
    counters: Option<pdh::Query>,
}

impl Sampler {
    pub(super) fn new() -> Self {
        Self(None)
    }

    pub(super) fn sample(&mut self, frame: &mut HostStatus) {
        let state = self.0.get_or_insert_with(|| State::init(frame));
        frame.uptime_seconds = Some(unsafe { GetTickCount64() } / 1000);
        frame.memory = memory();
        frame.cpu.usage_percent = if state.multiple_groups {
            None // GetSystemTimes only reports the calling thread's primary group.
        } else {
            let current = CpuTimes::read();
            let usage = current
                .zip(state.previous)
                .and_then(|(now, old)| now.usage(old));
            state.previous = current;
            usage
        };
        for gpu in &mut frame.gpus {
            gpu.usage_percent = None;
            gpu.used_bytes = None;
        }
        if let Some(counters) = &mut state.counters {
            counters.sample(&mut state.adapters, frame);
        }
    }
}

impl State {
    fn init(frame: &mut HostStatus) -> Self {
        frame.hostname = hostname();
        frame.os = windows_release();
        frame.arch = native_arch();
        frame.cpu.model = unsafe {
            registry_string(
                w!(r"HARDWARE\DESCRIPTION\System\CentralProcessor\0"),
                w!("ProcessorNameString"),
            )
        };
        frame.cpu.physical_cores = physical_cores();
        let logical = unsafe { GetActiveProcessorCount(ALL_PROCESSOR_GROUPS) };
        frame.cpu.logical_cores = (logical != 0).then_some(logical);
        let multiple_groups = unsafe { GetActiveProcessorGroupCount() } != 1;
        let adapters = gpu::enumerate(&mut frame.gpus);
        let counters = pdh::Query::open(multiple_groups, !adapters.is_empty());
        Self {
            previous: None,
            multiple_groups,
            adapters,
            counters,
        }
    }
}

fn wide_string(data: &[u16]) -> Option<String> {
    let end = data.iter().position(|&c| c == 0).unwrap_or(data.len());
    (end != 0).then(|| String::from_utf16_lossy(&data[..end]))
}

fn hostname() -> Option<String> {
    let mut buffer = [0; 256];
    let mut len = buffer.len() as u32;
    if unsafe {
        GetComputerNameExW(
            ComputerNamePhysicalDnsHostname,
            buffer.as_mut_ptr(),
            &mut len,
        )
    } == 0
    {
        return None;
    }
    wide_string(&buffer[..len as usize])
}

fn native_arch() -> Option<String> {
    let mut process = 0;
    let mut native = 0;
    if unsafe { IsWow64Process2(GetCurrentProcess(), &mut process, &mut native) } == 0 {
        return None;
    }
    match native {
        IMAGE_FILE_MACHINE_AMD64 => Some("x86_64".into()),
        IMAGE_FILE_MACHINE_ARM64 => Some("aarch64".into()),
        IMAGE_FILE_MACHINE_I386 => Some("x86".into()),
        _ => None,
    }
}

// Both arguments are NUL-terminated UTF-16 literals.
unsafe fn registry_string(path: PCWSTR, name: PCWSTR) -> Option<String> {
    let mut buffer = [0u16; 257];
    let mut bytes = size_of_val(&buffer) as u32;
    let status = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            path,
            name,
            RRF_RT_REG_SZ | RRF_SUBKEY_WOW6464KEY,
            null_mut(),
            buffer.as_mut_ptr().cast(),
            &mut bytes,
        )
    };
    if status != 0 {
        return None;
    }
    wide_string(&buffer)
}

fn windows_release() -> Option<String> {
    const VERSION: PCWSTR = w!(r"SOFTWARE\Microsoft\Windows NT\CurrentVersion");
    let product = unsafe { registry_string(VERSION, w!("ProductName")) };
    let build = unsafe { registry_string(VERSION, w!("CurrentBuildNumber")) }
        .and_then(|s| s.parse::<u32>().ok());
    let mut name = match (product, build) {
        (Some(name), _) => name,
        (None, Some(_)) => "Windows".into(),
        (None, None) => return None,
    };
    // Windows 11 retains the Windows 10 ProductName for compatibility. Don't
    // infer a client release for Server products with the same build number.
    if build.is_some_and(|n| n >= 22000) && name.starts_with("Windows 10 ") {
        name.replace_range(8..10, "11");
    }
    if let Some(version) = unsafe { registry_string(VERSION, w!("DisplayVersion")) } {
        name.push(' ');
        name.push_str(&version);
    }
    if let Some(build) = build {
        use std::fmt::Write;
        let _ = write!(name, " (build {build}");
        let mut revision = 0u32;
        let mut bytes = size_of::<u32>() as u32;
        if unsafe {
            RegGetValueW(
                HKEY_LOCAL_MACHINE,
                VERSION,
                w!("UBR"),
                RRF_RT_REG_DWORD | RRF_SUBKEY_WOW6464KEY,
                null_mut(),
                (&raw mut revision).cast(),
                &mut bytes,
            )
        } == 0
        {
            let _ = write!(name, ".{revision}");
        }
        name.push(')');
    }
    Some(name)
}

fn physical_cores() -> Option<u32> {
    let mut bytes = 0;
    unsafe { GetLogicalProcessorInformationEx(RelationProcessorCore, null_mut(), &mut bytes) };
    if bytes == 0 {
        return None;
    }
    // Each record represents one physical core, even across processor groups.
    // The records are variable length; the full Rust union can be larger than
    // an individual record, so read only the common Relationship/Size header.
    let mut storage = vec![0u64; (bytes as usize).div_ceil(size_of::<u64>())];
    if unsafe {
        GetLogicalProcessorInformationEx(
            RelationProcessorCore,
            storage.as_mut_ptr().cast(),
            &mut bytes,
        )
    } == 0
    {
        return None;
    }
    let data = unsafe { std::slice::from_raw_parts(storage.as_ptr().cast(), bytes as usize) };
    count_cores(data)
}

fn count_cores(mut data: &[u8]) -> Option<u32> {
    let mut count = 0;
    while !data.is_empty() {
        let size = u32::from_ne_bytes(data.get(4..8)?.try_into().ok()?) as usize;
        if size < 8 {
            return None;
        }
        data = data.get(size..)?;
        count += 1;
    }
    (count != 0).then_some(count)
}

#[derive(Clone, Copy)]
struct CpuTimes {
    idle: u64,
    total: u64,
}

impl CpuTimes {
    fn read() -> Option<Self> {
        let mut idle = FILETIME::default();
        let mut kernel = FILETIME::default();
        let mut user = FILETIME::default();
        if unsafe { GetSystemTimes(&mut idle, &mut kernel, &mut user) } == 0 {
            return None;
        }
        let ticks = |t: FILETIME| (u64::from(t.dwHighDateTime) << 32) | u64::from(t.dwLowDateTime);
        Some(Self {
            idle: ticks(idle),
            // Windows includes idle time in kernel time.
            total: ticks(kernel).checked_add(ticks(user))?,
        })
    }

    fn usage(self, old: Self) -> Option<f64> {
        let total = self.total.checked_sub(old.total)?;
        let busy = total.checked_sub(self.idle.checked_sub(old.idle)?)?;
        (total != 0).then(|| 100.0 * busy as f64 / total as f64)
    }
}

fn memory() -> MemoryStatus {
    let mut info = MEMORYSTATUSEX {
        dwLength: size_of::<MEMORYSTATUSEX>() as u32,
        ..Default::default()
    };
    if unsafe { GlobalMemoryStatusEx(&mut info) } == 0 {
        return MemoryStatus::default();
    }
    MemoryStatus {
        total_bytes: Some(info.ullTotalPhys),
        used_bytes: info.ullTotalPhys.checked_sub(info.ullAvailPhys),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cpu_usage_rejects_resets_and_invalid_intervals() {
        let old = CpuTimes {
            idle: 10,
            total: 20,
        };
        let usage = |idle, total| CpuTimes { idle, total }.usage(old);
        assert_eq!(usage(15, 40), Some(75.0));
        assert_eq!(usage(30, 40), Some(0.0));
        assert_eq!(usage(10, 20), None);
        assert_eq!(usage(0, 3), None);
        assert_eq!(usage(31, 40), None);
    }

    #[test]
    fn core_records_use_reported_sizes_and_reject_partial_data() {
        let mut data = [0u8; 112];
        data[4..8].copy_from_slice(&48u32.to_ne_bytes());
        data[52..56].copy_from_slice(&64u32.to_ne_bytes());
        assert_eq!(count_cores(&data), Some(2));
        assert_eq!(count_cores(&data[..111]), None);
        data[52] = 0;
        assert_eq!(count_cores(&data), None);
    }
}
