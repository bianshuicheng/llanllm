//! 「连接 AI 工具」后端：MCP 适配器路径/自测、模型 API 发现与最小对话、本地 MCP 配置预览。

use crate::common::mcp_bridge::{BRIDGE_CONFIG_FILE, ERROR_TOOL, NODES_TOOL, STATUS_TOOL};
use crate::master::state::AppState;
use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use std::sync::mpsc;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tauri::State;

/// 随主控安装的 stdio MCP 适配器：
/// 1) 正式包若带 runtime/llan-mcp.exe 优先使用；
/// 2) 否则回退到主控自身 `--mcp-stdio` 模式（开发/精简包均可用）。
pub fn adapter_command() -> Option<(PathBuf, Vec<String>)> {
    if let Some(rt) = crate::common::paths::runtime_dir() {
        for name in ["llan-mcp.exe", "llanllm-mcp.exe"] {
            let p = rt.join(name);
            if p.exists() {
                return Some((p, Vec::new()));
            }
        }
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            for name in ["llan-mcp.exe", "llanllm-mcp.exe"] {
                let p = dir.join(name);
                if p.exists() {
                    return Some((p, Vec::new()));
                }
            }
        }
        return Some((exe, vec!["--mcp-stdio".into()]));
    }
    None
}

#[tauri::command]
pub async fn ai_connection_info(state: State<'_, Arc<AppState>>) -> Result<Value, String> {
    let status = state.llama_status();
    let api = state.mcp_api.lock().unwrap().clone();
    let adapter = adapter_command();
    let bridge_cfg = crate::common::mcp_bridge::bridge_config_path();
    let saved_mcp = state
        .db
        .get_setting("mcp_config_path")
        .filter(|s| !s.trim().is_empty());
    let effective_mcp = state
        .llama
        .lock()
        .unwrap()
        .as_ref()
        .and_then(|p| p.params.mcp_config_path.clone());
    let effective_now = status.running && saved_mcp.is_some() && saved_mcp == effective_mcp;

    // 模型 API：运行中才做真实发现（避免把“端口打开”当成可用）
    let mut model_ids: Vec<String> = Vec::new();
    let mut discovery_error: Option<String> = None;
    if status.running {
        let url = format!("http://127.0.0.1:{}/v1/models", status.port);
        match reqwest::Client::new()
            .get(&url)
            .timeout(Duration::from_secs(3))
            .send()
            .await
        {
            Ok(resp) if resp.status().is_success() => {
                if let Ok(v) = resp.json::<Value>().await {
                    if let Some(arr) = v.get("data").and_then(|x| x.as_array()) {
                        model_ids = arr
                            .iter()
                            .filter_map(|m| m.get("id").and_then(|x| x.as_str()).map(String::from))
                            .collect();
                    }
                }
            }
            Ok(resp) => discovery_error = Some(format!("模型列表返回 HTTP {}", resp.status())),
            Err(e) => discovery_error = Some(format!("无法从主控本机查询模型列表：{e}")),
        }
    } else {
        discovery_error = Some("推理服务未运行：请先在「推理服务」页启动，再复制模型 API 配置".into());
    }

    let mut base_urls: Vec<Value> = Vec::new();
    base_urls.push(json!({
        "label": "本机（仅同一台电脑可用）",
        "url": format!("http://127.0.0.1:{}/v1", status.port),
        "local_only": true,
    }));
    for ip in crate::common::sysinfo::local_ips() {
        base_urls.push(json!({
            "label": format!("局域网 {ip}（其他电脑使用）"),
            "url": format!("http://{ip}:{}/v1", status.port),
            "local_only": false,
        }));
    }

    Ok(json!({
        "version": crate::common::sysinfo::app_version(),
        "master_name": state.master_name,
        "app_exe": std::env::current_exe().ok().map(|p| p.to_string_lossy().into_owned()),
        "mcp": {
            "adapter_path": adapter.as_ref().map(|(p, _)| p.to_string_lossy().into_owned()),
            "adapter_available": adapter.is_some(),
            "adapter_args": adapter.as_ref().map(|(_, a)| a.clone()).unwrap_or_default(),
            "api": api,
            "config_path": bridge_cfg.to_string_lossy(),
            "config_exists": bridge_cfg.exists(),
            "config_file": BRIDGE_CONFIG_FILE,
            "protocol_note": "stdio MCP；由外部 AI 客户端启动适配器，适配器只读查询本机 127.0.0.1 随机端口。",
            "tools": [STATUS_TOOL, NODES_TOOL, ERROR_TOOL, "llan_models"],
            "write_operations": false,
            "unavailable_reason": if adapter.is_none() {
                Some("未找到 MCP 适配器：主控可执行文件不可用".to_string())
            } else if api.as_ref().map(|a| a.error.is_some()).unwrap_or(true) {
                Some("主控本地只读接口未就绪：请确认主控台已启动；若刚启动请稍等 1-2 秒".to_string())
            } else { None },
        },
        "model_api": {
            "running": status.running,
            "chat_ready": status.chat_ready,
            "port": status.port,
            "model_ids": model_ids,
            "discovery_error": discovery_error,
            "base_urls": base_urls,
            "probe_origin": "主控本机（主控侧测试通过不代表客户端机器可达）",
            "auth_note": "llama-server 默认未启用 API Key；若客户端要求填写，请按客户端要求保守处理，不要使用配对密钥。",
        },
        "local_mcp": {
            "saved_path": saved_mcp,
            "effective_path": effective_mcp,
            "effective_now": effective_now,
            "running": status.running,
            "note": if effective_now {
                "当前推理服务已使用该 MCP 配置"
            } else if status.running {
                "配置已保存但当前运行的推理服务未使用；重启推理服务后生效"
            } else {
                "推理服务未运行；启动后生效"
            },
        },
    }))
}

#[tauri::command]
pub async fn ai_test_model_api(
    base_url: String,
    model_id: String,
) -> Result<Value, String> {
    let base = base_url.trim().trim_end_matches('/').to_string();
    if !(base.starts_with("http://") || base.starts_with("https://")) {
        return Err("Base URL 必须以 http:// 或 https:// 开头".into());
    }
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(30))
        .build()
        .map_err(|e| e.to_string())?;
    let started = Instant::now();
    let models_url = format!("{base}/models");
    let resp = client.get(&models_url).send().await.map_err(|e| {
        if e.is_timeout() {
            "地址不可达/超时：检查 IP、端口、主控防火墙与是否同一局域网".to_string()
        } else if e.is_connect() {
            format!("无法连接 {base}：主控推理服务未就绪、端口错误或网络不通（{e}）")
        } else {
            format!("请求失败：{e}")
        }
    })?;
    if resp.status() == reqwest::StatusCode::UNAUTHORIZED
        || resp.status() == reqwest::StatusCode::FORBIDDEN
    {
        return Err("鉴权失败（HTTP 401/403）：该客户端需要 API Key，但当前 llama-server 未配置或填写不一致".into());
    }
    if !resp.status().is_success() {
        return Err(format!("模型列表返回 HTTP {}：检查 Base URL 是否包含 /v1", resp.status()));
    }
    let list: Value = resp
        .json()
        .await
        .map_err(|e| format!("模型列表不是有效 JSON：{e}"))?;
    let models: Vec<String> = list
        .get("data")
        .and_then(|x| x.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|m| m.get("id").and_then(|x| x.as_str()).map(String::from))
                .collect()
        })
        .unwrap_or_default();
    if models.is_empty() {
        return Err("模型列表为空：推理服务可能尚未加载完成".into());
    }
    let chosen = if model_id.trim().is_empty() {
        models[0].clone()
    } else {
        model_id.trim().to_string()
    };
    if !models.iter().any(|m| m == &chosen) {
        return Err(format!(
            "模型 ID 不在服务列表：请求 {chosen}，实际可见 [{}]",
            models.join(", ")
        ));
    }
    let url = format!("{base}/chat/completions");
    let resp = client
        .post(&url)
        .json(&serde_json::json!({
            "model": chosen,
            "messages": [{"role": "user", "content": "请回复连接成功"}],
            "max_tokens": 128,
            "stream": false
        }))
        .send()
        .await
        .map_err(|e| format!("对话请求失败：{e}"))?;
    if !resp.status().is_success() {
        let code = resp.status();
        let body = resp.text().await.unwrap_or_default();
        return Err(format!(
            "对话请求 HTTP {code}：{}",
            body.chars().take(300).collect::<String>()
        ));
    }
    let v: Value = resp.json().await.map_err(|e| format!("对话响应不是 JSON：{e}"))?;
    let content = v
        .pointer("/choices/0/message/content")
        .and_then(|x| x.as_str())
        .unwrap_or("");
    let reasoning = v
        .pointer("/choices/0/message/reasoning_content")
        .and_then(|x| x.as_str())
        .unwrap_or("");
    let reply = if !content.trim().is_empty() {
        content.to_string()
    } else if !reasoning.trim().is_empty() {
        format!("（模型先输出了思考内容）{}", reasoning.chars().take(200).collect::<String>())
    } else {
        "（HTTP 2xx，但模型未返回文本；可能是思考模型或 max_tokens 太小）".to_string()
    };
    Ok(json!({
        "ok": true,
        "probe_origin": "主控本机",
        "base_url": base,
        "model": chosen,
        "models": models,
        "reply": reply,
        "latency_ms": started.elapsed().as_millis() as u64,
        "note": "此测试从主控电脑发起；远端客户端仍需在本机用同一地址做一次发现/对话。",
    }))
}

fn rpc_wait(rx: &mpsc::Receiver<String>, expect_id: u64, timeout: Duration) -> Result<Value, String> {
    let deadline = Instant::now() + timeout;
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err("等待 MCP 适配器响应超时".into());
        }
        let line = rx
            .recv_timeout(left)
            .map_err(|_| "MCP 适配器未响应（可能已退出）".to_string())?;
        let Ok(v) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        if v.get("id").and_then(|x| x.as_u64()) == Some(expect_id) {
            return Ok(v);
        }
    }
}

#[tauri::command]
pub async fn ai_test_mcp(state: State<'_, Arc<AppState>>) -> Result<Value, String> {
    if state.mcp_api.lock().unwrap().is_none() {
        return Err("主控本地只读接口尚未就绪：请稍后重试或重启主控台".into());
    }
    let (adapter, args) =
        adapter_command().ok_or("未找到 MCP 适配器：主控可执行文件不可用")?;
    let mut child = std::process::Command::new(&adapter)
        .args(&args)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .map_err(|e| format!("启动 MCP 适配器失败（{}）：{e}", adapter.display()))?;
    let mut stdin = child.stdin.take().ok_or("无法写入 MCP 适配器 stdin")?;
    let stdout = child.stdout.take().ok_or("无法读取 MCP 适配器 stdout")?;
    let (tx, rx) = mpsc::channel::<String>();
    std::thread::spawn(move || {
        let reader = BufReader::new(stdout);
        for line in reader.lines() {
            let Ok(line) = line else { break };
            if tx.send(line).is_err() {
                break;
            }
        }
    });
    let send = |stdin: &mut std::process::ChildStdin, req: Value| -> Result<(), String> {
        writeln!(stdin, "{req}").map_err(|e| format!("写入 MCP 请求失败：{e}"))
    };
    send(&mut stdin, json!({
        "jsonrpc": "2.0", "id": 1, "method": "initialize",
        "params": {"protocolVersion": "2024-11-05", "capabilities": {}, "clientInfo": {"name": "llanllm-self-test", "version": env!("CARGO_PKG_VERSION")}}
    }))?;
    let init = rpc_wait(&rx, 1, Duration::from_secs(5))?;
    if init.get("error").is_some() {
        let _ = child.kill();
        return Err(format!("MCP 初始化失败：{init}"));
    }
    send(&mut stdin, json!({"jsonrpc":"2.0","id":2,"method":"tools/list"}))?;
    let tools = rpc_wait(&rx, 2, Duration::from_secs(5))?;
    let names: Vec<String> = tools
        .pointer("/result/tools")
        .and_then(|x| x.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|t| t.get("name").and_then(|x| x.as_str()).map(String::from))
                .collect()
        })
        .unwrap_or_default();
    send(&mut stdin, json!({
        "jsonrpc":"2.0","id":3,"method":"tools/call",
        "params": {"name": STATUS_TOOL, "arguments": {}}
    }))?;
    let call = rpc_wait(&rx, 3, Duration::from_secs(8))?;
    let _ = child.kill();
    let _ = child.wait();
    if !names.iter().any(|n| n == STATUS_TOOL) {
        return Err(format!("MCP 工具列表缺少 {STATUS_TOOL}：{names:?}"));
    }
    let text = call
        .pointer("/result/content/0/text")
        .and_then(|x| x.as_str())
        .unwrap_or("");
    let is_error = call
        .pointer("/result/isError")
        .and_then(|x| x.as_bool())
        .unwrap_or(false);
    if is_error {
        return Err(format!("只读状态工具调用失败：{text}"));
    }
    Ok(json!({
        "ok": true,
        "adapter_path": adapter.to_string_lossy(),
        "tools": names,
        "called_tool": STATUS_TOOL,
        "status_preview": text.chars().take(1200).collect::<String>(),
        "note": "这是本机协议级自测；外部客户端仍需按复制内容注册后自行枚举工具并调用一次。",
    }))
}

#[tauri::command]
pub fn pick_mcp_config_file(app: tauri::AppHandle) -> Result<String, String> {
    use tauri_plugin_dialog::DialogExt;
    let picked = app
        .dialog()
        .file()
        .add_filter("MCP JSON", &["json"])
        .blocking_pick_file();
    let Some(f) = picked else {
        return Err("已取消".into());
    };
    Ok(crate::master::file_path_to_string(f))
}

fn redact(v: &Value) -> Value {
    match v {
        Value::Object(map) => {
            let mut out = serde_json::Map::new();
            for (k, val) in map {
                let low = k.to_lowercase();
                if low.contains("token")
                    || low.contains("key")
                    || low.contains("secret")
                    || low.contains("password")
                    || low.contains("authorization")
                {
                    out.insert(k.clone(), json!("***已隐藏***"));
                } else if low == "env" {
                    out.insert(k.clone(), json!({"***": "环境变量值已隐藏"}));
                } else {
                    out.insert(k.clone(), redact(val));
                }
            }
            Value::Object(out)
        }
        Value::Array(a) => Value::Array(a.iter().map(redact).collect()),
        Value::String(s) => {
            let low = s.to_lowercase();
            if low.contains("token=")
                || low.contains("key=")
                || low.contains("secret=")
                || low.contains("password=")
            {
                json!("***已隐藏***")
            } else {
                v.clone()
            }
        }
        _ => v.clone(),
    }
}

#[tauri::command]
pub fn mcp_config_preview(path: String) -> Value {
    let p = path.trim();
    if p.is_empty() {
        return json!({"valid": false, "error": "路径为空", "servers": [], "preview": ""});
    }
    let text = match std::fs::read_to_string(p) {
        Ok(t) => t,
        Err(e) => {
            return json!({"valid": false, "error": format!("文件不可读：{e}"), "servers": [], "preview": ""})
        }
    };
    let v: Value = match serde_json::from_str(&text) {
        Ok(v) => v,
        Err(e) => {
            return json!({
                "valid": false,
                "error": format!("JSON 格式错误：{e}"),
                "error_field": e.to_string(),
                "servers": [],
                "preview": redact(&Value::String(text)).to_string(),
            })
        }
    };
    let Some(servers) = v.get("mcpServers").and_then(|x| x.as_object()) else {
        return json!({
            "valid": false,
            "error": "缺少顶层 mcpServers 对象（Cursor/Claude 兼容格式）",
            "error_field": "mcpServers",
            "servers": [],
            "preview": redact(&v).to_string(),
        });
    };
    let mut names = Vec::new();
    let mut problem: Option<String> = None;
    for (name, s) in servers {
        if !s.is_object() {
            problem = Some(format!("mcpServers.{name} 必须是对象"));
            break;
        }
        let has_cmd = s.get("command").and_then(|x| x.as_str()).map(|x| !x.is_empty()).unwrap_or(false);
        let has_url = s.get("url").and_then(|x| x.as_str()).map(|x| !x.is_empty()).unwrap_or(false);
        if !has_cmd && !has_url {
            problem = Some(format!("mcpServers.{name} 缺少 command（stdio）或 url（远程）"));
            break;
        }
        names.push(name.clone());
    }
    let preview = serde_json::to_string_pretty(&redact(&v)).unwrap_or_default();
    json!({
        "valid": problem.is_none(),
        "error": problem,
        "servers": names,
        "preview": preview,
    })
}

/// 用当前/上次启动参数重启推理服务（本地 MCP 配置变更后使用）。
#[tauri::command]
pub fn llama_restart(
    app: tauri::AppHandle,
    state: State<'_, Arc<AppState>>,
) -> Result<serde_json::Value, String> {
    let params = {
        let g = state.llama.lock().unwrap();
        g.as_ref().map(|p| p.params.clone())
    }
    .or_else(|| {
        state
            .llama_retry
            .lock()
            .unwrap()
            .as_ref()
            .map(|r| r.params.clone())
    })
    .ok_or("当前没有可用的启动参数：请先在「推理服务」页启动一次")?;
    crate::master::llama::stop_llama(&state)?;
    std::thread::sleep(Duration::from_millis(600));
    let mut params = params;
    params.mcp_config_path = state
        .db
        .get_setting("mcp_config_path")
        .filter(|s| !s.is_empty());
    crate::master::llama::start_llama(app, state.inner().clone(), params)?;
    Ok(serde_json::to_value(state.llama_status()).unwrap_or_default())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redacts_secrets_in_mcp_preview() {
        let v = serde_json::json!({
            "mcpServers": {
                "x": {
                    "command": "npx",
                    "args": ["--api-token=abc", "safe"],
                    "env": {"API_KEY": "sk-secret", "PLAIN": "ok"}
                }
            }
        });
        let r = redact(&v);
        let s = r.to_string();
        assert!(!s.contains("sk-secret"));
        assert!(!s.contains("abc"), "敏感参数值应隐藏：{s}");
        assert!(s.contains("***已隐藏***"));
        assert!(r["mcpServers"]["x"]["command"] == "npx", "非敏感字段应保留");
    }

    #[test]
    fn adapter_command_points_to_existing_executable() {
        if let Some((p, args)) = adapter_command() {
            assert!(p.exists());
            assert!(args.is_empty() || args == vec!["--mcp-stdio".to_string()]);
        }
    }
}
