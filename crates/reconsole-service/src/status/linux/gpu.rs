//! Inventory the adapters once. Missing counters must not change their order.
#[path = "nvml.rs"]
mod nvml;

use reconsole_protocol::status::{GpuStatus, MAX_GPUS};
use std::fs::{self, File};
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};

pub(super) struct Gpus {
    counters: Vec<Counters>,
    nvml: Option<nvml::Nvml>,
}

impl Gpus {
    pub(super) fn discover(output: &mut Vec<GpuStatus>) -> Self {
        let mut cards = drm_cards();
        let nvml = nvml::Nvml::discover(&mut cards);
        if cards.iter().any(|card| matches!(card.name, Label::Pci(..))) {
            for path in [
                "/usr/share/hwdata/pci.ids",
                "/usr/share/misc/pci.ids",
                "/usr/share/pci.ids",
            ] {
                if let Ok(file) = File::open(path) {
                    resolve_names(&mut cards, BufReader::new(file));
                    break;
                }
            }
        }
        let mut counters = Vec::with_capacity(cards.len());
        output.clear();
        output.reserve(cards.len());
        for card in cards {
            counters.push(card.path.as_deref().map(Counters::new).unwrap_or_default());
            let name = match card.name {
                Label::Model(name) => name,
                Label::Pci(vendor, device) => format!("PCI {vendor:04x}:{device:04x}"),
            };
            output.push(GpuStatus {
                name,
                ..GpuStatus::default()
            });
        }
        Self { counters, nvml }
    }

    pub(super) fn sample(&self, output: &mut [GpuStatus]) {
        for (gpu, counters) in output.iter_mut().zip(&self.counters) {
            gpu.usage_percent = number(counters.busy.as_deref())
                .filter(|&percent| percent <= 100)
                .map(|percent| percent as f64);
            let total = number(counters.total.as_deref());
            gpu.total_bytes = total.filter(|&n| n > 0);
            gpu.used_bytes = number(counters.used.as_deref())
                .filter(|&used| total.is_none_or(|size| size > 0 && used <= size));
        }
        if let Some(nvml) = &self.nvml {
            nvml.sample(output);
        }
    }
}

#[derive(Default)]
struct Counters {
    busy: Option<PathBuf>,
    used: Option<PathBuf>,
    total: Option<PathBuf>,
}

impl Counters {
    fn new(device: &Path) -> Self {
        let counter = |file: &str| {
            let path = device.join(file);
            path.is_file().then_some(path)
        };
        Self {
            busy: counter("gpu_busy_percent"),
            // Only the VRAM heap, not GTT, shared RAM or the PCI BAR aperture.
            used: counter("mem_info_vram_used"),
            total: counter("mem_info_vram_total"),
        }
    }
}

fn number(path: Option<&Path>) -> Option<u64> {
    let mut buf = [0; 32];
    let n = File::open(path?).ok()?.read(&mut buf).ok()?;
    std::str::from_utf8(&buf[..n]).ok()?.trim().parse().ok()
}

struct Card {
    path: Option<PathBuf>,
    name: Label,
}

enum Label {
    Model(String),
    Pci(u16, u16),
}

fn drm_cards() -> Vec<Card> {
    let mut cards = Vec::new();
    let Ok(entries) = fs::read_dir("/sys/class/drm") else {
        return cards;
    };
    for entry in entries.flatten() {
        let filename = entry.file_name();
        let Some(index) = filename.to_str().and_then(|s| s.strip_prefix("card")) else {
            continue;
        };
        if index.is_empty() || !index.bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        let Ok(path) = entry.path().join("device").canonicalize() else {
            continue;
        };
        let Some(name) = drm_label(&path) else {
            continue;
        };
        cards.push(Card {
            path: Some(path),
            name,
        });
        if cards.len() == MAX_GPUS {
            break;
        }
    }
    // Canonical paths include the PCI bus address, unlike card numbers or names.
    cards.sort_unstable_by(|a, b| a.path.cmp(&b.path));
    cards.dedup_by(|a, b| a.path == b.path);
    cards
}

fn drm_label(path: &Path) -> Option<Label> {
    if let Ok(name) = fs::read_to_string(path.join("product_name"))
        && !name.trim().is_empty()
    {
        return Some(Label::Model(name.trim().to_owned()));
    }
    if let Some(vendor) = hex_id(&path.join("vendor"))
        && let Some(device) = hex_id(&path.join("device"))
    {
        return Some(Label::Pci(vendor, device));
    }
    let driver = fs::read_link(path.join("driver")).ok()?;
    Some(Label::Model(driver.file_name()?.to_str()?.to_owned()))
}

fn hex_id(path: &Path) -> Option<u16> {
    let id = fs::read_to_string(path).ok()?;
    u16::from_str_radix(id.trim().strip_prefix("0x")?, 16).ok()
}

// Stream pci.ids once for all cards. A single tab denotes a device; a second
// tab would be a subsystem ID, which is a different namespace.
fn resolve_names(cards: &mut [Card], mut input: impl BufRead) {
    let mut vendor = None;
    let mut vendor_name = String::new();
    let mut line = String::new();
    loop {
        line.clear();
        if !matches!(input.read_line(&mut line), Ok(1..)) {
            break;
        }
        if line.starts_with('#') || line.trim().is_empty() {
            continue;
        }
        if let Some(device) = line.strip_prefix('\t') {
            let Some(vendor) = vendor else { continue };
            let Some((id, name)) = pci_entry(device) else {
                continue;
            };
            for card in cards.iter_mut() {
                if matches!(card.name, Label::Pci(v, d) if (v, d) == (vendor, id)) {
                    card.name = Label::Model(format!("{vendor_name} {name}"));
                }
            }
            if !cards.iter().any(|c| matches!(c.name, Label::Pci(..))) {
                break;
            }
        } else {
            vendor = None;
            if let Some((id, name)) = pci_entry(&line)
                && cards
                    .iter()
                    .any(|c| matches!(c.name, Label::Pci(v, _) if v == id))
            {
                vendor = Some(id);
                vendor_name.clear();
                vendor_name.push_str(name);
            }
        }
    }
}

fn pci_entry(line: &str) -> Option<(u16, &str)> {
    let (id, name) = line.split_once(' ')?;
    let name = name.trim();
    if id.len() != 4 || name.is_empty() {
        return None;
    }
    Some((u16::from_str_radix(id, 16).ok()?, name))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pci_ids_separates_vendors_and_subsystems_but_keeps_identical_adapters() {
        let card = || Card {
            path: None,
            name: Label::Pci(0x1002, 0x1234),
        };
        let mut cards = [card(), card()];
        let ids = "1000  Other\n\t1234  Wrong\n1002  Vendor\n\t1000  First\n\t\t1234 0000  Board\n\t1234  GPU\n";
        resolve_names(&mut cards, ids.as_bytes());
        for card in cards {
            assert!(matches!(card.name, Label::Model(s) if s == "Vendor GPU"));
        }
    }

    #[test]
    fn unavailable_counters_clear_old_readings_without_removing_adapters() {
        let gpus = Gpus {
            counters: vec![Counters::default(), Counters::default()],
            nvml: None,
        };
        let mut output = vec![
            GpuStatus {
                name: "GPU".to_owned(),
                usage_percent: Some(75.0),
                total_bytes: Some(100),
                used_bytes: Some(60),
            };
            2
        ];
        gpus.sample(&mut output);
        for gpu in &output {
            assert_eq!(gpu.name, "GPU");
            assert_eq!(gpu.usage_percent, None);
            assert_eq!(gpu.total_bytes, None);
            assert_eq!(gpu.used_bytes, None);
        }
    }
}
