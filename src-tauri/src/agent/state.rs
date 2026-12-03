//! 被控端运行时状态：身份、配对信息、RPC 看护、缓存。

use crate::agent::rpc_runner::RpcRunner;
use crate::common::db::Db;
use crate::common::device::DeviceChoice;
use crate::common::paths;
use crate::common::sysinfo::{gpu_live_metrics, GpuInfo, MetricsCollector};
use std::collections::HashMap;
use std::io::Write;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU16, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

pub struct AgentState {
    pub db: Db,
    pub id: String,
    pub gpu: GpuInfo,
    pub rpc: std::sync::Arc<RpcRunner>,
    /// CUDA 可选组件（许可/下载/转发/安装状态）
    pub cuda: std::sync::Arc<crate::agent::cuda::AgentCuda>,
    node_key: Mutex<Option<[u8; 32]>>,
    master_id: Mutex<Option<String>>,
    master_name: Mutex<Option<String>>,
    master_ip: Mutex<Option<String>>,
    pending_pin: Mutex<Option<(String, Instant)>>,
    /// 安装包注入的引导码：(指纹, 引导码本体)。配对握手时随 PairHello 上送。
    /// 长期有效（可被主控作废），不设本地 TTL。
    bootstrap: Mutex<Option<(String, String)>>,
    rpc_port_setting: AtomicU16,
    /// 旧版计算 GPU 选择（Vulkan 索引，-1=自动）；仅用于迁移
    gpu_device: AtomicI64,
    /// 两层设备选择：物理适配器 + 后端偏好（持久化为 JSON）
    device_choice: Mutex<DeviceChoice>,
    /// 本次运行是否已完成一次「枚举→按选择重启」核对
    reconcile_done: std::sync::atomic::AtomicBool,
    /// 计算模式：0 自动 / 1 CPU / 2 GPU
    compute_mode: AtomicI64,
    ui_logs: Mutex<Vec<String>>,
    app: Mutex<Option<tauri::AppHandle>>,
    /// 广播发现到的主控：master_id → (ip, ctl_port)
    discovered: Mutex<HashMap<String, (String, u16)>>,
    /// 主控地址提示：手动填写优先，其次安装包注入（未配对时使用）
    addr_hint: Mutex<Option<(String, u16)>>,
    /// 每个主控地址的连续失败次数（用于提示失联后改用其它候选）
    conn_failures: Mutex<HashMap<String, u32>>,
    /// 最近一次连接错误（毫秒时间戳 + 文本，界面诊断展示）
    last_conn_error: Mutex<Option<(i64, String)>>,
    /// 最近一次收到主控 UDP 应答的时间（毫秒时间戳）
    last_presence_at: Mutex<Option<i64>>,
    /// 控制通道当前是否已建立（界面显示）
    ctl_connected: AtomicBool,
    /// 连接事件日志文件（持久化，重启后仍可查看）
    conn_log_path: PathBuf,
    /// 节点监控采集器（CPU/内存/网络速率；heartbeat 每 2s 快照一次）
    metrics: Mutex<MetricsCollector>,
    /// 最近一次 GPU 实时指标（NVIDIA 有值；核显为 None）
    gpu_live: Mutex<Option<crate::common::sysinfo::GpuLive>>,
    /// 进行中的更新接收会话（主控经控制通道推送安装包）
    pub update_rx: Mutex<Option<UpdateSession>>,
}

/// 主控推送的更新安装包接收状态（顺序分块追加写入）
pub struct UpdateSession {
    pub file: std::fs::File,
    pub path: PathBuf,
    pub size: u64,
    pub written: u64,
}

/// 一个待尝试的主控地址。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MasterCandidate {
    pub ip: String,
    pub port: u16,
    /// 候选来源（界面/日志用）：安装包/手动指定、广播发现、配对记录
    pub source: String,
    pub failures: u32,
}

/// 纯函数：主控连接候选排序（单元测试覆盖）。
pub fn rank_master_candidates(
    paired: bool,
    paired_master_id: Option<&str>,
    saved: Option<(&str, u16)>,
    hint: Option<(&str, u16)>,
    discovered: &[(String, String, u16)],
    failures: &HashMap<String, u32>,
) -> Vec<MasterCandidate> {
    fn fail(failures: &HashMap<String, u32>, ip: &str, port: u16) -> u32 {
        *failures.get(&format!("{ip}:{port}")).unwrap_or(&0)
    }
    let mut out: Vec<MasterCandidate> = Vec::new();
    let mut push = |ip: &str, port: u16, source: &str| {
        let ip = ip.trim();
        if ip.is_empty() || port == 0 {
            return;
        }
        if out.iter().any(|c| c.ip == ip && c.port == port) {
            return;
        }
        out.push(MasterCandidate {
            ip: ip.to_string(),
            port,
            source: source.to_string(),
            failures: fail(failures, ip, port),
        });
    };

    let mut disc: Vec<(String, String, u16)> = discovered.to_vec();
    disc.sort_by_key(|(id, ip, port)| (fail(failures, ip, *port), id.clone()));

    if paired {
        if let Some(mid) = paired_master_id {
            if let Some((_, ip, port)) = disc.iter().find(|(id, _, _)| id.as_str() == mid) {
                push(ip, *port, "发现（已配对主控）");
            }
        }
        if let Some((ip, port)) = saved {
            push(ip, port, "配对记录");
        }
        // 已配对：不主动尝试其它主控（避免误连），只保留本主控的候选
        if let Some((ip, port)) = hint {
            push(ip, port, "地址提示");
        }
    } else {
        if let Some((ip, port)) = hint {
            if fail(failures, ip, port) < 2 {
                push(ip, port, "安装包/手动指定");
            }
        }
        for (_, ip, port) in disc {
            push(&ip, port, "广播发现");
        }
        if let Some((ip, port)) = hint {
            push(ip, port, "安装包/手动指定（重试）");
        }
        if let Some((ip, port)) = saved {
            push(ip, port, "历史配对记录");
        }
    }
    out
}

fn tail_lines(path: &std::path::Path, n: usize) -> Vec<String> {
    let Ok(text) = std::fs::read_to_string(path) else {
        return Vec::new();
    };
    let mut v: Vec<String> = text.lines().rev().take(n).map(|s| s.to_string()).collect();
    v.reverse();
    v
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

const PIN_TTL: Duration = Duration::from_secs(300);
const UI_LOG_CAP: usize = 200;

impl AgentState {
    pub fn load(db: Db) -> Result<Self, String> {
        let id = db.get_setting("agent_id").unwrap_or_else(|| {
            let id = uuid::Uuid::new_v4().to_string();
            let _ = db.set_setting("agent_id", &id);
            id
        });
        let node_key = load_node_key();
        let master_id = db.get_setting("master_id");
        let master_name = db.get_setting("master_name");
        let master_ip = db.get_setting("master_ip");
        let rpc_port = db
            .get_setting("rpc_port")
            .and_then(|s| s.parse::<u16>().ok())
            .unwrap_or(crate::common::protocol::RPC_PORT_DEFAULT);

        let gpu_device = db
            .get_setting("gpu_device_index")
            .and_then(|s| s.parse::<i64>().ok())
            .unwrap_or(-1);
        let device_choice = db
            .get_setting("device_choice_json")
            .and_then(|s| serde_json::from_str::<DeviceChoice>(&s).ok())
            .unwrap_or_else(DeviceChoice::auto);
        let compute_mode = db
            .get_setting("compute_mode")
            .and_then(|s| s.parse::<i64>().ok())
            .unwrap_or(0);
        // 手动指定的主控地址优先于安装包注入；未配对时用它绕过广播隔离
        let manual_ip = db
            .get_setting("manual_master_ip")
            .filter(|s| !s.trim().is_empty());
        let manual_port = db
            .get_setting("manual_master_port")
            .and_then(|s| s.parse::<u16>().ok())
            .filter(|p| *p > 0)
            .unwrap_or(crate::common::protocol::CONTROL_PORT);
        let addr_hint = manual_ip.map(|ip| (ip, manual_port));
        let conn_log_path = paths::data_dir().join("agent-connection.log");
        let cuda_allowed = db
            .get_setting("cuda_download_allowed")
            .map(|s| s == "true")
            .unwrap_or(false);

        Ok(AgentState {
            db,
            id,
            gpu: crate::common::sysinfo::gpu_info(),
            rpc: std::sync::Arc::new(RpcRunner::new()),
            cuda: std::sync::Arc::new(crate::agent::cuda::AgentCuda::new(cuda_allowed)),
            node_key: Mutex::new(node_key),
            master_id: Mutex::new(master_id),
            master_name: Mutex::new(master_name),
            master_ip: Mutex::new(master_ip),
            pending_pin: Mutex::new(None),
            bootstrap: Mutex::new(None),
            rpc_port_setting: AtomicU16::new(rpc_port),
            gpu_device: AtomicI64::new(gpu_device),
            device_choice: Mutex::new(device_choice),
            reconcile_done: std::sync::atomic::AtomicBool::new(false),
            compute_mode: AtomicI64::new(compute_mode),
            ui_logs: Mutex::new(Vec::new()),
            app: Mutex::new(None),
            discovered: Mutex::new(HashMap::new()),
            addr_hint: Mutex::new(addr_hint),
            conn_failures: Mutex::new(HashMap::new()),
            last_conn_error: Mutex::new(None),
            last_presence_at: Mutex::new(None),
            ctl_connected: AtomicBool::new(false),
            conn_log_path,
            metrics: Mutex::new(MetricsCollector::default()),
            gpu_live: Mutex::new(None),
            update_rx: Mutex::new(None),
        })
    }

    pub fn set_app(&self, app: tauri::AppHandle) {
        *self.app.lock().unwrap() = Some(app);
        self.emit_state();
    }

    pub fn emit_state(&self) {
        if let Some(app) = self.app.lock().unwrap().as_ref() {
            use tauri::Emitter;
            let _ = app.emit("agent-state", self.status_view());
        }
    }

    pub fn push_ui_log(&self, line: String) {
        let mut logs = self.ui_logs.lock().unwrap();
        logs.push(line);
        if logs.len() > UI_LOG_CAP {
            let overflow = logs.len() - UI_LOG_CAP;
            logs.drain(..overflow);
        }
        drop(logs);
        self.emit_state();
    }

    // —— 配对 ——

    pub fn submit_pending_pin(&self, pin: &str) -> Result<(), String> {
        if pin.len() != 6 || !pin.bytes().all(|b| b.is_ascii_digit()) {
            return Err("PIN 必须是 6 位数字".into());
        }
        if self.is_paired() {
            return Err("本机已配对，请先在下方「解除配对」".into());
        }
        *self.pending_pin.lock().unwrap() =
            Some((pin.to_string(), Instant::now() + PIN_TTL));
        self.push_ui_log("已记录 PIN，等待主控发起配对…（5 分钟内有效）".into());
        Ok(())
    }

    pub fn take_pending_pin(&self) -> Option<String> {
        let mut p = self.pending_pin.lock().unwrap();
        match p.as_ref() {
            Some((pin, exp)) if *exp > Instant::now() => Some(pin.clone()),
            Some(_) => {
                *p = None;
                None
            }
            None => None,
        }
    }

    /// 查看（不消费）待配对 PIN
    pub fn peek_pending_pin(&self) -> Option<String> {
        let p = self.pending_pin.lock().unwrap();
        match p.as_ref() {
            Some((pin, exp)) if *exp > Instant::now() => Some(pin.clone()),
            _ => None,
        }
    }

    /// 安装包注入的主控地址（未配对时的优先候选）
    pub fn set_addr_hint(&self, ip: &str, port: u16) {
        let ip = ip.trim();
        if ip.is_empty() || port == 0 {
            return;
        }
        *self.addr_hint.lock().unwrap() = Some((ip.to_string(), port));
        self.conn_log(format!("主控地址提示：{ip}:{port}（来自安装包/手动设置）"));
    }

    pub fn addr_hint(&self) -> Option<(String, u16)> {
        self.addr_hint.lock().unwrap().clone()
    }

    pub fn clear_addr_hint(&self) {
        *self.addr_hint.lock().unwrap() = None;
    }

    /// 手动指定主控地址：持久化，并立即作为第一候选重连。
    pub fn set_manual_master(&self, ip: &str, port: u16) -> Result<(), String> {
        let ip = ip.trim();
        if ip.is_empty() {
            return Err("请输入主控 IP（例如 192.168.1.10）".into());
        }
        if port == 0 {
            return Err("端口必须是 1-65535".into());
        }
        *self.addr_hint.lock().unwrap() = Some((ip.to_string(), port));
        self.conn_failures.lock().unwrap().clear();
        let _ = self.db.set_setting("manual_master_ip", ip);
        let _ = self.db.set_setting("manual_master_port", &port.to_string());
        self.conn_log(format!("已手动指定主控地址：{ip}:{port}，立即尝试重连"));
        Ok(())
    }

    pub fn clear_manual_master(&self) {
        let _ = self.db.set_setting("manual_master_ip", "");
        let _ = self.db.set_setting("manual_master_port", "");
        self.clear_addr_hint();
        self.conn_failures.lock().unwrap().clear();
        self.conn_log("已清除手动主控地址，恢复广播发现");
    }

    /// 主控存在应答到达：记录 master_id → (ip, ctl_port)
    pub fn note_presence(&self, master_id: &str, ip: &str, port: u16) {
        self.discovered
            .lock()
            .unwrap()
            .insert(master_id.to_string(), (ip.to_string(), port));
        *self.last_presence_at.lock().unwrap() = Some(now_ms());
    }

    pub fn last_presence_ago_s(&self) -> Option<u64> {
        self.last_presence_at
            .lock()
            .unwrap()
            .map(|t| ((now_ms() - t).max(0) / 1000) as u64)
    }

    /// 连接候选排序（含来源与连续失败次数）。
    /// 已配对：该主控的发现项 → 配对保存的 IP → 其它发现项 → 地址提示。
    /// 未配对：地址提示（失败 <2 次时优先）→ 发现项按失败次数 → 提示兜底。
    pub fn master_candidates(&self) -> Vec<MasterCandidate> {
        let paired = self.is_paired();
        let paired_mid = self.master_id();
        let saved_ip = self.master_ip();
        let hint = self.addr_hint();
        let discovered: Vec<(String, String, u16)> = self
            .discovered
            .lock()
            .unwrap()
            .iter()
            .map(|(id, (ip, port))| (id.clone(), ip.clone(), *port))
            .collect();
        let failures = self.conn_failures.lock().unwrap().clone();
        rank_master_candidates(
            paired,
            paired_mid.as_deref(),
            saved_ip
                .as_deref()
                .map(|ip| (ip, crate::common::protocol::CONTROL_PORT)),
            hint.as_ref().map(|(ip, port)| (ip.as_str(), *port)),
            &discovered,
            &failures,
        )
    }

    /// 连接成功：清除该地址失败计数与最近错误。
    pub fn note_conn_success(&self, addr: &(String, u16), how: &str) {
        let key = format!("{}:{}", addr.0, addr.1);
        self.conn_failures.lock().unwrap().remove(&key);
        *self.last_conn_error.lock().unwrap() = None;
        self.conn_log(format!("连接成功：{key}（{how}）"));
    }

    /// 连接失败：累计该地址失败次数并记录原因（界面与日志文件可见）。
    pub fn note_conn_failure(&self, addr: &(String, u16), err: &str) {
        let key = format!("{}:{}", addr.0, addr.1);
        let n = {
            let mut f = self.conn_failures.lock().unwrap();
            let e = f.entry(key.clone()).or_insert(0);
            *e += 1;
            *e
        };
        *self.last_conn_error.lock().unwrap() = Some((now_ms(), err.to_string()));
        self.conn_log(format!("连接失败：{key}（连续第 {n} 次）：{err}"));
    }

    pub fn set_ctl_connected(&self, on: bool) {
        self.ctl_connected.store(on, Ordering::Relaxed);
    }

    /// 连接事件日志：时间戳 + 追加到数据目录文件（>2MB 轮转），同时进入界面日志。
    pub fn conn_log(&self, msg: impl Into<String>) {
        let line = format!(
            "{} [连接] {}",
            chrono::Local::now().format("%Y-%m-%d %H:%M:%S"),
            msg.into()
        );
        if let Ok(md) = std::fs::metadata(&self.conn_log_path) {
            if md.len() > 2 * 1024 * 1024 {
                let _ = std::fs::rename(
                    &self.conn_log_path,
                    self.conn_log_path.with_extension("log.1"),
                );
            }
        }
        if let Ok(mut f) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.conn_log_path)
        {
            let _ = writeln!(f, "{line}");
        }
        self.push_ui_log(line);
    }

    pub fn conn_log_path(&self) -> String {
        self.conn_log_path.to_string_lossy().into_owned()
    }

    pub fn clear_pending_pin(&self) {
        *self.pending_pin.lock().unwrap() = None;
    }

    /// 记录安装包注入的引导码（指纹 + 本体），供配对握手使用
    pub fn set_bootstrap(&self, token_id: &str, token: &str) {
        *self.bootstrap.lock().unwrap() = Some((token_id.to_string(), token.to_string()));
    }

    /// 查看当前引导码（不消费）
    pub fn peek_bootstrap(&self) -> Option<(String, String)> {
        self.bootstrap.lock().unwrap().clone()
    }

    /// 清除引导码（配对成功后）
    pub fn clear_bootstrap(&self) {
        *self.bootstrap.lock().unwrap() = None;
    }

    pub fn is_paired(&self) -> bool {
        self.node_key().is_some()
    }

    pub fn node_key(&self) -> Option<[u8; 32]> {
        *self.node_key.lock().unwrap()
    }

    pub fn master_id(&self) -> Option<String> {
        self.master_id.lock().unwrap().clone()
    }

    pub fn master_name(&self) -> Option<String> {
        self.master_name.lock().unwrap().clone()
    }

    pub fn master_ip(&self) -> Option<String> {
        self.master_ip.lock().unwrap().clone()
    }

    /// 配对成功：保存长期密钥（DPAPI）与主控信息
    pub fn complete_pairing(
        &self,
        node_key: &[u8; 32],
        master_id: &str,
        master_name: &str,
        master_ip: &str,
    ) -> Result<(), String> {
        save_node_key(node_key)?;
        *self.node_key.lock().unwrap() = Some(*node_key);
        *self.master_id.lock().unwrap() = Some(master_id.into());
        *self.master_name.lock().unwrap() = Some(master_name.into());
        *self.master_ip.lock().unwrap() = Some(master_ip.into());
        let _ = self.db.set_setting("master_id", master_id);
        let _ = self.db.set_setting("master_name", master_name);
        let _ = self.db.set_setting("master_ip", master_ip);
        // 已配对：以后按 master_id 发现或配对记录重连，地址提示不再优先
        self.clear_addr_hint();
        let _ = self.db.set_setting("manual_master_ip", "");
        let _ = self.db.set_setting("manual_master_port", "");
        self.conn_log(format!("配对完成：主控 {master_name}（{master_ip}）"));
        self.emit_state();
        Ok(())
    }

    pub fn unpair(&self) -> Result<(), String> {
        // 停 rpc → 清规则 → 清密钥
        let _ = self.rpc.stop();
        let fw = crate::agent::firewall::remove_rules().err();
        let _ = std::fs::remove_file(node_key_path());
        *self.node_key.lock().unwrap() = None;
        *self.master_id.lock().unwrap() = None;
        *self.master_name.lock().unwrap() = None;
        *self.master_ip.lock().unwrap() = None;
        *self.bootstrap.lock().unwrap() = None;
        let _ = self.db.set_setting("master_id", "");
        let _ = self.db.set_setting("master_name", "");
        let _ = self.db.set_setting("master_ip", "");
        self.push_ui_log("已解除配对（密钥与主控信息已清除）".into());
        if let Some(e) = fw {
            return Err(e);
        }
        Ok(())
    }

    // —— RPC / 缓存 ——

    pub fn rpc_port_setting(&self) -> u16 {
        self.rpc_port_setting.load(Ordering::Relaxed)
    }

    /// 兼容旧字段：返回旧版 Vulkan 索引（-1=自动）。新界面请用 device_choice()。
    pub fn gpu_device(&self) -> i64 {
        self.gpu_device.load(Ordering::Relaxed)
    }

    fn persist_choice(&self, c: &DeviceChoice) -> Result<(), String> {
        let json = serde_json::to_string(c).map_err(|e| e.to_string())?;
        self.db.set_setting("device_choice_json", &json)?;
        self.db.set_setting("gpu_device_index", "-1")?;
        Ok(())
    }

    /// 读取设备选择；旧版整数索引在本次枚举可用后按「唯一匹配才迁移」处理。
    pub fn device_choice(&self) -> DeviceChoice {
        let cached = self.device_choice.lock().unwrap().clone();
        if cached.pinned || cached.pending_reason.is_some() {
            return cached;
        }
        let legacy = self.gpu_device.load(Ordering::Relaxed);
        if legacy < 0 {
            return cached;
        }
        let devices = self.rpc.devices();
        if devices.is_empty() {
            return cached; // 尚无枚举结果，保持旧索引等待迁移
        }
        let adapters = crate::agent::rpc_runner::agent_adapters();
        let migrated = crate::common::device::migrate_legacy_index(legacy, &devices, &adapters);
        if migrated.pinned {
            let _ = self.persist_choice(&migrated);
            self.gpu_device.store(-1, Ordering::Relaxed);
            self.push_ui_log(format!(
                "旧版 GPU 索引 {legacy} 已迁移为：{}",
                migrated
                    .adapter
                    .as_ref()
                    .map(|a| a.name.clone())
                    .unwrap_or_default()
            ));
        } else if let Some(reason) = &migrated.pending_reason {
            self.push_ui_log(format!("设备设置待确认：{reason}"));
        }
        *self.device_choice.lock().unwrap() = migrated.clone();
        migrated
    }

    pub fn set_device_choice(&self, choice: DeviceChoice) -> Result<(), String> {
        self.persist_choice(&choice)?;
        self.gpu_device.store(-1, Ordering::Relaxed);
        *self.device_choice.lock().unwrap() = choice;
        self.reconcile_done
            .store(false, std::sync::atomic::Ordering::Relaxed);
        self.emit_state();
        Ok(())
    }

    /// 旧版按 Vulkan 索引选择：尽量迁移为物理适配器锁定。
    pub fn set_gpu_device(&self, idx: i64) {
        if idx < 0 {
            let _ = self.set_device_choice(DeviceChoice::auto());
            return;
        }
        let devices = self.rpc.devices();
        let adapters = crate::agent::rpc_runner::agent_adapters();
        if let Some(d) = devices
            .iter()
            .find(|d| d.backend == "Vulkan" && d.index == idx as usize)
        {
            let choice = match crate::common::device::match_adapter(d, &adapters) {
                Some(a) => DeviceChoice::pinned_to(a, Some("Vulkan".into())),
                None => DeviceChoice {
                    backend: Some("Vulkan".into()),
                    adapter: None,
                    pinned: true,
                    pending_reason: Some(format!(
                        "无法把「{}」关联到物理显卡，仅锁定 Vulkan 后端；设备重排后索引可能变化。",
                        d.name
                    )),
                },
            };
            let _ = self.set_device_choice(choice);
        } else {
            // 尚无枚举结果：保留旧索引，等本次日志到达后迁移
            self.gpu_device.store(idx, Ordering::Relaxed);
            let _ = self.db.set_setting("gpu_device_index", &idx.to_string());
        }
    }

    pub fn compute_mode(&self) -> i64 {
        self.compute_mode.load(Ordering::Relaxed)
    }

    pub fn set_compute_mode(&self, mode: i64) {
        self.compute_mode.store(mode, Ordering::Relaxed);
        let _ = self.db.set_setting("compute_mode", &mode.to_string());
    }

    /// 启动 rpc-server，并在首次枚举到设备后做一次「按选择限定设备」核对。
    pub fn start_rpc_with_autopick(self: &Arc<Self>) {
        let port = self.rpc_port_setting();
        let choice = self.device_choice();
        self.reconcile_done
            .store(false, std::sync::atomic::Ordering::Relaxed);
        // 已在运行则先停掉，确保本次选择/模式立即生效（否则 ensure_running 直接返回 false）
        if self.rpc.status().0 {
            let _ = self.rpc.stop();
            std::thread::sleep(Duration::from_millis(500));
        }
        match self
            .rpc
            .ensure_running(port, &choice, self.compute_mode())
        {
            Ok(true) => self.push_ui_log(format!(
                "rpc-server 已启动（端口 {port}，设备 {}）",
                if choice.pinned {
                    choice
                        .adapter
                        .as_ref()
                        .map(|a| format!("{} · {}", a.name, choice.backend.clone().unwrap_or_default()))
                        .unwrap_or_else(|| format!("{} 后端", choice.backend.clone().unwrap_or_default()))
                } else {
                    "自动".to_string()
                }
            )),
            Ok(false) => {}
            Err(e) => self.push_ui_log(format!("rpc-server 启动失败：{e}")),
        }
        self.emit_state();
        spawn_auto_gpu_pick(Arc::clone(self));
    }

    pub fn set_rpc_port(&self, port: u16) {
        self.rpc_port_setting.store(port, Ordering::Relaxed);
        let _ = self.db.set_setting("rpc_port", &port.to_string());
    }

    pub fn cache_dir(&self) -> PathBuf {
        paths::cache_dir()
    }

    pub fn cache_bytes(&self) -> u64 {
        dir_size(&paths::cache_dir())
    }

    pub fn clear_cache(&self) -> Result<String, String> {
        let dir = paths::cache_dir();
        if !dir.exists() {
            return Ok("缓存目录不存在，无需清理".into());
        }
        let before = dir_size(&dir);
        std::fs::remove_dir_all(&dir)
            .map_err(|e| format!("清理失败：{e}（rpc-server 可能正在占用，请先停止）"))?;
        std::fs::create_dir_all(&dir).map_err(|e| format!("重建缓存目录失败: {e}"))?;
        Ok(format!(
            "已清理本机缓存，释放 {}",
            human_bytes(before)
        ))
    }

    pub fn open_cache_dir(&self) -> Result<(), String> {
        let dir = paths::cache_dir();
        std::fs::create_dir_all(&dir).map_err(|e| format!("创建缓存目录失败: {e}"))?;
        #[cfg(windows)]
        std::process::Command::new("explorer")
            .arg(&dir)
            .spawn()
            .map_err(|e| format!("打开目录失败: {e}"))?;
        Ok(())
    }

    /// 刷新实时指标（heartbeat 每 2s 调用）：CPU/内存/网络 + GPU 实时值。
    /// 返回监控快照；GPU 数据同时更新内部缓存供 status_view 使用。
    pub fn refresh_metrics(&self) -> (crate::common::sysinfo::Metrics, crate::common::sysinfo::GpuLive) {
        let m = self.metrics.lock().unwrap().snapshot();
        let g = gpu_live_metrics();
        *self.gpu_live.lock().unwrap() = Some(g.clone());
        (m, g)
    }

    /// 兼容旧调用：NVIDIA 显存空闲值（核显返回共享额度近似值）
    pub fn refresh_vram_free(&self) -> Option<u64> {
        let g = gpu_live_metrics();
        if g.mem_free_mb.is_some() {
            *self.gpu_live.lock().unwrap() = Some(g.clone());
        }
        g.mem_free_mb.or(self.gpu.vram_free_mb)
    }

    pub fn status_view(&self) -> serde_json::Value {
        let (rpc_running, rpc_pid, rpc_uptime, rpc_port) = self.rpc.status();
        let master_ip = self.master_ip().unwrap_or_default();
        let selfcheck = crate::common::sysinfo::runtime_selfcheck();
        let live = self.gpu_live.lock().unwrap().clone();
        let m = self.metrics.lock().unwrap().snapshot();
        let backend = self.rpc.backend_summary();
        // 大数组先构建：避免 json! 宏嵌套过深触发 recursion limit
        let addr_hint_json = self
            .addr_hint()
            .map(|(ip, p)| serde_json::json!({"ip": ip, "port": p}));
        let discovered_json: Vec<serde_json::Value> = self
            .discovered
            .lock()
            .unwrap()
            .iter()
            .map(|(id, (ip, p))| serde_json::json!({"master_id": id, "ip": ip, "port": p}))
            .collect();
        let candidates_json: Vec<serde_json::Value> = self
            .master_candidates()
            .iter()
            .map(|c| {
                serde_json::json!({"ip": c.ip, "port": c.port, "source": c.source, "failures": c.failures})
            })
            .collect();
        let last_err_json = self.last_conn_error.lock().unwrap().clone();
        let broadcast_json: Vec<String> = crate::common::sysinfo::broadcast_targets()
            .iter()
            .map(|a| a.to_string())
            .collect();
        serde_json::json!({
            "id": self.id,
            "hostname": crate::common::sysinfo::hostname(),
            "ips": crate::common::sysinfo::local_ips(),
            "gpu": self.gpu.name,
            "gpu_kind": self.gpu.kind,
            "vram_total_mb": self.gpu.vram_total_mb,
            "vram_shared_mb": self.gpu.vram_shared_mb,
            "vram_free_mb": live.as_ref().and_then(|g| g.mem_free_mb).or(self.gpu.vram_free_mb),
            "gpu_util_pct": live.as_ref().and_then(|g| g.util_pct),
            "gpu_mem_used_mb": live.as_ref().and_then(|g| g.mem_used_mb),
            "compute_backend": backend,
            "device_choice": self.device_choice(),
            "device_devices": self.rpc.devices(),
            "device_applied": self.rpc.last_applied(),
            "cpu_pct": m.cpu_pct,
            "mem_used_mb": m.mem_used_mb,
            "mem_total_mb": m.mem_total_mb,
            "net_rx_bps": m.net_rx_bps,
            "net_tx_bps": m.net_tx_bps,
            "paired": self.is_paired(),
            "master_id": self.master_id(),
            "master_name": self.master_name(),
            "master_ip": self.master_ip(),
            "ctl_connected": self.ctl_connected.load(Ordering::Relaxed),
            "addr_hint": addr_hint_json,
            "discovered_masters": discovered_json,
            "master_candidates": candidates_json,
            "last_conn_error": last_err_json,
            "last_presence_s_ago": self.last_presence_ago_s(),
            "broadcast_targets": broadcast_json,
            "conn_log_path": self.conn_log_path(),
            "cuda": self.cuda.status_json(self),
            "rpc_running": rpc_running,
            "rpc_pid": rpc_pid,
            "rpc_uptime_s": rpc_uptime,
            "rpc_port": rpc_port,
            "cache_bytes": self.cache_bytes(),
            "cache_dir": self.cache_dir().to_string_lossy(),
            "logs": self.ui_logs.lock().unwrap().clone(),
            "rpc_logs": self.rpc.tail_logs(50),
            "version": crate::common::sysinfo::app_version(),
            "firewall_ok": crate::agent::firewall::rpc_rule_scoped_ok(&master_ip),
            "bootstrap_pending": self.peek_bootstrap().is_some(),
            "runtime_ok": selfcheck.ok,
            "runtime_message": selfcheck.message,
        })
    }

    /// 完整诊断包（主控「拉取诊断」用）：rpc 全量日志 + 系统/GPU/后端信息
    pub fn diag_json(&self) -> serde_json::Value {
        let runtime = crate::common::paths::runtime_dir();
        let discovered_json: Vec<serde_json::Value> = self
            .discovered
            .lock()
            .unwrap()
            .iter()
            .map(|(id, (ip, p))| serde_json::json!({"master_id": id, "ip": ip, "port": p}))
            .collect();
        let candidates_json: Vec<serde_json::Value> = self
            .master_candidates()
            .iter()
            .map(|c| {
                serde_json::json!({"ip": c.ip, "port": c.port, "source": c.source, "failures": c.failures})
            })
            .collect();
        let broadcast_json: Vec<String> = crate::common::sysinfo::broadcast_targets()
            .iter()
            .map(|a| a.to_string())
            .collect();
        let connection = serde_json::json!({
            "ctl_connected": self.ctl_connected.load(Ordering::Relaxed),
            "addr_hint": self.addr_hint().map(|(ip, p)| serde_json::json!({"ip": ip, "port": p})),
            "discovered_masters": discovered_json,
            "master_candidates": candidates_json,
            "last_conn_error": self.last_conn_error.lock().unwrap().clone(),
            "last_presence_s_ago": self.last_presence_ago_s(),
            "local_ips": crate::common::sysinfo::local_ips(),
            "broadcast_targets": broadcast_json,
            "hint": self.addr_hint(),
        });
        let connection_logs = tail_lines(&self.conn_log_path, 300);
        serde_json::json!({
            "version": crate::common::sysinfo::app_version(),
            "hostname": crate::common::sysinfo::hostname(),
            "ips": crate::common::sysinfo::local_ips(),
            "gpu_detected": crate::common::sysinfo::gpu_info(),
            "gpu_live": *self.gpu_live.lock().unwrap(),
            "compute_backend": self.rpc.backend_summary(),
            "is_admin": crate::common::sysinfo::is_elevated(),
            "vulkan_env": crate::common::sysinfo::vulkan_env(),
            "vulkan_dll_present": runtime
                .map(|d| d.join("ggml-vulkan.dll").exists())
                .unwrap_or(false),
            "nvidia_smi_present": crate::common::sysinfo::gpu_live_metrics().mem_total_mb.is_some(),
            "rpc_running": self.rpc.status().0,
            "rpc_logs": self.rpc.tail_logs(300),
            "ui_logs": self.ui_logs.lock().unwrap().clone(),
            "connection": connection,
            "connection_logs": connection_logs,
        })
    }
}

/// 设备核对（后台）：rpc-server 启动后等日志枚举设备（通常 1-3 秒），
/// 校验「固定选择」的环境变量是否已生效；自动模式在多卡时限制到最优卡，
/// 避免主控把层分到核显。每次启动只重启一次，结果不写回持久化选择。
pub fn spawn_auto_gpu_pick(state: Arc<AgentState>) {
    tauri::async_runtime::spawn(async move {
        // CPU 模式不枚举 GPU（无需选卡）
        if state.compute_mode() == 1 {
            return;
        }
        for _ in 0..30 {
            tokio::time::sleep(Duration::from_millis(500)).await;
            let devs = state.rpc.devices();
            if devs.is_empty() {
                continue;
            }
            if state
                .reconcile_done
                .swap(true, std::sync::atomic::Ordering::Relaxed)
            {
                return;
            }
            let adapters = crate::agent::rpc_runner::agent_adapters();
            let choice = state.device_choice();
            let (best, adapter) = if choice.pinned {
                let r =
                    crate::common::device::resolve_choice(&choice, &devs, &adapters, 0, None);
                let Some(d) = r.device else {
                    state.push_ui_log(format!(
                        "设备选择暂不可用：{}",
                        r.note.unwrap_or_default()
                    ));
                    return;
                };
                let adapter = crate::common::device::match_adapter(&d, &adapters);
                (d, adapter)
            } else {
                let ranked =
                    crate::common::device::rank_candidates(&devs, &adapters, 0, None);
                let Some((d, a, _)) = ranked.first() else {
                    return;
                };
                (d.clone(), a.clone())
            };
            let already = state
                .rpc
                .last_applied()
                .map(|(b, i)| b == best.backend && i == best.index)
                .unwrap_or(false);
            let need_restart = if choice.pinned {
                !already // 固定选择：确保过滤环境变量已生效
            } else {
                devs.len() > 1 // 自动：多卡时限制到最优卡，避免主控分到核显
            };
            if !need_restart {
                if !choice.pinned && devs.len() > 1 {
                    state.push_ui_log("多显卡检测：已在最优设备上运行".into());
                }
                return;
            }
            state.push_ui_log(format!(
                "设备核对：将使用 {} {}（{}）",
                best.backend,
                best.name,
                if choice.pinned {
                    "固定选择"
                } else {
                    "自动择优，可手动更改"
                }
            ));
            let temp = DeviceChoice {
                backend: Some(best.backend.clone()),
                adapter,
                pinned: true,
                pending_reason: None,
            };
            let port = state.rpc_port_setting();
            let _ = state.rpc.stop();
            tokio::time::sleep(Duration::from_millis(800)).await;
            match state
                .rpc
                .ensure_running(port, &temp, state.compute_mode())
            {
                Ok(_) => state.push_ui_log("rpc-server 已按设备选择重启".into()),
                Err(e) => state.push_ui_log(format!("按设备选择重启失败：{e}")),
            }
            state.emit_state();
            return;
        }
    });
}

pub fn human_bytes(n: u64) -> String {
    if n >= 1024 * 1024 * 1024 {
        format!("{:.2} GB", n as f64 / (1024.0 * 1024.0 * 1024.0))
    } else if n >= 1024 * 1024 {
        format!("{:.1} MB", n as f64 / (1024.0 * 1024.0))
    } else {
        format!("{n} B")
    }
}

pub fn dir_size(p: &std::path::Path) -> u64 {
    let mut total = 0u64;
    if let Ok(rd) = std::fs::read_dir(p) {
        for e in rd.flatten() {
            match e.file_type() {
                Ok(t) if t.is_dir() => total += dir_size(&e.path()),
                _ => total += e.metadata().map(|m| m.len()).unwrap_or(0),
            }
        }
    }
    total
}

fn node_key_path() -> PathBuf {
    paths::data_dir().join("node.key")
}

fn load_node_key() -> Option<[u8; 32]> {
    let p = node_key_path();
    let enc = std::fs::read(&p).ok()?;
    let plain = crate::common::crypto::dpapi_unprotect(&enc).ok()?;
    if plain.len() == 32 {
        let mut k = [0u8; 32];
        k.copy_from_slice(&plain);
        Some(k)
    } else {
        None
    }
}

fn save_node_key(key: &[u8; 32]) -> Result<(), String> {
    let enc = crate::common::crypto::dpapi_protect(key)?;
    std::fs::write(node_key_path(), enc).map_err(|e| format!("保存密钥失败: {e}"))
}

#[cfg(test)]
mod conn_tests {
    use super::*;

    fn discovery(id: &str, ip: &str, port: u16) -> (String, String, u16) {
        (id.into(), ip.into(), port)
    }

    #[test]
    fn unpaired_prefers_hint_until_two_failures() {
        let hint = Some(("10.0.0.5", 47891));
        let disc = vec![discovery("m1", "10.0.0.9", 47891)];
        let empty = HashMap::new();
        let out = rank_master_candidates(false, None, None, hint, &disc, &empty);
        assert_eq!(out[0].ip, "10.0.0.5");
        assert_eq!(out[0].source, "安装包/手动指定");
        assert_eq!(out[1].ip, "10.0.0.9", "提示之后应尝试广播发现的主控");

        let mut f = HashMap::new();
        f.insert("10.0.0.5:47891".to_string(), 2u32);
        let out = rank_master_candidates(false, None, None, hint, &disc, &f);
        assert_eq!(out[0].ip, "10.0.0.9", "提示连续失败 2 次后应先试发现地址");
        assert!(out.iter().any(|c| c.ip == "10.0.0.5"), "提示仍作为兜底候选");
    }

    #[test]
    fn paired_prefers_its_own_master_and_ignores_others() {
        let disc = vec![
            discovery("other", "10.0.0.7", 47891),
            discovery("mine", "10.0.0.9", 47891),
        ];
        let out = rank_master_candidates(
            true,
            Some("mine"),
            Some(("10.0.0.3", 47891)),
            Some(("10.0.0.5", 47891)),
            &disc,
            &HashMap::new(),
        );
        assert_eq!(out[0].ip, "10.0.0.9", "已配对主控的发现地址优先");
        assert_eq!(out[1].ip, "10.0.0.3", "配对保存的 IP 次之");
        assert!(!out.iter().any(|c| c.ip == "10.0.0.7"), "不能尝试其它主控");
    }

    #[test]
    fn candidates_are_deduped() {
        let disc = vec![
            discovery("m1", "10.0.0.5", 47891),
            discovery("m1", "10.0.0.5", 47891),
        ];
        let out = rank_master_candidates(
            false,
            None,
            None,
            Some(("10.0.0.5", 47891)),
            &disc,
            &HashMap::new(),
        );
        assert_eq!(out.len(), 1, "同一 ip:port 只保留一次");
    }
}
