//! 本机只读 MCP 桥接：主控台写配置，外部 AI 客户端以 stdio 启动适配器。
//!
//! - 主控在 127.0.0.1 上开一个随机端口的只读 HTTP 接口，令牌随机、仅存本机数据目录；
//! - `llan-mcp.exe` 读取配置（端口+令牌），用 stdio JSON-RPC 暴露只读工具；
//! - 不提供命令执行、防火墙修改、节点升级等写操作；不输出配对密钥/引导码；
//! - 主控未启动时工具返回可操作提示，而不是静默失败。

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::io::{BufRead, Read, Write};
use std::net::TcpStream;
use std::path::PathBuf;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub const MCP_PROTOCOL_VERSION: &str = "2024-11-05";
pub const BRIDGE_CONFIG_FILE: &str = "mcp-bridge.json";
pub const SERVER_NAME: &str = "llanllm-master";
pub const STATUS_TOOL: &str = "llan_master_status";
pub const NODES_TOOL: &str = "llan_nodes_summary";
pub const ERROR_TOOL: &str = "llan_last_error";
pub const MODELS_TOOL: &str = "llan_models";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BridgeConfig {
    pub port: u16,
    pub token: String,
    pub pid: u32,
    pub version: String,
    pub started_at: i64,
}

pub fn bridge_config_path() -> PathBuf {
    // 测试/便携场景可覆盖；正式运行使用主控数据目录
    if let Ok(p) = std::env::var("LLAN_MCP_CONFIG") {
        if !p.trim().is_empty() {
            return PathBuf::from(p);
        }
    }
    crate::common::paths::data_dir().join(BRIDGE_CONFIG_FILE)
}

pub fn write_bridge_config(cfg: &BridgeConfig) -> Result<(), String> {
    let p = bridge_config_path();
    if let Some(dir) = p.parent() {
        std::fs::create_dir_all(dir).map_err(|e| format!("创建 MCP 配置目录失败：{e}"))?;
    }
    let tmp = p.with_extension("json.tmp");
    std::fs::write(&tmp, serde_json::to_vec_pretty(cfg).map_err(|e| e.to_string())?)
        .map_err(|e| format!("写入 MCP 配置失败：{e}"))?;
    std::fs::rename(&tmp, &p).map_err(|e| format!("保存 MCP 配置失败：{e}"))
}

pub fn read_bridge_config() -> Result<BridgeConfig, String> {
    let p = bridge_config_path();
    let data = std::fs::read(&p).map_err(|_| {
        format!(
            "未找到主控本地接口配置：{}。请先启动 llanllm 主控台；启动后会自动生成本机只读 MCP 接口。",
            p.display()
        )
    })?;
    serde_json::from_slice(&data).map_err(|e| format!("MCP 配置格式错误：{e}（可重启主控台重新生成）"))
}

pub fn now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

fn http_get(cfg: &BridgeConfig, path: &str) -> Result<Value, String> {
    let addr = format!("127.0.0.1:{}", cfg.port);
    let mut stream = TcpStream::connect_timeout(
        &addr.parse().map_err(|e| format!("地址解析失败：{e}"))?,
        Duration::from_secs(2),
    )
    .map_err(|e| {
        format!(
            "无法连接主控台本地接口 127.0.0.1:{}（{e}）。请确认主控台正在运行；若刚重启过主控台，请重新复制 MCP 配置。",
            cfg.port
        )
    })?;
    let _ = stream.set_read_timeout(Some(Duration::from_secs(4)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
    let req = format!(
        "GET {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nX-LLan-Token: {}\r\nConnection: close\r\n\r\n",
        cfg.token
    );
    stream
        .write_all(req.as_bytes())
        .map_err(|e| format!("发送本地请求失败：{e}"))?;
    let mut buf = Vec::new();
    stream
        .read_to_end(&mut buf)
        .map_err(|e| format!("读取本地接口失败：{e}（主控可能已退出；请重启主控台后重试）"))?;
    let text = String::from_utf8_lossy(&buf);
    let (head, body) = text
        .split_once("\r\n\r\n")
        .ok_or("本地接口响应格式错误")?;
    let status_line = head.lines().next().unwrap_or_default();
    if !status_line.contains("200") {
        return Err(format!("本地接口返回异常：{status_line}"));
    }
    serde_json::from_str(body).map_err(|e| format!("本地接口返回不是 JSON：{e}"))
}

fn tool_defs() -> Value {
    json!([
        {
            "name": STATUS_TOOL,
            "description": "读取 llanllm 主控台当前运行状态：推理服务是否运行、模型、是否可对话、端口、后端证据、节点在线数。只读，结果带采样时间与来源。",
            "inputSchema": {"type": "object", "properties": {}, "additionalProperties": false}
        },
        {
            "name": NODES_TOOL,
            "description": "列出 llanllm 节点摘要：主机名、在线/离线、是否参与推理、GPU、显存、实际计算后端、版本。不含 IP 与配对密钥。",
            "inputSchema": {"type": "object", "properties": {}, "additionalProperties": false}
        },
        {
            "name": ERROR_TOOL,
            "description": "读取最近一次推理失败的中文归因摘要与建议（阶段/资源类型/摘要/建议，已去除原始日志与端点）。只读。",
            "inputSchema": {"type": "object", "properties": {}, "additionalProperties": false}
        },
        {
            "name": MODELS_TOOL,
            "description": "列出主控模型库中的模型名称、量化、大小与可用状态（不含文件路径）。只读。",
            "inputSchema": {"type": "object", "properties": {}, "additionalProperties": false}
        }
    ])
}

fn fmt_unknown(v: Option<&Value>) -> String {
    match v {
        Some(Value::Null) | None => "未知（未上报）".into(),
        Some(Value::String(s)) if s.is_empty() => "未知（未上报）".into(),
        Some(Value::String(s)) => s.clone(),
        Some(x) => x.to_string(),
    }
}

fn status_text(v: &Value) -> String {
    let sampled = v.get("sampled_at").and_then(|x| x.as_i64()).unwrap_or(0);
    let source = v.get("source").and_then(|x| x.as_str()).unwrap_or("llanllm 主控本地接口");
    let ev = v.get("backend_evidence").cloned().unwrap_or_default();
    format!(
        "llanllm 主控状态（采样时间 {}，来源：{}）\n- 主控版本：{}\n- 推理服务：{}\n- 模型：{}\n- 可对话：{}\n- 服务端口：{}\n- 计算模式：{}\n- 后端证据：请求={} / 已初始化={} / 本次分配={}\n- 节点：在线 {} / 已配对 {} / 参与推理 {}\n- 说明：本工具只读；不包含配对密钥、引导码与原始日志。",
        sampled,
        source,
        fmt_unknown(v.get("version")),
        if v.get("running").and_then(|x| x.as_bool()).unwrap_or(false) { "运行中" } else { "未运行" },
        fmt_unknown(v.get("model_name")),
        if v.get("chat_ready").and_then(|x| x.as_bool()).unwrap_or(false) { "是" } else { "否（加载中或未运行）" },
        fmt_unknown(v.get("port")),
        fmt_unknown(v.get("compute_mode_label")),
        fmt_unknown(ev.get("requested")),
        fmt_unknown(ev.get("initialized")),
        fmt_unknown(ev.get("assignment")),
        v.get("nodes_online").and_then(|x| x.as_u64()).unwrap_or(0),
        v.get("nodes_paired").and_then(|x| x.as_u64()).unwrap_or(0),
        v.get("nodes_enabled").and_then(|x| x.as_u64()).unwrap_or(0),
    )
}

fn nodes_text(v: &Value) -> String {
    let sampled = v.get("sampled_at").and_then(|x| x.as_i64()).unwrap_or(0);
    let empty = Vec::new();
    let nodes = v.get("nodes").and_then(|x| x.as_array()).unwrap_or(&empty);
    let mut out = format!(
        "llanllm 节点摘要（采样时间 {sampled}，来源：llanllm 主控本地接口；不含 IP/密钥）"
    );
    if nodes.is_empty() {
        out.push_str("\n- 暂无已配对节点。请先在主控「节点管理」完成配对。");
        return out;
    }
    for n in nodes {
        out.push_str(&format!(
            "\n- {}（{}，{}）：GPU={}；显存={} MB / 空闲 {} MB；计算后端={}；版本={}",
            fmt_unknown(n.get("hostname")),
            if n.get("online").and_then(|x| x.as_bool()).unwrap_or(false) { "在线" } else { "离线" },
            if n.get("enabled").and_then(|x| x.as_bool()).unwrap_or(false) { "参与推理" } else { "已停用" },
            fmt_unknown(n.get("gpu")),
            fmt_unknown(n.get("vram_total_mb")),
            fmt_unknown(n.get("vram_free_mb")),
            fmt_unknown(n.get("compute_backend")),
            fmt_unknown(n.get("version")),
        ));
    }
    out.push_str("\n- 未知字段表示节点尚未上报（例如核显无利用率接口）。");
    out
}

fn error_text(v: &Value) -> String {
    let sampled = v.get("sampled_at").and_then(|x| x.as_i64()).unwrap_or(0);
    let Some(f) = v.get("failure").filter(|x| !x.is_null()) else {
        return format!("llanllm 最近错误（采样时间 {sampled}）：当前没有记录到推理失败。");
    };
    let suggestions = f
        .get("suggestions")
        .and_then(|x| x.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|s| s.as_str())
                .map(|s| format!("  - {s}"))
                .collect::<Vec<_>>()
                .join("\n")
        })
        .unwrap_or_else(|| "  - 无".into());
    format!(
        "llanllm 最近一次推理失败（采样时间 {sampled}，来源：主控本地接口；已脱敏，不含原始日志/端点）\n- 阶段：{}\n- 资源类型：{}\n- 摘要：{}\n- 建议：\n{}",
        fmt_unknown(f.get("stage")),
        fmt_unknown(f.get("kind")),
        fmt_unknown(f.get("summary")),
        suggestions
    )
}

fn models_text(v: &Value) -> String {
    let sampled = v.get("sampled_at").and_then(|x| x.as_i64()).unwrap_or(0);
    let empty = Vec::new();
    let models = v.get("models").and_then(|x| x.as_array()).unwrap_or(&empty);
    let mut out = format!("llanllm 模型库（采样时间 {sampled}，不含文件路径）");
    if models.is_empty() {
        out.push_str("\n- 模型库为空。请到主控「模型管理」导入或下载模型。");
        return out;
    }
    for m in models {
        out.push_str(&format!(
            "\n- {}（量化 {}，{} MB，{}）",
            fmt_unknown(m.get("name")),
            fmt_unknown(m.get("quant")),
            m.get("size").and_then(|x| x.as_u64()).unwrap_or(0) / 1048576,
            if m.get("ready").and_then(|x| x.as_bool()).unwrap_or(false) { "可用" } else { "不可用/待修复" },
        ));
    }
    out
}

fn call_tool(name: &str) -> Result<String, String> {
    let cfg = read_bridge_config()?;
    let (path, fmt) = match name {
        STATUS_TOOL => ("/status", status_text as fn(&Value) -> String),
        NODES_TOOL => ("/nodes", nodes_text as fn(&Value) -> String),
        ERROR_TOOL => ("/errors", error_text as fn(&Value) -> String),
        MODELS_TOOL => ("/models", models_text as fn(&Value) -> String),
        other => return Err(format!("未知工具：{other}。可用工具：{STATUS_TOOL}, {NODES_TOOL}, {ERROR_TOOL}, {MODELS_TOOL}")),
    };
    let v = http_get(&cfg, path)?;
    Ok(fmt(&v))
}

/// 处理一条 JSON-RPC 消息；通知返回 None。
pub fn handle_message(msg: &Value) -> Option<Value> {
    let id = msg.get("id").cloned();
    let method = msg.get("method").and_then(|x| x.as_str()).unwrap_or_default();
    if id.is_none() {
        return None; // notification（initialized / cancelled）
    }
    let reply = |result: Value| json!({"jsonrpc":"2.0","id":id.clone(),"result":result});
    let error = |code: i64, message: String| {
        json!({"jsonrpc":"2.0","id":id.clone(),"error":{"code":code,"message":message}})
    };
    match method {
        "initialize" => Some(reply(json!({
            "protocolVersion": MCP_PROTOCOL_VERSION,
            "capabilities": {"tools": {}},
            "serverInfo": {"name": SERVER_NAME, "version": env!("CARGO_PKG_VERSION")},
            "instructions": "llanllm 主控台只读 MCP：可查询主控状态、节点摘要、最近错误、模型库；不提供写操作。"
        }))),
        "ping" => Some(reply(json!({}))),
        "tools/list" => Some(reply(json!({"tools": tool_defs()}))),
        "tools/call" => {
            let name = msg
                .pointer("/params/name")
                .and_then(|x| x.as_str())
                .unwrap_or_default();
            match call_tool(name) {
                Ok(text) => Some(reply(json!({
                    "content": [{"type":"text","text":text}],
                    "isError": false
                }))),
                Err(e) => {
                    let text = format!(
                        "{e}\n\n下一步：1) 启动 llanllm 主控台；2) 在「设置 → 连接 AI 工具」重新复制 MCP 配置；3) 若主控台已启动，检查本机数据目录中的 mcp-bridge.json 是否存在。"
                    );
                    Some(reply(json!({
                        "content": [{"type":"text","text":text}],
                        "isError": true
                    })))
                }
            }
        }
        other => Some(error(-32601, format!("不支持的方法：{other}"))),
    }
}

/// stdio 主循环：按行读取 JSON-RPC（MCP stdio 传输）。
pub fn run_stdio() {
    let stdin = std::io::stdin();
    let mut stdout = std::io::stdout();
    eprintln!(
        "[llan-mcp] 启动；配置文件 {}",
        bridge_config_path().display()
    );
    for line in stdin.lock().lines() {
        let Ok(line) = line else { break };
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let msg: Value = match serde_json::from_str(line) {
            Ok(v) => v,
            Err(e) => {
                let _ = writeln!(
                    stdout,
                    "{}",
                    json!({"jsonrpc":"2.0","id":null,"error":{"code":-32700,"message":format!("JSON 解析失败：{e}")}})
                );
                let _ = stdout.flush();
                continue;
            }
        };
        if let Some(resp) = handle_message(&msg) {
            let _ = writeln!(stdout, "{resp}");
            let _ = stdout.flush();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn initialize_and_tools_list_are_read_only() {
        let init = handle_message(&json!({
            "jsonrpc":"2.0","id":1,"method":"initialize",
            "params":{"protocolVersion":"2024-11-05","capabilities":{}}
        }))
        .expect("initialize 应有响应");
        assert_eq!(init["result"]["protocolVersion"], MCP_PROTOCOL_VERSION);
        assert_eq!(init["result"]["serverInfo"]["name"], SERVER_NAME);

        let tools = handle_message(&json!({"jsonrpc":"2.0","id":2,"method":"tools/list"}))
            .expect("tools/list 应有响应");
        let arr = tools["result"]["tools"].as_array().expect("tools 数组");
        let names: Vec<&str> = arr.iter().filter_map(|t| t["name"].as_str()).collect();
        for expect in [STATUS_TOOL, NODES_TOOL, ERROR_TOOL, MODELS_TOOL] {
            assert!(names.contains(&expect), "缺少只读工具 {expect}");
        }
        assert!(!names.iter().any(|n| n.contains("exec") || n.contains("firewall")));
    }

    #[test]
    fn notifications_have_no_reply() {
        assert!(handle_message(&json!({"jsonrpc":"2.0","method":"notifications/initialized"})).is_none());
    }

    #[test]
    fn unknown_method_returns_error() {
        let v = handle_message(&json!({"jsonrpc":"2.0","id":9,"method":"tools/execute"}))
            .expect("应有错误响应");
        assert_eq!(v["error"]["code"], -32601);
    }
}
