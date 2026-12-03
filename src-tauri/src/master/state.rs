//! 主控运行时状态：节点表（内存+DB）、llama-server 进程、配对 PIN。

use crate::common::db::{Db, ModelRow, NodeRow};
use serde::Serialize;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Serialize)]
pub struct NodeInfo {
    pub id: String,
    pub hostname: String,
    pub ips: Vec<String>,
    pub gpu: Option<String>,
    pub vram_total_mb: Option<u64>,
    pub vram_free_mb: Option<u64>,
    /// "dedicated" | "integrated"（核显）
    pub gpu_kind: Option<String>,
    pub vram_shared_mb: Option<u64>,
    pub gpu_util_pct: Option<u32>,
    pub gpu_mem_used_mb: Option<u64>,
    /// 实际计算后端（rpc-server 日志解析）
    pub compute_backend: Option<String>,
    pub cpu_pct: Option<f32>,
    pub mem_used_mb: Option<u64>,
    pub mem_total_mb: Option<u64>,
    pub net_rx_bps: Option<u64>,
    pub net_tx_bps: Option<u64>,
    pub version: String,
    pub rpc_port: u16,
    pub ctl_port: u16,
}

#[derive(Debug, Clone)]
pub struct LiveNode {
    pub info: NodeInfo,
    pub last_seen: Instant,
    pub first_seen: Instant,
    pub paired: bool,
    /// 是否参与推理（主控手动开关，持久化在 DB）
    pub enabled: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct NodeView {
    pub id: String,
    pub hostname: String,
    pub ip: String,
    pub ips: Vec<String>,
    pub gpu: Option<String>,
    pub vram_total_mb: Option<u64>,
    pub vram_free_mb: Option<u64>,
    pub gpu_kind: Option<String>,
    pub vram_shared_mb: Option<u64>,
    pub gpu_util_pct: Option<u32>,
    pub gpu_mem_used_mb: Option<u64>,
    pub compute_backend: Option<String>,
    pub cpu_pct: Option<f32>,
    pub mem_used_mb: Option<u64>,
    pub mem_total_mb: Option<u64>,
    pub net_rx_bps: Option<u64>,
    pub net_tx_bps: Option<u64>,
    pub version: String,
    pub online: bool,
    pub paired: bool,
    /// 是否参与推理（手动开关）
    pub enabled: bool,
    pub ctl_port: u16,
    pub rpc_port: u16,
}

#[derive(Debug, Clone)]
pub struct PinEntry {
    pub pin: String,
    /// 说明（手动配对 / 导出引导）
    pub label: String,
    pub expires_at: Instant,
}

impl PinEntry {
    pub fn expired(&self) -> bool {
        self.expires_at <= Instant::now()
    }
}

/// 一次启动的完整参数（用于自动重试与成功配置复用）
#[derive(Debug, Clone)]
pub struct StartParams {
    pub model_path: String,
    pub model_name: String,
    pub model_size: u64,
    pub ctx_size: u32,
    pub ngl: i32,
    pub port: u16,
    pub rpc_targets: Vec<String>,
    pub start_nodes: Vec<String>,
    pub compute_mode: i64,
    pub mcp_config_path: Option<String>,
    /// 显式后端设备名（CUDA0 / Vulkan0…；None=交给运行时）
    pub device_name: Option<String>,
    pub device_choice: crate::common::device::DeviceChoice,
    /// 本次请求设备的说明（界面「用户选择」）
    pub requested: String,
    /// 实际解析到的物理适配器/后端（成功后记录）
    pub resolved_adapter: Option<crate::common::device::AdapterId>,
    pub resolved_backend: Option<String>,
    /// 允许自动重试与降级（用户可关闭）
    pub auto_adapt: bool,
    pub lock_ctx: bool,
    pub lock_ngl: bool,
    /// 成功配置复用作用域（模型/上下文/节点/版本）
    pub scope: String,
}

/// 同条件成功记录（用于自动模式优先复用）
#[derive(Debug, Clone)]
pub struct SuccessRecord {
    pub backend: String,
    pub adapter: crate::common::device::AdapterId,
    pub scope: String,
}

/// 自动重试状态（每次启动最多 2 次，每次只调整一类设置）
#[derive(Debug, Clone)]
pub struct RetryState {
    pub params: StartParams,
    pub attempts: u32,
}

/// 后端证据三态：请求 / 已初始化 / 本次分配
#[derive(Debug, Clone, Serialize, Default)]
pub struct BackendEvidence {
    pub requested: Option<String>,
    pub initialized: Option<String>,
    pub assignment: Option<String>,
    pub note: Option<String>,
}

/// llama-server 进程
pub struct LlamaProc {
    pub child: tokio::process::Child,
    pub _managed: crate::common::proc::ManagedChild,
    pub started_at: Instant,
    pub model_path: String,
    pub model_name: String,
    pub model_size: u64,
    pub port: u16,
    pub ctx_size: u32,
    pub ngl: i32,
    pub rpc_targets: Vec<String>,
    /// 本次参与推理的节点 id 清单（加载进度按本次运行展示）
    pub start_nodes: Vec<String>,
    /// 本次启动参数（自动重试/成功记录用）
    pub params: StartParams,
}

/// 模型加载进度（阶段式：权重分发无逐字节进度，按日志里程碑 + 时间估算）
#[derive(Debug, Clone, Serialize)]
pub struct LlamaProgress {
    pub phase: String,
    pub percent: u32,
}

#[derive(Serialize, Clone)]
pub struct LlamaStatusView {
    pub running: bool,
    pub port: u16,
    pub model_name: Option<String>,
    pub model_path: Option<String>,
    pub uptime_s: u64,
    pub ctx_size: Option<u32>,
    pub ngl: Option<i32>,
    pub rpc_targets: Vec<String>,
    pub logs: Vec<String>,
    /// 前端聊天/健康探测地址
    pub base_url: String,
    /// 加载进度（未运行为 null）
    pub progress: Option<LlamaProgress>,
    /// /health 探测通过 → 内置聊天窗可对话
    pub chat_ready: bool,
    pub model_size: Option<u64>,
    /// 上次退出的中文原因诊断（OOM 等）
    pub last_exit_reason: Option<String>,
    /// 当前计算模式：0 自动 / 1 CPU / 2 GPU
    pub compute_mode: i64,
    /// 后端证据三态
    pub backend_evidence: BackendEvidence,
    /// 失败归因（结构卡片）
    pub failure: Option<crate::common::diag::FailureDiag>,
    /// 计划历史（原方案→自动调整→最终）
    pub plan_history: Vec<String>,
}

pub struct AppState {
    pub db: Db,
    pub master_id: String,
    pub master_name: String,
    pub nodes: Mutex<HashMap<String, LiveNode>>,
    /// 待验证的 PIN（被控主动连接提交证明）
    pub pending_pins: Mutex<Vec<PinEntry>>,
    /// 被控主动连入的持久控制会话：node_id → 句柄
    pub ctl_sessions: Mutex<HashMap<String, Arc<crate::master::ctl_server::CtlSession>>>,
    pub llama: Mutex<Option<LlamaProc>>,
    pub llama_logs: Mutex<Vec<String>>,
    /// /health 探测通过（模型加载完成、可对话）
    pub llama_ready: std::sync::atomic::AtomicBool,
    /// 上次 llama-server 退出的中文原因诊断（OOM 等；None=正常/未知）
    pub llama_exit_reason: Mutex<Option<String>>,
    /// 结构化失败归因（阶段/证据/建议）
    pub llama_failure: Mutex<Option<crate::common::diag::FailureDiag>>,
    /// 计划历史（重试调整记录）
    pub llama_plan_history: Mutex<Vec<String>>,
    /// 自动重试状态
    pub llama_retry: Mutex<Option<RetryState>>,
    /// 同条件成功记录
    pub last_success: Mutex<Option<SuccessRecord>>,
    /// CUDA 可选组件管理（本机 + 逐节点转发）
    pub cuda: Arc<crate::master::cuda::CudaManager>,
    /// 本机只读 MCP 接口（127.0.0.1 随机端口）
    pub mcp_api: Mutex<Option<crate::master::mcp_api::McpApiInfo>>,
    pub models_dir_override: Mutex<Option<PathBuf>>,
    pub hf: Arc<crate::master::hf::HfState>,
}

impl AppState {
    pub fn new(db: Db) -> Self {
        let master_id = db
            .get_setting("master_id")
            .unwrap_or_else(|| {
                let id = uuid::Uuid::new_v4().to_string();
                let _ = db.set_setting("master_id", &id);
                id
            });
        let master_name = crate::common::sysinfo::hostname();
        let models_dir = db.get_setting("models_dir");
        AppState {
            db,
            master_id,
            master_name,
            nodes: Mutex::new(HashMap::new()),
            pending_pins: Mutex::new(Vec::new()),
            ctl_sessions: Mutex::new(HashMap::new()),
            llama: Mutex::new(None),
            llama_logs: Mutex::new(Vec::new()),
            llama_ready: std::sync::atomic::AtomicBool::new(false),
            llama_exit_reason: Mutex::new(None),
            llama_failure: Mutex::new(None),
            llama_plan_history: Mutex::new(Vec::new()),
            llama_retry: Mutex::new(None),
            last_success: Mutex::new(None),
            cuda: Arc::new(crate::master::cuda::CudaManager::new()),
            mcp_api: Mutex::new(None),
            models_dir_override: Mutex::new(models_dir.map(PathBuf::from)),
            hf: Arc::new(crate::master::hf::HfState::new()),
        }
    }

    pub fn models_dir(&self) -> PathBuf {
        if let Some(p) = self.models_dir_override.lock().unwrap().clone() {
            return p;
        }
        crate::common::paths::default_models_dir()
    }

    /// 心跳到达后把已配对节点的最新 IP/显存写回 DB（幂等）
    pub fn refresh_paired_node(&self, node_id: &str) {
        let nodes = self.nodes.lock().unwrap();
        if let Some(live) = nodes.get(node_id) {
            if let Some(mut row) = self.db.list_nodes().into_iter().find(|n| n.id == node_id) {
                let ip = live.info.ips.first().cloned().unwrap_or_default();
                if row.last_ip != ip
                    || row.gpu != live.info.gpu
                    || row.vram_free_mb != live.info.vram_free_mb
                {
                    row.last_ip = ip;
                    row.gpu = live.info.gpu.clone();
                    row.vram_total_mb = live.info.vram_total_mb;
                    row.vram_free_mb = live.info.vram_free_mb;
                    row.version = Some(live.info.version.clone());
                    let _ = self.db.upsert_node(&row);
                }
            }
        }
    }

    pub fn nodes_snapshot(&self) -> Vec<NodeView> {
        let nodes = self.nodes.lock().unwrap();
        let mut out: Vec<NodeView> = nodes
            .values()
            .map(|n| NodeView {
                id: n.info.id.clone(),
                hostname: n.info.hostname.clone(),
                ip: n.info.ips.first().cloned().unwrap_or_default(),
                ips: n.info.ips.clone(),
                gpu: n.info.gpu.clone(),
                vram_total_mb: n.info.vram_total_mb,
                vram_free_mb: n.info.vram_free_mb,
                gpu_kind: n.info.gpu_kind.clone(),
                vram_shared_mb: n.info.vram_shared_mb,
                gpu_util_pct: n.info.gpu_util_pct,
                gpu_mem_used_mb: n.info.gpu_mem_used_mb,
                compute_backend: n.info.compute_backend.clone(),
                cpu_pct: n.info.cpu_pct,
                mem_used_mb: n.info.mem_used_mb,
                mem_total_mb: n.info.mem_total_mb,
                net_rx_bps: n.info.net_rx_bps,
                net_tx_bps: n.info.net_tx_bps,
                version: n.info.version.clone(),
                online: n.last_seen.elapsed() < Duration::from_secs(7),
                paired: n.paired,
                enabled: n.enabled,
                ctl_port: n.info.ctl_port,
                rpc_port: n.info.rpc_port,
            })
            .collect();
        out.sort_by(|a, b| {
            b.paired
                .cmp(&a.paired)
                .then_with(|| a.hostname.cmp(&b.hostname))
        });
        out
    }

    pub fn llama_status(&self) -> LlamaStatusView {
        use std::sync::atomic::Ordering;
        let ready = self.llama_ready.load(Ordering::Relaxed);
        let logs = self.llama_logs.lock().unwrap().clone();
        let guard = self.llama.lock().unwrap();
        let compute_mode = self
            .db
            .get_setting("compute_mode")
            .and_then(|s| s.parse::<i64>().ok())
            .unwrap_or(0);
        let failure = self.llama_failure.lock().unwrap().clone();
        let plan_history = self.llama_plan_history.lock().unwrap().clone();
        match guard.as_ref() {
            Some(p) => {
                let progress = Some(Self::progress_from(&logs, ready, p.started_at));
                let evidence = Self::evidence_from(&logs, Some(&p.params));
                LlamaStatusView {
                    running: true,
                    port: p.port,
                    model_name: Some(p.model_name.clone()),
                    model_path: Some(p.model_path.clone()),
                    uptime_s: p.started_at.elapsed().as_secs(),
                    ctx_size: Some(p.ctx_size),
                    ngl: Some(p.ngl),
                    rpc_targets: p.rpc_targets.clone(),
                    logs,
                    progress,
                    chat_ready: ready,
                    model_size: Some(p.model_size),
                    last_exit_reason: self.llama_exit_reason.lock().unwrap().clone(),
                    compute_mode,
                    backend_evidence: evidence,
                    failure,
                    plan_history,
                    base_url: format!("http://127.0.0.1:{}", p.port),
                }
            }
            None => LlamaStatusView {
                running: false,
                port: crate::common::protocol::LLAMA_PORT_DEFAULT,
                model_name: None,
                model_path: None,
                uptime_s: 0,
                ctx_size: None,
                ngl: None,
                rpc_targets: vec![],
                logs: logs.clone(),
                progress: None,
                chat_ready: false,
                model_size: None,
                last_exit_reason: self.llama_exit_reason.lock().unwrap().clone(),
                compute_mode,
                backend_evidence: Self::evidence_from(&logs, None),
                failure,
                plan_history,
                base_url: format!(
                    "http://127.0.0.1:{}",
                    crate::common::protocol::LLAMA_PORT_DEFAULT
                ),
            },
        }
    }

    /// 后端证据三态：请求 / 已初始化 / 本次分配（来自真实启动日志）
    pub(crate) fn evidence_from(logs: &[String], params: Option<&StartParams>) -> BackendEvidence {
        // 真实 b12318 日志（-lv 4）：
        //   device_info: / - CUDA0 : NVIDIA ...
        //   llama_prepare_model_devices: using device CUDA0 (NVIDIA ...)
        //   load_tensors: offloaded 43/43 layers to GPU
        //   llama_kv_cache: CUDA0 KV buffer size = ...
        // 旧版本还有 load_backend: loaded CUDA backend / ggml_cuda: found N CUDA devices。
        fn device_token(low: &str, marker: &str) -> Option<String> {
            let pos = low.find(marker)?;
            let rest = &low[pos + marker.len()..];
            let tok: String = rest
                .chars()
                .take_while(|c| c.is_ascii_alphanumeric())
                .collect();
            for b in ["cuda", "vulkan", "sycl"] {
                if tok.starts_with(b) {
                    return Some(format!("{}{}", b.to_uppercase(), &tok[b.len()..]));
                }
            }
            None
        }

        // 先找「本次实际分配」：它最能说明真正在算的设备。
        let mut assignment: Option<String> = None;
        for line in logs {
            let low = line.to_lowercase();
            if assignment.is_some() {
                break;
            }
            if let Some(t) = device_token(&low, "using device ") {
                assignment = Some(t);
            } else if let Some(t) = device_token(&low, "assigned to device ") {
                assignment = Some(t);
            } else if low.contains("buffer size =") {
                // 兜底：load_tensors / llama_kv_cache / sched_reserve 行里的设备名
                'outer: for b in ["cuda", "vulkan"] {
                    for idx in ["0", "1", "2", "3"] {
                        if low.contains(&format!("{b}{idx}")) {
                            assignment = Some(format!("{}{}", b.to_uppercase(), idx));
                            break 'outer;
                        }
                    }
                }
            }
        }
        // 有实际分配设备时直接由它推导初始化后端；否则才看枚举/后端加载行。
        let mut initialized: Option<String> = None;
        if let Some(a) = &assignment {
            if a.starts_with("CUDA") {
                initialized = Some("CUDA".into());
            } else if a.starts_with("Vulkan") {
                initialized = Some("Vulkan".into());
            }
        }
        if initialized.is_none() {
            for line in logs {
                let low = line.to_lowercase();
                if low.contains("using device cuda")
                    || low.contains("- cuda0")
                    || low.contains("load_backend: loaded cuda backend")
                    || (low.contains("found") && low.contains("cuda devices"))
                {
                    initialized = Some("CUDA".into());
                    break;
                }
                if low.contains("using device vulkan")
                    || low.contains("- vulkan0")
                    || low.contains("load_backend: loaded vulkan backend")
                    || low.contains("ggml_vulkan: found")
                    || low.contains("ggml_vulkan: 0 =")
                {
                    initialized = Some("Vulkan".into());
                    break;
                }
            }
        }
        let requested = params.map(|p| p.requested.clone());
        let mut note = None;
        if let (Some(req), Some(init)) = (&requested, &initialized) {
            let rl = req.to_lowercase();
            if (rl.contains("cuda") || rl.contains("vulkan")) && !rl.contains(&init.to_lowercase()) {
                note = Some(format!("请求 {req}，实际初始化 {init}"));
            }
        }
        if note.is_none() {
            if let (Some(p), None) = (params, &initialized) {
                if p.device_name.is_some() {
                    note = Some(
                        "日志中尚未出现后端初始化证据（-lv 4 的设备枚举行）；若已可对话请以「本次分配」为准".into(),
                    );
                }
            }
        }
        BackendEvidence { requested, initialized, assignment, note }
    }

    /// 从日志里程碑 + 运行时长估算加载进度。
    /// 权重经 RPC 分发到各节点时 llama.cpp 不输出逐字节进度，
    /// 用阶段式进度（启动→加载→预热→可对话）+ 加载段线性爬升近似。
    fn progress_from(logs: &[String], ready: bool, started_at: Instant) -> LlamaProgress {
        if ready {
            return LlamaProgress { phase: "可对话".into(), percent: 100 };
        }
        // 从最新往回找里程碑（日志为追加式，最新状态决定阶段）
        let recent = logs
            .iter()
            .rev()
            .take(400)
            .map(|s| s.as_str())
            .collect::<Vec<&str>>()
            .join("\n");
        let elapsed = started_at.elapsed().as_secs();
        if recent.contains("listening") {
            return LlamaProgress { phase: "预热中（服务已监听）".into(), percent: 92 };
        }
        if recent.contains("load_tensors") || recent.contains("rpc") {
            // 权重分发段：30% 起步，随时间爬升到 85%（不精确但趋势正确）
            let pct = (30 + (elapsed * 3).min(55)) as u32;
            return LlamaProgress {
                phase: "加载模型 · 向节点分发权重".into(),
                percent: pct,
            };
        }
        LlamaProgress {
            phase: "启动 llama-server".into(),
            percent: if elapsed > 3 { 15 } else { 8 },
        }
    }

    /// 启动前校验模型行
    pub fn validate_model(&self, m: &ModelRow) -> String {
        let path = PathBuf::from(&m.path);
        match std::fs::metadata(&path) {
            Ok(md) => {
                if md.len() == m.size {
                    "ok".into()
                } else {
                    "size_mismatch".into()
                }
            }
            Err(_) => "missing".into(),
        }
    }

    pub fn node_row(&self, node_id: &str) -> Option<NodeRow> {
        self.db.list_nodes().into_iter().find(|n| n.id == node_id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::common::device::DeviceChoice;

    fn params(requested: &str) -> StartParams {
        StartParams {
            model_path: "m.gguf".into(),
            model_name: "m".into(),
            model_size: 1,
            ctx_size: 4096,
            ngl: 99,
            port: 8080,
            rpc_targets: vec![],
            start_nodes: vec![],
            compute_mode: 0,
            mcp_config_path: None,
            device_name: Some("CUDA0".into()),
            device_choice: DeviceChoice::auto(),
            requested: requested.into(),
            resolved_adapter: None,
            resolved_backend: Some("CUDA".into()),
            auto_adapt: true,
            lock_ctx: false,
            lock_ngl: false,
            scope: String::new(),
        }
    }

    /// 真实 b12318 -lv 4 日志：三态证据必须能识别 CUDA 与实际分配设备
    #[test]
    fn evidence_from_real_cuda_log() {
        let lines: Vec<String> = vec![
            "0.00.296 I cmn  common_param: device_info:".into(),
            "0.00.361 I cmn  common_param:   - CUDA0   : NVIDIA GeForce RTX 5070 Laptop GPU (8123 MiB, 7013 MiB free)".into(),
            "0.00.972 I llama_prepare_model_devices: using device CUDA0 (NVIDIA GeForce RTX 5070 Laptop GPU) (0000:01:00.0) - 7013 MiB free".into(),
            "0.01.681 I load_tensors: offloaded 43/43 layers to GPU".into(),
        ];
        let e = AppState::evidence_from(&lines, Some(&params("自动：NVIDIA GeForce RTX 5070 Laptop GPU（CUDA0）")));
        assert_eq!(e.initialized.as_deref(), Some("CUDA"));
        assert_eq!(e.assignment.as_deref(), Some("CUDA0"));
        assert!(e.note.is_none());
    }

    #[test]
    fn evidence_detects_requested_vs_actual_mismatch() {
        let lines: Vec<String> = vec![
            "0.00.361 I cmn  common_param:   - Vulkan0   : AMD Radeon(TM) 610M (32221 MiB, 30610 MiB free)".into(),
            "0.00.972 I llama_prepare_model_devices: using device Vulkan0 (AMD Radeon(TM) 610M)".into(),
        ];
        let e = AppState::evidence_from(&lines, Some(&params("手动：NVIDIA RTX（CUDA0）")));
        assert_eq!(e.initialized.as_deref(), Some("Vulkan"));
        assert!(e.note.unwrap().contains("实际初始化 Vulkan"));
    }
}
