"""真实链路：主控 --mcp-api-serve（真实 AppState + 本机 HTTP）↔ 主控 --mcp-stdio（MCP 适配器）。

不启动 GUI / 发现端口 / 防火墙；使用临时 LLAN_APP_DIR，避免接触用户数据。
用法：python -I scripts/mcp_real_chain_smoke.py <llanllm-master.exe>
"""

import json
import os
import subprocess
import sys
import tempfile
import time
from pathlib import Path


def main() -> int:
    try:
        sys.stdout.reconfigure(encoding="utf-8", errors="replace")
        sys.stderr.reconfigure(encoding="utf-8", errors="replace")
    except Exception:
        pass
    if len(sys.argv) != 2:
        print("usage: mcp_real_chain_smoke.py <llanllm-master.exe>", file=sys.stderr)
        return 2
    exe = Path(sys.argv[1]).resolve()
    if not exe.exists():
        print(f"missing master exe: {exe}", file=sys.stderr)
        return 2

    app_dir = Path(tempfile.mkdtemp(prefix="llan-mcp-chain-"))
    env = dict(os.environ)
    env["LLAN_APP_DIR"] = str(app_dir)
    cfg_path = app_dir / "data" / "mcp-bridge.json"

    api = subprocess.Popen(
        [str(exe), "--mcp-api-serve"],
        stdin=subprocess.DEVNULL,
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
        env=env,
    )
    try:
        deadline = time.time() + 30
        while time.time() < deadline and not cfg_path.exists():
            if api.poll() is not None:
                print("mcp-api-serve exited early", file=sys.stderr)
                return 1
            time.sleep(0.2)
        if not cfg_path.exists():
            print("mcp-bridge.json not created", file=sys.stderr)
            return 1
        cfg = json.loads(cfg_path.read_text(encoding="utf-8"))
        assert cfg["port"] > 0 and cfg["token"], cfg

        child = subprocess.Popen(
            [str(exe), "--mcp-stdio"],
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
                raise RuntimeError(f"no response: {req.get('method')}")
            return json.loads(line)

        init = rpc(
            {
                "jsonrpc": "2.0",
                "id": 1,
                "method": "initialize",
                "params": {
                    "protocolVersion": "2024-11-05",
                    "capabilities": {},
                    "clientInfo": {"name": "real-chain", "version": "1"},
                },
            }
        )
        assert init["result"]["serverInfo"]["name"] == "llanllm-master"
        tools = rpc({"jsonrpc": "2.0", "id": 2, "method": "tools/list"})
        names = [t["name"] for t in tools["result"]["tools"]]
        assert "llan_master_status" in names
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
        assert "llanllm 主控本地接口" in text, text
        assert "推理服务：未运行" in text, text
        assert "采样时间" in text
        nodes = rpc(
            {
                "jsonrpc": "2.0",
                "id": 4,
                "method": "tools/call",
                "params": {"name": "llan_nodes_summary", "arguments": {}},
            }
        )
        assert nodes["result"]["isError"] is False, nodes
        child.kill()
        child.wait(timeout=5)
        print(
            json.dumps(
                {
                    "api_port": cfg["port"],
                    "server": init["result"]["serverInfo"]["name"],
                    "tools": names,
                    "status": text[:600],
                    "nodes": nodes["result"]["content"][0]["text"][:400],
                },
                ensure_ascii=False,
                indent=2,
            )
        )
        print("MCP real chain smoke: OK")
        return 0
    finally:
        api.terminate()
        try:
            api.wait(timeout=5)
        except Exception:
            api.kill()


if __name__ == "__main__":
    raise SystemExit(main())
