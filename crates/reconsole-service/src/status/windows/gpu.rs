//! WDDM hardware topology and per-engine performance counter attribution.
use reconsole_protocol::status::GpuStatus;
use std::collections::HashMap;
use windows_sys::Wdk::Graphics::Direct3D::{
    D3DKMT_ADAPTERINFO, D3DKMT_ADAPTERREGISTRYINFO, D3DKMT_ADAPTERTYPE, D3DKMT_CLOSEADAPTER,
    D3DKMT_ENUMADAPTERS2, D3DKMT_QUERYADAPTERINFO, D3DKMT_SEGMENTSIZEINFO, D3DKMTCloseAdapter,
    D3DKMTEnumAdapters2, D3DKMTQueryAdapterInfo, KMTQAITYPE_ADAPTERREGISTRYINFO,
    KMTQAITYPE_ADAPTERTYPE, KMTQAITYPE_GETSEGMENTSIZE, KMTQUERYADAPTERINFOTYPE,
};

pub(super) struct Adapter {
    luid: u64,
    // (physical adapter, engine ordinal) within this logical adapter.
    engines: HashMap<(u32, u32), f64>,
}

pub(super) fn enumerate(gpus: &mut Vec<GpuStatus>) -> Vec<Adapter> {
    let mut entries = [D3DKMT_ADAPTERINFO::default(); reconsole_protocol::status::MAX_GPUS];
    let mut request = D3DKMT_ENUMADAPTERS2 {
        NumAdapters: entries.len() as u32,
        pAdapters: entries.as_mut_ptr(),
    };
    if unsafe { D3DKMTEnumAdapters2(&mut request) } < 0 {
        return Vec::new();
    }
    let entries = &mut entries[..request.NumAdapters as usize];
    entries.sort_unstable_by_key(|entry| (entry.AdapterLuid.HighPart, entry.AdapterLuid.LowPart));
    let mut adapters = Vec::new();
    for entry in entries {
        let description = describe(entry.hAdapter);
        // Enumeration opens every returned adapter, including software devices.
        // Retain only the LUID, never the driver handle, between samples.
        unsafe {
            D3DKMTCloseAdapter(&D3DKMT_CLOSEADAPTER {
                hAdapter: entry.hAdapter,
            })
        };
        if let Some(gpu) = description {
            let id = entry.AdapterLuid;
            adapters.push(Adapter {
                luid: ((id.HighPart as u64) << 32) | u64::from(id.LowPart),
                engines: HashMap::new(),
            });
            gpus.push(gpu);
        }
    }
    adapters
}

// T must match the SDK's output record for the requested KMTQAITYPE.
unsafe fn info<T: Default>(handle: u32, kind: KMTQUERYADAPTERINFOTYPE) -> Option<T> {
    let mut value = T::default();
    let mut request = D3DKMT_QUERYADAPTERINFO {
        hAdapter: handle,
        Type: kind,
        pPrivateDriverData: (&raw mut value).cast(),
        PrivateDriverDataSize: size_of::<T>() as u32,
    };
    (unsafe { D3DKMTQueryAdapterInfo(&mut request) } >= 0).then_some(value)
}

fn describe(handle: u32) -> Option<GpuStatus> {
    // d3dkmthk.h: D3DKMT_ADAPTERTYPE exposes these flags as a C bitfield.
    const RENDER_SUPPORTED: u32 = 1 << 0;
    const SOFTWARE_DEVICE: u32 = 1 << 2;
    let kind = unsafe { info::<D3DKMT_ADAPTERTYPE>(handle, KMTQAITYPE_ADAPTERTYPE)? };
    let flags = unsafe { kind.Anonymous.Value };
    if flags & RENDER_SUPPORTED == 0 || flags & SOFTWARE_DEVICE != 0 {
        return None;
    }
    let registry =
        unsafe { info::<D3DKMT_ADAPTERREGISTRYINFO>(handle, KMTQAITYPE_ADAPTERREGISTRYINFO)? };
    let name = super::wide_string(&registry.AdapterString)?;
    let limits = unsafe { info::<D3DKMT_SEGMENTSIZEINFO>(handle, KMTQAITYPE_GETSEGMENTSIZE) };
    Some(GpuStatus {
        name,
        total_bytes: limits
            .map(|s| s.DedicatedVideoMemorySize)
            .filter(|&n| n > 0),
        ..Default::default()
    })
}

// GPU Engine: pid_N_luid_0xHIGH_0xLOW_phys_N_eng_N_engtype_...
// GPU Adapter Memory: luid_0xHIGH_0xLOW_phys_N
// Neither process IDs nor engine names identify a GPU or a hardware engine.
fn instance(name: &str) -> Option<(u64, u32, Option<u32>)> {
    let (_, id) = name.split_once("luid_")?;
    let mut fields = id.split('_');
    let hex = |part: &str| u32::from_str_radix(part.strip_prefix("0x")?, 16).ok();
    let high = hex(fields.next()?)?;
    let low = hex(fields.next()?)?;
    let luid = (u64::from(high) << 32) | u64::from(low);
    if fields.next()? != "phys" {
        return None;
    }
    let physical = fields.next()?.parse().ok()?;
    let engine = match fields.next() {
        None => None,
        Some("eng") => Some(fields.next()?.parse().ok()?),
        _ => return None,
    };
    Some((luid, physical, engine))
}

pub(super) fn engine(adapters: &mut [Adapter], name: &str, percent: f64) {
    if !percent.is_finite() || percent < 0.0 {
        return;
    }
    let Some((id, physical, Some(engine))) = instance(name) else {
        return;
    };
    if let Some(adapter) = adapters.iter_mut().find(|a| a.luid == id) {
        *adapter.engines.entry((physical, engine)).or_default() += percent;
    }
}

impl Adapter {
    // Sum all processes sharing an engine, then take the busiest engine.
    // Independent engines can run concurrently, so adding their loads overcounts.
    pub(super) fn take_usage(&mut self) -> Option<f64> {
        self.engines
            .drain()
            .map(|(_, p)| p.min(100.0))
            .reduce(f64::max)
    }
}

pub(super) fn memory(adapters: &[Adapter], gpus: &mut [GpuStatus], name: &str, bytes: i64) {
    let Some((id, _, None)) = instance(name) else {
        return;
    };
    let Ok(bytes) = u64::try_from(bytes) else {
        return;
    };
    if let Some(index) = adapters.iter().position(|a| a.luid == id) {
        let used = &mut gpus[index].used_bytes;
        *used = used.unwrap_or_default().checked_add(bytes);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn adapter(luid: u64) -> Adapter {
        Adapter {
            luid,
            engines: HashMap::new(),
        }
    }

    #[test]
    fn busiest_engine_combines_processes_not_parallel_engines() {
        let mut devices = [adapter(1), adapter(0xffff_ffff_0000_0001)];
        for (pid, physical, engine_id, usage) in [
            (5, 0, 1, 30.),
            (6, 0, 1, 40.),
            (7, 0, 2, 60.),
            (8, 1, 1, 55.),
        ] {
            let name = format!(
                "pid_{pid}_luid_0xffffffff_0x00000001_phys_{physical}_eng_{engine_id}_engtype_3D"
            );
            engine(&mut devices, &name, usage);
        }
        assert_eq!(devices[0].take_usage(), None);
        assert_eq!(devices[1].take_usage(), Some(70.));
        assert_eq!(devices[1].take_usage(), None);
    }

    #[test]
    fn memory_matches_luid_even_when_names_and_counter_order_do_not_help() {
        let devices = [adapter(2), adapter(1)];
        let mut gpus = [GpuStatus::default(), GpuStatus::default()];
        memory(&devices, &mut gpus, "luid_0x0_0x1_phys_0", 4 << 30);
        memory(&devices, &mut gpus, "luid_0x0_0x1_phys_1", 128);
        memory(&devices, &mut gpus, "luid_0x0_0x2_phys_0", -1);
        memory(&devices, &mut gpus, "luid_0x0_0x3_phys_0", 256);
        assert_eq!(gpus[0].used_bytes, None);
        assert_eq!(gpus[1].used_bytes, Some((4 << 30) + 128));
    }
}
