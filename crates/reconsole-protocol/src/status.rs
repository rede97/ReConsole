//! On-demand host telemetry. Use a dedicated authenticated channel with the
//! `status` capability. After the `ok: true` acknowledgement, every frame is
//! a complete snapshot. Close the channel (including stdin) to unsubscribe.
use crate::{read_frame, valid_name};
use serde::{Deserialize, Serialize};
use std::io::{self, Read};

/// Maximum JSON body size, excluding the little-endian u32 length.
pub const MAX_FRAME: usize = 64 * 1024;
/// Adapters are distinct even when their model names match.
pub const MAX_GPUS: usize = 64;

/// Wall-clock sample time in Unix milliseconds. Uptime is elapsed seconds,
/// memory is bytes, and all utilization values use the inclusive 0–100 scale.
/// `None` means unavailable (including a counter's first interval), never zero.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct HostStatus {
    /// Sample time in milliseconds since the Unix epoch.
    pub sampled_at_ms: u64,
    /// Machine name reported by the host, not the client's SSH alias.
    pub hostname: Option<String>,
    /// Operating system description.
    pub os: Option<String>,
    /// Host processor architecture.
    pub arch: Option<String>,
    /// Seconds since the host booted.
    pub uptime_seconds: Option<u64>,
    /// Host processor topology and load.
    pub cpu: CpuStatus,
    /// Host physical memory usage.
    pub memory: MemoryStatus,
    /// Visible graphics adapters in subscription order; names may repeat.
    pub gpus: Vec<GpuStatus>,
    /// Manager serving this subscription, not the SSH bridge.
    pub manager: ManagerStatus,
}

/// CPU readings for the whole machine rather than a single session.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct CpuStatus {
    /// Processor model reported by the operating system.
    pub model: Option<String>,
    /// Number of physical processor cores.
    pub physical_cores: Option<u32>,
    /// Number of logical processors, including hardware threads.
    pub logical_cores: Option<u32>,
    /// Aggregate utilization from 0 to 100; absent until measurable.
    pub usage_percent: Option<f64>,
}

/// Physical memory readings, excluding swap.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemoryStatus {
    /// Total minus available physical memory, in bytes.
    pub used_bytes: Option<u64>,
    /// Total physical memory in bytes.
    pub total_bytes: Option<u64>,
}

/// One adapter. Memory is dedicated video memory, not shared system RAM.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct GpuStatus {
    /// Adapter label for display, not a unique identifier.
    pub name: String,
    /// Adapter utilization from 0 to 100.
    pub usage_percent: Option<f64>,
    /// Dedicated video memory in use, in bytes.
    pub used_bytes: Option<u64>,
    /// Dedicated video memory capacity in bytes.
    pub total_bytes: Option<u64>,
}

/// Counts include only live sessions in this namespace. An incomplete count
/// is reported as three absent values, not as a partial or stale total.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManagerStatus {
    /// Service instance name selected by the client.
    pub namespace: String,
    /// Manager software version, independent of the SSH protocol revision.
    pub version: String,
    /// Process ID of the running manager.
    pub pid: u32,
    /// Seconds since the manager started.
    pub uptime_seconds: u64,
    /// Live sessions, equal to the sum of attached and detached sessions.
    pub sessions: Option<u32>,
    /// Live sessions with an interactive client.
    pub attached: Option<u32>,
    /// Live sessions without an interactive client.
    pub detached: Option<u32>,
}

/// Send as the only operation on the channel, never as an ordinary `watch`.
pub fn request() -> serde_json::Value {
    serde_json::json!({"op":"status.watch"})
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Kind {
    Status,
}

#[derive(Serialize, Deserialize)]
struct Event<T> {
    event: Kind,
    #[serde(flatten)]
    sample: T,
    // Do not accept an error or ACK in the middle of a subscription.
    #[serde(default, skip_serializing)]
    error: Option<serde::de::IgnoredAny>,
    #[serde(default, skip_serializing)]
    ok: Option<serde::de::IgnoredAny>,
}

fn invalid() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "invalid host status event")
}

fn label(text: &str) -> bool {
    !text.trim().is_empty() && text.chars().count() <= 256 && !text.chars().any(|c| {
        c.is_control() || matches!(c, '\u{061c}' | '\u{200e}' | '\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{2069}' | '\u{feff}')
    })
}

fn bytes(used: Option<u64>, total: Option<u64>) -> bool {
    used.is_none_or(|n| n <= i64::MAX as u64)
        && total.is_none_or(|n| n <= i64::MAX as u64)
        && used.zip(total).is_none_or(|(a, b)| a <= b)
}

fn percent(value: Option<f64>) -> bool {
    value.is_none_or(|p| (0.0..=100.0).contains(&p))
}

impl HostStatus {
    fn validate(&self) -> io::Result<()> {
        let manager = &self.manager;
        let counts = match (manager.sessions, manager.attached, manager.detached) {
            (None, None, None) => true,
            (Some(n), Some(a), Some(d)) => n <= i32::MAX as u32 && a.checked_add(d) == Some(n),
            _ => false,
        };
        if !counts
            || manager.pid == 0
            || !valid_name(&manager.namespace)
            || !crate::hello::valid_version(&manager.version)
            || self.sampled_at_ms > i64::MAX as u64
            || manager.uptime_seconds > i64::MAX as u64
            || self.uptime_seconds.is_some_and(|n| n > i64::MAX as u64)
            || [&self.hostname, &self.os, &self.arch, &self.cpu.model]
                .into_iter()
                .flatten()
                .any(|s| !label(s))
            || [self.cpu.physical_cores, self.cpu.logical_cores]
                .into_iter()
                .flatten()
                .any(|n| n == 0 || n > i32::MAX as u32)
            || !percent(self.cpu.usage_percent)
            || !bytes(self.memory.used_bytes, self.memory.total_bytes)
            || self.gpus.len() > MAX_GPUS
            || self.gpus.iter().any(|gpu| {
                !label(&gpu.name)
                    || !percent(gpu.usage_percent)
                    || !bytes(gpu.used_bytes, gpu.total_bytes)
            })
        {
            return Err(invalid());
        }
        Ok(())
    }
}

/// Encode a self-contained event body; the transport supplies the frame length.
pub fn encode(sample: &HostStatus) -> io::Result<Vec<u8>> {
    sample.validate()?;
    let bytes = serde_json::to_vec(&Event {
        event: Kind::Status,
        sample,
        error: None,
        ok: None,
    })?;
    if bytes.len() > MAX_FRAME {
        return Err(invalid());
    }
    Ok(bytes)
}

/// Decode one complete body (no length prefix). Never display remote error text.
pub fn parse(bytes: &[u8]) -> io::Result<HostStatus> {
    if bytes.len() > MAX_FRAME {
        return Err(invalid());
    }
    let event: Event<HostStatus> = serde_json::from_slice(bytes).map_err(|_| invalid())?;
    if event.error.is_some() || event.ok.is_some() {
        return Err(invalid());
    }
    event.sample.validate()?;
    Ok(event.sample)
}

/// Read a single event from a subscription after the ACK. Drop the stream on error or EOF.
pub fn read_event(reader: &mut impl Read) -> io::Result<HostStatus> {
    parse(&read_frame(reader, MAX_FRAME)?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    fn event() -> Value {
        json!({"event":"status","sampled_at_ms":1783000000012u64,"hostname":"lab", "uptime_seconds":400,
            "cpu":{"usage_percent":0.0,"physical_cores":4,"logical_cores":8},
            "memory":{"used_bytes":4096,"total_bytes":16384},
            "gpus":[{"name":"G","usage_percent":null},{"name":"G","usage_percent":100.0,"used_bytes":0}],
            "manager":{"namespace":"ci","version":"0.2.0","pid":17,"uptime_seconds":30,"sessions":3,"attached":1,"detached":2}})
    }

    #[test]
    fn framed_samples_keep_unknowns_distinct_from_zero_and_preserve_duplicate_models() {
        let mut wire = Vec::new();
        crate::write_frame(&mut wire, event().to_string().as_bytes()).unwrap();
        let status = read_event(&mut wire.as_slice()).unwrap();
        assert_eq!(status.manager.detached, Some(2));
        assert_eq!(status.cpu.usage_percent, Some(0.0));
        assert_eq!(status.gpus[0].usage_percent, None);
        assert_eq!(status.gpus[1].usage_percent, Some(100.0));
        assert_eq!(status.gpus[1].used_bytes, Some(0));
        assert_eq!(parse(&encode(&status).unwrap()).unwrap(), status);
    }

    #[test]
    fn reject_forged_or_oversized_snapshots_before_publication() {
        for (path, value) in [
            ("/event", json!("initial")),
            ("/cpu/physical_cores", json!(0)),
            ("/cpu/usage_percent", json!(101)),
            ("/gpus/0/usage_percent", json!(-0.1)),
            ("/gpus/0/name", json!("GPU\u{202e}X")),
            ("/memory/used_bytes", json!(20000)),
            ("/manager/sessions", json!(2)),
            ("/manager/detached", Value::Null),
            ("/manager/pid", json!(0)),
            ("/manager/namespace", json!("bad name")),
            ("/sampled_at_ms", json!(u64::MAX)),
            (
                "/gpus",
                Value::Array(vec![json!({"name":"G"}); MAX_GPUS + 1]),
            ),
        ] {
            let mut v = event();
            *v.pointer_mut(path).unwrap() = value;
            assert!(parse(v.to_string().as_bytes()).is_err(), "{path}");
        }
        let mut v = event();
        v["error"] = json!("sensitive remote error");
        assert_eq!(
            parse(v.to_string().as_bytes()).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
        assert_eq!(
            read_event(&mut ((MAX_FRAME + 1) as u32).to_le_bytes().as_slice())
                .unwrap_err()
                .kind(),
            io::ErrorKind::InvalidData
        );
        assert!(parse(br#"{"ok":true}"#).is_err());
        assert!(parse(&[]).is_err());
    }
}
