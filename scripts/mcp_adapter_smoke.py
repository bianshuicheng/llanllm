"""MCP 适配器冒烟：mock 主控本地 HTTP 接口 + 真实 llan-mcp.exe stdio 协议。

验证：initialize、tools/list、tools/call 只读状态、主控不在线时的可操作提示。
用法：python -I scripts/mcp_adapter_smoke.py <llan-mcp.exe>
"""

import json
import os
import subprocess
import sys
import tempfile
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

TOKEN = "smoke-token-123456"
PORT = 0


class Handler(BaseHTTPRequestHandler):
    def do_GET(self):  # noqa: N802
        if self.headers.get("X-LLan-Token") != TOKEN:
            self.send_response(401)
            self.end_headers()
            self.wfile.write(b'{"error":"unauthorized"}')
            return
        path = self.path.split("?")[0]
        now = int(time.time())
        if path == "/status":
            body = {
                "sampled_at": now,
                "source": "smoke mock",
                "version": "0.0.0-smoke",
                "running": True,
                "model_name": "smoke-model.gguf",
                "chat_ready": True,
                "port": 8080,
                "compute_mode_label": "GPU",
                "backend_evidence": {
                    "requested": "CUDA0",
                    "initialized": "CUDA",
                    "assignment": "CUDA0",
                },
                "nodes_online": 1,
                "nodes_paired": 2,
                "nodes_enabled": 1,
            }
        elif path == "/nodes":
            body = {
                "sampled_at": now,
                "source": "smoke mock",
                "nodes": [
                    {
                        "hostname": "node-a",
                        "online": True,
                        "enabled": True,
                        "gpu": "RTX 5070",
                        "vram_total_mb": 8192,
                        "vram_free_mb": 7000,
                        "compute_backend": "CUDA: RTX 5070",
                        "version": "0.2.0",
                    }
                ],
            }
        elif path == "/errors":
            body = {"sampled_at": now, "source": "smoke mock", "failure": None}
        elif path == "/models":
            body = {
                "sampled_at": now,
                "source": "smoke mock",
                "models": [
                    {"name": "smoke-model.gguf", "quant": "Q4_K_M", "size": 1048576, "ready": True}
                ],
            }
        else:
            self.send_response(404)
            self.end_headers()
            return
        data = json.dumps(body).encode()
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)

    def log_message(self, *args):  # noqa: D401
        return


def main() -> int:
    try:
        sys.stdout.reconfigure(encoding="utf-8", errors="replace")
        sys.stderr.reconfigure(encoding="utf-8", errors="replace")
    except Exception:
        pass
    if len(sys.argv) < 2:
        print("usage: mcp_adapter_smoke.py <adapter.exe> [args...]", file=sys.stderr)
        return 2
    exe = Path(sys.argv[1]).resolve()
    extra_args = sys.argv[2:]
    if not exe.exists():
        print(f"missing adapter: {exe}", file=sys.stderr)
        return 2

    server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
    port = server.server_address[1]
    threading.Thread(target=server.serve_forever, daemon=True).start()

    temp = Path(tempfile.mkdtemp(prefix="llan-mcp-smoke-"))
    appdata = temp / "LocalAppData"
    cfg_dir = appdata / "com.llanllm.master" / "data"
    cfg_dir.mkdir(parents=True)
    (cfg_dir / "mcp-bridge.json").write_text(
        json.dumps(
            {
                "port": port,
                "token": TOKEN,
                "pid": os.getpid(),
                "version": "smoke",
                "started_at": int(time.time()),
            }
        ),
        encoding="utf-8",
    )
    env = dict(os.environ)
    env["LOCALAPPDATA"] = str(appdata)
    env["LLAN_MCP_CONFIG"] = str(cfg_dir / "mcp-bridge.json")

    child = subprocess.Popen(
        [str(exe), *extra_args],
        stdin=subprocess.PIPE,
        stdout=subprocess.PIPE,
        stderr=subprocess.DEVNULL,
        env=env,
        text=True,
        encoding="utf-8",
    )
    assert child.stdin and child.stdout

    def rpc(req: dict) -> dict:
        child.stdin.write(json.dumps(req) + "\n")
        child.stdin.flush()
        line = child.stdout.readline()
        if not line:
            raise RuntimeError(f"no response for {req.get('method')}")
        return json.loads(line)

    results = {}
    init = rpc(
        {
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": "2024-11-05",
                "capabilities": {},
                "clientInfo": {"name": "smoke-client", "version": "1"},
            },
        }
    )
    results["initialize"] = init["result"]["serverInfo"]["name"]
    tools = rpc({"jsonrpc": "2.0", "id": 2, "method": "tools/list"})
    names = [t["name"] for t in tools["result"]["tools"]]
    assert "llan_master_status" in names, names
    results["tools"] = names
    call = rpc(
        {
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": {"name": "llan_master_status", "arguments": {}},
        }
    )
    text = call["result"]["content"][0]["text"]
    assert call["result"]["isError"] is False, call
    assert "smoke-model.gguf" in text and "采样时间" in text, text
    results["status_text"] = text

    # 主控接口不可达：必须返回可操作提示（isError=true），而不是静默失败
    server.shutdown()
    call2 = rpc(
        {
            "jsonrpc": "2.0",
            "id": 4,
            "method": "tools/call",
            "params": {"name": "llan_master_status", "arguments": {}},
        }
    )
    assert call2["result"]["isError"] is True, call2
    text2 = call2["result"]["content"][0]["text"]
    assert "请先启动" in text2 or "无法连接" in text2 or "启动 llanllm" in text2, text2
    results["offline_hint"] = text2[:200]

    child.kill()
    child.wait(timeout=5)
    print(json.dumps(results, ensure_ascii=False, indent=2))
    print("MCP adapter smoke: OK")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
