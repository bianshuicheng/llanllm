//! llama-server 进程管理：拼装参数、启动/停止、日志捕获、失败归因、有界自动重试。

use crate::common::paths;
use crate::common::proc::{base_command, spawn_managed};
use crate::common::protocol::LLAMA_PORT_DEFAULT;
use crate::master::state::{AppState, LlamaProc, StartParams};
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

/// 启动 llama-server（参数见 StartParams）。
/// 每次启动重置本轮日志/就绪/失败状态；计划历史保留（自动重试时追加）。
pub fn start_llama(app: AppHandle, state: Arc<AppState>, params: StartParams) -> Result<(), String> {
    use std::sync::atomic::Ordering;
    // 作用域随最终参数重建：自动重试改了 ctx/ngl 后，成功记录必须对应当前配置
    let params = {
        let mut p = params;
        p.scope = compute_scope(&p);
        p
    };
    *state.llama_exit_reason.lock().unwrap() = None;
    *state.llama_failure.lock().unwrap() = None;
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
    let mpath = PathBuf::from(&params.model_path);
    let md = std::fs::metadata(&mpath).map_err(|e| {
        format!(
            "模型文件不可用：{}（{e}）。请到「模型管理」重新定位。",
            params.model_path
        )
    })?;
    if md.is_dir() {
        return Err("所选路径是目录，不是 .gguf 文件".into());
    }

    let mode = crate::common::compute_mode::ComputeMode::from_i64(params.compute_mode);
    // CPU 模式且无远端节点：本机纯 CPU（--device none + ngl 0）。
    // CPU 模式但有远端节点：只禁用本机 GPU 后端，层仍可卸载到 RPC 节点。
    let cpu_with_rpc = mode == crate::common::compute_mode::ComputeMode::Cpu
        && !params.rpc_targets.is_empty();
    let effective_ngl = if mode == crate::common::compute_mode::ComputeMode::Cpu && !cpu_with_rpc {
        0
    } else {
        params.ngl
    };

    // 运行前重置本轮日志
    *state.llama_logs.lock().unwrap() = Vec::new();

    let mut cmd = base_command(&exe);
    cmd.arg("-m").arg(&mpath);
    if !params.rpc_targets.is_empty() {
        cmd.arg("--rpc").arg(params.rpc_targets.join(","));
    }
    cmd.arg("-ngl").arg(effective_ngl.to_string());
    cmd.arg("--ctx-size").arg(params.ctx_size.to_string());
    cmd.arg("--host").arg("0.0.0.0");
    cmd.arg("--port").arg(params.port.to_string());
    // 4 = DEBUG：后端设备枚举、每层分配、显存/计算缓冲明细都在这层，
    // 是「后端证据」「错误归因」和自动调参日志回放的真实数据来源。
    cmd.arg("-lv").arg("4");

    match mode {
        crate::common::compute_mode::ComputeMode::Cpu => {
            // 变量名来自 ggml-backend-reg.cpp：GGML_DISABLE_VULKAN（不是 GGML_VK_DISABLE）
            // 实测（b12318）：CUDA_VISIBLE_DEVICES 空串会被忽略，必须用 -1 隐藏；
            // Vulkan 用 GGML_VK_VISIBLE_DEVICES 空串隐藏（GGML_DISABLE_VULKAN 对 rpc-server 无效）。
            cmd.env("GGML_DISABLE_VULKAN", "1");
            cmd.env("CUDA_VISIBLE_DEVICES", "-1");
            cmd.env("GGML_VK_VISIBLE_DEVICES", "");
            if cpu_with_rpc {
                // 不使用 --device none：否则 RPC 设备也会被排除
                push_log(
                    &state,
                    &app,
                    "[后端] CPU 计算模式：仅禁用本机 GPU，层可卸载到远端节点".into(),
                );
            } else {
                cmd.arg("--device").arg("none");
                push_log(&state, &app, "[后端] CPU 计算模式：已禁用 GPU 卸载".into());
            }
        }
        _ => {
            if let Some(dev) = &params.device_name {
                // 用环境变量而不是 --device 过滤：--device 会把 RPC 设备一并排除，
                // 导致分布式推理失效；CUDA_VISIBLE_DEVICES / GGML_VK_VISIBLE_DEVICES
                // 只影响本机对应后端，RPC 设备仍然可见。
                let low = dev.to_lowercase();
                let idx: String = dev
                    .chars()
                    .skip_while(|c| !c.is_ascii_digit())
                    .take_while(|c| c.is_ascii_digit())
                    .collect();
                if low.starts_with("cuda") {
                    cmd.env("GGML_DISABLE_VULKAN", "1");
                    cmd.env("GGML_VK_VISIBLE_DEVICES", "");
                    if !idx.is_empty() {
                        cmd.env("CUDA_VISIBLE_DEVICES", &idx);
                    }
                    push_log(
                        &state,
                        &app,
                        format!("[后端] 本机锁定 CUDA 设备 {dev}（已禁用 Vulkan，保留 RPC）"),
                    );
                } else if low.starts_with("vulkan") {
                    // -1 才会真正隐藏 CUDA（空串被忽略）
                    cmd.env("CUDA_VISIBLE_DEVICES", "-1");
                    if !idx.is_empty() {
                        cmd.env("GGML_VK_VISIBLE_DEVICES", &idx);
                    }
                    push_log(
                        &state,
                        &app,
                        format!("[后端] 本机锁定 Vulkan 设备 {dev}（已禁用 CUDA，保留 RPC）"),
                    );
                } else {
                    // SYCL 等其它后端仍用 --device
                    cmd.arg("--device").arg(dev);
                }
            }
        }
    }
    if let Some(p) = &params.mcp_config_path {
        if std::path::Path::new(p).exists() {
            cmd.arg("--mcp-servers-config").arg(p);
        }
    }
    cmd.env("LLAMA_CACHE", paths::cache_dir());
    cmd.current_dir(exe.parent().unwrap_or(std::path::Path::new(".")));

    let (child, managed) = spawn_managed(cmd)?;
    let started_at = std::time::Instant::now();

    push_log(
        &state,
        &app,
        format!(
            "[启动] llama-server 模型={} rpc=[{}] ctx={} ngl={} port={} size={} 设备={}",
            params.model_path,
            if params.rpc_targets.is_empty() {
                "仅本机".to_string()
            } else {
                params.rpc_targets.join(",")
            },
            params.ctx_size,
            effective_ngl,
            params.port,
            format_bytes(md.len()),
            params
                .device_name
                .clone()
                .unwrap_or_else(|| format!("（{mode:?}）"))
        ),
    );

    let proc = LlamaProc {
        child,
        _managed: managed,
        started_at,
        model_path: params.model_path.clone(),
        model_name: params.model_name.clone(),
        model_size: md.len(),
        port: params.port,
        ctx_size: params.ctx_size,
        ngl: effective_ngl,
        rpc_targets: params.rpc_targets.clone(),
        start_nodes: params.start_nodes.clone(),
        params: params.clone(),
    };
    *guard = Some(proc);
    drop(guard);

    // 自动重试状态：仅当外层没有预置时创建（重试路径会保留 attempts）
    {
        let mut rs = state.llama_retry.lock().unwrap();
        if rs.is_none() {
            *rs = Some(crate::master::state::RetryState {
                params: params.clone(),
                attempts: 0,
            });
        }
    }

    // 健康探测：/health 通过 → 可对话；首次就绪时记录同条件成功配置。
    // 按 started_at 识别「本代」，自动重试后旧探测器自动退出。
    {
        let st = state.clone();
        let my_started = started_at;
        let base = format!("http://127.0.0.1:{}/health", params.port);
        tauri::async_runtime::spawn(async move {
            use std::sync::atomic::Ordering;
            let client = reqwest::Client::new();
            loop {
                let running = {
                    let g = st.llama.lock().unwrap();
                    g.as_ref().map(|p| (p.params.clone(), p.started_at))
                };
                let Some((p, started)) = running else {
                    st.llama_ready.store(false, Ordering::Relaxed);
                    break;
                };
                if started != my_started {
                    break; // 已被新一代进程取代
                }
                if let Ok(resp) = client.get(&base).send().await {
                    if resp.status().is_success() {
                        st.llama_ready.store(true, Ordering::Relaxed);
                        // 成功记录用「日志里实际初始化的后端」，而不是请求值
                        let logs = st.llama_logs.lock().unwrap().clone();
                        let ev = crate::master::state::AppState::evidence_from(&logs, Some(&p));
                        let actual_backend = ev.initialized.clone().or(p.resolved_backend.clone());
                        if let (Some(backend), Some(adapter)) =
                            (actual_backend, p.resolved_adapter.clone())
                        {
                            *st.last_success.lock().unwrap() =
                                Some(crate::master::state::SuccessRecord {
                                    backend: backend.clone(),
                                    adapter,
                                    scope: p.scope.clone(),
                                });
                            st.llama_plan_history.lock().unwrap().push(format!(
                                "就绪：backend={backend} ctx={} ngl={}（模型 {} / 节点 {}）",
                                p.ctx_size,
                                if crate::common::compute_mode::ComputeMode::from_i64(p.compute_mode)
                                    == crate::common::compute_mode::ComputeMode::Cpu
                                {
                                    0
                                } else {
                                    p.ngl
                                },
                                p.model_name,
                                if p.start_nodes.is_empty() {
                                    "仅本机".to_string()
                                } else {
                                    format!("{} 台", p.start_nodes.len())
                                }
                            ));
                        }
                        break;
                    }
                }
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
        });
    }

    // 捕获 stdout/stderr → 日志
    read_pipes(app.clone(), state.clone());

    // 监视退出：失败归因 + 有界自动重试（最多 2 次，每次只调整一类设置）
    let app2 = app.clone();
    let state2 = state.clone();
    tauri::async_runtime::spawn(async move {
        let (info, stopped_by_user, exited_params) = loop {
            let done: Option<(String, bool, Option<StartParams>)> = {
                let mut guard = state2.llama.lock().unwrap();
                match guard.as_mut() {
                    Some(p) => match p.child.try_wait() {
                        Ok(Some(status)) => {
                            let params = p.params.clone();
                            let info = format!("[退出] llama-server 已退出（{status}）");
                            guard.take();
                            Some((info, false, Some(params)))
                        }
                        Ok(None) => None,
                        Err(e) => {
                            let params = p.params.clone();
                            let info = format!("[退出] 等待进程状态失败：{e}");
                            guard.take();
                            Some((info, false, Some(params)))
                        }
                    },
                    None => Some(("[退出] 进程已被停止".to_string(), true, None)),
                }
            }; // 锁在 await 前释放
            if let Some(v) = done {
                break v;
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
        };
        state2
            .llama_ready
            .store(false, std::sync::atomic::Ordering::Relaxed);
        push_log(&state2, &app2, info);

        if stopped_by_user {
            return;
        }

        // 失败归因（真实日志尾部，最多 400 行）
        let logs: Vec<String> = {
            let l = state2.llama_logs.lock().unwrap();
            let tail: Vec<String> = l.iter().rev().take(400).cloned().collect();
            tail.into_iter().rev().collect()
        };
        let integrated = exited_params
            .as_ref()
            .and_then(|p| p.resolved_adapter.clone())
            .map(|a| a.kind() == "integrated")
            .unwrap_or_else(|| crate::common::sysinfo::gpu_info().is_integrated());
        // 用户选择 Vulkan/CPU 时我们会用 CUDA_VISIBLE_DEVICES=-1 主动隐藏 CUDA，
        // 此时日志里的 "no CUDA-capable device is detected" 是预期行为，不能当成故障。
        let requested = exited_params
            .as_ref()
            .map(|p| p.requested.to_lowercase())
            .unwrap_or_default();
        let intentionally_no_cuda = !requested.contains("cuda")
            && (requested.contains("vulkan") || requested.contains("cpu"));
        let logs: Vec<String> = if intentionally_no_cuda {
            logs.into_iter()
                .filter(|l| !l.to_lowercase().contains("no cuda-capable device is detected"))
                .collect()
        } else {
            logs
        };
        let diag = crate::common::diag::classify(&logs, integrated);
        if let Some(f) = &diag {
            push_log(
                &state2,
                &app2,
                format!("[归因] {}（阶段：{}）", f.summary, f.stage),
            );
            *state2.llama_exit_reason.lock().unwrap() =
                Some(format!("{} 建议：{}", f.summary, f.suggestions.join("；")));
        }
        *state2.llama_failure.lock().unwrap() = diag.clone();
        app2.emit("llama-status", state2.llama_status()).ok();

        let Some(f) = diag else {
            return;
        };
        let retry = state2.llama_retry.lock().unwrap().clone();
        let Some(r) = retry else {
            return;
        };
        if !r.params.auto_adapt {
            push_log(
                &state2,
                &app2,
                "[自动调整] 已关闭：保留当前方案，等待手动处理".into(),
            );
            return;
        }
        if r.attempts >= 2 {
            push_log(
                &state2,
                &app2,
                "[自动调整] 本次启动已达到重试上限（2 次），停止自动尝试".into(),
            );
            return;
        }
        let Some((next, change)) = plan_retry(&r.params, &f, r.attempts) else {
            push_log(
                &state2,
                &app2,
                "[自动调整] 没有可自动调整的参数（已锁定或无调整空间）".into(),
            );
            return;
        };
        push_log(
            &state2,
            &app2,
            format!(
                "[自动调整] 第 {}/2 次：{} —— {}",
                r.attempts + 1,
                change,
                f.summary
            ),
        );
        state2.llama_plan_history.lock().unwrap().push(format!(
            "自动调整 {}/2：{}（原因：{}）",
            r.attempts + 1,
            change,
            f.summary
        ));
        // 回收：旧进程已 take 并 Drop（Job 关闭→整树退出），等端口释放后再重启
        tokio::time::sleep(Duration::from_millis(1200)).await;
        // 等待期间用户可能点了「停止」：取消本次自动重试
        if state2.llama_retry.lock().unwrap().is_none() {
            push_log(&state2, &app2, "[自动调整] 已被用户取消".into());
            return;
        }
        let mut nr = r.clone();
        nr.params = next.clone();
        nr.attempts += 1;
        *state2.llama_retry.lock().unwrap() = Some(nr);
        if let Err(e) = start_llama(app2.clone(), state2.clone(), next) {
            push_log(&state2, &app2, format!("[自动调整] 重启失败：{e}"));
            *state2.llama_retry.lock().unwrap() = None;
            app2.emit("llama-status", state2.llama_status()).ok();
        }
    });

    app.emit("llama-status", state.llama_status()).ok();
    Ok(())
}

/// 成功配置作用域：模型 + 大小（量化）+ 上下文 + 层数 + 节点 + 运行时版本。
/// 不含本次运行索引，避免设备重排导致记录失效；设备匹配由 SuccessRecord 的
/// backend/adapter 在 rank_candidates 中完成。
pub fn compute_scope(p: &StartParams) -> String {
    let cpu_pure = crate::common::compute_mode::ComputeMode::from_i64(p.compute_mode)
        == crate::common::compute_mode::ComputeMode::Cpu
        && p.rpc_targets.is_empty();
    format!(
        "{}|{}|ctx{}|ngl{}|nodes{}|ver{}",
        p.model_path,
        p.model_size,
        p.ctx_size,
        if cpu_pure { 0 } else { p.ngl },
        p.rpc_targets.join(","),
        env!("CARGO_PKG_VERSION")
    )
}

/// 计算一次自动重试：返回（新参数，中文变更说明）。
/// 规则（规格）：每次只调整一类设置；用户锁定/显式指定的项不覆盖；
/// 单次失败不永久拉黑，下一次启动仍从用户原方案开始。
pub fn plan_retry(
    params: &StartParams,
    failure: &crate::common::diag::FailureDiag,
    attempt: u32,
) -> Option<(StartParams, String)> {
    if attempt >= 2 {
        return None;
    }
    let mut next = params.clone();

    let lower_ngl = |p: &mut StartParams| -> Option<String> {
        if p.lock_ngl || p.ngl <= 0 {
            return None;
        }
        let old = p.ngl;
        let v = (old / 2).max(1).min(old - 1);
        p.ngl = v;
        Some(format!("GPU 层数 {old} → {v}"))
    };
    let lower_ctx = |p: &mut StartParams| -> Option<String> {
        if p.lock_ctx || p.ctx_size <= 2048 {
            return None;
        }
        let old = p.ctx_size;
        let v = (old / 2).max(2048).min(old - 1);
        p.ctx_size = v;
        Some(format!("上下文 {old} → {v}"))
    };

    match failure.stage.as_str() {
        "backend_init" => {
            if params.device_choice.pinned {
                return None;
            }
            if next.device_name.take().is_some() {
                next.resolved_backend = None;
                next.resolved_adapter = None;
                Some((next, "取消设备锁定，改由运行时按可用后端选择".into()))
            } else {
                None
            }
        }
        // 模型损坏/节点失联/未知：自动改参数无意义，交给人处理
        "model_invalid" | "node_lost" | "unknown" => None,
        "kv_cache" => {
            // KV 缓存过大：优先降上下文
            if attempt == 0 {
                if let Some(c) = lower_ctx(&mut next) {
                    return Some((next, c));
                }
                lower_ngl(&mut next).map(|c| (next, c))
            } else {
                if let Some(c) = lower_ngl(&mut next) {
                    return Some((next, c));
                }
                lower_ctx(&mut next).map(|c| (next, c))
            }
        }
        // 权重/计算缓冲/预热/远端节点显存：优先降层数，再降上下文
        _ => {
            if attempt == 0 {
                if let Some(c) = lower_ngl(&mut next) {
                    return Some((next, c));
                }
                lower_ctx(&mut next).map(|c| (next, c))
            } else {
                if let Some(c) = lower_ctx(&mut next) {
                    return Some((next, c));
                }
                lower_ngl(&mut next).map(|c| (next, c))
            }
        }
    }
}

pub fn stop_llama(state: &Arc<AppState>) -> Result<(), String> {
    use std::sync::atomic::Ordering;
    *state.llama_retry.lock().unwrap() = None; // 用户主动停止：取消待执行的自动重试
    state.llama_ready.store(false, Ordering::Relaxed);
    *state.llama_exit_reason.lock().unwrap() = None; // 主动停止不是错误
    let mut guard = state.llama.lock().unwrap();
    if let Some(mut p) = guard.take() {
        p.child
            .start_kill()
            .map_err(|e| format!("停止失败: {e}"))?;
        // 等待退出（最多 5 秒），确保端口释放后再允许重启
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while std::time::Instant::now() < deadline {
            match p.child.try_wait() {
                Ok(Some(_)) => break,
                _ => std::thread::sleep(Duration::from_millis(100)),
            }
        }
        // ManagedChild 随 p 释放 → Job 句柄关闭 → 整树终止
    }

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
            while let Ok(Some(l)) = lines.next_line().await {
                push_log(&st, &app, format!("[stdout] {l}"));
            }
        });
    }
    if let Some(err) = stderr {
        let st = state.clone();
        tauri::async_runtime::spawn(async move {
            use tokio::io::{AsyncBufReadExt, BufReader};
            let mut lines = BufReader::new(err).lines();
            while let Ok(Some(l)) = lines.next_line().await {
                push_log(&st, &app, format!("[llama] {l}"));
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::common::device::DeviceChoice;
    use crate::common::diag::FailureDiag;

    fn base_params() -> StartParams {
        StartParams {
            model_path: "m.gguf".into(),
            model_name: "m".into(),
            model_size: 1,
            ctx_size: 8192,
            ngl: 99,
            port: 8080,
            rpc_targets: vec![],
            start_nodes: vec![],
            compute_mode: 0,
            mcp_config_path: None,
            device_name: Some("CUDA0".into()),
            device_choice: DeviceChoice {
                backend: Some("cuda".into()),
                adapter: None,
                pinned: false,
                pending_reason: None,
            },
            requested: "自动".into(),
            resolved_adapter: None,
            resolved_backend: Some("cuda".into()),
            auto_adapt: true,
            lock_ctx: false,
            lock_ngl: false,
            scope: "m|c8192|n0".into(),
        }
    }

    fn failure(stage: &str) -> FailureDiag {
        FailureDiag {
            stage: stage.into(),
            kind: "device".into(),
            summary: "test".into(),
            suggestions: vec![],
            evidence: vec![],
            endpoint: None,
        }
    }

    #[test]
    fn retry_is_bounded_to_two_attempts() {
        let p = base_params();
        assert!(plan_retry(&p, &failure("weight_load"), 2).is_none());
    }

    #[test]
    fn weight_load_lowers_ngl_then_ctx() {
        let p = base_params();
        let (a1, c1) = plan_retry(&p, &failure("weight_load"), 0).expect("第一次");
        assert_eq!(a1.ngl, 49);
        assert_eq!(a1.ctx_size, 8192, "第一次只改一类");
        assert!(c1.contains("层数"));
        let (a2, c2) = plan_retry(&a1, &failure("weight_load"), 1).expect("第二次");
        assert_eq!(a2.ctx_size, 4096);
        assert_eq!(a2.ngl, 49, "第二次只改上下文");
        assert!(c2.contains("上下文"));
    }

    #[test]
    fn kv_cache_lowers_ctx_first() {
        let p = base_params();
        let (a, c) = plan_retry(&p, &failure("kv_cache"), 0).expect("应调整");
        assert_eq!(a.ctx_size, 4096);
        assert_eq!(a.ngl, 99);
        assert!(c.contains("上下文"));
    }

    #[test]
    fn locks_prevent_changes() {
        let mut p = base_params();
        p.lock_ngl = true;
        p.lock_ctx = true;
        assert!(plan_retry(&p, &failure("compute_buffer"), 0).is_none());
    }

    #[test]
    fn backend_init_unpins_device_once() {
        let p = base_params();
        let (a, c) = plan_retry(&p, &failure("backend_init"), 0).expect("应取消锁定");
        assert!(a.device_name.is_none());
        assert!(c.contains("取消设备锁定"));
        assert!(plan_retry(&a, &failure("backend_init"), 1).is_none());
    }

    #[test]
    fn pinned_backend_is_never_overridden() {
        let mut p = base_params();
        p.device_choice.pinned = true;
        assert!(plan_retry(&p, &failure("backend_init"), 0).is_none());
    }

    #[test]
    fn node_lost_and_model_invalid_not_auto_retried() {
        let p = base_params();
        assert!(plan_retry(&p, &failure("node_lost"), 0).is_none());
        assert!(plan_retry(&p, &failure("model_invalid"), 0).is_none());
    }

    #[test]
    fn cpu_mode_adjusts_ctx_not_ngl() {
        let mut p = base_params();
        p.compute_mode = 1; // CPU
        p.ngl = 0;
        p.device_name = None;
        let (a, c) = plan_retry(&p, &failure("compute_buffer"), 0).expect("应调整");
        assert_eq!(a.ngl, 0);
        assert_eq!(a.ctx_size, 4096);
        assert!(c.contains("上下文"));
    }
}
