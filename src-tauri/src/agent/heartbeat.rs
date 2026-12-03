//! UDP 心跳广播：向本机每个网段的广播地址发送本机信息（HMAC 签名，每 2 秒），
//! 并监听主控的单播「存在应答」——被控由此得知主控 IP 并主动发起控制连接。
//! （UDP 出站后的回包走有状态放行，被控端无需任何防火墙规则。）
//!
//! 只发 255.255.255.255 在多网卡机器（虚拟机/VPN/WSL）上常被路由到默认网卡，
//! 导致真实局域网里的主控收不到心跳——因此按网段做定向广播，每个网段都发。
//!
//! 连接日志：所有与主控发现/连接相关的事件写入 `agent-connection.log`
//! （界面「连接诊断」可查看/复制），用于排查主控收不到广播、防火墙、跨网段等问题。

use crate::agent::state::AgentState;
use crate::common::protocol::{
    verify_presence, HeartbeatBase, HeartbeatSigned, PresenceSigned, DISCOVERY_PORT, PROTO_VERSION,
};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::net::UdpSocket;

pub async fn run_heartbeat(state: Arc<AgentState>) {
    let sock = match UdpSocket::bind(("0.0.0.0", 0)).await {
        Ok(s) => s,
        Err(e) => {
            state.conn_log(format!("心跳 socket 创建失败：{e}（无法发现主控）"));
            return;
        }
    };
    if sock.set_broadcast(true).is_err() {
        state.conn_log("设置 UDP 广播失败（可能被系统策略阻止）".into());
    }

    let ctl_port = crate::common::protocol::CONTROL_PORT;
    let hint = state.addr_hint();
    state.conn_log(format!(
        "心跳启动：本机 IP {:?}；广播目标 {:?}；发现端口 UDP {}；{}",
        crate::common::sysinfo::local_ips(),
        crate::common::sysinfo::broadcast_targets()
            .iter()
            .map(|a| a.to_string())
            .collect::<Vec<_>>(),
        DISCOVERY_PORT,
        match &hint {
            Some((ip, p)) => format!("安装包/手动指定的主控 {ip}:{p}"),
            None => "尚无指定主控地址（等待广播发现）".to_string(),
        }
    ));

    let mut send_count: u64 = 0;
    let mut last_err_log: HashMap<String, Instant> = HashMap::new();
    let mut last_presence_log: Option<Instant> = None;
    let mut last_no_reply_log = Instant::now() - Duration::from_secs(60);
    let mut hint_mismatch_logged = false;

    loop {
        let master_id = state.master_id();
        // 监控采样：CPU/内存/网络 + GPU 实时值（NVIDIA 有利用率；核显为 None）
        let (m, g) = state.refresh_metrics();
        let hb = HeartbeatBase {
            v: PROTO_VERSION,
            kind: "hb".into(),
            id: state.id.clone(),
            hostname: crate::common::sysinfo::hostname(),
            ips: crate::common::sysinfo::local_ips(),
            gpu: state.gpu.name.clone(),
            vram_free_mb: g.mem_free_mb.or(state.gpu.vram_free_mb),
            vram_total_mb: state.gpu.vram_total_mb,
            gpu_kind: state.gpu.kind.clone(),
            vram_shared_mb: state.gpu.vram_shared_mb,
            gpu_util_pct: g.util_pct,
            gpu_mem_used_mb: g.mem_used_mb,
            compute_backend: state.rpc.backend_summary(),
            version: crate::common::sysinfo::app_version(),
            master_id: master_id.clone(),
            rpc_port: state.rpc.port(),
            ctl_port,
            cpu_pct: Some(m.cpu_pct),
            mem_used_mb: Some(m.mem_used_mb),
            mem_total_mb: Some(m.mem_total_mb),
            net_rx_bps: Some(m.net_rx_bps),
            net_tx_bps: Some(m.net_tx_bps),
            ts: chrono::Utc::now().timestamp(),
        };
        let signed = HeartbeatSigned {
            sig: crate::common::protocol::sign_heartbeat_base(&hb),
            base: hb,
        };
        let targets = crate::common::sysinfo::broadcast_targets();
        match serde_json::to_vec(&signed) {
            Ok(buf) => {
                send_count += 1;
                // 多网卡：每个网段各发一份（255.255.255.255 + 各定向广播）
                for target in &targets {
                    if let Err(e) = sock.send_to(&buf, target).await {
                        let key = target.to_string();
                        let now = Instant::now();
                        let due = last_err_log
                            .get(&key)
                            .map(|t| now.duration_since(*t) > Duration::from_secs(60))
                            .unwrap_or(true);
                        if due {
                            last_err_log.insert(key.clone(), now);
                            state.conn_log(format!(
                                "心跳发送失败（{key}）：{e}。该网段主控将收不到本机广播。"
                            ));
                        }
                    }
                }
            }
            Err(e) => state.conn_log(format!("心跳序列化失败：{e}")),
        }

        // 监听主控的存在应答（UDP 回包，最多等 600ms）
        let mut buf = vec![0u8; 2048];
        let mut got_presence = false;
        while let Ok(Ok((n, src))) =
            tokio::time::timeout(Duration::from_millis(600), sock.recv_from(&mut buf)).await
        {
            let p = match serde_json::from_slice::<PresenceSigned>(&buf[..n]) {
                Ok(p) => p,
                Err(_) => {
                    // 可能是别的程序的 UDP 包，不必每 2 秒刷屏
                    if last_presence_log
                        .map(|t| t.elapsed() > Duration::from_secs(60))
                        .unwrap_or(true)
                    {
                        state.conn_log(format!(
                            "收到无法解析的 UDP 包（来自 {src}，{n} 字节）——不是本程序主控应答"
                        ));
                    }
                    continue;
                }
            };
            if p.base.kind != "presence" || p.base.v != PROTO_VERSION {
                if last_presence_log
                    .map(|t| t.elapsed() > Duration::from_secs(60))
                    .unwrap_or(true)
                {
                    state.conn_log(format!(
                        "忽略 {src} 的应答：协议版本不匹配（本机 v{}，对方 kind={} v={}）",
                        PROTO_VERSION, p.base.kind, p.base.v
                    ));
                }
                continue;
            }
            if !verify_presence(&p) {
                if last_presence_log
                    .map(|t| t.elapsed() > Duration::from_secs(60))
                    .unwrap_or(true)
                {
                    state.conn_log(format!(
                        "忽略 {src} 的应答：HMAC 校验失败（对方不是持有共享密钥的主控）"
                    ));
                }
                continue;
            }
            let now = chrono::Utc::now().timestamp();
            if (p.base.ts - now).abs() > 120 {
                if last_presence_log
                    .map(|t| t.elapsed() > Duration::from_secs(60))
                    .unwrap_or(true)
                {
                    state.conn_log(format!(
                        "忽略 {src} 的应答：时间偏差过大（本机 {}，主控 {}）——请同步两台电脑时间",
                        now, p.base.ts
                    ));
                }
                continue;
            }
            // 已配对时只接受已配对主控的应答
            if let Some(cur) = &master_id {
                if &p.base.master_id != cur {
                    if last_presence_log
                        .map(|t| t.elapsed() > Duration::from_secs(60))
                        .unwrap_or(true)
                    {
                        state.conn_log(format!(
                            "忽略其它主控应答 {src}（master_id={}）：本机已配对 {}",
                            p.base.master_id, cur
                        ));
                    }
                    continue;
                }
            }
            got_presence = true;
            let first_or_due = last_presence_log
                .map(|t| t.elapsed() > Duration::from_secs(30))
                .unwrap_or(true);
            if first_or_due {
                last_presence_log = Some(Instant::now());
                state.conn_log(format!(
                    "收到主控应答：master_id={} @ {}（控制端口 {}）；已加入连接候选",
                    p.base.master_id,
                    src.ip(),
                    p.base.ctl_port
                ));
            }
            if !hint_mismatch_logged {
                if let Some((hint_ip, _)) = state.addr_hint() {
                    if hint_ip != src.ip().to_string() {
                        hint_mismatch_logged = true;
                        state.conn_log(format!(
                            "注意：指定/注入的主控地址 {hint_ip} 与广播应答来源 {} 不一致；将优先尝试指定地址，失败后自动改用应答地址",
                            src.ip()
                        ));
                    }
                }
            }
            state.note_presence(&p.base.master_id, &src.ip().to_string(), p.base.ctl_port);
        }

        // 一段时间没收到应答：给出可执行的排查提示（每 20 秒最多一次）
        let ago = state.last_presence_ago_s();
        if !got_presence
            && ago.map(|s| s > 15).unwrap_or(true)
            && last_no_reply_log.elapsed() > Duration::from_secs(20)
        {
            last_no_reply_log = Instant::now();
            state.conn_log(format!(
                "等待主控应答：已发送 {} 轮广播到 {:?}，{}。排查顺序：① 主控端防火墙入站 UDP {} / TCP {} 是否放行（本程序规则只放行本地子网）；② 两台电脑是否同一网段/VLAN（跨网段广播不通）；③ 主控是否正在运行。若广播不通，可在下方「连接诊断」手动填写主控 IP。",
                send_count,
                targets.iter().map(|a| a.to_string()).collect::<Vec<_>>(),
                match ago {
                    Some(s) => format!("最近一次应答在 {s} 秒前"),
                    None => "本次运行还未收到过应答".to_string(),
                },
                DISCOVERY_PORT,
                ctl_port
            ));
        }

        tokio::time::sleep(Duration::from_secs(2)).await;
    }
}
