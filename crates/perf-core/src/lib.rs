//! `#![no_std]` telemetry data model, 64-entry ring buffer, baseline memory-leak
//! diff calculator, and MCP tool schema catalog for `ps5-perf-mcp`.
#![cfg_attr(not(feature = "std"), no_std)]

use core::fmt::{self, Write};
use ps5_mcp_core::buf::write_json_escaped;

pub const VERSION: &str = env!("CARGO_PKG_VERSION");
pub const DEFAULT_PORT: u16 = 9099;
pub const HISTORY_CAP: usize = 64;

pub const MCP_INSTRUCTIONS: &str = "Collect live performance and memory telemetry directly from a jailbroken PlayStation 5 via ps5-perfd (Rust no_std on ps5-mcp-core + PS5_PayloadSDK). Use ps5_perf_baseline_set before entering a scene or test, then ps5_perf_baseline_diff afterwards to detect direct/flexible RAM regressions or leaks. Unavailable temperature sensors are reported as JSON null. Five wrong PIN tries lock /mcp for 30 seconds.";

pub const MCP_TOOLS_JSON: &str = r#"[
{"name":"ps5_perf_snapshot","description":"Capture a live PS5 telemetry snapshot: firmware, direct/flexible RAM (bytes), CPU/SoC temperatures in C (null when sensor is unavailable), uptime, process count, and CPU cores.","annotations":{"readOnlyHint":true,"destructiveHint":false,"idempotentHint":true,"openWorldHint":false},"inputSchema":{"type":"object","properties":{}}},
{"name":"ps5_perf_processes","description":"List top PS5 processes sorted by resident memory (RSS) with optional name filter and limit (1..32).","annotations":{"readOnlyHint":true,"destructiveHint":false,"idempotentHint":true,"openWorldHint":false},"inputSchema":{"type":"object","properties":{"limit":{"type":"integer","default":12,"minimum":1,"maximum":32},"search":{"type":"string","default":"","description":"Optional case-insensitive process name filter."}}}},
{"name":"ps5_perf_baseline_set","description":"Record the current memory and temperature snapshot as the active baseline for leak/regression comparisons.","annotations":{"readOnlyHint":false,"destructiveHint":false,"idempotentHint":true,"openWorldHint":false},"inputSchema":{"type":"object","properties":{"label":{"type":"string","default":"baseline","description":"Short label for this baseline (e.g. menu, level1)."}}}},
{"name":"ps5_perf_baseline_diff","description":"Compare a fresh live telemetry snapshot against the saved baseline, reporting exact byte deltas and potential leak warnings.","annotations":{"readOnlyHint":true,"destructiveHint":false,"idempotentHint":true,"openWorldHint":false},"inputSchema":{"type":"object","properties":{"leak_threshold_mb":{"type":"integer","default":16,"minimum":1,"maximum":4096,"description":"Flag leak_warning=true if free direct or flexible memory dropped by at least this many MiB."}}}},
{"name":"ps5_perf_history","description":"Return aggregated statistics (min/max/latest) and recent timestamps from the in-memory telemetry ring buffer (up to 64 samples).","annotations":{"readOnlyHint":true,"destructiveHint":false,"idempotentHint":true,"openWorldHint":false},"inputSchema":{"type":"object","properties":{"limit":{"type":"integer","default":16,"minimum":1,"maximum":64}}}}
]"#;

/// Write a temperature sensor reading as a JSON integer when `temp_c >= 0` or `null` when unavailable.
pub fn write_nullable_temp_c<W: Write + ?Sized>(out: &mut W, temp_c: i32) -> fmt::Result {
    if temp_c >= 0 {
        write!(out, "{}", temp_c)
    } else {
        out.write_str("null")
    }
}

/// Single point-in-time hardware telemetry sample.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PerfSnapshot {
    pub timestamp_ms: u64,
    pub uptime_sec: u64,
    pub direct_total: i64,
    pub direct_free: u64,
    pub direct_largest: u64,
    pub direct_ranges: u32,
    pub flexible_configured: u64,
    pub flexible_available: u64,
    pub cpu_temp_c: i32,
    pub soc_temp_c: i32,
    pub cpu_count: u32,
    pub process_count: u32,
}

impl PerfSnapshot {
    pub fn write_json<W: Write + ?Sized>(&self, fw: &str, out: &mut W) -> fmt::Result {
        out.write_str("{\"ok\":true,\"version\":\"")?;
        write_json_escaped(out, VERSION)?;
        out.write_str("\",\"firmware\":\"")?;
        write_json_escaped(out, fw)?;
        write!(
            out,
            "\",\"timestamp_ms\":{},\"uptime_sec\":{},\"cpu_count\":{},\"process_count\":{},\"cpu_temp_c\":",
            self.timestamp_ms, self.uptime_sec, self.cpu_count, self.process_count
        )?;
        write_nullable_temp_c(out, self.cpu_temp_c)?;
        out.write_str(",\"soc_temp_c\":")?;
        write_nullable_temp_c(out, self.soc_temp_c)?;
        write!(
            out,
            ",\"direct\":{{\"total_bytes\":{},\"free_bytes\":{},\"largest_bytes\":{},\"free_ranges\":{}}},\"flexible\":{{\"configured_bytes\":{},\"available_bytes\":{}}}}}",
            self.direct_total,
            self.direct_free,
            self.direct_largest,
            self.direct_ranges,
            self.flexible_configured,
            self.flexible_available,
        )
    }
}

/// Comparison between a saved baseline and a fresh snapshot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BaselineDiff {
    pub elapsed_ms: u64,
    /// Negative means free direct memory decreased (more memory consumed).
    pub direct_free_delta: i64,
    /// Negative means available flexible memory decreased.
    pub flexible_avail_delta: i64,
    pub process_count_delta: i64,
    pub cpu_temp_delta: i32,
    pub leak_warning: bool,
}

pub fn compute_baseline_diff(
    baseline: &PerfSnapshot,
    current: &PerfSnapshot,
    leak_threshold_bytes: i64,
) -> BaselineDiff {
    let direct_free_delta = (current.direct_free as i128 - baseline.direct_free as i128)
        .clamp(i64::MIN as i128, i64::MAX as i128) as i64;
    let flexible_avail_delta = (current.flexible_available as i128 - baseline.flexible_available as i128)
        .clamp(i64::MIN as i128, i64::MAX as i128) as i64;
    let process_count_delta = current.process_count as i64 - baseline.process_count as i64;
    let cpu_temp_delta = if baseline.cpu_temp_c >= 0 && current.cpu_temp_c >= 0 {
        current.cpu_temp_c - baseline.cpu_temp_c
    } else {
        0
    };
    let leak_warning = direct_free_delta <= -leak_threshold_bytes
        || flexible_avail_delta <= -leak_threshold_bytes;

    BaselineDiff {
        elapsed_ms: current.timestamp_ms.saturating_sub(baseline.timestamp_ms),
        direct_free_delta,
        flexible_avail_delta,
        process_count_delta,
        cpu_temp_delta,
        leak_warning,
    }
}

/// Fixed-capacity ring buffer storing the latest [`HISTORY_CAP`] snapshots.
pub struct PerfRing {
    items: [PerfSnapshot; HISTORY_CAP],
    head: usize,
    len: usize,
}

impl Default for PerfRing {
    fn default() -> Self {
        Self::new()
    }
}

impl PerfRing {
    pub const fn new() -> Self {
        Self {
            items: [PerfSnapshot {
                timestamp_ms: 0,
                uptime_sec: 0,
                direct_total: 0,
                direct_free: 0,
                direct_largest: 0,
                direct_ranges: 0,
                flexible_configured: 0,
                flexible_available: 0,
                cpu_temp_c: -1,
                soc_temp_c: -1,
                cpu_count: 0,
                process_count: 0,
            }; HISTORY_CAP],
            head: 0,
            len: 0,
        }
    }

    pub fn push(&mut self, snap: PerfSnapshot) {
        self.items[self.head] = snap;
        self.head = (self.head + 1) % HISTORY_CAP;
        if self.len < HISTORY_CAP {
            self.len += 1;
        }
    }

    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Get the `i`-th sample from oldest (`0`) to newest (`len - 1`).
    pub fn get(&self, i: usize) -> Option<&PerfSnapshot> {
        if i >= self.len {
            return None;
        }
        let start = if self.len == HISTORY_CAP { self.head } else { 0 };
        Some(&self.items[(start + i) % HISTORY_CAP])
    }

    /// Return `(min_direct_free, max_direct_free, min_flex_avail, max_flex_avail)`.
    pub fn memory_bounds(&self) -> (u64, u64, u64, u64) {
        if self.len == 0 {
            return (0, 0, 0, 0);
        }
        let mut min_d = u64::MAX;
        let mut max_d = 0u64;
        let mut min_f = u64::MAX;
        let mut max_f = 0u64;
        for i in 0..self.len {
            if let Some(s) = self.get(i) {
                min_d = min_d.min(s.direct_free);
                max_d = max_d.max(s.direct_free);
                min_f = min_f.min(s.flexible_available);
                max_f = max_f.max(s.flexible_available);
            }
        }
        (min_d, max_d, min_f, max_f)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ps5_mcp_core::buf::StackBuf;
    use ps5_mcp_core::json::JsonArrayIter;

    #[test]
    fn tools_catalog_has_five_valid_tools() {
        assert_eq!(JsonArrayIter::new(MCP_TOOLS_JSON).unwrap().count(), 5);
    }

    #[test]
    fn snapshot_serializes_unavailable_soc_temp_as_null_and_valid_temp_as_number() {
        let mut buf = StackBuf::<512>::new();
        let snap_unavail = PerfSnapshot {
            cpu_temp_c: 45,
            soc_temp_c: -1,
            cpu_count: 16,
            ..Default::default()
        };
        snap_unavail.write_json("FW13.60", &mut buf).unwrap();
        assert!(buf.as_str().contains(r#""firmware":"FW13.60""#));
        assert!(buf.as_str().contains(r#""cpu_temp_c":45,"soc_temp_c":null"#));

        buf.clear();
        let snap_both = PerfSnapshot {
            cpu_temp_c: 45,
            soc_temp_c: 52,
            ..Default::default()
        };
        snap_both.write_json("FW14.42", &mut buf).unwrap();
        assert!(buf.as_str().contains(r#""cpu_temp_c":45,"soc_temp_c":52"#));
    }

    #[test]
    fn baseline_diff_flags_memory_leak() {
        let base = PerfSnapshot {
            timestamp_ms: 1_000,
            direct_free: 2_000_000_000,
            flexible_available: 500_000_000,
            cpu_temp_c: 55,
            process_count: 80,
            ..Default::default()
        };
        let cur = PerfSnapshot {
            timestamp_ms: 11_000,
            direct_free: 1_960_000_000, // -40 MB
            flexible_available: 495_000_000,
            cpu_temp_c: 58,
            process_count: 81,
            ..Default::default()
        };
        let diff = compute_baseline_diff(&base, &cur, 16 * 1024 * 1024);
        assert_eq!(diff.elapsed_ms, 10_000);
        assert_eq!(diff.direct_free_delta, -40_000_000);
        assert_eq!(diff.cpu_temp_delta, 3);
        assert_eq!(diff.process_count_delta, 1);
        assert!(diff.leak_warning);
    }

    #[test]
    fn ring_buffer_wraps_cleanly() {
        let mut ring = PerfRing::new();
        for i in 0..80u64 {
            ring.push(PerfSnapshot {
                timestamp_ms: i * 1000,
                direct_free: 100 + i,
                flexible_available: 50 + i,
                ..Default::default()
            });
        }
        assert_eq!(ring.len(), HISTORY_CAP);
        assert_eq!(ring.get(0).unwrap().timestamp_ms, 16_000);
        assert_eq!(ring.get(HISTORY_CAP - 1).unwrap().timestamp_ms, 79_000);
        let (min_d, max_d, min_f, max_f) = ring.memory_bounds();
        assert_eq!((min_d, max_d, min_f, max_f), (116, 179, 66, 129));
    }
}
