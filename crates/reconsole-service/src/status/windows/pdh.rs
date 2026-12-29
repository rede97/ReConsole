//! One local PDH query, loaded only when needed and only from System32.
use super::gpu::{self, Adapter};
use reconsole_protocol::status::HostStatus;
use std::ffi::CStr;
use std::ptr::{null, null_mut};
use windows_sys::Win32::Foundation::{FreeLibrary, HMODULE};
use windows_sys::Win32::System::LibraryLoader::{
    GetProcAddress, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW,
};
use windows_sys::Win32::System::Performance::{
    PDH_CSTATUS_NEW_DATA, PDH_CSTATUS_VALID_DATA, PDH_FMT_COUNTERVALUE as Value,
    PDH_FMT_COUNTERVALUE_ITEM_A as Item, PDH_FMT_DOUBLE, PDH_FMT_LARGE, PDH_HCOUNTER, PDH_HQUERY,
    PDH_MORE_DATA,
};
use windows_sys::core::{PCSTR, s, w};

// Pdh.h: PDH_FUNCTION is __stdcall. Use the windows-sys handle, value, and
// status representations, but avoid a load-time import from the app directory.
type Open = unsafe extern "system" fn(PCSTR, usize, *mut PDH_HQUERY) -> u32;
type Add = unsafe extern "system" fn(PDH_HQUERY, PCSTR, usize, *mut PDH_HCOUNTER) -> u32;
type QueryFn = unsafe extern "system" fn(PDH_HQUERY) -> u32;
type Read = unsafe extern "system" fn(PDH_HCOUNTER, u32, *mut u32, *mut Value) -> u32;
type Array = unsafe extern "system" fn(PDH_HCOUNTER, u32, *mut u32, *mut u32, *mut Item) -> u32;
// Pdh.h: return bytes without the counter's default display scale.
const PDH_FMT_NOSCALE: u32 = 0x1000;

struct Library(HMODULE);

impl Drop for Library {
    fn drop(&mut self) {
        unsafe { FreeLibrary(self.0) };
    }
}

pub(super) struct Query {
    _library: Library,
    handle: PDH_HQUERY,
    close: QueryFn,
    collect: QueryFn,
    read: Read,
    array: Array,
    cpu: PDH_HCOUNTER,
    engines: PDH_HCOUNTER,
    memory: PDH_HCOUNTER,
    primed: bool,
    buffer: Vec<Item>,
}

impl Drop for Query {
    fn drop(&mut self) {
        // Closing the query releases all counters before the DLL is unloaded.
        unsafe { (self.close)(self.handle) };
    }
}

impl Query {
    pub(super) fn open(cpu: bool, gpu: bool) -> Option<Self> {
        if !cpu && !gpu {
            return None;
        }
        let module =
            unsafe { LoadLibraryExW(w!("pdh.dll"), null_mut(), LOAD_LIBRARY_SEARCH_SYSTEM32) };
        if module.is_null() {
            return None;
        }
        let library = Library(module);
        macro_rules! export {
            ($name:literal, $ty:ty) => {{
                let proc = unsafe { GetProcAddress(library.0, s!($name)) }?;
                unsafe { std::mem::transmute::<unsafe extern "system" fn() -> isize, $ty>(proc) }
            }};
        }
        let open = export!("PdhOpenQueryA", Open);
        let add = export!("PdhAddEnglishCounterA", Add);
        let collect = export!("PdhCollectQueryData", QueryFn);
        let close = export!("PdhCloseQuery", QueryFn);
        let read = export!("PdhGetFormattedCounterValue", Read);
        let array = export!("PdhGetFormattedCounterArrayA", Array);
        let mut handle = null_mut();
        if unsafe { open(null(), 0, &mut handle) } != 0 {
            return None;
        }
        let counter = |enabled, path| {
            let mut result = null_mut();
            if enabled && unsafe { add(handle, path, 0, &mut result) } == 0 {
                result
            } else {
                null_mut()
            }
        };
        let query = Self {
            _library: library,
            handle,
            close,
            collect,
            read,
            array,
            cpu: counter(cpu, s!(r"\Processor Information(_Total)\% Processor Time")),
            engines: counter(gpu, s!(r"\GPU Engine(*)\Utilization Percentage")),
            memory: counter(gpu, s!(r"\GPU Adapter Memory(*)\Dedicated Usage")),
            primed: false,
            buffer: Vec::new(),
        };
        if query.cpu.is_null() && query.engines.is_null() && query.memory.is_null() {
            return None;
        }
        Some(query)
    }

    pub(super) fn sample(&mut self, adapters: &mut [Adapter], frame: &mut HostStatus) {
        if unsafe { (self.collect)(self.handle) } != 0 {
            self.primed = false;
            return;
        }
        if self.primed {
            if !self.cpu.is_null() {
                let mut value = Value::default();
                if unsafe { (self.read)(self.cpu, PDH_FMT_DOUBLE, null_mut(), &mut value) } == 0
                    && valid(&value)
                {
                    let percent = unsafe { value.Anonymous.doubleValue };
                    if percent.is_finite() && percent >= 0.0 {
                        frame.cpu.usage_percent = Some(percent.min(100.0));
                    }
                }
            }
            for (name, value) in self.items(self.engines, PDH_FMT_DOUBLE) {
                gpu::engine(adapters, name, unsafe { value.Anonymous.doubleValue });
            }
            for (gpu, adapter) in frame.gpus.iter_mut().zip(adapters.iter_mut()) {
                gpu.usage_percent = adapter.take_usage();
            }
        }
        self.primed = true;
        for (name, value) in self.items(self.memory, PDH_FMT_LARGE | PDH_FMT_NOSCALE) {
            gpu::memory(adapters, &mut frame.gpus, name, unsafe {
                value.Anonymous.largeValue
            });
        }
    }

    fn items(
        &mut self,
        counter: PDH_HCOUNTER,
        format: u32,
    ) -> impl Iterator<Item = (&str, &Value)> {
        self.fill(counter, format).iter().filter_map(|item| {
            if item.szName.is_null() || !valid(&item.FmtValue) {
                return None;
            }
            // PDH writes NUL-terminated instance names following the item array
            // in the same buffer. Only the ASCII numeric identifiers are used.
            let name = unsafe { CStr::from_ptr(item.szName.cast()) }
                .to_str()
                .ok()?;
            Some((name, &item.FmtValue))
        })
    }

    fn fill(&mut self, counter: PDH_HCOUNTER, format: u32) -> &[Item] {
        if counter.is_null() {
            return &[];
        }
        // Keep a single aligned scratch allocation for both wildcard counters.
        // Only the prefix actually written as items is ever viewed as a slice.
        let mut count = 0;
        let mut bytes = (self.buffer.capacity() * size_of::<Item>()) as u32;
        let mut status = PDH_MORE_DATA;
        if bytes != 0 {
            status = unsafe {
                (self.array)(
                    counter,
                    format,
                    &mut bytes,
                    &mut count,
                    self.buffer.as_mut_ptr(),
                )
            };
        }
        if status == PDH_MORE_DATA {
            // PDH only guarantees the required size for a zero-length inquiry.
            bytes = 0;
            if unsafe { (self.array)(counter, format, &mut bytes, &mut count, null_mut()) }
                != PDH_MORE_DATA
                || bytes > 4 * 1024 * 1024
            {
                return &[];
            }
            self.buffer
                .reserve_exact((bytes as usize).div_ceil(size_of::<Item>()));
            status = unsafe {
                (self.array)(
                    counter,
                    format,
                    &mut bytes,
                    &mut count,
                    self.buffer.as_mut_ptr(),
                )
            };
        }
        if status != 0 || count as usize > self.buffer.capacity() {
            return &[];
        }
        unsafe { std::slice::from_raw_parts(self.buffer.as_ptr(), count as usize) }
    }
}

fn valid(value: &Value) -> bool {
    matches!(value.CStatus, PDH_CSTATUS_VALID_DATA | PDH_CSTATUS_NEW_DATA)
}
