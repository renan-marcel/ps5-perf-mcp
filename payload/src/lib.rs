//! `ps5-perfd` — Native `#![no_std]` Rust PS5 Performance & Memory Telemetry MCP Server.
//! Built on `renan-marcel/ps5-mcp-core` + `renan-marcel/PS5_PayloadSDK`.
#![cfg_attr(not(test), no_std)]

use core::ffi::{c_char, c_int};
use core::fmt::Write;

use ps5_mcp_core::buf::{write_json_escaped, StackBuf};
use ps5_mcp_core::http::HttpWriter;
use ps5_mcp_core::json::{json_get_i64, json_get_str, unescape_json_str};
use ps5_mcp_core::mcp::{send_tool_text, McpServerInfo, McpToolHandler};
use ps5_mcp_runtime::{now_ms, run_daemon, DaemonConfig, Ps5McpApp};
use ps5_perf_core::{
    compute_baseline_diff, PerfRing, PerfSnapshot, DEFAULT_PORT, MCP_INSTRUCTIONS, MCP_TOOLS_JSON,
    VERSION,
};

const WEB_UI_HTML: &str = include_str!("web_ui.html");

/// Two-pass streaming JSON-escaped `TextContent` response supporting large JSON
/// payloads (32 processes or 64 ring samples) with zero heap allocation.
fn send_streaming_tool_text<W: HttpWriter>(
    writer: &mut W,
    id_raw: &str,
    raw_text: &str,
    is_error: bool,
) {
    let mut prefix = StackBuf::<160>::new();
    let _ = write!(
        prefix,
        "{{\"jsonrpc\":\"2.0\",\"id\":{},\"result\":{{\"content\":[{{\"type\":\"text\",\"text\":\"",
        id_raw
    );
    let suffix: &[u8] = if is_error {
        b"\"}],\"isError\":true}}"
    } else {
        b"\"}],\"isError\":false}}"
    };

    let mut escaped_len = 0usize;
    for b in raw_text.bytes() {
        escaped_len += match b {
            b'"' | b'\\' | b'\n' | b'\r' | b'\t' => 2,
            0x00..=0x1F => 6,
            _ => 1,
        };
    }

    let total_len = prefix.len() + escaped_len + suffix.len();
    let mut hdr = StackBuf::<512>::new();
    let _ = write!(
        hdr,
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nAccess-Control-Allow-Origin: *\r\nAccess-Control-Allow-Headers: X-PIN, Authorization, Content-Type, Accept, Mcp-Session-Id, MCP-Protocol-Version\r\nAccess-Control-Expose-Headers: Mcp-Session-Id\r\nAccess-Control-Allow-Methods: GET, POST, DELETE, OPTIONS\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n",
        total_len
    );
    if !writer.write_all(hdr.as_bytes()) || !writer.write_all(prefix.as_bytes()) {
        return;
    }

    let mut chunk = [0u8; 512];
    let mut pos = 0usize;
    for b in raw_text.bytes() {
        if pos + 8 > chunk.len() {
            if !writer.write_all(&chunk[..pos]) {
                return;
            }
            pos = 0;
        }
        match b {
            b'"' => {
                chunk[pos] = b'\\';
                chunk[pos + 1] = b'"';
                pos += 2;
            }
            b'\\' => {
                chunk[pos] = b'\\';
                chunk[pos + 1] = b'\\';
                pos += 2;
            }
            b'\n' => {
                chunk[pos] = b'\\';
                chunk[pos + 1] = b'n';
                pos += 2;
            }
            b'\r' => {
                chunk[pos] = b'\\';
                chunk[pos + 1] = b'r';
                pos += 2;
            }
            b'\t' => {
                chunk[pos] = b'\\';
                chunk[pos + 1] = b't';
                pos += 2;
            }
            0x00..=0x1F => {
                let mut tmp = StackBuf::<8>::new();
                let _ = write!(tmp, "\\u{:04x}", b);
                let tb = tmp.as_bytes();
                chunk[pos..pos + tb.len()].copy_from_slice(tb);
                pos += tb.len();
            }
            _ => {
                chunk[pos] = b;
                pos += 1;
            }
        }
    }
    if pos > 0 && !writer.write_all(&chunk[..pos]) {
        return;
    }
    let _ = writer.write_all(suffix);
}

#[repr(C)]
#[derive(Clone, Copy)]
struct Ps5PerfProc {
    pid: i32,
    rss_bytes: u64,
    vsz_bytes: u64,
    name: [u8; 24],
}

impl Default for Ps5PerfProc {
    fn default() -> Self {
        Self {
            pid: 0,
            rss_bytes: 0,
            vsz_bytes: 0,
            name: [0; 24],
        }
    }
}

extern "C" {
    fn ps5_perf_cpu_temp() -> i32;
    fn ps5_perf_soc_temp() -> i32;
    fn ps5_perf_cpu_count() -> u32;
    fn ps5_perf_uptime_sec() -> u64;
    fn ps5_perf_top_procs(
        search: *const c_char,
        out: *mut Ps5PerfProc,
        max_out: u32,
        total_procs_out: *mut u32,
    ) -> u32;
}

struct PerfApp {
    fw_buf: StackBuf<64>,
    ring: PerfRing,
    last_sample_ms: u64,
    has_baseline: bool,
    baseline_label: StackBuf<48>,
    baseline: PerfSnapshot,
}

impl PerfApp {
    const fn new() -> Self {
        Self {
            fw_buf: StackBuf::new(),
            ring: PerfRing::new(),
            last_sample_ms: 0,
            has_baseline: false,
            baseline_label: StackBuf::new(),
            baseline: PerfSnapshot {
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
            },
        }
    }

    fn collect_snapshot(&mut self) -> PerfSnapshot {
        let mut mem = ps5_sys::MemoryInfo::default();
        let _ = unsafe { ps5_sys::ps5_memory_info_query(&mut mem) };

        let mut total_procs = 0u32;
        let _ = unsafe {
            ps5_perf_top_procs(core::ptr::null(), core::ptr::null_mut(), 0, &mut total_procs)
        };

        let snap = PerfSnapshot {
            timestamp_ms: now_ms(),
            uptime_sec: unsafe { ps5_perf_uptime_sec() },
            direct_total: mem.direct_total,
            direct_free: mem.direct_free,
            direct_largest: mem.direct_largest,
            direct_ranges: mem.direct_ranges,
            flexible_configured: mem.flexible_configured,
            flexible_available: mem.flexible_available,
            cpu_temp_c: unsafe { ps5_perf_cpu_temp() },
            soc_temp_c: unsafe { ps5_perf_soc_temp() },
            cpu_count: unsafe { ps5_perf_cpu_count() },
            process_count: total_procs,
        };
        self.ring.push(snap);
        self.last_sample_ms = snap.timestamp_ms;
        snap
    }
}

impl McpToolHandler for PerfApp {
    fn server_info(&self) -> McpServerInfo {
        McpServerInfo {
            name: "ps5-perfd",
            version: VERSION,
            instructions: MCP_INSTRUCTIONS,
            tools_json: MCP_TOOLS_JSON,
        }
    }

    fn call_tool<W: HttpWriter>(
        &mut self,
        name: &str,
        arguments_json: &str,
        id_raw: &str,
        writer: &mut W,
    ) {
        match name {
            "ps5_perf_snapshot" => {
                let snap = self.collect_snapshot();
                let mut out = StackBuf::<512>::new();
                snap.write_json(self.fw_buf.as_str(), &mut out);
                send_tool_text(writer, id_raw, out.as_str(), false);
            }
            "ps5_perf_processes" => {
                let limit = json_get_i64(arguments_json, "limit").unwrap_or(12).clamp(1, 32) as u32;
                let search = json_get_str(arguments_json, "search").unwrap_or("");
                let mut dec = [0u8; 64];
                let unesc = unescape_json_str(search, &mut dec);
                let mut csearch = [0u8; 64];
                let slen = unesc.len().min(63);
                csearch[..slen].copy_from_slice(&unesc.as_bytes()[..slen]);
                csearch[slen] = 0;

                let mut procs = [Ps5PerfProc::default(); 32];
                let mut total = 0u32;
                let count = unsafe {
                    ps5_perf_top_procs(
                        csearch.as_ptr().cast(),
                        procs.as_mut_ptr(),
                        limit,
                        &mut total,
                    )
                } as usize;

                let mut out = StackBuf::<4096>::new();
                let _ = write!(out, "{{\"ok\":true,\"total_processes\":{},\"returned\":{},\"processes\":[", total, count);
                for (i, p) in procs.iter().take(count).enumerate() {
                    let nlen = p.name.iter().position(|&b| b == 0).unwrap_or(p.name.len());
                    let pname = core::str::from_utf8(&p.name[..nlen]).unwrap_or("");
                    if i > 0 {
                        let _ = out.write_str(",");
                    }
                    let _ = write!(out, "{{\"pid\":{},\"name\":\"", p.pid);
                    write_json_escaped(&mut out, pname);
                    let _ = write!(
                        out,
                        "\",\"rss_bytes\":{},\"vsz_bytes\":{}}}",
                        p.rss_bytes, p.vsz_bytes
                    );
                }
                let _ = out.write_str("]}");
                send_streaming_tool_text(writer, id_raw, out.as_str(), false);
            }
            "ps5_perf_baseline_set" => {
                let raw_label = json_get_str(arguments_json, "label").unwrap_or("baseline");
                let mut dec = [0u8; 48];
                let unesc = unescape_json_str(raw_label, &mut dec);
                self.baseline_label.clear();
                let _ = self.baseline_label.write_str(unesc);
                let snap = self.collect_snapshot();
                self.baseline = snap;
                self.has_baseline = true;

                let mut out = StackBuf::<384>::new();
                let _ = out.write_str("{\"ok\":true,\"label\":\"");
                write_json_escaped(&mut out, self.baseline_label.as_str());
                let _ = write!(
                    out,
                    "\",\"timestamp_ms\":{},\"direct_free\":{},\"flexible_available\":{},\"process_count\":{}}}",
                    snap.timestamp_ms, snap.direct_free, snap.flexible_available, snap.process_count
                );
                send_tool_text(writer, id_raw, out.as_str(), false);
            }
            "ps5_perf_baseline_diff" => {
                if !self.has_baseline {
                    send_tool_text(
                        writer,
                        id_raw,
                        "No baseline set. Call ps5_perf_baseline_set first.",
                        true,
                    );
                    return;
                }
                let thresh_mb = json_get_i64(arguments_json, "leak_threshold_mb")
                    .unwrap_or(16)
                    .clamp(1, 4096);
                let cur = self.collect_snapshot();
                let diff = compute_baseline_diff(&self.baseline, &cur, thresh_mb * 1024 * 1024);

                let mut out = StackBuf::<512>::new();
                let _ = out.write_str("{\"ok\":true,\"label\":\"");
                write_json_escaped(&mut out, self.baseline_label.as_str());
                let _ = write!(
                    out,
                    "\",\"elapsed_ms\":{},\"direct_free_delta\":{},\"flexible_avail_delta\":{},\"process_count_delta\":{},\"cpu_temp_delta\":{},\"leak_threshold_mb\":{},\"leak_warning\":{}}}",
                    diff.elapsed_ms,
                    diff.direct_free_delta,
                    diff.flexible_avail_delta,
                    diff.process_count_delta,
                    diff.cpu_temp_delta,
                    thresh_mb,
                    diff.leak_warning,
                );
                send_tool_text(writer, id_raw, out.as_str(), false);
            }
            "ps5_perf_history" => {
                let limit = json_get_i64(arguments_json, "limit").unwrap_or(16).clamp(1, 64) as usize;
                let (min_d, max_d, min_f, max_f) = self.ring.memory_bounds();
                let total = self.ring.len();
                let start = total.saturating_sub(limit);

                let mut out = StackBuf::<4608>::new();
                let _ = write!(
                    out,
                    "{{\"ok\":true,\"samples_stored\":{},\"direct_free_min\":{},\"direct_free_max\":{},\"flexible_avail_min\":{},\"flexible_avail_max\":{},\"recent\":[",
                    total, min_d, max_d, min_f, max_f
                );
                for (idx, i) in (start..total).enumerate() {
                    if let Some(s) = self.ring.get(i) {
                        if idx > 0 {
                            let _ = out.write_str(",");
                        }
                        let _ = write!(
                            out,
                            "{{\"t_ms\":{},\"df\":{},\"fa\":{},\"cpu_c\":{},\"procs\":{}}}",
                            s.timestamp_ms, s.direct_free, s.flexible_available, s.cpu_temp_c, s.process_count
                        );
                    }
                }
                let _ = out.write_str("]}");
                send_streaming_tool_text(writer, id_raw, out.as_str(), false);
            }
            _ => send_tool_text(writer, id_raw, "Unknown tool", true),
        }
    }
}

impl Ps5McpApp for PerfApp {
    fn status_json(&mut self, fw: &str, out: &mut StackBuf<512>) {
        self.fw_buf.clear();
        let _ = self.fw_buf.write_str(fw);
        let snap = self.collect_snapshot();
        snap.write_json(fw, out);
    }

    fn web_ui_html(&self) -> Option<&'static str> {
        Some(WEB_UI_HTML)
    }

    fn on_tick(&mut self, now: u64) {
        // Sample ring buffer automatically every 5 seconds.
        if now.saturating_sub(self.last_sample_ms) >= 5_000 {
            let _ = self.collect_snapshot();
        }
    }
}

const CONFIG: DaemonConfig = DaemonConfig {
    app_name: "ps5-perfd",
    version: VERSION,
    comm_prefix: c"ps5-perfd",
    data_dir: c"/data/ps5-perf-mcp",
    pin_path: c"/data/ps5-perf-mcp/pin.txt",
    quiet_path: c"/data/ps5-perf-mcp/quiet",
    default_port: DEFAULT_PORT,
};

#[cfg(not(test))]
#[no_mangle]
pub extern "C" fn main(argc: c_int, argv: *const *const c_char, _envp: *const *const c_char) -> c_int {
    let mut app = PerfApp::new();
    run_daemon(argc, argv, &CONFIG, &mut app)
}

#[cfg(not(test))]
#[panic_handler]
fn panic(_: &core::panic::PanicInfo<'_>) -> ! {
    extern "C" {
        fn abort() -> !;
    }
    unsafe { abort() }
}
