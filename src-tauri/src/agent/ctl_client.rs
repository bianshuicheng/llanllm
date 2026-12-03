//! 被控端控制客户端：主动连接主控 47891（出站，被控零入站防火墙）。
//!
//! - 未配对 + 有凭证（安装包注入的引导码 或 手动输入的 6 位 PIN）+ 已发现主控
//!   → 发起配对（PairHello → PairAck → AEAD PairProof → AEAD PairDone）
//!   凭证随 PairHello 明文携带指纹、密文帧证明持有本体，主控在库中核对
//! - 已配对 → 用 node_key 建立持久控制会话，接收主控指令并应答
//! - 断线自动重连（指数退避，上限 10s）

use crate::agent::state::AgentState;
use crate::common::crypto::{
    aead_open, aead_seal, derive_node_key, derive_session_keys, ecdh, random_bytes,
    random_ephemeral, Aead,
};
use crate::common::protocol::{
    read_frame, read_json_frame, write_frame, write_json_frame, CtlRequest, CtlResponse,
    HandshakeMsg,
};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::net::TcpStream;
use x25519_dalek::PublicKey;

const DIR_I2R: u8 = 0x01; // 发起方（被控）→ 应答方（主控）
const DIR_R2I: u8 = 0x02; // 应答方（主控）→ 发起方（被控）

pub async fn run_ctl_client(state: Arc<AgentState>) {
    let mut backoff = 2u64;
    let mut last_wait_log = Instant::now() - Duration::from_secs(60);
    let mut last_no_cred_log = Instant::now() - Duration::from_secs(60);
    loop {
        let paired = state.is_paired();
        let pin = if paired { None } else { state.peek_pending_pin() };
        let bootstrap = if paired { None } else { state.peek_bootstrap() };
        let candidates = state.master_candidates();
        state.set_ctl_connected(false);

        if candidates.is_empty() {
            if last_wait_log.elapsed() >= Duration::from_secs(10) {
                last_wait_log = Instant::now();
                let hint = state.addr_hint();
                state.conn_log(format!(
                    "尚未发现主控：已广播心跳，等待 UDP {} 应答；{}。可在下方「连接诊断」手动填写主控 IP。",
                    crate::common::protocol::DISCOVERY_PORT,
                    match hint {
                        Some((ip, p)) => format!("当前指定地址 {ip}:{p}"),
                        None => "当前未指定地址".to_string(),
                    }
                ));
            }
            tokio::time::sleep(Duration::from_secs(backoff)).await;
            backoff = (backoff * 2).min(10);
            continue;
        }

        let mut connected_this_round = false;
        for cand in &candidates {
            let addr = (cand.ip.clone(), cand.port);
            state.conn_log(format!(
                "尝试连接主控 {}:{}（来源：{}，此前连续失败 {} 次）",
                addr.0, addr.1, cand.source, cand.failures
            ));
            let result = if paired {
                ctl_session(&state, &addr).await
            } else {
                match (&bootstrap, &pin) {
                    (Some((tid, tok)), _) => {
                        try_pair(&state, &addr, tid.clone(), Some(tok.clone())).await
                    }
                    (_, Some(p)) => try_pair(&state, &addr, String::new(), Some(p.clone())).await,
                    _ => {
                        if last_no_cred_log.elapsed() >= Duration::from_secs(30) {
                            last_no_cred_log = Instant::now();
                            state.conn_log(
                                "未配对且没有可用凭证：请输入主控 PIN，或使用主控导出的被控端安装包",
                            );
                        }
                        tokio::time::sleep(Duration::from_secs(5)).await;
                        continue;
                    }
                }
            };
            state.set_ctl_connected(false);
            match result {
                Ok(()) => {
                    state.note_conn_success(
                        &addr,
                        if paired {
                            "控制会话正常结束"
                        } else {
                            "配对会话正常结束"
                        },
                    );
                    connected_this_round = true;
                    backoff = 2;
                    break;
                }
                Err(e) => {
                    state.note_conn_failure(&addr, &e);
                    // 已配对主控身份不符/被拒绝：不再尝试其它地址，避免误连别人的主控
                    if paired && (e.contains("身份不匹配") || e.contains("拒绝")) {
                        break;
                    }
                }
            }
        }
        if !connected_this_round {
            tokio::time::sleep(Duration::from_secs(backoff)).await;
            backoff = (backoff * 2).min(10);
        } else {
            // 会话结束立即重连（1s 退避，避免断线风暴）
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
    }
}

/// 主动配对：`secret` 为 Some 时放进 PIN 证明帧（引导码或 6 位 PIN）。
/// 配对成功后同一连接直接转为控制会话（keys 延续）。
async fn try_pair(
    state: &Arc<AgentState>,
    addr: &(String, u16),
    token_id: String,
    secret: Option<String>,
) -> Result<(), String> {
    let addr_str = format!("{}:{}", addr.0, addr.1);
    let mut stream = tokio::time::timeout(Duration::from_secs(5), TcpStream::connect(&addr_str))
        .await
        .map_err(|_| {
            format!(
                "连接主控 {addr_str} 超时（5 秒）：检查主控 IP 是否正确、主控端防火墙是否放行 TCP 47891、两台电脑是否同网段"
            )
        })?
        .map_err(|e| format!("连接 {addr_str} 失败：{}", connect_error_hint(&e)))?;

    let (sk, pk) = random_ephemeral();
    let salt = random_bytes(16);
    let gpu = state.gpu.clone();
    write_json_frame(
        &mut stream,
        &HandshakeMsg::PairHello {
            id: state.id.clone(),
            epk: hex::encode(pk.as_bytes()),
            salt: hex::encode(&salt),
            hostname: crate::common::sysinfo::hostname(),
            gpu: gpu.name.clone(),
            vram_total_mb: gpu.vram_total_mb,
            version: crate::common::sysinfo::app_version(),
            token_id,
        },
    )
    .await
    .map_err(|e| format!("发送 PairHello 失败: {e}"))?;

    let ack = read_json_frame::<HandshakeMsg>(&mut stream)
        .await
        .map_err(|e| format!("读取 PairAck 失败: {e}"))?;
    let (epk, _master_name, master_id) = match ack {
        HandshakeMsg::PairAck { epk, master_name, master_id } => (epk, master_name, master_id),
        HandshakeMsg::PairFail { reason } => return Err(reason),
        _ => return Err("主控应答异常".into()),
    };

    // 若已配对到其他主控则拒绝
    if let Some(cur) = state.master_id() {
        if cur != master_id {
            return Err("本机已配对到其他主控".into());
        }
    }

    let epk_bytes: [u8; 32] = hex::decode(&epk)
        .ok()
        .and_then(|v| v.try_into().ok())
        .ok_or("主控临时公钥格式错误")?;
    // salt 即本端生成的原始字节（线上是它的 hex 编码），无需再解码
    let peer = PublicKey::from(epk_bytes);
    let shared = ecdh(&sk, &peer);
    let mut salt_secret = salt;
    let secret = secret.unwrap_or_default();
    salt_secret.extend_from_slice(secret.as_bytes());
    let (k_i2r, k_r2i) = derive_session_keys(&shared, &salt_secret);

    // 凭证证明（AEAD，主控逐个核对凭证）
    let proof = HandshakeMsg::PairProof;
    let sealed = aead_seal(&k_i2r, 0, DIR_I2R, &serde_json::to_vec(&proof).unwrap(), b"pair");
    write_frame(&mut stream, &sealed)
        .await
        .map_err(|e| format!("发送凭证证明失败: {e}"))?;

    // 等待 PairDone（主控持有正确凭证才能产生）
    let sealed2 = read_frame(&mut stream)
        .await
        .map_err(|e| format!("等待配对确认失败: {e}"))?;
    let plain2 = aead_open(&k_r2i, 0, DIR_R2I, &sealed2, b"pair")?;
    let done: HandshakeMsg = serde_json::from_slice(&plain2)
        .map_err(|e| format!("配对确认解析失败: {e}"))?;
    let (done_master_id, done_master_name) = match done {
        HandshakeMsg::PairDone { master_id, master_name } => (master_id, master_name),
        _ => return Err("主控配对确认类型异常".into()),
    };

    let node_key = derive_node_key(&k_i2r);
    let ip = addr.0.clone();
    state.complete_pairing(&node_key, &done_master_id, &done_master_name, &ip)?;
    state.take_pending_pin();
    state.clear_bootstrap();
    state.push_ui_log(format!(
        "配对成功：主控「{done_master_name}」({ip})，node_key 已加密保存"
    ));

    // 配对成功后立即做两件事（不阻塞会话）：启动 rpc-server + 防火墙收紧
    {
        let st = Arc::clone(state);
        tauri::async_runtime::spawn(async move {
            let port = st.rpc_port_setting();
            let choice = st.device_choice();
            match st.rpc.ensure_running(port, &choice, st.compute_mode()) {
                Ok(true) => st.push_ui_log(format!("rpc-server 已启动（端口 {port}）")),
                Ok(false) => {}
                Err(e) => st.push_ui_log(format!("rpc-server 启动失败：{e}")),
            }
            st.emit_state();
            // auto 模式下启动自动选优监视（多显卡机器锁定独显）
            crate::agent::state::spawn_auto_gpu_pick(st);
        });
    }
    {
        let st = Arc::clone(state);
        let master_ips = vec![ip.clone()];
        tauri::async_runtime::spawn(async move {
            let first = master_ips.first().cloned().unwrap_or_default();
            if crate::agent::firewall::rpc_rule_scoped_ok(&first) {
                st.push_ui_log("防火墙规则已就绪（50052 仅允许主控访问）".to_string());
                return;
            }
            match crate::agent::firewall::apply_scoped_rules(&master_ips) {
                Ok(()) => st.push_ui_log(format!(
                    "防火墙规则已更新：50052 仅允许主控（{}）访问",
                    master_ips.join(", ")
                )),
                Err(e) => st.push_ui_log(format!(
                    "防火墙规则设置失败：{e}（若安装时已放行可忽略；主控可能无法连接本机 RPC）"
                )),
            }
            st.emit_state();
        });
    }

    // 同一连接转为控制会话（seq 从 1 继续）
    state.conn_log(format!("配对成功：主控「{done_master_name}」({ip})，控制通道建立"));
    state.note_conn_success(addr, "配对成功");
    state.set_ctl_connected(true);
    let r = serve_session(state, stream, Aead::new(k_i2r), Aead::new(k_r2i), 1, 1).await;
    state.set_ctl_connected(false);
    r
}

/// 已配对：用 node_key 建立持久控制会话
async fn ctl_session(state: &Arc<AgentState>, addr: &(String, u16)) -> Result<(), String> {
    let node_key = state.node_key().ok_or("未配对")?;
    let expect_master = state.master_id().ok_or("未配对")?;
    let addr_str = format!("{}:{}", addr.0, addr.1);

    let mut stream = tokio::time::timeout(Duration::from_secs(5), TcpStream::connect(&addr_str))
        .await
        .map_err(|_| {
            format!(
                "连接主控 {addr_str} 超时（5 秒）：检查主控 IP 是否正确、主控端防火墙是否放行 TCP 47891、两台电脑是否同网段"
            )
        })?
        .map_err(|e| format!("连接 {addr_str} 失败：{}", connect_error_hint(&e)))?;

    let (sk, pk) = random_ephemeral();
    let salt = random_bytes(16);
    write_json_frame(
        &mut stream,
        &HandshakeMsg::CtlHello {
            id: state.id.clone(),
            epk: hex::encode(pk.as_bytes()),
            salt: hex::encode(&salt),
        },
    )
    .await
    .map_err(|e| format!("发送 CtlHello 失败: {e}"))?;

    let ready = read_json_frame::<HandshakeMsg>(&mut stream)
        .await
        .map_err(|e| {
            eprintln!("[ctl-client] read CtlReady failed: {e}");
            format!("读取 CtlReady 失败: {e}")
        })?;
    let (epk, master_id) = match ready {
        HandshakeMsg::CtlReady { epk, master_id } => (epk, master_id),
        HandshakeMsg::CtlFail { reason } => {
            eprintln!("[ctl-client] master rejected session: {reason}");
            return Err(reason);
        }
        _ => {
            eprintln!("[ctl-client] unexpected handshake reply type");
            return Err("主控会话应答异常".into());
        }
    };
    if master_id != expect_master {
        eprintln!(
            "[ctl-client] master id mismatch: got {master_id}, expect {expect_master}"
        );
        return Err("主控身份不匹配".into());
    }

    let epk_bytes: [u8; 32] = hex::decode(&epk)
        .ok()
        .and_then(|v| v.try_into().ok())
        .ok_or("主控临时公钥格式错误")?;
    // salt 即本端生成的原始字节（线上是它的 hex 编码），无需再解码
    let peer = PublicKey::from(epk_bytes);
    let shared = ecdh(&sk, &peer);
    let mut salt2 = salt;
    salt2.extend_from_slice(&node_key);
    let (k_i2r, k_r2i) = derive_session_keys(&shared, &salt2);

    // 首条指令兼做双向认证（两端都必须持有 node_key）
    state.conn_log(format!("控制通道已建立：{}:{}", addr.0, addr.1));
    state.note_conn_success(addr, "控制会话已认证");
    state.set_ctl_connected(true);
    let r = serve_session(state, stream, Aead::new(k_i2r), Aead::new(k_r2i), 0, 0).await;
    state.set_ctl_connected(false);
    r
}

/// 把系统连接错误翻译成可执行的中文提示。
fn connect_error_hint(e: &std::io::Error) -> String {
    let s = e.to_string();
    let low = s.to_lowercase();
    let hint = if low.contains("refused") {
        "主控端口未监听：主控程序可能未启动，或控制端口不是 47891"
    } else if low.contains("timed out") || low.contains("timeout") {
        "超时：最常见是主控端 Windows 防火墙拦截入站 TCP 47891（需要放行本地子网），或 IP 不可达"
    } else if low.contains("unreachable") {
        "网络不可达：检查 IP 是否填错、是否在同一网段/VLAN"
    } else if low.contains("reset") {
        "连接被重置：可能被安全软件拦截，或主控端程序异常"
    } else {
        "网络错误"
    };
    format!("{s}（{hint}）")
}

/// 会话服务循环：收主控指令（R2I）→ dispatch → 应答（I2R）
async fn serve_session(
    state: &Arc<AgentState>,
    mut stream: TcpStream,
    send_aead: Aead,
    recv_aead: Aead,
    mut seq_tx: u64,
    mut seq_rx: u64,
) -> Result<(), String> {
    state.emit_state();
    loop {
        let frame = match read_frame(&mut stream).await {
            Ok(f) => f,
            Err(e) => {
                eprintln!("[ctl-client] read_frame error: {e}");
                return Err("连接已断开".into());
            }
        };
        let plain = recv_aead
            .open(seq_rx, DIR_R2I, &frame, b"ctl")
            .map_err(|e| format!("解密指令失败: {e}"))?;
        seq_rx += 1;
        let req: CtlRequest =
            serde_json::from_slice(&plain).map_err(|e| format!("指令解析失败: {e}"))?;
        let resp = dispatch(state, &req).await;
        let buf = serde_json::to_vec(&resp).map_err(|e| e.to_string())?;
        let sealed = send_aead.seal(seq_tx, DIR_I2R, &buf, b"ctl");
        seq_tx += 1;
        write_frame(&mut stream, &sealed)
            .await
            .map_err(|e| format!("发送应答失败: {e}"))?;
    }
}

/// 静默覆盖安装更新包（被控已是管理员，零 UAC、零卸载步骤）。
/// /UPDATE：NSIS 模板在 update 模式下跳过「卸载旧版」直接覆盖安装，
/// config.json / 配对数据全部保留，装完钩子自动重启新版本。
/// 返回 Err 时调用方回退 UAC 提权。
fn install_silently(path: &std::path::Path) -> Result<(), String> {
    use std::os::windows::process::CommandExt;
    use std::process::Command;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    const CREATE_BREAKAWAY_FROM_JOB: u32 = 0x0100_0000;
    let out = Command::new(path)
        .args(["/S", "/UPDATE"])
        .creation_flags(CREATE_NO_WINDOW | CREATE_BREAKAWAY_FROM_JOB)
        .output()
        .map_err(|e| format!("启动安装器失败: {e}"))?;
    if out.status.success() {
        Ok(())
    } else {
        Err(format!(
            "安装器退出码 {}",
            crate::common::elevate::explain_exit_code(out.status.code().unwrap_or(-1))
        ))
    }
}

async fn dispatch(state: &Arc<AgentState>, req: &CtlRequest) -> CtlResponse {
    let id = req.id.as_str();
    match req.method.as_str() {
        "ping" => CtlResponse::ok(id, serde_json::json!({
            "pong": true, "ts": chrono::Utc::now().timestamp()
        })),
        "whoami" => CtlResponse::ok(id, serde_json::json!({ "id": state.id })),
        "status" => {
            let (rpc_running, rpc_pid, rpc_uptime, rpc_port) = state.rpc.status();
            let free = state.refresh_vram_free();
            let st = crate::common::protocol::AgentStatus {
                rpc_running,
                rpc_pid,
                rpc_uptime_s: rpc_uptime,
                rpc_port,
                cache_bytes: state.cache_bytes(),
                gpu: state.gpu.name.clone(),
                vram_free_mb: free.or(state.gpu.vram_free_mb),
                vram_total_mb: state.gpu.vram_total_mb,
                version: crate::common::sysinfo::app_version(),
            };
            CtlResponse::ok(id, serde_json::to_value(st).unwrap_or_default())
        }
        "rpc.start" => {
            let port = req
                .params
                .get("port")
                .and_then(|v| v.as_u64())
                .map(|v| v as u16)
                .unwrap_or_else(|| state.rpc_port_setting());
            let choice = state.device_choice();
            match state.rpc.ensure_running(port, &choice, state.compute_mode()) {
                Ok(true) => CtlResponse::ok(id, serde_json::json!({"started": true, "port": port})),
                Ok(false) => CtlResponse::ok(id, serde_json::json!({"started": false, "port": port})),
                Err(e) => CtlResponse::err(id, 500, e),
            }
        }
        "rpc.stop" => match state.rpc.stop() {
            Ok(()) => CtlResponse::ok(id, serde_json::json!({"stopped": true})),
            Err(e) => CtlResponse::err(id, 500, e),
        },
        "rpc.restart" => {
            // CUDA 组件安装/移除后由主控触发，使 rpc-server 重新加载后端
            let port = state.rpc_port_setting();
            let _ = state.rpc.stop();
            std::thread::sleep(std::time::Duration::from_millis(700));
            let choice = state.device_choice();
            match state.rpc.ensure_running(port, &choice, state.compute_mode()) {
                Ok(_) => {
                    state.push_ui_log("rpc-server 已重启（CUDA 组件变更后生效）".into());
                    CtlResponse::ok(id, serde_json::json!({"restarted": true, "port": port}))
                }
                Err(e) => CtlResponse::err(id, 500, e),
            }
        }
        // 主控启动推理前调用：返回主控应拨号的本机地址与会话对端信息。
        // 主控优先使用真实连接 IP，避免心跳里多网卡 IP 顺序不稳定导致连错网卡。
        "rpc.targets" => {
            let free = state.refresh_vram_free();
            CtlResponse::ok(id, serde_json::json!({
                "rpc_port": state.rpc.port(),
                "ips": crate::common::sysinfo::local_ips(),
                "vram_free_mb": free.or(state.gpu.vram_free_mb),
            }))
        }
        "cache.info" => CtlResponse::ok(id, serde_json::json!({ "bytes": state.cache_bytes() })),
        // 完整诊断：rpc 日志 + GPU/后端/驱动探测（主控节点详情一键拉取）
        "diag.collect" => CtlResponse::ok(id, state.diag_json()),
        "cache.clear" => match state.clear_cache() {
            Ok(msg) => CtlResponse::ok(id, serde_json::json!(msg)),
            Err(e) => CtlResponse::err(id, 500, e),
        },
        "firewall.setup" => {
            let master_ips: Vec<String> = req
                .params
                .get("master_ips")
                .and_then(|v| v.as_array())
                .map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect())
                .unwrap_or_default();
            let legacy: Option<String> = req
                .params
                .get("master_ip")
                .and_then(|v| v.as_str().map(String::from));
            let mut ips = master_ips;
            if ips.is_empty() {
                if let Some(ip) = legacy {
                    if !ip.is_empty() {
                        ips.push(ip);
                    }
                }
            }
            if ips.is_empty() {
                return CtlResponse::err(id, 400, "缺少 master_ips");
            }
            let st = Arc::clone(state);
            tauri::async_runtime::spawn(async move {
                match crate::agent::firewall::apply_scoped_rules(&ips) {
                    Ok(()) => st.push_ui_log("防火墙规则已更新（仅主控可访问 50052）".to_string()),
                    Err(e) => st.push_ui_log(format!("防火墙规则失败：{e}")),
                }
                st.emit_state();
            });
            CtlResponse::ok(id, serde_json::json!({"started": true}))
        }
        // —— 开机自启（主控可远程控制） ——
        "autostart.get" => {
            CtlResponse::ok(id, serde_json::json!({ "enabled": crate::common::autostart::is_enabled() }))
        }
        "autostart.set" => {
            let Some(on) = req.params.get("enabled").and_then(|v| v.as_bool()) else {
                return CtlResponse::err(id, 400, "缺少 enabled");
            };
            match crate::common::autostart::set_enabled(on) {
                Ok(()) => {
                    state.push_ui_log(if on {
                        "已开启开机自启（主控指令）".into()
                    } else {
                        "已关闭开机自启（主控指令）".into()
                    });
                    CtlResponse::ok(id, serde_json::json!({"enabled": on}))
                }
                Err(e) => CtlResponse::err(id, 500, e),
            }
        }
        // —— 计算模式（主控远程控制） ——
        "compute.mode.get" => CtlResponse::ok(
            id,
            serde_json::json!({
                "mode": state.compute_mode(),
                "capability": crate::common::compute_mode::capability_score(),
            }),
        ),
        "compute.mode.set" => {
            let Some(mode) = req.params.get("mode").and_then(|v| v.as_i64()) else {
                return CtlResponse::err(id, 400, "缺少 mode");
            };
            state.set_compute_mode(mode);
            let port = state.rpc_port_setting();
            let _ = state.rpc.stop();
            let st = Arc::clone(state);
            tauri::async_runtime::spawn(async move {
                tokio::time::sleep(std::time::Duration::from_millis(800)).await;
                let choice = st.device_choice();
                match st.rpc.ensure_running(port, &choice, st.compute_mode()) {
                    Ok(_) => st.push_ui_log(format!(
                        "计算模式已切换为 {}，rpc-server 已重启",
                        crate::common::compute_mode::ComputeMode::from_i64(st.compute_mode()).label()
                    )),
                    Err(e) => st.push_ui_log(format!("切换计算模式重启失败：{e}")),
                }
                st.emit_state();
            });
            CtlResponse::ok(id, serde_json::json!({ "mode": mode }))
        }
        // —— 计算设备选择（主控可远程控制；两层映射：物理适配器 + 后端偏好） ——
        "gpu.list" | "device.list" => {
            let devices = state.rpc.devices();
            let adapters = crate::agent::rpc_runner::agent_adapters();
            CtlResponse::ok(id, serde_json::json!({
                "devices": devices,
                "adapters": adapters,
                "choice": state.device_choice(),
                "current": state.gpu_device(),
                "applied": state.rpc.last_applied(),
            }))
        }
        "gpu.set" | "device.set" => {
            // 新协议：{backend, index}；旧协议：{index}（Vulkan 语义）
            let backend = req
                .params
                .get("backend")
                .and_then(|v| v.as_str())
                .map(String::from);
            let index_i64 = req.params.get("index").and_then(|v| v.as_i64());
            let index = index_i64.and_then(|v| (v >= 0).then_some(v as usize));
            match (backend, index) {
                (Some(b), Some(i)) => {
                    let devices = state.rpc.devices();
                    let adapters = crate::agent::rpc_runner::agent_adapters();
                    let Some(d) = devices
                        .iter()
                        .find(|d| d.backend.eq_ignore_ascii_case(&b) && d.index == i)
                    else {
                        return CtlResponse::err(id, 400, format!("设备 {b}{i} 不在当前枚举列表"));
                    };
                    let choice = match crate::common::device::match_adapter(d, &adapters) {
                        Some(a) => crate::common::device::DeviceChoice::pinned_to(
                            a,
                            Some(d.backend.clone()),
                        ),
                        None => crate::common::device::DeviceChoice {
                            backend: Some(d.backend.clone()),
                            adapter: None,
                            pinned: true,
                            pending_reason: Some(format!(
                                "无法把「{}」关联到物理显卡，只能锁定后端；设备重排后索引可能变化。",
                                d.name
                            )),
                        },
                    };
                    if let Err(e) = state.set_device_choice(choice.clone()) {
                        return CtlResponse::err(id, 500, e);
                    }
                    let port = state.rpc_port_setting();
                    let _ = state.rpc.stop();
                    let st = Arc::clone(state);
                    let note = format!("{} {}", d.backend, d.name);
                    let choice2 = choice.clone();
                    tauri::async_runtime::spawn(async move {
                        tokio::time::sleep(std::time::Duration::from_millis(800)).await;
                        match st.rpc.ensure_running(port, &choice2, st.compute_mode()) {
                            Ok(_) => st.push_ui_log(format!(
                                "计算设备已切换为 {note}，rpc-server 已重启"
                            )),
                            Err(e) => st.push_ui_log(format!("切换计算设备重启失败：{e}")),
                        }
                        st.emit_state();
                    });
                    CtlResponse::ok(id, serde_json::json!({"choice": choice}))
                }
                (Some(b), None) => {
                    // 只锁后端（不指定具体设备）
                    let choice = crate::common::device::DeviceChoice {
                        backend: Some(b.clone()),
                        adapter: None,
                        pinned: true,
                        pending_reason: Some(
                            "仅锁定后端，未指定物理显卡；多卡时由运行时选择。".into(),
                        ),
                    };
                    if let Err(e) = state.set_device_choice(choice.clone()) {
                        return CtlResponse::err(id, 500, e);
                    }
                    let port = state.rpc_port_setting();
                    let _ = state.rpc.stop();
                    let st = Arc::clone(state);
                    let choice2 = choice.clone();
                    tauri::async_runtime::spawn(async move {
                        tokio::time::sleep(std::time::Duration::from_millis(800)).await;
                        match st.rpc.ensure_running(port, &choice2, st.compute_mode()) {
                            Ok(_) => st.push_ui_log(format!("已锁定 {b} 后端，rpc-server 已重启")),
                            Err(e) => st.push_ui_log(format!("切换后端重启失败：{e}")),
                        }
                        st.emit_state();
                    });
                    CtlResponse::ok(id, serde_json::json!({"choice": choice}))
                }
                (None, Some(_)) | (None, None) => {
                    // 旧协议只有 Vulkan 索引（-1=自动）
                    let idx = index_i64.unwrap_or(-1);
                    state.set_gpu_device(idx);
                    let choice = state.device_choice();
                    let port = state.rpc_port_setting();
                    let _ = state.rpc.stop();
                    let st = Arc::clone(state);
                    tauri::async_runtime::spawn(async move {
                        tokio::time::sleep(std::time::Duration::from_millis(800)).await;
                        match st.rpc.ensure_running(port, &choice, st.compute_mode()) {
                            Ok(_) => st.push_ui_log(format!(
                                "计算 GPU 已切换（{}），rpc-server 已重启",
                                if idx >= 0 {
                                    format!("Vulkan#{idx}")
                                } else {
                                    "自动".to_string()
                                }
                            )),
                            Err(e) => st.push_ui_log(format!("切换 GPU 重启失败：{e}")),
                        }
                        st.emit_state();
                    });
                    CtlResponse::ok(id, serde_json::json!({"applied": idx}))
                }
            }
        }
        "device.auto" => {
            let choice = crate::common::device::DeviceChoice::auto();
            if let Err(e) = state.set_device_choice(choice.clone()) {
                return CtlResponse::err(id, 500, e);
            }
            let port = state.rpc_port_setting();
            let _ = state.rpc.stop();
            let st = Arc::clone(state);
            let choice2 = choice.clone();
            tauri::async_runtime::spawn(async move {
                tokio::time::sleep(std::time::Duration::from_millis(800)).await;
                match st.rpc.ensure_running(port, &choice2, st.compute_mode()) {
                    Ok(_) => st.push_ui_log("计算设备已恢复自动选择，rpc-server 已重启".into()),
                    Err(e) => st.push_ui_log(format!("恢复自动选择重启失败：{e}")),
                }
                st.emit_state();
            });
            CtlResponse::ok(id, serde_json::json!({"choice": choice}))
        }
        // —— CUDA 可选组件（仅已认证主控可调用；下载必须用户明确触发） ——
        "cuda.status" => CtlResponse::ok(id, state.cuda.status_json(state)),
        "cuda.permission.set" => {
            let Some(allowed) = req.params.get("allowed").and_then(|v| v.as_bool()) else {
                return CtlResponse::err(id, 400, "缺少 allowed");
            };
            state.cuda.set_allowed(state, allowed);
            CtlResponse::ok(id, state.cuda.status_json(state))
        }
        "cuda.download" => {
            let want = req
                .params
                .get("component_id")
                .and_then(|v| v.as_str())
                .unwrap_or_default();
            match state.cuda.start_download(state, Some(want)) {
                Ok(msg) => CtlResponse::ok(id, serde_json::json!({"started": true, "message": msg})),
                Err(e) => CtlResponse::err(id, 409, e),
            }
        }
        "cuda.cancel" => CtlResponse::ok(
            id,
            serde_json::json!({"message": state.cuda.cancel(state)}),
        ),
        "cuda.activate" => match state.cuda.activate(state) {
            Ok(msg) => CtlResponse::ok(id, serde_json::json!({"message": msg})),
            Err(e) => CtlResponse::err(id, 409, e),
        },
        "cuda.remove" => match state.cuda.remove(state) {
            Ok(msg) => CtlResponse::ok(id, serde_json::json!({"message": msg})),
            Err(e) => CtlResponse::err(id, 409, e),
        },
        "cuda.relay.begin" => {
            let component_id = req
                .params
                .get("component_id")
                .and_then(|v| v.as_str())
                .unwrap_or_default();
            let size = req.params.get("size").and_then(|v| v.as_u64()).unwrap_or(0);
            match state.cuda.relay_begin(state, component_id, size) {
                Ok(v) => CtlResponse::ok(id, v),
                Err(e) => CtlResponse::err(id, 409, e),
            }
        }
        "cuda.relay.chunk" => {
            let Some(data) = req.params.get("data").and_then(|v| v.as_str()) else {
                return CtlResponse::err(id, 400, "缺少 data");
            };
            match state.cuda.relay_chunk(state, data) {
                Ok(written) => CtlResponse::ok(id, serde_json::json!({"written": written})),
                Err(e) => CtlResponse::err(id, 500, e),
            }
        }
        "cuda.relay.commit" => match state.cuda.relay_commit(state) {
            Ok(v) => CtlResponse::ok(id, v),
            Err(e) => CtlResponse::err(id, 500, e),
        },
        "cuda.relay.abort" => {
            state.cuda.abort_relay("主控中止了转发（断点保留）");
            CtlResponse::ok(id, serde_json::json!({"aborted": true}))
        }
        // —— 被控端更新：主控分块推送安装包（走本加密通道，每块 ≤512KB） ——
        "update.begin" => {
            let Some(size) = req.params.get("size").and_then(|v| v.as_u64()) else {
                return CtlResponse::err(id, 400, "缺少 size");
            };
            // v0.1.15 安装包含 CUDA cublas，体积可达 ~1GB
            if size == 0 || size > 1900 * 1024 * 1024 {
                return CtlResponse::err(id, 400, "安装包大小异常");
            }
            let dir = crate::common::paths::app_dir().join("update");
            if let Err(e) = std::fs::create_dir_all(&dir) {
                return CtlResponse::err(id, 500, format!("创建更新目录失败: {e}"));
            }
            let path = dir.join("agent-installer.exe");
            let file = match std::fs::File::create(&path) {
                Ok(f) => f,
                Err(e) => return CtlResponse::err(id, 500, format!("创建更新文件失败: {e}")),
            };
            *state.update_rx.lock().unwrap() = Some(crate::agent::state::UpdateSession {
                file,
                path,
                size,
                written: 0,
            });
            state.push_ui_log(format!("开始接收主控推送的更新包（{size} 字节）…"));
            CtlResponse::ok(id, serde_json::json!({"started": true, "size": size}))
        }
        "update.chunk" => {
            let Some(data_b64) = req.params.get("data").and_then(|v| v.as_str()) else {
                return CtlResponse::err(id, 400, "缺少 data");
            };
            let mut guard = state.update_rx.lock().unwrap();
            let Some(session) = guard.as_mut() else {
                return CtlResponse::err(id, 409, "未开始更新会话（先 update.begin）");
            };
            use base64::Engine as _;
            let bytes = match base64::engine::general_purpose::STANDARD.decode(data_b64) {
                Ok(b) => b,
                Err(e) => return CtlResponse::err(id, 400, format!("数据解码失败: {e}")),
            };
            if session.written + bytes.len() as u64 > session.size {
                return CtlResponse::err(id, 400, "数据超出声明大小");
            }
            use std::io::Write;
            if let Err(e) = session.file.write_all(&bytes) {
                return CtlResponse::err(id, 500, format!("写入更新文件失败: {e}"));
            }
            session.written += bytes.len() as u64;
            CtlResponse::ok(id, serde_json::json!({"written": session.written}))
        }
        "update.commit" => {
            let session = match state.update_rx.lock().unwrap().take() {
                Some(s) => s,
                None => return CtlResponse::err(id, 409, "无进行中的更新会话"),
            };
            if session.written != session.size {
                return CtlResponse::err(
                    id,
                    400,
                    format!("接收不完整（{}/{} 字节），更新中止", session.written, session.size),
                );
            }
            let path = session.path.clone();
            state.push_ui_log("更新包接收完成，正在静默安装并自动重启（无需确认）…".into());
            // 被控端 manifest 为 requireAdministrator：本进程已是管理员，
            // 直接静默安装（零 UAC）。/UPDATE：跳过卸载直接覆盖安装，零窗口。
            // 安装器必须 breakaway 脱离本进程的 Job Object——它会 RmShutdown
            // 杀掉被控，job 关闭时若安装器还在 job 内会被一起杀掉。
            // 回退路径同样带 /S /UPDATE：不带参数启动 NSIS 安装器会弹完整向导！
            tauri::async_runtime::spawn_blocking(move || {
                match install_silently(&path) {
                    Ok(()) => {}
                    Err(direct_err) => {
                        eprintln!("[update] 直接安装失败({direct_err})，回退 UAC 提权");
                        if let Err(e) = crate::common::elevate::run_elevated_program(
                            &path,
                            &["/S", "/UPDATE"],
                            "更新被控端",
                        ) {
                            eprintln!("[update] 提权安装失败: {e}");
                        }
                    }
                }
            });
            CtlResponse::ok(id, serde_json::json!({"started": true}))
        }
        "update.abort" => {
            if let Some(session) = state.update_rx.lock().unwrap().take() {
                let _ = std::fs::remove_file(&session.path);
            }
            state.push_ui_log("主控取消了更新推送".into());
            CtlResponse::ok(id, serde_json::json!({"aborted": true}))
        }
        other => CtlResponse::err(id, 404, format!("未知指令: {other}")),
    }
}
