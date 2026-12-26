"""E2E test validating ps5-perf-mcp against the official MCP Python SDK `streamable_http_client`."""

from __future__ import annotations

import json
import os
import shutil
import subprocess
from pathlib import Path

import httpx
import pytest
from mcp import ClientSession
from mcp.client.streamable_http import streamable_http_client

REPO_ROOT = Path(__file__).resolve().parents[1]


def _find_cargo() -> str:
    found = shutil.which("cargo")
    if found:
        return found
    return str(Path.home() / ".cargo" / "bin" / ("cargo.exe" if os.name == "nt" else "cargo"))


@pytest.mark.asyncio
async def test_ps5_perf_mcp_e2e() -> None:
    cargo = _find_cargo()
    build = subprocess.run(
        [cargo, "build", "--example", "mock_perf_mcp", "-p", "ps5-perf-core"],
        cwd=REPO_ROOT,
        capture_output=True,
        text=True,
        check=False,
    )
    assert build.returncode == 0, build.stderr

    bin_name = "mock_perf_mcp.exe" if os.name == "nt" else "mock_perf_mcp"
    exe = REPO_ROOT / "target" / "debug" / "examples" / bin_name
    proc = subprocess.Popen([str(exe), "445566"], cwd=REPO_ROOT, stdout=subprocess.PIPE, text=True)
    try:
        assert proc.stdout is not None
        ready = proc.stdout.readline().strip()
        port = int(ready.split()[1])
        url = f"http://127.0.0.1:{port}/mcp"

        async with httpx.AsyncClient(headers={"Authorization": "Bearer 445566"}) as hc:
            async with streamable_http_client(url, http_client=hc) as (r, w):
                async with ClientSession(r, w) as s:
                    init = await s.initialize()
                    assert init.server_info.name == "ps5-perfd"
                    tools = await s.list_tools()
                    assert len(tools.tools) == 5

                    snap = json.loads((await s.call_tool("ps5_perf_snapshot", {})).content[0].text)
                    assert snap["ok"] is True
                    assert snap["firmware"] == "FW13.60"
                    assert snap["cpu_temp_c"] == 54
                    assert snap["soc_temp_c"] is None
                    assert snap["direct"]["free_bytes"] > 0

                    snap2 = json.loads((await s.call_tool("ps5_perf_snapshot", {})).content[0].text)
                    assert snap2["soc_temp_c"] == 58

                    base = json.loads((await s.call_tool("ps5_perf_baseline_set", {"label": "menu"})).content[0].text)
                    assert base["label"] == "menu"

                    diff = json.loads((await s.call_tool("ps5_perf_baseline_diff", {"leak_threshold_mb": 16})).content[0].text)
                    assert diff["leak_warning"] is True
                    assert diff["direct_free_delta"] == -20_000_000

                    hist = json.loads((await s.call_tool("ps5_perf_history", {"limit": 10})).content[0].text)
                    assert hist["samples_stored"] >= 3
    finally:
        proc.terminate()
        try:
            proc.wait(timeout=3)
        except subprocess.TimeoutExpired:
            proc.kill()
