//! llama-server 进程管理：拼装 --rpc 参数、启动/停止、日志捕获。

use crate::common::paths;
use crate::common::proc::{base_command, spawn_managed};
use crate::common::protocol::LLAMA_PORT_DEFAULT;
use crate::master::state::{AppState, LlamaProc};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tauri::{AppHandle, Emitter};

pub const LOG_CAP: usize = 800;

pub fn push_log(state: &Arc<AppState>, app: &AppHandle, line: String) {
    let mut logs = state.llama_logs.lock().unwrap();
    logs.push(line.clone());
    if logs.len() > LOG_CAP {
        let overflow = logs.len() - LOG_CAP;
        logs.drain(..overflow);
    }
    drop(logs);
    app.emit("llama-log", line).ok();
}

/// 启动 llama-server。
/// - `model_path`：gguf 绝对路径（任意位置）
/// - `rpc_targets`：在线已配对节点 "ip:50052" 列表
/// - `start_nodes`：本次参与的节点 id 清单（加载进度按本次运行展示）
/// - `gpu_device`：-1 自动 / >=0 用 GGML_VK_VISIBLE_DEVICES 锁定本机 Vulkan 设备
#[allow(clippy::too_many_arguments)]
pub fn start_llama(
    app: AppHandle,
    state: Arc<AppState>,
    model_path: String,
    model_name: String,
    ctx_size: u32,
    ngl: i32,
    port: u16,
    rpc_targets: Vec<String>,
    start_nodes: Vec<String>,
    gpu_device: i64,
    // 计算模式：0 自动 / 1 CPU / 2 GPU
    compute_mode: i64,
    // MCP server 配置文件路径（Cursor 兼容 JSON；空=不启用）
    mcp_config_path: Option<String>,
    // 显式设备名（CUDA0 / Vulkan0 等；空=按 gpu_device 自动）
    device_name: Option<String>,
) -> Result<(), String> {
    use std::sync::atomic::Ordering;
    // 新一轮启动：清空上次的退出诊断
    *state.llama_exit_reason.lock().unwrap() = None;
    state.llama_ready.store(false, Ordering::Relaxed);
    let mut guard = state.llama.lock().unwrap();
    if guard.is_some() {
        return Err("推理服务已在运行，请先停止".into());
    }

    let exe = paths::runtime_dir()
        .ok_or("未找到 llama.cpp 运行时（runtime/llama-server.exe）")?
        .join("llama-server.exe");
    if !exe.exists() {
        return Err(format!("未找到 llama-server：{}", exe.display()));
    }
    let mpath = PathBuf::from(&model_path);
    let md = std::fs::metadata(&mpath)
        .map_err(|e| format!("模型文件不可用：{}（{e}）。请到「模型管理」重新定位。", model_path))?;
    if md.is_dir() {
        return Err("所选路径是目录，不是 .gguf 文件".into());
    }

    let mut cmd = base_command(&exe);
    cmd.arg("-m").arg(&mpath);
    if !rpc_targets.is_empty() {
        cmd.arg("--rpc").arg(rpc_targets.join(","));
    }
    // 计算模式：CPU = --device none + -ngl 0（纯 CPU 推理）；GPU/auto 正常
    let mode = crate::common::compute_mode::ComputeMode::from_i64(compute_mode);
    let effective_ngl = if mode == crate::common::compute_mode::ComputeMode::Cpu {
        0
    } else {
        ngl
    };
    cmd.arg("-ngl").arg(effective_ngl.to_string());
    if mode == crate::common::compute_mode::ComputeMode::Cpu {
        cmd.arg("--device").arg("none");
        // 变量名来自 ggml-backend-reg.cpp：GGML_DISABLE_VULKAN（不是 GGML_VK_DISABLE）
        cmd.env("GGML_DISABLE_VULKAN", "1");
    } else {
        // GPU/auto 模式：若本机有 NVIDIA 卡，屏蔽 Vulkan 让 CUDA 独占
        let has_nvidia = crate::common::sysinfo::gpu_info()
            .name
            .as_deref()
            .map(|n| n.to_lowercase().contains("nvidia"))
            .unwrap_or(false);
        if has_nvidia {
            cmd.env("GGML_DISABLE_VULKAN", "1");
            push_log(&state, &app, "[后端] 检测到 NVIDIA GPU，优先 CUDA 后端".into());
        }
    }
    cmd.arg("--ctx-size").arg(ctx_size.to_string());
    cmd.arg("--host").arg("0.0.0.0");
    cmd.arg("--port").arg(port.to_string());
    if mode != crate::common::compute_mode::ComputeMode::Cpu {
        if let Some(dev) = &device_name {
            // 显式设备名（CUDA0 / Vulkan0）：NVIDIA 卡首选 CUDA 后端
            cmd.arg("--device").arg(dev);
            push_log(&state, &app, format!("[后端] 使用计算设备 {dev}"));
        } else if gpu_device >= 0 {
            cmd.env("GGML_VK_VISIBLE_DEVICES", gpu_device.to_string());
        }
    }
    // MCP：llama.cpp b12318 支持 --mcp-servers-config（Cursor 兼容 JSON，stdio）
    if let Some(p) = &mcp_config_path {
        if std::path::Path::new(p).exists() {
            cmd.arg("--mcp-servers-config").arg(p);
        }
    }
    cmd.env("LLAMA_CACHE", paths::cache_dir());
    cmd.current_dir(exe.parent().unwrap_or(std::path::Path::new(".")));

    let (child, managed) = spawn_managed(cmd)?;
    let started_at = std::time::Instant::now();

    *state.llama_logs.lock().unwrap() = Vec::new();
    push_log(
        &state,
        &app,
        format!(
            "[启动] llama-server 模型={} rpc=[{}] ctx={} ngl={} port={} size={} GPU={}",
            model_path,
            if rpc_targets.is_empty() { "仅本机".to_string() } else { rpc_targets.join(",") },
            ctx_size,
            effective_ngl,
            port,
            format_bytes(md.len()),
            if gpu_device >= 0 {
                format!("Vulkan#{}", gpu_device)
            } else {
                "自动".to_string()
            }
        ),
    );

    let proc = LlamaProc {
        child,
        _managed: managed,
        started_at,
        model_path: model_path.clone(),
        model_name,
        model_size: md.len(),
        port,
        ctx_size,
        ngl,
        rpc_targets,
        start_nodes,
    };
    *guard = Some(proc);
    drop(guard);

    // 健康探测：/health 通过 → chat_ready=true（前端据此显示「可对话」）
    {
        let st = state.clone();
        let base = format!("http://127.0.0.1:{port}/health");
        tauri::async_runtime::spawn(async move {
            use std::sync::atomic::Ordering;
            let client = reqwest::Client::new();
            loop {
                let running = st.llama.lock().unwrap().is_some();
                if !running {
                    st.llama_ready.store(false, Ordering::Relaxed);
                    break;
                }
                if let Ok(resp) = client.get(&base).send().await {
                    if resp.status().is_success() {
                        st.llama_ready.store(true, Ordering::Relaxed);
                    }
                }
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
        });
    }

    // 捕获 stdout/stderr → 日志
    read_pipes(app.clone(), state.clone());

    // 监视进程退出
    let app2 = app.clone();
    let state2 = state.clone();
    tauri::async_runtime::spawn(async move {
        let exit_info = loop {
            let done: Option<String> = {
                let mut guard = state2.llama.lock().unwrap();
                match guard.as_mut() {
                    Some(p) => match p.child.try_wait() {
                        Ok(Some(status)) => {
                            let mut info = format!("[退出] llama-server 已退出（{status}）");
                            // 退出原因诊断：显存不足（装驱动后核显/小显存节点
                            // 参与时的常见失败——层 + KV + 计算缓冲超出设备额度）
                            let logs = state2.llama_logs.lock().unwrap();
                            let tail = logs
                                .iter()
                                .rev()
                                .take(300)
                                .map(|s| s.as_str())
                                .collect::<Vec<&str>>()
                                .join("\n");
                            drop(logs);
                            let oom = tail.contains("ErrorOutOfDeviceMemory")
                                || tail.contains("failed to allocate")
                                || tail.contains("allocation failed")
                                || tail.contains("allocateMemory");
                            let reason = if oom {
                                Some(
                                    "显存不足（OOM）：参与节点中的核显/小显存设备装不下分到的层与计算缓冲。\
                                     建议：① 把 GPU 层数从 99 降到 20~30 重试；\
                                     ② 在「节点管理」停用刚装驱动的核显节点；\
                                     ③ 减小上下文大小；\
                                     ④ 主控设置页确认「本机计算 GPU」选的是独显。"
                                        .to_string(),
                                )
                            } else {
                                None
                            };
                            if let Some(r) = &reason {
                                info = format!("{info} —— {r}");
                            }
                            *state2.llama_exit_reason.lock().unwrap() = reason;
                            guard.take();
                            Some(info)
                        }
                        Ok(None) => None,
                        Err(e) => {
                            let info = format!("[退出] 等待进程状态失败：{e}");
                            guard.take();
                            Some(info)
                        }
                    },
                    None => Some("[退出] 进程已被停止".to_string()),
                }
            }; // guard 在此离开作用域，await 之前释放
            if let Some(info) = done {
                break info;
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
        };
        state2
            .llama_ready
            .store(false, std::sync::atomic::Ordering::Relaxed);
        push_log(&state2, &app2, exit_info);
        app2.emit("llama-status", state2.llama_status()).ok();
    });

    app.emit("llama-status", state.llama_status()).ok();
    Ok(())
}

pub fn stop_llama(state: &Arc<AppState>) -> Result<(), String> {
    use std::sync::atomic::Ordering;
    state.llama_ready.store(false, Ordering::Relaxed);
    *state.llama_exit_reason.lock().unwrap() = None; // 主动停止不是错误
    let mut guard = state.llama.lock().unwrap();
    if let Some(p) = guard.as_mut() {
        p.child.start_kill().map_err(|e| format!("停止失败: {e}"))?;
    }
    // ManagedChild 随 take() 释放 → Job 句柄关闭 → 整树终止
    guard.take();
    Ok(())
}

/// 日志读取：进入时把 stdout/stderr 从 state 中的 child 取走，
/// 两个后台任务逐行推送到前端。
fn read_pipes(app: AppHandle, state: Arc<AppState>) {
    let (stdout, stderr) = {
        let mut guard = state.llama.lock().unwrap();
        match guard.as_mut() {
            Some(p) => (p.child.stdout.take(), p.child.stderr.take()),
            None => (None, None),
        }
    };
    if let Some(out) = stdout {
        let app = app.clone();
        let st = state.clone();
        tauri::async_runtime::spawn(async move {
            use tokio::io::{AsyncBufReadExt, BufReader};
            let mut lines = BufReader::new(out).lines();
            loop {
                match lines.next_line().await {
                    Ok(Some(l)) => {
                        let line = format!("[stdout] {l}");
                        push_log(&st, &app, line);
                    }
                    _ => break,
                }
            }
        });
    }
    if let Some(err) = stderr {
        let app = app.clone();
        let st = state.clone();
        tauri::async_runtime::spawn(async move {
            use tokio::io::{AsyncBufReadExt, BufReader};
            let mut lines = BufReader::new(err).lines();
            loop {
                match lines.next_line().await {
                    Ok(Some(l)) => {
                        let line = format!("[llama] {l}");
                        push_log(&st, &app, line);
                    }
                    _ => break,
                }
            }
        });
    }
}

pub fn format_bytes(n: u64) -> String {
    if n >= 1024 * 1024 * 1024 {
        format!("{:.2} GB", n as f64 / (1024.0 * 1024.0 * 1024.0))
    } else if n >= 1024 * 1024 {
        format!("{:.1} MB", n as f64 / (1024.0 * 1024.0))
    } else {
        format!("{n} B")
    }
}

/// 默认端口给 UI 展示用
pub fn default_port() -> u16 {
    LLAMA_PORT_DEFAULT
}
