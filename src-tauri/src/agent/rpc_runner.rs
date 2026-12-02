//! ggml-rpc-server 进程看护：启动、崩溃自动拉起、停止、状态。

use crate::common::paths;
use crate::common::proc::{base_command, spawn_managed};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU16, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

pub struct RpcProc {
    pub child: tokio::process::Child,
    pub _managed: crate::common::proc::ManagedChild,
    pub started_at: Instant,
    pub port: u16,
}

#[derive(Default)]
struct RpcInner {
    proc: Option<RpcProc>,
    restarts: u32,
    last_exit_note: Option<String>,
}

pub struct RpcRunner {
    inner: Mutex<RpcInner>,
    port: AtomicU16,
    stopping: AtomicBool,
    /// 最近一次启动使用的 GPU 选择（看护崩溃重启时沿用）
    last_gpu_device: AtomicI64,
    logs: Mutex<Vec<String>>,
}

const LOG_CAP: usize = 300;
const MAX_RESTARTS: u32 = 50;

impl RpcRunner {
    pub fn new() -> Self {
        RpcRunner {
            inner: Mutex::new(RpcInner::default()),
            port: AtomicU16::new(crate::common::protocol::RPC_PORT_DEFAULT),
            stopping: AtomicBool::new(false),
            last_gpu_device: AtomicI64::new(-1),
            logs: Mutex::new(Vec::new()),
        }
    }

    pub fn port(&self) -> u16 {
        self.port.load(Ordering::Relaxed)
    }

    fn push_log(&self, line: String) {
        let mut logs = self.logs.lock().unwrap();
        logs.push(line);
        if logs.len() > LOG_CAP {
            let overflow = logs.len() - LOG_CAP;
            logs.drain(..overflow);
        }
    }

    pub fn tail_logs(&self, n: usize) -> Vec<String> {
        let logs = self.logs.lock().unwrap();
        if logs.len() <= n {
            logs.clone()
        } else {
            logs[logs.len() - n..].to_vec()
        }
    }

    /// 解析 rpc-server 日志里的完整 Vulkan 设备列表（含原始索引）。
    /// 设备行形如 "ggml_vulkan: 0 = Intel(R) UHD Graphics 630 (Intel Corporation) | ..."
    /// —— 这是设置「计算 GPU」下拉与 GGML_VK_VISIBLE_DEVICES 的依据。
    pub fn vulkan_devices(&self) -> Vec<(usize, String)> {
        let logs = self.logs.lock().unwrap().clone();
        let mut out: Vec<(usize, String)> = Vec::new();
        for line in &logs {
            let l = line.to_lowercase();
            if !l.contains("ggml_vulkan") {
                continue;
            }
            // "0 = Intel(R) ..."：冒号后的 "0 = " 是 Vulkan 原始索引
            for marker in [": 0 = ", ": 1 = ", ": 2 = ", ": 3 = "] {
                if let Some(pos) = line.to_lowercase().find(marker) {
                    let rest = &line[pos + marker.len()..];
                    let name = rest.split(" (").next().unwrap_or("").trim().to_string();
                    let idx: usize = marker
                        .trim_start_matches(": ")
                        .trim_end_matches(" = ")
                        .parse()
                        .unwrap_or(usize::MAX);
                    if !name.is_empty()
                        && idx != usize::MAX
                        && !out.iter().any(|(i, _)| *i == idx)
                    {
                        out.push((idx, name));
                    }
                }
            }
        }
        out.sort_by_key(|(i, _)| *i);
        out
    }

    /// 解析 rpc-server 日志，判定**实际计算后端**（Vulkan 设备名 或 CPU）。
    /// rpc-server 启动时输出：
    ///   load_backend: loaded Vulkan backend from ...\ggml-vulkan.dll   ← DLL 在
    ///   ggml_vulkan: Found 1 Vulkan devices:                            ← ICD/驱动在
    ///   ggml_vulkan: 0 = Intel(R) Iris(R) Xe Graphics (Intel...) | ...
    /// 没有 "Found" 行 = 没有可用 Vulkan 设备（通常缺显卡驱动）→ 已回退 CPU。
    pub fn backend_summary(&self) -> Option<String> {
        let devs = self.vulkan_devices();
        if let Some((_, name)) = devs.first() {
            return Some(format!("Vulkan: {name}"));
        }
        let logs = self.logs.lock().unwrap().clone();
        if logs.is_empty() {
            return None;
        }
        let vk_dll_loaded = logs
            .iter()
            .any(|l| l.to_lowercase().contains("load_backend: loaded vulkan backend"));
        if vk_dll_loaded {
            Some("CPU — Vulkan DLL 在但初始化失败（装显卡驱动后重启可启用核显，详见诊断）".into())
        } else if logs
            .iter()
            .any(|l| l.to_lowercase().contains("loaded cpu backend"))
        {
            Some("CPU — 未检测到 Vulkan 设备（装显卡驱动后重启可启用核显，详见诊断）".into())
        } else {
            None
        }
    }

    /// 启动（若已运行则直接返回 Ok(false)）。
    /// `gpu_device`：-1 = 自动，>=0 = Vulkan 设备索引。
    /// `mode`：0 自动 / 1 CPU（只加载 CPU 后端）/ 2 GPU（Vulkan）。
    pub fn ensure_running(
        self: &Arc<Self>,
        port: u16,
        gpu_device: i64,
        mode: i64,
    ) -> Result<bool, String> {
        {
            let mut inner = self.inner.lock().unwrap();
            if let Some(p) = inner.proc.as_mut() {
                if p.child.try_wait().map(|s| s.is_none()).unwrap_or(false) {
                    return Ok(false); // 已在运行
                }
            }
        }
        self.stopping.store(false, Ordering::Relaxed);
        self.port.store(port, Ordering::Relaxed);

        let exe = paths::runtime_dir()
            .ok_or("未找到 llama.cpp 运行时（runtime/ggml-rpc-server.exe）")?
            .join("ggml-rpc-server.exe");
        if !exe.exists() {
            return Err(format!("未找到 ggml-rpc-server：{}", exe.display()));
        }

        let mut cmd = base_command(&exe);
        cmd.arg("-H").arg("0.0.0.0").arg("-p").arg(port.to_string()).arg("-c");
        let cmode = crate::common::compute_mode::ComputeMode::from_i64(mode);
        if cmode == crate::common::compute_mode::ComputeMode::Cpu {
            // 仅加载 CPU 后端：屏蔽 Vulkan；CUDA DLL 在无 N 卡时 score=0 自动跳过
            cmd.env("GGML_DISABLE_VULKAN", "1");
            self.last_gpu_device.store(-1, Ordering::Relaxed);
        } else {
            // NVIDIA 机器优先 CUDA：屏蔽 Vulkan 后端，让 CUDA 独占。
            // CUDA DLL 静态链接 runtime，score>0 时自动注册；无 N 卡时 score=0 自动跳过。
            let has_nvidia = crate::common::sysinfo::gpu_info()
                .name
                .as_deref()
                .map(|n| n.to_lowercase().contains("nvidia"))
                .unwrap_or(false);
            if has_nvidia {
                cmd.env("GGML_DISABLE_VULKAN", "1");
                self.push_log("[后端] 检测到 NVIDIA GPU，优先 CUDA 后端（已禁用 Vulkan）".into());
                self.last_gpu_device.store(-1, Ordering::Relaxed);
            } else if gpu_device >= 0 {
                cmd.env("GGML_VK_VISIBLE_DEVICES", gpu_device.to_string());
                self.last_gpu_device.store(gpu_device, Ordering::Relaxed);
            } else {
                self.last_gpu_device.store(-1, Ordering::Relaxed);
            }
        }
        cmd.env("LLAMA_CACHE", paths::cache_dir());
        cmd.current_dir(exe.parent().unwrap_or(std::path::Path::new(".")));

        let (child, managed) = spawn_managed(cmd)?;
        self.last_gpu_device.store(gpu_device, Ordering::Relaxed);
        let dev_note = if gpu_device >= 0 {
            format!("GPU=Vulkan#{}", gpu_device)
        } else {
            "GPU=自动".to_string()
        };
        self.push_log(format!(
            "[启动] ggml-rpc-server -H 0.0.0.0 -p {port} -c {dev_note} pid={}",
            child.id().unwrap_or(0)
        ));

        let started_at = Instant::now();
        let (stdout, stderr) = {
            let mut inner = self.inner.lock().unwrap();
            inner.proc = Some(RpcProc { child, _managed: managed, started_at, port });
            let p = inner.proc.as_mut().unwrap();
            (p.child.stdout.take(), p.child.stderr.take())
        };

        self.spawn_pipe_readers(stdout, stderr);
        self.spawn_supervisor();
        Ok(true)
    }

    fn spawn_pipe_readers(
        self: &Arc<Self>,
        stdout: Option<tokio::process::ChildStdout>,
        stderr: Option<tokio::process::ChildStderr>,
    ) {
        if let Some(out) = stdout {
            let this = Arc::clone(self);
            tauri::async_runtime::spawn(async move {
                read_lines(out, &this).await;
            });
        }
        if let Some(err) = stderr {
            let this = Arc::clone(self);
            tauri::async_runtime::spawn(async move {
                read_lines_err(err, &this).await;
            });
        }
    }

    /// 看护：进程意外退出时 3 秒后自动拉起（主动停止除外）
    fn spawn_supervisor(self: &Arc<Self>) {
        let this = Arc::clone(self);
        tauri::async_runtime::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_millis(800)).await;
                let mut exited = false;
                {
                    let mut inner = this.inner.lock().unwrap();
                    if let Some(p) = inner.proc.as_mut() {
                        match p.child.try_wait() {
                            Ok(Some(status)) => {
                                inner.last_exit_note = Some(format!("进程退出：{status}"));
                                this.push_log(format!("[退出] ggml-rpc-server 退出（{status}）"));
                                exited = true;
                            }
                            Ok(None) => {}
                            Err(e) => {
                                inner.last_exit_note = Some(format!("等待失败：{e}"));
                                exited = true;
                            }
                        }
                    }
                }
                if !exited {
                    continue;
                }
                if this.stopping.load(Ordering::Relaxed) {
                    this.inner.lock().unwrap().proc = None;
                    this.stopping.store(false, Ordering::Relaxed);
                    break;
                }
                // 崩溃自动拉起
                let restart: Option<u16> = {
                    let mut inner = this.inner.lock().unwrap();
                    if inner.restarts >= MAX_RESTARTS {
                        this.push_log("[看护] 重启次数过多，暂停自动重启".into());
                        None
                    } else {
                        inner.restarts += 1;
                        let port = inner
                            .proc
                            .as_ref()
                            .map(|p| p.port)
                            .unwrap_or_else(|| this.port());
                        inner.proc = None;
                        this.push_log(format!("[看护] 3 秒后自动重启 rpc-server（端口 {port}）"));
                        Some(port)
                    }
                };
                match restart {
                    Some(port) => {
                        tokio::time::sleep(Duration::from_secs(3)).await;
                        // 看护重启沿用崩溃前的 GPU 选择（0 沿用：由调用方状态决定）——
                        // 看护任务持有不到 state，auto 修正器/用户手动设置已把结果
                        // 写回 DB；这里用 last_gpu_device 记录的值。
                        let dev = this.last_gpu_device.load(Ordering::Relaxed);
                        if let Err(e) = this.ensure_running(port, dev, 0) {
                            this.push_log(format!("[看护] 重启失败：{e}"));
                            break;
                        }
                        break; // 新的 supervisor 已随新进程启动
                    }
                    None => break,
                }
            }
        });
    }

    pub fn stop(&self) -> Result<(), String> {
        let mut inner = self.inner.lock().unwrap();
        if let Some(p) = inner.proc.as_mut() {
            self.stopping.store(true, Ordering::Relaxed);
            p.child.start_kill().map_err(|e| format!("停止失败: {e}"))?;
            self.push_log("[停止] ggml-rpc-server 已请求停止".into());
        }
        Ok(())
    }

    pub fn status(&self) -> (bool, Option<u32>, u64, u16) {
        let mut inner = self.inner.lock().unwrap();
        match inner.proc.as_mut() {
            Some(p) => {
                let running = p.child.try_wait().map(|s| s.is_none()).unwrap_or(false);
                (running, p.child.id(), p.started_at.elapsed().as_secs(), p.port)
            }
            None => (false, None, 0, self.port()),
        }
    }
}

async fn read_lines(out: tokio::process::ChildStdout, runner: &RpcRunner) {
    use tokio::io::{AsyncBufReadExt, BufReader};
    let mut lines = BufReader::new(out).lines();
    loop {
        match lines.next_line().await {
            Ok(Some(l)) => runner.push_log(format!("[rpc] {l}")),
            _ => break,
        }
    }
}

async fn read_lines_err(err: tokio::process::ChildStderr, runner: &RpcRunner) {
    use tokio::io::{AsyncBufReadExt, BufReader};
    let mut lines = BufReader::new(err).lines();
    loop {
        match lines.next_line().await {
            Ok(Some(l)) => runner.push_log(format!("[rpc] {l}")),
            _ => break,
        }
    }
}
