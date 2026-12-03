//! 被控端入口：Tauri 应用、命令注册、心跳/控制服务/RPC 看护后台任务。

pub mod ctl_client;
pub mod cuda;
pub mod firewall;
pub mod heartbeat;
pub mod rpc_runner;
pub mod state;

use crate::common::db::Db;
use crate::common::paths;
use state::AgentState;
use std::sync::Arc;
use tauri::{Manager, State};

pub fn run() {
    paths::ensure_dirs().expect("初始化数据目录失败");

    tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_fs::init())
        .plugin(tauri_plugin_opener::init())
        .setup(|app| {
            let handle = app.handle().clone();
            let db = Db::open(&paths::data_dir().join("agent.db"))?;
            let state = Arc::new(AgentState::load(db)?);
            state.set_app(handle.clone());
            // CUDA 组件一致性：旧版内置残留仅在哈希完全匹配时复用，否则清理
            state.cuda.ensure_consistent();
            app.manage(state.clone());

            // 读取安装包注入的引导配置，自动完成配对（无需手动输入 PIN）。
            // 两个来源：1) 安装目录 config.json（NSIS 安装器写入）
            //          2) 自身 exe 尾部的注入标记（直接运行导出的 exe 时）
            // 引导码长期有效（可被主控作废），过期只在界面上提示但不阻断。
            if !state.is_paired() {
                let cfg_from_json = std::env::current_exe().ok().and_then(|exe| {
                    let dir = exe.parent()?.to_path_buf();
                    let data = std::fs::read(dir.join("config.json")).ok()?;
                    serde_json::from_slice::<crate::common::bootstrap::BootstrapConfig>(&data).ok()
                });
                let cfg_from_tail = std::env::current_exe().ok().and_then(|exe| {
                    let blob = std::fs::read(&exe).ok()?;
                    crate::common::bootstrap::parse_tail(&blob)
                });
                let cfg = cfg_from_json.or(cfg_from_tail);
                if let Some(cfg) = cfg {
                    let master_ip = cfg.master_ip.trim().to_string();
                    // 手动指定过地址时不覆盖（用户可能已发现安装包注入的 IP 不可达）
                    if !master_ip.is_empty() && state.addr_hint().is_none() {
                        state.set_addr_hint(&master_ip, cfg.ctl_port);
                    }
                    state.set_bootstrap(&cfg.token_id, &cfg.token);
                    if cfg.expired(chrono::Utc::now().timestamp()) {
                        state.push_ui_log(
                            "安装包中的引导码已过期，请到主控重新导出安装包，或手动输入 PIN。".into(),
                        );
                    } else {
                        state.push_ui_log(format!(
                            "检测到安装包注入的引导配置（主控「{}」@ {master_ip}），自动配对中…",
                            cfg.master_name
                        ));
                    }
                }
            }

            // 心跳广播（含监听主控存在应答）
            tauri::async_runtime::spawn(heartbeat::run_heartbeat(state.clone()));
            // 主动连接主控：配对 + 持久控制会话
            tauri::async_runtime::spawn(ctl_client::run_ctl_client(state.clone()));
            // 已配对则自动启动 rpc-server
            if state.is_paired() {
                let st = state.clone();
                tauri::async_runtime::spawn(async move {
                    st.start_rpc_with_autopick();
                });
            }
            // 系统托盘：点叉号隐藏到托盘后台运行（常驻心跳 + rpc-server）
            crate::common::tray::intercept_close(app.handle());
            crate::common::tray::setup_tray(
                app.handle(),
                "LLM 被控端（后台运行中）",
                "显示被控端",
                "退出被控端（停止 rpc-server）",
            )?;

            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            get_role,
            agent_status,
            submit_pair_pin,
            cancel_pair_pin,
            unpair,
            rpc_restart,
            rpc_stop,
            clear_agent_cache,
            open_agent_cache_dir,
            set_agent_rpc_port,
            agent_autostart_set,
            set_agent_gpu_device,
            set_agent_device,
            set_agent_device_auto,
            set_agent_compute_mode,
            set_agent_master_addr,
            clear_agent_master_addr,
            open_agent_log_dir,
            agent_diag,
        ])
        .run(tauri::generate_context!())
        .ok(); // 托盘「退出」触发 app.exit()，此处正常返回（子进程由 Job Object 整树终止）
}

#[tauri::command]
pub fn get_role() -> String {
    "agent".into()
}

#[tauri::command]
pub fn agent_status(state: State<'_, Arc<AgentState>>) -> serde_json::Value {
    let mut v = state.status_view();
    if let Some(obj) = v.as_object_mut() {
        obj.insert(
            "autostart".into(),
            serde_json::json!(crate::common::autostart::is_enabled()),
        );
        obj.insert(
            "is_admin".into(),
            serde_json::json!(crate::common::sysinfo::is_elevated()),
        );
        obj.insert(
            "gpu_device".into(),
            serde_json::json!(state.gpu_device()),
        );
        obj.insert(
            "compute_mode".into(),
            serde_json::json!(state.compute_mode()),
        );
        obj.insert(
            "capability".into(),
            serde_json::to_value(crate::common::compute_mode::capability_score())
                .unwrap_or_default(),
        );
        obj.insert(
            "gpu_devices".into(),
            serde_json::json!(
                state
                    .rpc
                    .vulkan_devices()
                    .into_iter()
                    .map(|(i, n)| serde_json::json!({"index": i, "name": n}))
                    .collect::<Vec<_>>()
            ),
        );
        obj.insert("device_choice".into(), serde_json::json!(state.device_choice()));
        obj.insert(
            "devices".into(),
            serde_json::json!(state.rpc.devices()),
        );
        obj.insert(
            "device_applied".into(),
            serde_json::json!(state.rpc.last_applied()),
        );
    }
    v
}

/// 被控端本机的开机自启开关（界面直接控制）
#[tauri::command]
pub fn agent_autostart_set(
    state: State<'_, Arc<AgentState>>,
    enabled: bool,
) -> Result<bool, String> {
    crate::common::autostart::set_enabled(enabled)?;
    state.push_ui_log(if enabled {
        "已开启开机自启".into()
    } else {
        "已关闭开机自启".into()
    });
    Ok(crate::common::autostart::is_enabled())
}

#[tauri::command]
pub fn submit_pair_pin(
    state: State<'_, Arc<AgentState>>,
    pin: String,
) -> Result<String, String> {
    state.submit_pending_pin(&pin)?;
    Ok("已记录 PIN，等待主控发起配对。请保持本窗口开启。".into())
}

#[tauri::command]
pub fn cancel_pair_pin(state: State<'_, Arc<AgentState>>) {
    state.clear_pending_pin();
}

#[tauri::command]
pub fn unpair(state: State<'_, Arc<AgentState>>) -> Result<String, String> {
    state.unpair()?;
    Ok("已解除配对".into())
}

/// 被控端本机设置：计算 GPU 选择（-1 自动 / >=0 Vulkan 设备索引，旧接口）
#[tauri::command]
pub fn set_agent_gpu_device(
    state: State<'_, Arc<AgentState>>,
    index: i64,
) -> Result<String, String> {
    state.set_gpu_device(index);
    state.start_rpc_with_autopick();
    Ok(format!(
        "计算 GPU 已设置为 {}，rpc-server 已重启",
        if index >= 0 {
            format!("Vulkan 设备 #{index}")
        } else {
            "自动（性能优先）".to_string()
        }
    ))
}

/// 被控端本机设置：按「后端 + 本次索引」选择（两层映射，优先锁定物理显卡）
#[tauri::command]
pub fn set_agent_device(
    state: State<'_, Arc<AgentState>>,
    backend: String,
    index: usize,
) -> Result<String, String> {
    let devices = state.rpc.devices();
    let adapters = crate::agent::rpc_runner::agent_adapters();
    let Some(d) = devices
        .iter()
        .find(|d| d.backend.eq_ignore_ascii_case(&backend) && d.index == index)
    else {
        return Err(format!("设备 {backend}{index} 不在当前枚举列表（请重启 rpc-server 后重试）"));
    };
    let choice = match crate::common::device::match_adapter(d, &adapters) {
        Some(a) => crate::common::device::DeviceChoice::pinned_to(a, Some(d.backend.clone())),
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
    state.set_device_choice(choice.clone())?;
    state.start_rpc_with_autopick();
    Ok(format!(
        "计算设备已固定为 {} {}，rpc-server 已重启",
        d.backend, d.name
    ))
}

#[tauri::command]
pub fn set_agent_device_auto(state: State<'_, Arc<AgentState>>) -> Result<String, String> {
    state.set_device_choice(crate::common::device::DeviceChoice::auto())?;
    state.start_rpc_with_autopick();
    Ok("计算设备已恢复为自动选择（多卡时自动启用性能更优的独显），rpc-server 已重启".into())
}

/// 被控端本机设置：计算模式（0 自动 / 1 CPU / 2 GPU）
#[tauri::command]
pub fn set_agent_compute_mode(
    state: State<'_, Arc<AgentState>>,
    mode: i64,
) -> Result<String, String> {
    state.set_compute_mode(mode);
    state.start_rpc_with_autopick();
    Ok(format!(
        "计算模式已设为 {}，rpc-server 已重启",
        crate::common::compute_mode::ComputeMode::from_i64(mode).label()
    ))
}

/// 手动指定主控地址：绕过广播不通/跨网段/防火墙拦截 UDP 的情况。
#[tauri::command]
pub fn set_agent_master_addr(
    state: State<'_, Arc<AgentState>>,
    ip: String,
    port: Option<u16>,
) -> Result<String, String> {
    let port = port.filter(|p| *p > 0).unwrap_or(crate::common::protocol::CONTROL_PORT);
    state.set_manual_master(&ip, port)?;
    Ok(format!(
        "已指定主控 {ip}:{port}，正在尝试连接；连接日志已写入 {}",
        state.conn_log_path()
    ))
}

#[tauri::command]
pub fn clear_agent_master_addr(state: State<'_, Arc<AgentState>>) -> String {
    state.clear_manual_master();
    "已清除手动主控地址，恢复广播发现".into()
}

#[tauri::command]
pub fn open_agent_log_dir(state: State<'_, Arc<AgentState>>) -> Result<(), String> {
    let log_path = state.conn_log_path();
    let p = std::path::Path::new(&log_path);
    let dir = p.parent().unwrap_or(std::path::Path::new("."));
    std::fs::create_dir_all(dir).map_err(|e| format!("创建目录失败: {e}"))?;
    #[cfg(windows)]
    std::process::Command::new("explorer")
        .arg(dir)
        .spawn()
        .map_err(|e| format!("打开目录失败: {e}"))?;
    Ok(())
}

/// 完整诊断包（连接候选/发现/日志文件尾部，供用户复制发回排查）
#[tauri::command]
pub fn agent_diag(state: State<'_, Arc<AgentState>>) -> serde_json::Value {
    state.diag_json()
}

#[tauri::command]
pub fn rpc_restart(state: State<'_, Arc<AgentState>>) -> Result<String, String> {
    let port = state.rpc_port_setting();
    state.rpc.stop().ok();
    std::thread::sleep(std::time::Duration::from_millis(500));
    let choice = state.device_choice();
    match state.rpc.ensure_running(port, &choice, state.compute_mode()) {
        Ok(true) => {
            state.push_ui_log(format!("rpc-server 已重启（端口 {port}）"));
            Ok(format!("rpc-server 已重启（端口 {port}）"))
        }
        Ok(false) => Ok("rpc-server 已在运行".into()),
        Err(e) => Err(e),
    }
}

#[tauri::command]
pub fn rpc_stop(state: State<'_, Arc<AgentState>>) -> Result<String, String> {
    state.rpc.stop()?;
    state.push_ui_log("rpc-server 已停止".into());
    Ok("rpc-server 已停止".into())
}

#[tauri::command]
pub fn clear_agent_cache(state: State<'_, Arc<AgentState>>) -> Result<String, String> {
    state.clear_cache()
}

#[tauri::command]
pub fn open_agent_cache_dir(state: State<'_, Arc<AgentState>>) -> Result<(), String> {
    state.open_cache_dir()
}

#[tauri::command]
pub fn set_agent_rpc_port(
    state: State<'_, Arc<AgentState>>,
    port: u16,
) -> Result<String, String> {
    state.set_rpc_port(port);
    Ok(format!("端口已保存为 {port}，重启 rpc-server 后生效"))
}
