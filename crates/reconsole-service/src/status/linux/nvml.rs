//! Optional NVIDIA Management Library. No link-time driver or SDK dependency.
use super::{Card, Label, MAX_GPUS};
use reconsole_protocol::status::GpuStatus;
use std::ffi::{CStr, CString, c_char, c_int, c_uint, c_void};
use std::ptr;

// nvml.h: opaque nvmlDevice_t and the original (unversioned) counter layouts.
type Device = *mut c_void;
type Control = unsafe extern "C" fn() -> c_int;
type Count = unsafe extern "C" fn(*mut c_uint) -> c_int;
type ByIndex = unsafe extern "C" fn(c_uint, *mut Device) -> c_int;
type ByBus = unsafe extern "C" fn(*const c_char, *mut Device) -> c_int;
type Name = unsafe extern "C" fn(Device, *mut c_char, c_uint) -> c_int;
type ReadUsage = unsafe extern "C" fn(Device, *mut Utilization) -> c_int;
type ReadMemory = unsafe extern "C" fn(Device, *mut Memory) -> c_int;

#[repr(C)]
#[derive(Default)]
struct Utilization {
    gpu: c_uint,
    memory: c_uint,
}

#[repr(C)]
#[derive(Default)]
struct Memory {
    total: u64,
    free: u64,
    used: u64,
}

struct Library(*mut c_void);

impl Library {
    fn open() -> Option<Self> {
        // Never search the working directory or accept a caller-supplied soname.
        for path in [
            c"/usr/lib/x86_64-linux-gnu/libnvidia-ml.so.1",
            c"/usr/lib/aarch64-linux-gnu/libnvidia-ml.so.1",
            c"/usr/lib64/libnvidia-ml.so.1",
            c"/usr/lib64/nvidia/libnvidia-ml.so.1",
            c"/usr/lib/libnvidia-ml.so.1",
        ] {
            // SAFETY: path is a NUL-terminated absolute system library path.
            let handle = unsafe { libc::dlopen(path.as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL) };
            if !handle.is_null() {
                return Some(Self(handle));
            }
        }
        None
    }
}

impl Drop for Library {
    fn drop(&mut self) {
        // SAFETY: one close for the successful dlopen, after the last NVML call.
        unsafe { libc::dlclose(self.0) };
    }
}

pub(super) struct Nvml {
    _library: Library,
    shutdown: Control,
    usage: ReadUsage,
    memory: ReadMemory,
    devices: Vec<(usize, Device)>,
}

impl Nvml {
    pub(super) fn discover(cards: &mut Vec<Card>) -> Option<Self> {
        let library = Library::open()?;
        macro_rules! symbol {
            ($name:literal, $ty:ty) => {{
                // SAFETY: each symbol below has the indicated nvml.h signature.
                // The library remains loaded for the lifetime of these pointers.
                let addr = unsafe { libc::dlsym(library.0, $name.as_ptr()) };
                if addr.is_null() {
                    return None;
                }
                unsafe { std::mem::transmute::<*mut c_void, $ty>(addr) }
            }};
        }
        let init = symbol!(c"nvmlInit_v2", Control);
        let shutdown = symbol!(c"nvmlShutdown", Control);
        let count = symbol!(c"nvmlDeviceGetCount_v2", Count);
        let by_index = symbol!(c"nvmlDeviceGetHandleByIndex_v2", ByIndex);
        let by_bus = symbol!(c"nvmlDeviceGetHandleByPciBusId_v2", ByBus);
        let name = symbol!(c"nvmlDeviceGetName", Name);
        let usage = symbol!(c"nvmlDeviceGetUtilizationRates", ReadUsage);
        let memory = symbol!(c"nvmlDeviceGetMemoryInfo", ReadMemory);
        // SAFETY: all entry points were resolved before initialization. A
        // successful initialization owns exactly one shutdown in Drop.
        if unsafe { init() } != 0 {
            return None;
        }
        let mut nvml = Self {
            _library: library,
            shutdown,
            usage,
            memory,
            devices: Vec::new(),
        };
        let device_name = |device| {
            let mut buf = [0_u8; 96];
            // SAFETY: valid device and an output buffer of the stated byte size.
            if unsafe { name(device, buf.as_mut_ptr().cast(), buf.len() as c_uint) } != 0 {
                return None;
            }
            let s = CStr::from_bytes_until_nul(&buf).ok()?.to_str().ok()?.trim();
            (!s.is_empty()).then(|| s.to_owned())
        };

        // Associate existing DRM adapters by PCI address, never by model name.
        for (index, card) in cards.iter_mut().enumerate() {
            if matches!(card.name, Label::Pci(vendor, _) if vendor != 0x10de) {
                continue;
            }
            let Some(bus) = card.path.as_ref().and_then(|p| p.file_name()) else {
                continue;
            };
            let Ok(bus) = CString::new(bus.as_encoded_bytes()) else {
                continue;
            };
            let mut device = ptr::null_mut();
            // SAFETY: bus is NUL-terminated, device is writable, NVML is live.
            if unsafe { by_bus(bus.as_ptr(), &mut device) } == 0 {
                nvml.devices.push((index, device));
                if let Some(name) = device_name(device) {
                    card.name = Label::Model(name);
                }
            }
        }
        // Headless compute devices may not have any DRM node. Append those in
        // NVML's initialization order and keep their handles across samples.
        let mut n = 0;
        // SAFETY: NVML is initialized and writes to a valid count pointer.
        if unsafe { count(&mut n) } == 0 {
            for i in 0..n.min(MAX_GPUS as c_uint) {
                if cards.len() == MAX_GPUS {
                    break;
                }
                let mut device = ptr::null_mut();
                // SAFETY: i is in the reported range; device is a writable handle.
                if unsafe { by_index(i, &mut device) } != 0
                    || nvml.devices.iter().any(|&(_, d)| d == device)
                {
                    continue;
                }
                if let Some(name) = device_name(device) {
                    nvml.devices.push((cards.len(), device));
                    cards.push(Card {
                        name: Label::Model(name),
                        path: None,
                    });
                }
            }
        }
        (!nvml.devices.is_empty()).then_some(nvml)
    }

    pub(super) fn sample(&self, output: &mut [GpuStatus]) {
        for &(index, device) in &self.devices {
            let gpu = &mut output[index];
            let mut usage = Utilization::default();
            let mut memory = Memory::default();
            // SAFETY: these handles belong to this live NVML session. Read the
            // matching repr(C) output structures only on successful calls.
            if unsafe { (self.usage)(device, &mut usage) } == 0 && usage.gpu <= 100 {
                gpu.usage_percent = Some(f64::from(usage.gpu));
            }
            if unsafe { (self.memory)(device, &mut memory) } == 0
                && memory.total > 0
                && memory.total != u64::MAX
            {
                gpu.total_bytes = Some(memory.total);
                gpu.used_bytes = (memory.used <= memory.total).then_some(memory.used);
            }
        }
    }
}

impl Drop for Nvml {
    fn drop(&mut self) {
        // SAFETY: _library is dropped after this method returns.
        unsafe { (self.shutdown)() };
    }
}
