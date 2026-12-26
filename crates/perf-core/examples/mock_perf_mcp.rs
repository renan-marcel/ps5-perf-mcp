//! Host-side mock PS5 perf MCP server powered by `ps5-mcp-core` + `ps5-perf-core`
//! for validating compatibility with the official MCP Python SDK `streamable_http_client`.

use std::env;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::time::Instant;

use ps5_mcp_core::auth::{AuthGuard, AuthOutcome};
use ps5_mcp_core::buf::StackBuf;
use ps5_mcp_core::http::{
    parse_content_length_header, parse_http_request_line, parse_pin_header, send_auth_failure,
    send_cors_preflight, send_http_response, send_pin_required, HttpMethod, HttpWriter,
};
use ps5_mcp_core::json::{json_get_i64, json_get_str};
use ps5_mcp_core::mcp::{handle_mcp_http, send_tool_text, McpServerInfo, McpToolHandler};
use ps5_perf_core::{
    compute_baseline_diff, PerfRing, PerfSnapshot, MCP_INSTRUCTIONS, MCP_TOOLS_JSON, VERSION,
};

struct MockPerfHandler {
    ring: PerfRing,
    baseline: Option<(String, PerfSnapshot)>,
    tick: u64,
}

impl MockPerfHandler {
    fn sample(&mut self) -> PerfSnapshot {
        self.tick += 1;
        let s = PerfSnapshot {
            timestamp_ms: self.tick * 1000,
            uptime_sec: 3600 + self.tick,
            direct_total: 12_000_000_000,
            direct_free: 4_000_000_000 - self.tick * 20_000_000,
            direct_largest: 2_000_000_000,
            direct_ranges: 4,
            flexible_configured: 1_000_000_000,
            flexible_available: 600_000_000,
            cpu_temp_c: 54,
            soc_temp_c: if (self.tick & 1) == 1 { -1 } else { 58 },
            cpu_count: 16,
            process_count: 88,
        };
        self.ring.push(s);
        s
    }
}

impl McpToolHandler for MockPerfHandler {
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
                let s = self.sample();
                let mut buf = StackBuf::<512>::new();
                s.write_json("FW13.60", &mut buf).unwrap();
                send_tool_text(writer, id_raw, buf.as_str(), false);
            }
            "ps5_perf_processes" => {
                let search = json_get_str(arguments_json, "search").unwrap_or("");
                let resp = format!(
                    r#"{{"ok":true,"search":"{search}","processes":[{{"pid":96,"name":"eboot.bin","rss_bytes":134217728}}]}}"#
                );
                send_tool_text(writer, id_raw, &resp, false);
            }
            "ps5_perf_baseline_set" => {
                let label = json_get_str(arguments_json, "label").unwrap_or("baseline").to_string();
                let s = self.sample();
                self.baseline = Some((label.clone(), s));
                let resp = format!(r#"{{"ok":true,"label":"{label}","direct_free":{}}}"#, s.direct_free);
                send_tool_text(writer, id_raw, &resp, false);
            }
            "ps5_perf_baseline_diff" => {
                let Some((ref label, base)) = self.baseline.clone() else {
                    send_tool_text(writer, id_raw, "No baseline set; call ps5_perf_baseline_set first.", true);
                    return;
                };
                let thresh_mb = json_get_i64(arguments_json, "leak_threshold_mb").unwrap_or(16).clamp(1, 4096);
                let cur = self.sample();
                let diff = compute_baseline_diff(&base, &cur, thresh_mb * 1024 * 1024);
                let resp = format!(
                    r#"{{"ok":true,"label":"{label}","elapsed_ms":{},"direct_free_delta":{},"flexible_avail_delta":{},"leak_warning":{}}}"#,
                    diff.elapsed_ms, diff.direct_free_delta, diff.flexible_avail_delta, diff.leak_warning
                );
                send_tool_text(writer, id_raw, &resp, false);
            }
            "ps5_perf_history" => {
                let (min_d, max_d, min_f, max_f) = self.ring.memory_bounds();
                let resp = format!(
                    r#"{{"ok":true,"samples_stored":{},"direct_free_min":{},"direct_free_max":{},"flexible_avail_min":{},"flexible_avail_max":{}}}"#,
                    self.ring.len(),
                    min_d,
                    max_d,
                    min_f,
                    max_f
                );
                send_tool_text(writer, id_raw, &resp, false);
            }
            _ => send_tool_text(writer, id_raw, "Unknown tool", true),
        }
    }
}

fn main() {
    let pin_str = env::args().nth(1).unwrap_or_else(|| "123456".to_string());
    let mut pin = [0u8; 6];
    pin.copy_from_slice(&pin_str.as_bytes()[..6]);
    let mut auth = AuthGuard::new(pin);
    let mut handler = MockPerfHandler {
        ring: PerfRing::new(),
        baseline: None,
        tick: 0,
    };
    let start = Instant::now();

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    println!("READY {port}");
    let _ = std::io::stdout().flush();

    for stream in listener.incoming().flatten() {
        let mut writer = stream.try_clone().unwrap();
        let mut reader = BufReader::new(stream);
        let mut first = String::new();
        if reader.read_line(&mut first).unwrap_or(0) == 0 {
            continue;
        }
        let Some(req) = parse_http_request_line(&first) else {
            continue;
        };
        let mut pin_hdr = String::new();
        let mut content_len = 0usize;
        loop {
            let mut h = String::new();
            let n = reader.read_line(&mut h).unwrap_or(0);
            if n == 0 || h == "\r\n" || h == "\n" {
                break;
            }
            if let Some(p) = parse_pin_header(&h) {
                pin_hdr = p.to_string();
            } else if let Some(cl) = parse_content_length_header(&h) {
                content_len = cl;
            }
        }
        let mut body_bytes = vec![0u8; content_len];
        if content_len > 0 && reader.read_exact(&mut body_bytes).is_err() {
            continue;
        }
        let body = String::from_utf8_lossy(&body_bytes).to_string();

        if req.method == HttpMethod::Options {
            send_cors_preflight(&mut writer);
        } else if req.path == "/mcp" || req.path == "/mcp/" {
            if req.method == HttpMethod::Get || req.method == HttpMethod::Delete {
                handle_mcp_http(req.method, "", &mut handler, &mut writer);
                continue;
            }
            if pin_hdr.is_empty() {
                send_pin_required(&mut writer);
                continue;
            }
            match auth.verify(pin_hdr.as_bytes(), start.elapsed().as_millis() as u64) {
                AuthOutcome::Accepted => handle_mcp_http(req.method, &body, &mut handler, &mut writer),
                other => send_auth_failure(&mut writer, other),
            }
        } else {
            send_http_response(&mut writer, "404 Not Found", "application/json", b"{\"ok\":false}", true);
        }
    }
}
