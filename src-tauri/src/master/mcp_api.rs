//! 主控本地只读 HTTP 接口：仅绑定 127.0.0.1，随机端口 + 随机令牌。
//! 供 llan-mcp.exe（stdio MCP 适配器）查询运行状态/节点/错误/模型。

use crate::common::compute_mode::ComputeMode;
use crate::common::mcp_bridge::{
    now_secs, write_bridge_config, BridgeConfig, MCP_PROTOCOL_VERSION, SERVER_NAME,
};
use crate::master::state::AppState;
use serde::Serialize;
use std::sync::Arc;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tauri::{AppHandle, Emitter};

#[derive(Debug, Clone, Serialize)]
pub struct McpApiInfo {
    pub port: u16,
    pub config_path: String,
    pub started_at: i64,
    pub protocol: String,
    pub error: Option<String>,
}

/// 绑定本机随机端口、写配置并启动只读接口；供 GUI 与 `--mcp-api-serve` 复用。
pub async fn start(state: Arc<AppState>) -> Result<McpApiInfo, String> {
    let listener = TcpListener::bind(("127.0.0.1", 0))
        .await
        .map_err(|e| format!("绑定本机 MCP 接口失败：{e}"))?;
    let port = listener
        .local_addr()
        .map(|a| a.port())
        .map_err(|e| e.to_string())?;
    let token = hex::encode(crate::common::crypto::random_bytes(32));
    let cfg = BridgeConfig {
        port,
        token: token.clone(),
        pid: std::process::id(),
        version: crate::common::sysinfo::app_version(),
        started_at: now_secs(),
    };
    let config_path = crate::common::mcp_bridge::bridge_config_path();
    write_bridge_config(&cfg)?;
    let info = McpApiInfo {
        port,
        config_path: config_path.to_string_lossy().into_owned(),
        started_at: cfg.started_at,
        protocol: MCP_PROTOCOL_VERSION.into(),
        error: None,
    };
    *state.mcp_api.lock().unwrap() = Some(info.clone());
    tokio::spawn(serve_loop(listener, state, token));
    eprintln!("[mcp] 本机只读接口 127.0.0.1:{port}（令牌仅写入本机数据目录）");
    Ok(info)
}

pub async fn run(app: AppHandle, state: Arc<AppState>) {
    match start(state.clone()).await {
        Ok(info) => {
            app.emit("mcp-api-status", info).ok();
        }
        Err(e) => {
            eprintln!("[mcp] {e}");
            let info = McpApiInfo {
                port: 0,
                config_path: crate::common::mcp_bridge::bridge_config_path()
                    .to_string_lossy()
                    .into_owned(),
                started_at: now_secs(),
                protocol: MCP_PROTOCOL_VERSION.into(),
                error: Some(e),
            };
            *state.mcp_api.lock().unwrap() = Some(info.clone());
            app.emit("mcp-api-status", info).ok();
        }
    }
}

/// 接受循环（抽出来便于单测直接启动真实 HTTP 处理逻辑）。
pub(crate) async fn serve_loop(listener: TcpListener, state: Arc<AppState>, token: String) {
    loop {
        let Ok((stream, _)) = listener.accept().await else {
            continue;
        };
        let st = state.clone();
        let t = token.clone();
        tokio::spawn(async move {
            let _ = handle(stream, st, &t).await;
        });
    }
}

async fn handle(mut stream: TcpStream, state: Arc<AppState>, token: &str) -> Result<(), String> {
    let mut buf = Vec::with_capacity(1024);
    let mut tmp = [0u8; 1024];
    loop {
        let n = stream.read(&mut tmp).await.map_err(|e| e.to_string())?;
        if n == 0 {
            return Ok(());
        }
        buf.extend_from_slice(&tmp[..n]);
        if buf.windows(4).any(|w| w == b"\r\n\r\n") {
            break;
        }
        if buf.len() > 16 * 1024 {
            return respond(&mut stream, 431, b"{}").await;
        }
    }
    let text = String::from_utf8_lossy(&buf);
    let mut lines = text.lines();
    let request = lines.next().unwrap_or_default();
    let mut parts = request.split_whitespace();
    let method = parts.next().unwrap_or_default();
    let path = parts.next().unwrap_or_default();
    let path = path.split('?').next().unwrap_or(path);
    if method != "GET" {
        return respond(&mut stream, 405, br#"{"error":"method_not_allowed"}"#).await;
    }
    let mut got_token = String::new();
    for line in lines {
        if line.trim().is_empty() {
            break;
        }
        if let Some((k, v)) = line.split_once(':') {
            if k.trim().eq_ignore_ascii_case("x-llan-token") {
                got_token = v.trim().to_string();
            }
        }
    }
    if got_token != token {
        return respond(&mut stream, 401, br#"{"error":"unauthorized"}"#).await;
    }
    let body = match path {
        "/status" => status_body(&state),
        "/nodes" => nodes_body(&state),
        "/errors" => errors_body(&state),
        "/models" => models_body(&state),
        "/health" => serde_json::json!({
            "ok": true,
            "server": SERVER_NAME,
            "protocol": MCP_PROTOCOL_VERSION,
            "sampled_at": now_secs(),
            "source": "llanllm 主控本地接口",
            "version": crate::common::sysinfo::app_version(),
        }),
        _ => return respond(&mut stream, 404, br#"{"error":"not_found"}"#).await,
    };
    let bytes = serde_json::to_vec(&body).unwrap_or_else(|_| b"{}".to_vec());
    respond(&mut stream, 200, &bytes).await
}

async fn respond(stream: &mut TcpStream, code: u16, body: &[u8]) -> Result<(), String> {
    let head = format!(
        "HTTP/1.1 {code} OK\r\nContent-Type: application/json; charset=utf-8\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n",
        body.len()
    );
    stream
        .write_all(head.as_bytes())
        .await
        .map_err(|e| e.to_string())?;
    stream.write_all(body).await.map_err(|e| e.to_string())?;
    let _ = stream.shutdown().await;
    Ok(())
}

fn status_body(state: &AppState) -> serde_json::Value {
    let status = state.llama_status();
    let nodes = state.nodes_snapshot();
    let online = nodes.iter().filter(|n| n.online).count();
    let paired = nodes.iter().filter(|n| n.paired).count();
    let enabled = nodes.iter().filter(|n| n.enabled && n.paired).count();
    let mode = ComputeMode::from_i64(status.compute_mode);
    serde_json::json!({
        "sampled_at": now_secs(),
        "source": "llanllm 主控本地接口",
        "version": crate::common::sysinfo::app_version(),
        "running": status.running,
        "model_name": status.model_name,
        "chat_ready": status.chat_ready,
        "port": status.port,
        "uptime_s": status.uptime_s,
        "compute_mode": status.compute_mode,
        "compute_mode_label": mode.label(),
        "backend_evidence": status.backend_evidence,
        "nodes_online": online,
        "nodes_paired": paired,
        "nodes_enabled": enabled,
        "unknown_fields": ["节点实时利用率需查询 /nodes 之外的心跳快照；本接口不返回原始日志/路径/IP"],
    })
}

fn nodes_body(state: &AppState) -> serde_json::Value {
    let nodes: Vec<serde_json::Value> = state
        .nodes_snapshot()
        .into_iter()
        .map(|n| {
            serde_json::json!({
                "id": n.id,
                "hostname": n.hostname,
                "online": n.online,
                "paired": n.paired,
                "enabled": n.enabled,
                "gpu": n.gpu,
                "gpu_kind": n.gpu_kind,
                "vram_total_mb": n.vram_total_mb,
                "vram_free_mb": n.vram_free_mb,
                "compute_backend": n.compute_backend,
                "version": n.version,
            })
        })
        .collect();
    serde_json::json!({
        "sampled_at": now_secs(),
        "source": "llanllm 主控本地接口（不含 IP/密钥）",
        "nodes": nodes,
    })
}

fn errors_body(state: &AppState) -> serde_json::Value {
    let failure = state
        .llama_failure
        .lock()
        .unwrap()
        .as_ref()
        .map(|f| {
            serde_json::json!({
                "stage": f.stage,
                "kind": f.kind,
                "summary": f.summary,
                "suggestions": f.suggestions,
                // 原始证据行与端点（IP）不对外提供
            })
        });
    serde_json::json!({
        "sampled_at": now_secs(),
        "source": "llanllm 主控本地接口（脱敏错误摘要）",
        "failure": failure,
    })
}

fn models_body(state: &AppState) -> serde_json::Value {
    let models: Vec<serde_json::Value> = state
        .db
        .list_models()
        .into_iter()
        .map(|m| {
            serde_json::json!({
                "name": m.name,
                "quant": m.quant,
                "size": m.size,
                "ready": m.status == "ok",
                "status": m.status,
            })
        })
        .collect();
    serde_json::json!({
        "sampled_at": now_secs(),
        "source": "llanllm 主控本地接口（不含文件路径）",
        "models": models,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    async fn get(port: u16, path: &str, token: Option<&str>) -> (u16, String) {
        let mut s = tokio::net::TcpStream::connect(("127.0.0.1", port))
            .await
            .expect("connect");
        let auth = token
            .map(|t| format!("X-LLan-Token: {t}\r\n"))
            .unwrap_or_default();
        let req = format!("GET {path} HTTP/1.1\r\nHost: 127.0.0.1\r\n{auth}Connection: close\r\n\r\n");
        s.write_all(req.as_bytes()).await.unwrap();
        let mut buf = Vec::new();
        s.read_to_end(&mut buf).await.unwrap();
        let text = String::from_utf8_lossy(&buf).into_owned();
        let code = text
            .lines()
            .next()
            .and_then(|l| l.split_whitespace().nth(1))
            .and_then(|c| c.parse().ok())
            .unwrap_or(0);
        let sep = "\r\n\r\n";
        let body = text
            .split_once(sep)
            .map(|x| x.1.to_string())
            .unwrap_or_default();
        (code, body)
    }

    #[tokio::test]
    async fn local_api_requires_token_and_returns_sampled_status() {
        let dir = std::env::temp_dir().join(format!("llan-mcp-api-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let db = crate::common::db::Db::open(&dir.join("master.db")).unwrap();
        let state = Arc::new(AppState::new(db));
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(serve_loop(listener, state, "tok".into()));

        let (code, _) = get(port, "/status", None).await;
        assert_eq!(code, 401);
        let (code, body) = get(port, "/status", Some("tok")).await;
        assert_eq!(code, 200);
        let v: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(v["source"], "llanllm 主控本地接口");
        assert!(v["sampled_at"].as_i64().unwrap() > 0);
        let (code2, body2) = get(port, "/nodes", Some("tok")).await;
        assert_eq!(code2, 200);
        let n: serde_json::Value = serde_json::from_str(&body2).unwrap();
        assert!(n["nodes"].is_array());
        let _ = std::fs::remove_dir_all(dir);
    }
}
