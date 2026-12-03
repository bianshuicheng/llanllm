//! 主控端入口：Tauri 应用、命令注册、后台任务。

pub mod ai_tools;
pub mod ctl_server;
pub mod cuda;
pub mod discovery;
pub mod export;
pub mod hf;
pub mod llama;
pub mod mcp_api;
pub mod models;
pub mod pairing;
pub mod state;

use crate::common::db::Db;
use crate::common::paths;
use crate::common::protocol::CONTROL_PORT;
use state::{AppState, NodeView};
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::Arc;
use tauri::{AppHandle, Emitter, Manager, State};
use tauri_plugin_dialog::DialogExt;

pub fn run() {
    paths::ensure_dirs().expect("初始化数据目录失败");

    tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_fs::init())
        .plugin(tauri_plugin_opener::init())
        .setup(|app| {
            let handle = app.handle().clone();
            let db_path = paths::data_dir().join("master.db");
            let db = Db::open(&db_path)?;
            let state = Arc::new(AppState::new(db));
            // CUDA 组件一致性：v0.1.15/16 残留若与当前清单逐文件一致则复用，否则清理
            state.cuda.ensure_consistent();

            // 启动时把 DB 里的已配对节点读进内存（标记离线，等心跳）
            {
                let mut nodes = state.nodes.lock().unwrap();
                for row in state.db.list_nodes() {
                    let now = std::time::Instant::now() - std::time::Duration::from_secs(9999);
                    nodes.insert(
                        row.id.clone(),
                        state::LiveNode {
                            info: state::NodeInfo {
                                id: row.id.clone(),
                                hostname: row.hostname,
                                ips: vec![row.last_ip.clone()],
                                gpu: row.gpu.clone(),
                                vram_total_mb: row.vram_total_mb,
                                vram_free_mb: row.vram_free_mb,
                                gpu_kind: None,
                                vram_shared_mb: None,
                                gpu_util_pct: None,
                                gpu_mem_used_mb: None,
                                compute_backend: None,
                                cpu_pct: None,
                                mem_used_mb: None,
                                mem_total_mb: None,
                                net_rx_bps: None,
                                net_tx_bps: None,
                                version: row.version.unwrap_or_default(),
                                rpc_port: crate::common::protocol::RPC_PORT_DEFAULT,
                                ctl_port: CONTROL_PORT,
                            },
                            last_seen: now,
                            first_seen: now,
                            paired: true,
                            enabled: row.enabled,
                        },
                    );
                }
            }

            app.manage(state.clone());

            // 后台任务
            tauri::async_runtime::spawn(discovery::run_discovery(
                handle.clone(),
                state.clone(),
            ));
            // 控制服务器：接受被控端主动连接（配对 + 持久会话）
            tauri::async_runtime::spawn(ctl_server::run_ctl_server(
                handle.clone(),
                state.clone(),
            ));
            // 本机只读 MCP 接口（127.0.0.1 随机端口 + 随机令牌；不开放到局域网）
            tauri::async_runtime::spawn(mcp_api::run(handle.clone(), state.clone()));
            // 过期 PIN 清理
            tauri::async_runtime::spawn(pairing::run_pin_sweeper(
                handle.clone(),
                state.clone(),
            ));
            // 自动放行主控端口（UDP 47890 发现 + TCP 47891 控制），规则缺失才提权
            tauri::async_runtime::spawn(async move {
                auto_open_firewall(handle, state).await;
            });

            // 系统托盘：点叉号隐藏到托盘后台运行，llama-server 继续服务局域网
            crate::common::tray::intercept_close(app.handle());
            crate::common::tray::setup_tray(
                app.handle(),
                "LLM 局域网推理 · 主控台（后台运行中）",
                "显示主控台",
                "退出主控（停止所有子进程）",
            )?;

            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            get_role,
            get_master_info,
            get_nodes,
            create_pair_pin,
            cancel_pair_pin,
            remove_node,
            set_node_enabled,
            import_model_dialog,
            import_model,
            list_models,
            relocate_model_dialog,
            relocate_model,
            remove_model,
            get_models_dir,
            set_models_dir,
            open_dir,
            llama_start,
            llama_stop,
            llama_status,
            llama_nodes_progress,
            node_request,
            clear_node_cache,
            clear_master_cache,
            master_cache_info,
            allow_discovery_firewall,
            export_agent_installer,
            list_bootstrap_tokens,
            revoke_bootstrap_token,
            autostart_status,
            autostart_set,
            push_agent_update,
            set_master_gpu_device,
            set_master_gpu_choice,
            set_master_gpu_auto,
            set_auto_adapt,
            set_llama_locks,
            master_gpu_devices,
            cuda::cuda_local_status,
            cuda::cuda_local_download,
            cuda::cuda_local_cancel,
            cuda::cuda_local_activate,
            cuda::cuda_local_remove,
            cuda::cuda_local_clear_cache,
            cuda::cuda_relay_to_node,
            ai_tools::ai_connection_info,
            ai_tools::ai_test_model_api,
            ai_tools::ai_test_mcp,
            ai_tools::pick_mcp_config_file,
            ai_tools::mcp_config_preview,
            ai_tools::llama_restart,
            set_compute_mode,
            get_mcp_config,
            set_mcp_config,
            quick_bench,
            hf_list_files,
            hf_download,
            hf_cancel,
            hf_status,
            get_hf_mirror,
            set_hf_mirror,
        ])
        .run(tauri::generate_context!())
        .ok(); // 托盘「退出」触发 app.exit()，此处正常返回（子进程由 Job Object 整树终止）
}

// ———————— 命令 ————————

#[tauri::command]
pub fn get_role() -> String {
    "master".into()
}

#[derive(serde::Serialize)]
pub struct MasterInfo {
    pub master_id: String,
    pub master_name: String,
    pub models_dir: String,
    pub cache_dir: String,
    pub cache_bytes: u64,
    pub version: String,
    /// llama.cpp 运行时自检（缺 VC++ 运行库等问题的显式提示）
    pub runtime_ok: bool,
    pub runtime_message: String,
    /// 本机各网卡 IP（导出被控端时注入的是主用 IP）
    pub local_ips: Vec<String>,
    /// 主控自身监控（CPU/内存/GPU）
    pub metrics: Option<SelfMetrics>,
}

/// 主控自身监控快照（主控也是推理链路成员）
#[derive(serde::Serialize)]
pub struct SelfMetrics {
    pub cpu_pct: f32,
    pub mem_used_mb: u64,
    pub mem_total_mb: u64,
    pub gpu: serde_json::Value,
}

#[tauri::command]
pub fn get_master_info(state: State<'_, Arc<AppState>>) -> MasterInfo {
    let cache_dir = paths::cache_dir();
    let check = crate::common::sysinfo::runtime_selfcheck();
    let m = crate::common::sysinfo::quick_metrics();
    let gpu = crate::common::sysinfo::gpu_info();
    MasterInfo {
        master_id: state.master_id.clone(),
        master_name: state.master_name.clone(),
        models_dir: state.models_dir().to_string_lossy().into_owned(),
        cache_dir: cache_dir.to_string_lossy().into_owned(),
        cache_bytes: models::dir_size(&cache_dir),
        version: crate::common::sysinfo::app_version(),
        runtime_ok: check.ok,
        runtime_message: check.message,
        local_ips: crate::common::sysinfo::local_ips(),
        metrics: Some(SelfMetrics {
            cpu_pct: m.cpu_pct,
            mem_used_mb: m.mem_used_mb,
            mem_total_mb: m.mem_total_mb,
            gpu: serde_json::to_value(&gpu).unwrap_or_default(),
        }),
    }
}

#[tauri::command]
pub fn get_nodes(state: State<'_, Arc<AppState>>) -> Vec<NodeView> {
    state.nodes_snapshot()
}

#[derive(serde::Serialize)]
pub struct PinInfo {
    pub pin: String,
    pub expires_in_s: u64,
}

/// 生成配对 PIN：被控端在发现主控后主动连接并提交 PIN 证明
#[tauri::command]
pub fn create_pair_pin(
    app: AppHandle,
    state: State<'_, Arc<AppState>>,
    node_id: String,
) -> Result<PinInfo, String> {
    let _ = node_id; // 新架构下无需目标地址：被控通过广播应答发现主控后主动连入
    let pin = crate::common::crypto::gen_pin6();
    pairing::add_pending_pin(&state, &pin, std::time::Duration::from_secs(300), "手动配对");
    app.emit("pair-progress", serde_json::json!({
        "state": "waiting", "message": "请在被控端输入 PIN，被控端将主动连接完成配对…"
    })).ok();
    Ok(PinInfo { pin, expires_in_s: 300 })
}

#[tauri::command]
pub fn cancel_pair_pin(state: State<'_, Arc<AppState>>) {
    state.pending_pins.lock().unwrap().clear();
}

#[tauri::command]
pub fn remove_node(
    state: State<'_, Arc<AppState>>,
    node_id: String,
) -> Result<String, String> {
    state.db.delete_node(&node_id)?;
    state.nodes.lock().unwrap().remove(&node_id);
    // 断开该节点的控制会话（被控发现连接失效后会自动重试，直到解除配对）
    state.ctl_sessions.lock().unwrap().remove(&node_id);
    Ok("已删除配对记录（被控端不会自动解除，如需彻底解绑请在被控端点「解除配对」）".into())
}

/// 手动开关节点：是否参与推理（持久化，下次启动推理生效）
#[tauri::command]
pub fn set_node_enabled(
    state: State<'_, Arc<AppState>>,
    node_id: String,
    enabled: bool,
) -> Result<String, String> {
    let mut row = state
        .db
        .list_nodes()
        .into_iter()
        .find(|n| n.id == node_id)
        .ok_or("节点不存在")?;
    row.enabled = enabled;
    state.db.upsert_node(&row)?;
    if let Some(live) = state.nodes.lock().unwrap().get_mut(&node_id) {
        live.enabled = enabled;
    }
    Ok(if enabled {
        "已启用该节点参与推理（下次启动推理时生效）".to_string()
    } else {
        "已停用该节点（当前运行的推理不受影响，下次启动推理时不再包含它）".to_string()
    })
}

// ———————— 模型 ————————

#[tauri::command]
pub fn import_model_dialog(
    app: AppHandle,
    state: State<'_, Arc<AppState>>,
) -> Result<crate::common::db::ModelRow, String> {
    let picked = app
        .dialog()
        .file()
        .add_filter("GGUF 模型", &["gguf"])
        .add_filter("所有文件", &["*"])
        .blocking_pick_file();
    let path = match picked {
        Some(f) => file_path_to_string(f),
        None => return Err("已取消".into()),
    };
    let row = models::import_model(&state, &path)?;
    emit_models_changed(&app, "imported", Some(&row.id));
    Ok(row)
}

#[tauri::command]
pub fn import_model(
    app: AppHandle,
    state: State<'_, Arc<AppState>>,
    path: String,
) -> Result<crate::common::db::ModelRow, String> {
    let row = models::import_model(&state, &path)?;
    emit_models_changed(&app, "imported", Some(&row.id));
    Ok(row)
}

#[tauri::command]
pub fn list_models(state: State<'_, Arc<AppState>>) -> Vec<crate::common::db::ModelRow> {
    models::list_models(&state)
}

fn emit_models_changed(app: &AppHandle, reason: &str, id: Option<&str>) {
    app.emit(
        "models-changed",
        serde_json::json!({
            "reason": reason,
            "model_id": id,
            "at": chrono::Utc::now().timestamp(),
        }),
    )
    .ok();
}

pub(crate) fn file_path_to_string(f: tauri_plugin_dialog::FilePath) -> String {
    match f {
        tauri_plugin_dialog::FilePath::Url(u) => u.to_string(),
        tauri_plugin_dialog::FilePath::Path(p) => p.to_string_lossy().into_owned(),
    }
}

#[tauri::command]
pub fn relocate_model_dialog(
    app: AppHandle,
    state: State<'_, Arc<AppState>>,
    id: String,
) -> Result<crate::common::db::ModelRow, String> {
    let _row = state.db.get_model(&id).ok_or("条目不存在")?;
    let picked = app
        .dialog()
        .file()
        .add_filter("GGUF 模型", &["gguf"])
        .add_filter("所有文件", &["*"])
        .blocking_pick_file();
    let path = match picked {
        Some(f) => file_path_to_string(f),
        None => return Err("已取消".into()),
    };
    let row = models::relocate_model(&state, &id, &path)?;
    emit_models_changed(&app, "relocated", Some(&id));
    Ok(row)
}

#[tauri::command]
pub fn relocate_model(
    app: AppHandle,
    state: State<'_, Arc<AppState>>,
    id: String,
    new_path: String,
) -> Result<crate::common::db::ModelRow, String> {
    let row = models::relocate_model(&state, &id, &new_path)?;
    emit_models_changed(&app, "relocated", Some(&id));
    Ok(row)
}

#[tauri::command]
pub fn remove_model(
    app: AppHandle,
    state: State<'_, Arc<AppState>>,
    id: String,
    delete_file: bool,
) -> Result<String, String> {
    models::remove_model(&state, &id, delete_file)?;
    emit_models_changed(&app, "removed", Some(&id));
    Ok(if delete_file {
        "已删除记录与文件".into()
    } else {
        "已删除记录（文件保留在原位置）".into()
    })
}

#[tauri::command]
pub fn get_models_dir(state: State<'_, Arc<AppState>>) -> String {
    state.models_dir().to_string_lossy().into_owned()
}

#[tauri::command]
pub fn set_models_dir(
    app: AppHandle,
    state: State<'_, Arc<AppState>>,
    new_dir: String,
    move_files: bool,
) -> Result<serde_json::Value, String> {
    let moved = models::change_models_dir(&state, &new_dir, move_files)?;
    emit_models_changed(&app, "models_dir", None);
    Ok(serde_json::json!({
        "moved": moved,
        "dir": new_dir,
        "message": if move_files {
            format!("模型目录已更改，迁移了 {moved} 个文件")
        } else {
            "模型目录已更改（未迁移文件）".to_string()
        }
    }))
}

#[tauri::command]
pub fn open_dir(path: String) -> Result<(), String> {
    let p = PathBuf::from(&path);
    if !p.exists() {
        std::fs::create_dir_all(&p).map_err(|e| format!("目录不存在且无法创建：{e}"))?;
    }
    #[cfg(windows)]
    {
        std::process::Command::new("explorer")
            .arg(&p)
            .spawn()
            .map_err(|e| format!("打开目录失败: {e}"))?;
    }
    #[cfg(not(windows))]
    {
        let _ = p;
        return Err("当前平台未实现".into());
    }
    Ok(())
}

// ———————— 本机计算设备选择（两层映射） ————————

/// `llama-server --list-devices` 解析（CUDA/Vulkan/SYCL/CPU）。
/// 带结果缓存（60s TTL），避免设置页轮询时反复枚举。
static MASTER_DEVICE_CACHE: std::sync::Mutex<
    Option<(std::time::Instant, Vec<crate::common::device::BackendDevice>)>,
> = std::sync::Mutex::new(None);

/// CUDA 组件安装/移除后立即让设备枚举缓存失效。
pub fn invalidate_device_cache() {
    if let Ok(mut g) = MASTER_DEVICE_CACHE.lock() {
        *g = None;
    }
}

fn llama_devices() -> Vec<crate::common::device::BackendDevice> {
    use crate::common::device::BackendDevice;
    if let Ok(guard) = MASTER_DEVICE_CACHE.lock() {
        if let Some((t, v)) = guard.as_ref() {
            if t.elapsed().as_secs() < 60 {
                return v.clone();
            }
        }
    }
    let mut devs: Vec<BackendDevice> = Vec::new();
    if let Some(dir) = paths::runtime_dir() {
        let exe = dir.join("llama-server.exe");
        if exe.exists() {
            let mut cmd = std::process::Command::new(&exe);
            cmd.arg("--list-devices");
            #[cfg(windows)]
            {
                use std::os::windows::process::CommandExt;
                const CREATE_NO_WINDOW: u32 = 0x0800_0000;
                cmd.creation_flags(CREATE_NO_WINDOW);
            }
            if let Ok(out) = cmd.output() {
                // b12318 部分后端把设备列表写到 stderr，合并解析
                let mut text = String::from_utf8_lossy(&out.stdout).into_owned();
                text.push('\n');
                text.push_str(&String::from_utf8_lossy(&out.stderr));
                devs = crate::common::device::parse_list_devices(&text);
            }
        }
    }
    if let Ok(mut guard) = MASTER_DEVICE_CACHE.lock() {
        *guard = Some((std::time::Instant::now(), devs.clone()));
    }
    devs
}

/// 物理适配器（DXGI，过滤远程控制类虚拟显示驱动），用于把运行时设备
/// 关联回真实显卡并持久化选择。
fn master_adapters() -> Vec<crate::common::device::AdapterId> {
    let gpus: Vec<_> = crate::common::sysinfo::dxgi_gpus()
        .into_iter()
        .filter(|g| {
            g.name
                .as_deref()
                .map(|n| {
                    let n = n.to_lowercase();
                    ![
                        "mirage",
                        "virtual",
                        "indirect",
                        "displaylink",
                        "todesk",
                        "sunlogin",
                        "anydesk",
                        "teamviewer",
                        "remote",
                    ]
                    .iter()
                    .any(|p| n.contains(p))
                })
                .unwrap_or(false)
        })
        .collect();
    crate::common::resources::unique_adapters(gpus)
}

fn persist_gpu_choice(
    state: &Arc<AppState>,
    choice: &crate::common::device::DeviceChoice,
) -> Result<(), String> {
    let json = serde_json::to_string(choice).map_err(|e| e.to_string())?;
    state.db.set_setting("device_choice_json", &json)?;
    // 清掉旧整数配置，避免下次又被当成待迁移
    state.db.set_setting("gpu_device_index", "-1")?;
    Ok(())
}

/// 读取持久化选择。旧版只有 `gpu_device_index`（Vulkan 索引）：
/// 仅在能唯一确定物理显卡时迁移，否则返回「待确认」（不落盘）。
fn master_gpu_choice(
    state: &Arc<AppState>,
    devices: &[crate::common::device::BackendDevice],
    adapters: &[crate::common::device::AdapterId],
) -> crate::common::device::DeviceChoice {
    if let Some(json) = state.db.get_setting("device_choice_json") {
        if let Ok(c) = serde_json::from_str::<crate::common::device::DeviceChoice>(&json) {
            return c;
        }
    }
    let legacy = state
        .db
        .get_setting("gpu_device_index")
        .and_then(|s| s.parse::<i64>().ok())
        .unwrap_or(-1);
    crate::common::device::migrate_legacy_index(legacy, devices, adapters)
}

fn auto_adapt_enabled(state: &Arc<AppState>) -> bool {
    state
        .db
        .get_setting("auto_adapt")
        .map(|s| s != "false")
        .unwrap_or(true)
}

fn llama_lock_flags(state: &Arc<AppState>) -> (bool, bool) {
    let lock_ctx = state
        .db
        .get_setting("lock_ctx")
        .map(|s| s == "true")
        .unwrap_or(false);
    let lock_ngl = state
        .db
        .get_setting("lock_ngl")
        .map(|s| s == "true")
        .unwrap_or(false);
    (lock_ctx, lock_ngl)
}

#[tauri::command]
pub fn set_master_gpu_choice(
    state: State<'_, Arc<AppState>>,
    backend: String,
    index: usize,
) -> Result<String, String> {
    let devices = llama_devices();
    let adapters = master_adapters();
    let Some(dev) = devices
        .iter()
        .find(|d| d.backend.eq_ignore_ascii_case(&backend) && d.index == index)
    else {
        return Err(format!(
            "设备 {backend}{index} 不在当前枚举列表中（请刷新设备列表后重试）"
        ));
    };
    let choice = match crate::common::device::match_adapter(dev, &adapters) {
        Some(adapter) => {
            crate::common::device::DeviceChoice::pinned_to(adapter, Some(dev.backend.clone()))
        }
        None => crate::common::device::DeviceChoice {
            backend: Some(dev.backend.clone()),
            adapter: None,
            pinned: true,
            pending_reason: Some(format!(
                "无法把「{}」关联到物理显卡（名称/显存不匹配），只能锁定后端；设备重排后索引可能变化。",
                dev.name
            )),
        },
    };
    persist_gpu_choice(state.inner(), &choice)?;
    Ok(format!(
        "本机计算设备已固定为 {} {}；下次启动推理服务时生效",
        dev.backend, dev.name
    ))
}

#[tauri::command]
pub fn set_master_gpu_auto(state: State<'_, Arc<AppState>>) -> Result<String, String> {
    persist_gpu_choice(state.inner(), &crate::common::device::DeviceChoice::auto())?;
    Ok("本机计算设备已设为「自动（按显存与成功记录择优）」；下次启动推理服务时生效".into())
}

/// 旧版按整数索引选择（Vulkan 语义）的兼容入口。
#[tauri::command]
pub fn set_master_gpu_device(
    state: State<'_, Arc<AppState>>,
    index: i64,
) -> Result<String, String> {
    if index < 0 {
        return set_master_gpu_auto(state);
    }
    let devices = llama_devices();
    let d = devices
        .iter()
        .find(|d| d.backend == "Vulkan" && d.index == index as usize)
        .or_else(|| devices.iter().find(|d| d.index == index as usize));
    match d {
        Some(d) => set_master_gpu_choice(state, d.backend.clone(), d.index),
        None => Err(format!("未找到设备索引 {index}（请刷新设备列表）")),
    }
}

#[tauri::command]
pub fn set_auto_adapt(state: State<'_, Arc<AppState>>, enabled: bool) -> Result<String, String> {
    state
        .db
        .set_setting("auto_adapt", if enabled { "true" } else { "false" })?;
    Ok(if enabled {
        "已开启自动适配：失败时会自动降低层数/上下文重试（每次启动最多 2 次）".into()
    } else {
        "已关闭自动适配：失败后保留现场，等待手动调整".to_string()
    })
}

#[tauri::command]
pub fn set_llama_locks(
    state: State<'_, Arc<AppState>>,
    lock_ctx: bool,
    lock_ngl: bool,
) -> Result<String, String> {
    state
        .db
        .set_setting("lock_ctx", if lock_ctx { "true" } else { "false" })?;
    state
        .db
        .set_setting("lock_ngl", if lock_ngl { "true" } else { "false" })?;
    Ok(format!(
        "高级参数锁定：上下文={}，GPU 层数={}",
        if lock_ctx { "锁定" } else { "允许自动调整" },
        if lock_ngl { "锁定" } else { "允许自动调整" }
    ))
}

#[tauri::command]
pub fn master_gpu_devices(state: State<'_, Arc<AppState>>) -> serde_json::Value {
    let devices = llama_devices();
    let adapters = master_adapters();
    let choice = master_gpu_choice(state.inner(), &devices, &adapters);
    let (lock_ctx, lock_ngl) = llama_lock_flags(state.inner());
    serde_json::json!({
        "adapters": adapters,
        "devices": devices,
        "choice": choice,
        "auto_adapt": auto_adapt_enabled(state.inner()),
        "lock_ctx": lock_ctx,
        "lock_ngl": lock_ngl,
    })
}

// ———————— 推理服务 ————————

/// 收集 RPC 拨号目标：对每个在线已配对且启用的节点发起 rpc.targets 询问，
/// 优先用控制会话的真实对端 IP；问不通回退会话对端 IP。
/// 返回 (node_id, "ip:port") —— node_id 用于「本次运行节点清单」（加载进度按本次运行展示）。
async fn collect_rpc_targets(state: &Arc<AppState>) -> Vec<(String, String)> {
    let sessions: Vec<(String, String, Arc<crate::master::ctl_server::CtlSession>)> = {
        let nodes = state.nodes.lock().unwrap();
        let sessions = state.ctl_sessions.lock().unwrap();
        let mut out = Vec::new();
        for n in nodes
            .values()
            .filter(|n| n.paired && n.enabled && n.last_seen.elapsed() < std::time::Duration::from_secs(7))
        {
            if let Some(s) = sessions.get(&n.info.id) {
                out.push((n.info.id.clone(), n.info.hostname.clone(), Arc::clone(s)));
            }
        }
        out
    };
    let mut out = Vec::new();
    for (node_id, _hostname, session) in sessions {
        // 手动开关为「禁用」的节点不参与推理（上面的 filter 已保证）
        let fallback = format!(
            "{}:{}",
            session.peer_ip,
            crate::common::protocol::RPC_PORT_DEFAULT
        );
        let target = match tokio::time::timeout(
            std::time::Duration::from_secs(5),
            session.request("rpc.targets", serde_json::json!({})),
        )
        .await
        {
            Ok(Ok(v)) => {
                if let Some(free) = v.get("vram_free_mb").and_then(|x| x.as_u64()) {
                    let mut nodes = state.nodes.lock().unwrap();
                    if let Some(live) = nodes.get_mut(&node_id) {
                        live.info.vram_free_mb = Some(free);
                    }
                }
                let ip = v
                    .get("ips")
                    .and_then(|x| x.as_array())
                    .and_then(|a| a.first())
                    .and_then(|x| x.as_str())
                    .map(String::from)
                    .unwrap_or_else(|| session.peer_ip.clone());
                let port = v
                    .get("rpc_port")
                    .and_then(|x| x.as_u64())
                    .map(|x| x as u16)
                    .unwrap_or(crate::common::protocol::RPC_PORT_DEFAULT);
                format!("{ip}:{port}")
            }
            _ => fallback,
        };
        if !target.starts_with(':') {
            out.push((node_id, target));
        }
    }
    out
}

#[tauri::command]
pub async fn llama_start(
    app: AppHandle,
    state: State<'_, Arc<AppState>>,
    model_id: String,
    ctx_size: u32,
    ngl: i32,
    port: u16,
    // 计算模式：0 自动 / 1 CPU / 2 GPU
    compute_mode: Option<i64>,
) -> Result<state::LlamaStatusView, String> {
    // 运行时自检先行：干净机器缺 VC++ 运行库时给出明确中文原因，而不是黑盒失败
    let check = crate::common::sysinfo::runtime_selfcheck();
    if !check.ok {
        return Err(format!("llama.cpp 运行时不可用：{}", check.message));
    }

    let model = state.db.get_model(&model_id).ok_or("模型条目不存在")?;
    let status = state.validate_model(&model);
    if status != "ok" {
        return Err(match status.as_str() {
            "missing" => format!(
                "模型文件不可用：{}（文件被移动或删除）。请到「模型管理」点击「重新定位」。",
                model.path
            ),
            "size_mismatch" => format!(
                "模型文件内容已变化：{}（大小与导入时不一致）。请重新定位或移除。",
                model.path
            ),
            _ => format!("模型状态异常：{status}"),
        });
    }

    // 自动收集所有在线已配对且启用的节点（真实连接 IP 优先）
    let collected = collect_rpc_targets(state.inner()).await;
    let targets: Vec<String> = collected.iter().map(|(_, t)| t.clone()).collect();
    let start_nodes: Vec<String> = collected.iter().map(|(id, _)| id.clone()).collect();

    // 计算模式：参数优先 → DB 设置 → 自动
    let mode = compute_mode
        .or_else(|| {
            state
                .db
                .get_setting("compute_mode")
                .and_then(|s| s.parse::<i64>().ok())
        })
        .unwrap_or(0);
    let cpu_mode =
        crate::common::compute_mode::ComputeMode::from_i64(mode)
            == crate::common::compute_mode::ComputeMode::Cpu;
    // CPU 模式且无远端节点才是纯本机 CPU；有节点时层可卸载到 RPC
    let effective_ngl = if cpu_mode && targets.is_empty() { 0 } else { ngl };

    // 本机设备：两层映射（物理适配器 + 后端偏好）。自动模式按显存/成功记录择优。
    let devs = llama_devices();
    let adapters = master_adapters();
    let choice = master_gpu_choice(state.inner(), &devs, &adapters);
    let meta = crate::common::gguf::read_meta(std::path::Path::new(&model.path));
    let est = crate::common::resources::estimate(meta.as_ref(), model.size, ctx_size);
    // 选卡只按「权重」筛选：KV/计算缓冲可在加载阶段再降，不能因为它们
    // 把独显误判为放不下而退回核显。有远端节点时本机只分担部分权重。
    let local_need = if targets.is_empty() {
        est.weights_mb
    } else {
        (est.weights_mb / (targets.len() as u64 + 1)).max(512)
    };
    // 成功记录只在同作用域内复用（模型/大小=量化、上下文、节点、运行时版本）
    let scope = {
        let probe = state::StartParams {
            model_path: model.path.clone(),
            model_name: model.name.clone(),
            model_size: model.size,
            ctx_size,
            ngl,
            port,
            rpc_targets: targets.clone(),
            start_nodes: start_nodes.clone(),
            compute_mode: mode,
            mcp_config_path: None,
            device_name: None,
            device_choice: choice.clone(),
            requested: String::new(),
            resolved_adapter: None,
            resolved_backend: None,
            auto_adapt: true,
            lock_ctx: false,
            lock_ngl: false,
            scope: String::new(),
        };
        llama::compute_scope(&probe)
    };
    let last_success = {
        let ls = state.last_success.lock().unwrap().clone();
        ls.filter(|s| s.scope == scope)
            .map(|s| (s.backend, s.adapter))
    };
    let last_pair = last_success.as_ref().map(|(b, a)| (b.as_str(), a));
    let resolution = crate::common::device::resolve_choice(
        &choice,
        &devs,
        &adapters,
        local_need,
        last_pair,
    );
    let device_name = if cpu_mode {
        None
    } else {
        resolution.device.as_ref().map(|d| d.arg())
    };
    let requested_label = if cpu_mode {
        "CPU 计算模式（不启用 GPU）".to_string()
    } else {
        resolution.requested.clone()
    };
    if !cpu_mode {
        if let Some(d) = &resolution.device {
            app.emit(
                "llama-log",
                format!(
                    "[设备] {} → 本次使用 {} {}（{}权重约 {} MiB，含 KV/计算缓冲约 {} MiB）{}",
                    resolution.requested,
                    d.backend,
                    d.name,
                    if est.approximate { "粗估" } else { "按 GGUF 元数据，" },
                    local_need,
                    est.total_gpu_mb,
                    resolution
                        .note
                        .as_deref()
                        .map(|n| format!("；{n}"))
                        .unwrap_or_default()
                ),
            )
            .ok();
        } else if let Some(n) = &resolution.note {
            app.emit(
                "llama-log",
                format!("[设备] {}（{n}）", resolution.requested),
            )
            .ok();
        }
    }

    // MCP server 配置（Cursor 兼容 JSON 文件；设置页管理路径）
    let mcp_path = state.db.get_setting("mcp_config_path").filter(|s| !s.is_empty());
    let (lock_ctx, lock_ngl) = llama_lock_flags(state.inner());
    let auto_adapt = auto_adapt_enabled(state.inner());

    // 用户手动启动：清空上一轮计划历史/失败卡片/重试计数
    *state.llama_retry.lock().unwrap() = None;
    *state.llama_failure.lock().unwrap() = None;
    {
        let mut hist = state.llama_plan_history.lock().unwrap();
        hist.clear();
        hist.push(format!(
            "原方案：设备={} ctx={} ngl={} 节点={} 自动调整={}",
            requested_label,
            ctx_size,
            effective_ngl,
            if targets.is_empty() {
                "仅本机".to_string()
            } else {
                targets.join(",")
            },
            if auto_adapt { "开" } else { "关" }
        ));
    }

    let params = state::StartParams {
        model_path: model.path.clone(),
        model_name: model.name.clone(),
        model_size: model.size,
        ctx_size,
        ngl,
        port,
        rpc_targets: targets,
        start_nodes,
        compute_mode: mode,
        mcp_config_path: mcp_path,
        device_name,
        device_choice: choice,
        requested: requested_label,
        resolved_adapter: if cpu_mode { None } else { resolution.adapter.clone() },
        resolved_backend: if cpu_mode {
            None
        } else {
            resolution.device.as_ref().map(|d| d.backend.clone())
        },
        auto_adapt,
        lock_ctx,
        lock_ngl,
        scope,
    };
    llama::start_llama(app, state.inner().clone(), params)?;
    Ok(state.llama_status())
}

/// 设置计算模式（主控本机，持久化）
#[tauri::command]
pub fn set_compute_mode(state: State<'_, Arc<AppState>>, mode: i64) -> Result<String, String> {
    let m = crate::common::compute_mode::ComputeMode::from_i64(mode);
    state.db.set_setting("compute_mode", &m.as_i64().to_string())?;
    Ok(format!("本机计算模式已设为「{}」，下次启动推理时生效", m.label()))
}

/// MCP 配置管理（仅可信 MCP server！子进程继承 llama-server 权限）
#[tauri::command]
pub fn get_mcp_config(state: State<'_, Arc<AppState>>) -> serde_json::Value {
    let path = state
        .db
        .get_setting("mcp_config_path")
        .unwrap_or_default();
    let (exists, json_preview) = if path.is_empty() {
        (false, String::new())
    } else {
        let p = std::path::Path::new(&path);
        let exists = p.exists();
        let preview = if exists {
            std::fs::read_to_string(p)
                .map(|s| s.chars().take(2000).collect())
                .unwrap_or_default()
        } else {
            String::new()
        };
        (exists, preview)
    };
    serde_json::json!({ "path": path, "exists": exists, "json_preview": json_preview })
}

#[tauri::command]
pub fn set_mcp_config(
    state: State<'_, Arc<AppState>>,
    path: String,
) -> Result<String, String> {
    let path = path.trim().replace('"', "");
    if !path.is_empty() {
        let p = std::path::Path::new(&path);
        if !p.exists() {
            return Err(format!("MCP 配置文件不存在：{path}"));
        }
        // 基本格式校验：必须是包含 mcpServers 的 JSON
        let text = std::fs::read_to_string(p).map_err(|e| e.to_string())?;
        let v: serde_json::Value =
            serde_json::from_str(&text).map_err(|e| format!("MCP JSON 格式错误：{e}"))?;
        if v.get("mcpServers").is_none() {
            return Err("MCP JSON 必须包含顶层 mcpServers 对象".into());
        }
    }
    state.db.set_setting("mcp_config_path", &path)?;
    Ok(if path.is_empty() {
        "已禁用 MCP server".to_string()
    } else {
        format!("MCP 配置已设为 {path}，下次启动推理时生效；仅启用可信 MCP server")
    })
}

/// 秒级性能评测：模型已加载时用短请求测 TTFT 与生成速度（几秒完成）。
/// 注意：不重新加载模型（那要几十秒），直接对已运行的 /v1 服务发一个小请求。
#[tauri::command]
pub async fn quick_bench(
    state: State<'_, Arc<AppState>>,
    prompt: Option<String>,
) -> Result<serde_json::Value, String> {
    let (running, port) = {
        let g = state.llama.lock().unwrap();
        match g.as_ref() {
            Some(p) => (true, p.port),
            None => (false, crate::common::protocol::LLAMA_PORT_DEFAULT),
        }
    };
    if !running {
        return Err("推理服务未运行——请先启动服务并等待「可对话」后再评测".into());
    }
    let base = format!("http://127.0.0.1:{port}");
    // 先探测健康状态
    let client = reqwest::Client::new();
    if !client
        .get(format!("{base}/health"))
        .send()
        .await
        .map(|r| r.status().is_success())
        .unwrap_or(false)
    {
        return Err("模型尚未加载完成（/health 未通过），请稍候再评测".into());
    }

    let prompt = prompt.unwrap_or_else(|| "用一句话介绍你自己。".to_string());
    let body = serde_json::json!({
        "messages": [{ "role": "user", "content": prompt }],
        "max_tokens": 64,
        "temperature": 0.0,
        "stream": true,
    });
    let start = std::time::Instant::now();
    let resp = client
        .post(format!("{base}/v1/chat/completions"))
        .json(&body)
        .send()
        .await
        .map_err(|e| format!("评测请求失败：{e}"))?;
    if !resp.status().is_success() {
        return Err(format!("评测请求 HTTP {}", resp.status()));
    }
    let mut stream = resp.bytes_stream();
    use futures_util::StreamExt;
    let mut first_token_ms: Option<u64> = None;
    let mut token_count = 0usize;
    let mut buf = String::new();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|e| e.to_string())?;
        buf.push_str(&String::from_utf8_lossy(&chunk));
        while let Some(pos) = buf.find("\n\n") {
            let line = buf[..pos].to_string();
            buf = buf[pos + 2..].to_string();
            for l in line.lines() {
                let t = l.trim();
                if !t.starts_with("data:") || t.contains("[DONE]") {
                    continue;
                }
                let payload = t[5..].trim();
                if let Ok(j) = serde_json::from_str::<serde_json::Value>(payload) {
                    if let Some(delta) = j["choices"][0]["delta"]["content"].as_str() {
                        if !delta.is_empty() {
                            if first_token_ms.is_none() {
                                first_token_ms = Some(start.elapsed().as_millis() as u64);
                            }
                            // 粗略按 4 字符/token 计（中英文混合近似），够用于方案对比
                            token_count += (delta.chars().count() + 3) / 4;
                        }
                    }
                }
            }
        }
    }
    let total_ms = start.elapsed().as_millis() as u64;
    let tok_s = if total_ms > 0 {
        (token_count as f64) / (total_ms as f64 / 1000.0)
    } else {
        0.0
    };
    Ok(serde_json::json!({
        "first_token_ms": first_token_ms,
        "total_ms": total_ms,
        "tokens_approx": token_count,
        "tokens_per_sec": (tok_s * 10.0).round() / 10.0,
        "note": "TTFT=首字延迟；tok/s 为近似值（按 4 字符/token 估算）",
    }))
}

#[tauri::command]
pub fn llama_stop(state: State<'_, Arc<AppState>>) -> Result<state::LlamaStatusView, String> {
    llama::stop_llama(&state)?;
    Ok(state.llama_status())
}

#[tauri::command]
pub fn llama_status(state: State<'_, Arc<AppState>>) -> state::LlamaStatusView {
    state.llama_status()
}

/// 每节点的模型加载进度（权重缓存落盘量 / 模型总大小，封顶 99%，
/// 全部就绪由 llama_status.chat_ready 标记）。
#[tauri::command]
pub async fn llama_nodes_progress(
    state: State<'_, Arc<AppState>>,
) -> Result<Vec<serde_json::Value>, String> {
    // 只看**本次运行**的节点清单（评审：缓存可能来自上一次运行、
    // 禁用/失联节点不应出现在本轮进度里）
    let (model_size, running, start_nodes) = {
        let g = state.llama.lock().unwrap();
        (
            g.as_ref().map(|p| p.model_size),
            g.is_some(),
            g.as_ref().map(|p| p.start_nodes.clone()).unwrap_or_default(),
        )
    };
    if !running {
        return Err("推理服务未运行".into());
    }
    let model_size = model_size.unwrap_or(0);
    if model_size == 0 {
        return Err("模型大小未知".into());
    }
    let sessions: Vec<(String, String, Arc<crate::master::ctl_server::CtlSession>)> = {
        let sessions = state.ctl_sessions.lock().unwrap();
        start_nodes
            .iter()
            .filter_map(|id| {
                sessions.get(id).map(|s| {
                    let host = state
                        .nodes
                        .lock()
                        .unwrap()
                        .get(id)
                        .map(|n| n.info.hostname.clone())
                        .unwrap_or_else(|| id.clone());
                    (id.clone(), host, Arc::clone(s))
                })
            })
            .collect()
    };
    let mut out = Vec::new();
    for (id, hostname, session) in sessions {
        let pct = match tokio::time::timeout(
            std::time::Duration::from_secs(5),
            session.request("cache.info", serde_json::json!({})),
        )
        .await
        {
            Ok(Ok(v)) => v
                .get("bytes")
                .and_then(|b| b.as_u64())
                .map(|b| ((b as f64 / model_size as f64) * 100.0).min(99.0)),
            _ => None,
        };
        out.push(serde_json::json!({ "id": id, "hostname": hostname, "pct": pct }));
    }
    Ok(out)
}

// ———————— 节点控制（缓存等，经持久会话下发） ————————

#[tauri::command]
pub async fn node_request(
    state: State<'_, Arc<AppState>>,
    node_id: String,
    method: String,
    params: serde_json::Value,
) -> Result<serde_json::Value, String> {
    let session = state
        .ctl_sessions
        .lock()
        .unwrap()
        .get(&node_id)
        .map(Arc::clone)
        .ok_or_else(|| "节点未连接（等待被控端主动连接主控）".to_string())?;
    session.request(&method, params).await
}

#[tauri::command]
pub async fn clear_node_cache(
    state: State<'_, Arc<AppState>>,
    node_id: String,
) -> Result<String, String> {
    let session = state
        .ctl_sessions
        .lock()
        .unwrap()
        .get(&node_id)
        .map(Arc::clone)
        .ok_or_else(|| "节点未连接（等待被控端主动连接主控）".to_string())?;
    let v = session
        .request("cache.clear", serde_json::json!({}))
        .await
        .map_err(|e| format!("清理被控缓存失败：{e}"))?;
    Ok(v.as_str().unwrap_or("已完成").to_string())
}

#[tauri::command]
pub fn clear_master_cache(state: State<'_, Arc<AppState>>) -> Result<String, String> {
    models::clear_master_cache(&state)
}

#[derive(serde::Serialize)]
pub struct CacheInfo {
    pub bytes: u64,
    pub path: String,
    pub human: String,
}

#[tauri::command]
pub fn master_cache_info(_state: State<'_, Arc<AppState>>) -> CacheInfo {
    let dir = paths::cache_dir();
    let bytes = models::dir_size(&dir);
    CacheInfo {
        bytes,
        path: dir.to_string_lossy().into_owned(),
        human: llama::format_bytes(bytes),
    }
}

// ———————— 防火墙（主控自身，自动放行） ————————

const FW_RULE_DISCOVERY: &str = "LLanLLM Master Discovery";
const FW_RULE_CTL: &str = "LLanLLM Master CTL";

fn master_firewall_rules_present() -> bool {
    let out = crate::common::elevate::run_ps(
        "netsh advfirewall firewall show rule name=\"LLanLLM Master Discovery\"; netsh advfirewall firewall show rule name=\"LLanLLM Master CTL\"",
    );
    out.map(|s| {
        s.contains(FW_RULE_DISCOVERY) && s.contains(FW_RULE_CTL)
    })
    .unwrap_or(false)
}

/// 主控防火墙脚本：UDP 47890（心跳入站）+ TCP 47891（被控控制连接入站）。
/// profile=any：Windows 把家庭/办公网判成「公用」时（v0.1.0 的实际故障）规则也生效；
/// 入站来源用 localsubnet 限制到本网段，不因 profile=any 扩大暴露面。
fn master_firewall_script() -> String {
    format!(
        r#"netsh advfirewall firewall delete rule name="{FW_RULE_DISCOVERY}"
netsh advfirewall firewall delete rule name="{FW_RULE_CTL}"
netsh advfirewall firewall add rule name="{FW_RULE_DISCOVERY}" dir=in action=allow protocol=UDP localport=47890 remoteip=localsubnet profile=any
netsh advfirewall firewall add rule name="{FW_RULE_CTL}" dir=in action=allow protocol=TCP localport=47891 remoteip=localsubnet profile=any
"#
    )
}

/// 启动时自动放行主控端口（UDP 47890 心跳入站 + TCP 47891 被控控制连接入站）。
/// 规则已存在则跳过（不重复弹 UAC）。
async fn auto_open_firewall(app: AppHandle, _state: Arc<AppState>) {
    if master_firewall_rules_present() {
        app.emit("firewall-status", serde_json::json!({
            "ok": true, "message": "防火墙规则已就绪（UDP 47890 / TCP 47891）"
        })).ok();
        return;
    }
    let script = paths::data_dir().join("fw-master-auto.cmd");
    let content = master_firewall_script();
    if std::fs::write(&script, content).is_err() {
        app.emit("firewall-status", serde_json::json!({
            "ok": false, "message": "无法写入防火墙脚本（数据目录不可写）"
        })).ok();
        return;
    }
    app.emit("firewall-status", serde_json::json!({
        "ok": false,
        "message": "正在自动放行主控端口（UDP 47890 / TCP 47891），请在弹出的管理员确认框中点「是」…"
    })).ok();
    match crate::common::elevate::run_elevated_cmd(&script, "放行主控端口") {
        Ok(_) => {
            app.emit("firewall-status", serde_json::json!({
                "ok": true, "message": "已自动放行主控端口（UDP 47890 / TCP 47891）"
            })).ok();
        }
        Err(e) => {
            app.emit("firewall-status", serde_json::json!({
                "ok": false,
                "message": format!("主控端口自动放行失败：{e}（被控端将无法发现/连接本机，可稍后在「节点管理」重试）")
            })).ok();
        }
    }
}

/// 手动重试放行（设置页/节点页按钮）
#[tauri::command]
pub fn allow_discovery_firewall(app: AppHandle) -> Result<String, String> {
    let script = paths::data_dir().join("fw-master-manual.cmd");
    std::fs::write(&script, master_firewall_script()).map_err(|e| format!("写脚本失败: {e}"))?;
    crate::common::elevate::run_elevated_cmd(&script, "放行主控端口")
        .map(|_| "已放行 UDP 47890（发现）与 TCP 47891（被控控制连接），全部网络类型、限本网段".to_string())
        .map_err(|e| {
            app.emit("firewall-error", e.clone()).ok();
            e
        })
}

// ———————— 导出被控端 ————————

#[tauri::command]
pub fn export_agent_installer(
    app: AppHandle,
    state: State<'_, Arc<AppState>>,
    label: Option<String>,
) -> Result<String, String> {
    let template = export::locate_template().ok_or_else(|| {
        "未找到被控端安装器模板。请先构建被控端安装包（agent-installer.exe）并放到主控程序目录。"
            .to_string()
    })?;

    let master_name = &state.master_name;
    let picked = app
        .dialog()
        .file()
        .set_file_name(format!("LLM被控端-引导安装-{master_name}.exe").as_str())
        .add_filter("可执行文件", &["exe"])
        .blocking_save_file();
    let out = match picked {
        Some(f) => file_path_to_string(f),
        None => return Err("已取消".into()),
    };

    // 每次导出生成新的长期引导码并落库（主控重启后依然有效，可在导出记录里作废）
    let cfg = export::create_bootstrap(state.inner(), &label.unwrap_or_else(|| "导出安装包".into()))?;
    let size = export::inject_and_write(Path::new(&template), &cfg, Path::new(&out))?;

    Ok(format!(
        "已导出被控端安装包：{}\n大小 {:.1} MB。\n引导码长期有效（可在「导出记录」中作废）；\
         把该文件拷到新电脑双击安装，装完启动即自动入网，无需输入 PIN。",
        out,
        size as f64 / 1048576.0,
    ))
}

// ———————— 导出记录（引导码管理） ————————

#[derive(serde::Serialize)]
pub struct BootstrapTokenView {
    pub id: String,
    pub label: String,
    pub created_at: i64,
    pub expires_at: i64,
    pub use_count: i64,
    pub last_used_at: Option<i64>,
}

#[tauri::command]
pub fn list_bootstrap_tokens(state: State<'_, Arc<AppState>>) -> Vec<BootstrapTokenView> {
    state
        .db
        .list_tokens()
        .into_iter()
        .map(|t| BootstrapTokenView {
            id: t.id,
            label: t.label,
            created_at: t.created_at,
            expires_at: t.expires_at,
            use_count: t.use_count,
            last_used_at: t.last_used_at,
        })
        .collect()
}

#[tauri::command]
pub fn revoke_bootstrap_token(
    state: State<'_, Arc<AppState>>,
    id: String,
) -> Result<String, String> {
    state.db.delete_token(&id)?;
    Ok("已作废该引导码。用它导出的安装包将无法自动入网（已装好并配对的节点不受影响）。".into())
}

// ———————— 开机自启（主控自身） ————————

#[tauri::command]
pub fn autostart_status() -> bool {
    crate::common::autostart::is_enabled()
}

#[tauri::command]
pub fn autostart_set(enabled: bool) -> Result<bool, String> {
    crate::common::autostart::set_enabled(enabled)?;
    Ok(crate::common::autostart::is_enabled())
}

// ———————— 推送被控端更新 ————————

/// 更新分块大小：b64 后约 700KB，保证单帧 < FRAME_MAX(1MiB)
const UPDATE_CHUNK: usize = 512 * 1024;

/// 把被控端安装器模板经加密控制通道推送给指定节点并触发静默更新。
/// 被控端接收完成后弹 UAC 提权安装（安装器自动重启新版本）。
#[tauri::command]
pub async fn push_agent_update(
    app: AppHandle,
    state: State<'_, Arc<AppState>>,
    node_id: String,
) -> Result<String, String> {
    let template = export::locate_template()
        .ok_or("未找到被控端安装器模板（runtime/agent-installer.exe），无法推送更新")?;
    let blob = std::fs::read(&template)
        .map_err(|e| format!("读取更新包失败（{}）：{e}", template.display()))?;
    let size = blob.len();
    let total_chunks = size.div_ceil(UPDATE_CHUNK);

    let session = state
        .ctl_sessions
        .lock()
        .unwrap()
        .get(&node_id)
        .map(Arc::clone)
        .ok_or_else(|| "节点未连接（等待被控端主动连接主控）".to_string())?;

    // 1) 开始会话
    session
        .request("update.begin", serde_json::json!({ "size": size }))
        .await
        .map_err(|e| format!("被控端开始接收失败：{e}"))?;

    // 2) 顺序分块推送（b64）
    use base64::Engine as _;
    for (i, chunk) in blob.chunks(UPDATE_CHUNK).enumerate() {
        let b64 = base64::engine::general_purpose::STANDARD.encode(chunk);
        session
            .request("update.chunk", serde_json::json!({ "data": b64 }))
            .await
            .map_err(|e| format!("第 {}/{} 块发送失败：{e}", i + 1, total_chunks))?;
        app.emit(
            "update-progress",
            serde_json::json!({
                "node_id": node_id,
                "sent": i + 1,
                "total": total_chunks,
                "bytes_sent": (i + 1) * UPDATE_CHUNK,
                "bytes_total": size,
            }),
        )
        .ok();
    }

    // 3) 提交（被控端校验完整性后提权安装）
    session
        .request("update.commit", serde_json::json!({}))
        .await
        .map_err(|e| format!("更新提交失败：{e}"))?;

    Ok(format!(
        "更新包已推送（{total_chunks} 块，{:.1} MB）。被控端将弹出管理员确认框，\
         确认后自动完成安装并重启；稍候节点会以新版本重新上线。",
        size as f64 / 1048576.0
    ))
}

// ———————— HuggingFace 下载 ————————

fn hf_base(state: &State<'_, Arc<AppState>>) -> String {
    state
        .db
        .get_setting("hf_mirror")
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| hf::DEFAULT_MIRROR.into())
}

#[tauri::command]
pub async fn hf_list_files(
    state: State<'_, Arc<AppState>>,
    repo_id: String,
) -> Result<Vec<hf::HfFile>, String> {
    let base = hf_base(&state);
    hf::list_repo_files(&base, &repo_id).await
}

#[tauri::command]
pub fn hf_download(
    app: AppHandle,
    state: State<'_, Arc<AppState>>,
    repo_id: String,
    files: Vec<hf::HfFile>,
) -> Result<String, String> {
    if files.is_empty() {
        return Err("请至少选择一个文件".into());
    }
    let base = hf_base(&state);
    let dest = state.models_dir();
    let st = state.inner().clone();
    let hf = st.hf.clone();
    let repo = repo_id.trim().to_string();
    tauri::async_runtime::spawn(async move {
        let _ = hf::download_batch(app, st, hf, base, repo, files, dest).await;
    });
    Ok("下载已开始".into())
}

#[tauri::command]
pub fn hf_cancel(state: State<'_, Arc<AppState>>) {
    state.hf.cancel.store(true, Ordering::SeqCst);
}

#[tauri::command]
pub fn hf_status(state: State<'_, Arc<AppState>>) -> Option<hf::HfProgress> {
    state.hf.last.lock().unwrap().clone()
}

#[tauri::command]
pub fn get_hf_mirror(state: State<'_, Arc<AppState>>) -> String {
    hf_base(&state)
}

#[tauri::command]
pub fn set_hf_mirror(
    state: State<'_, Arc<AppState>>,
    mirror: String,
) -> Result<String, String> {
    let m = mirror.trim().trim_end_matches('/').to_string();
    if !m.is_empty() && !m.starts_with("http://") && !m.starts_with("https://") {
        return Err("镜像地址必须以 http(s):// 开头".into());
    }
    state.db.set_setting("hf_mirror", &m)?;
    let shown = if m.is_empty() { hf::DEFAULT_MIRROR.to_string() } else { m };
    Ok(format!("HF 下载源已设为 {shown}"))
}
