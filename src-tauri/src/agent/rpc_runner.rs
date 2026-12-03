//! ggml-rpc-server 进程看护：启动、崩溃自动拉起、停止、状态。
//!
//! 设备选择采用两层映射：持久化「物理适配器 + 后端偏好」（DeviceChoice），
//! 每次启动时再解析成本次枚举的后端索引（CUDA_VISIBLE_DEVICES /
//! GGML_VK_VISIBLE_DEVICES）。过滤后的日志索引会重排，因此额外缓存
//! 一次未过滤的完整设备列表用于解析，绝不把本次索引当作持久身份。

use crate::common::device::{AdapterId, BackendDevice, DeviceChoice};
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
    /// 最近一次启动使用的选择（看护崩溃重启时沿用）
    last_choice: Mutex<DeviceChoice>,
    last_mode: AtomicI64,
    /// 最近一次实际应用的过滤（backend, 原始索引）；None = 未过滤
    last_applied: Mutex<Option<(String, usize)>>,
    /// 未过滤时的完整设备枚举（用于把物理适配器解析成运行时索引）
    full_devices: Mutex<Vec<BackendDevice>>,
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
            last_choice: Mutex::new(DeviceChoice::auto()),
            last_mode: AtomicI64::new(0),
            last_applied: Mutex::new(None),
            full_devices: Mutex::new(Vec::new()),
            logs: Mutex::new(Vec::new()),
        }
    }

    pub fn port(&self) -> u16 {
        self.port.load(Ordering::Relaxed)
    }

    pub fn last_applied(&self) -> Option<(String, usize)> {
        self.last_applied.lock().unwrap().clone()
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

    /// 从 rpc-server 日志解析本次枚举的全部后端设备（Vulkan + CUDA）。
    /// 若存在未过滤的完整枚举缓存，优先返回它（索引才是物理索引）。
    pub fn devices(&self) -> Vec<BackendDevice> {
        let logs = self.logs.lock().unwrap().clone();
        // rpc-server 启动时会打印权威的 "Devices:" 列表（CUDA0/Vulkan0…），
        // 优先用它；后端日志行作为补充（更早出现、过滤时也可见）。
        // 日志行带 "[rpc] " 前缀，解析权威设备块前先去掉（前缀在行首会遮挡后端名）
        let raw: Vec<String> = logs
            .iter()
            .map(|l| l.trim_start_matches("[rpc] ").to_string())
            .collect();
        let mut cur = crate::common::device::parse_list_devices(&raw.join("
"));
        for d in crate::common::device::parse_vulkan_log_devices(&logs)
            .into_iter()
            .chain(crate::common::device::parse_cuda_log_devices(&logs))
        {
            if !cur
                .iter()
                .any(|x| x.backend == d.backend && x.index == d.index)
            {
                cur.push(d);
            }
        }
        cur.sort_by(|a, b| (a.backend.clone(), a.index).cmp(&(b.backend.clone(), b.index)));

        let filtered = self.last_applied.lock().unwrap().is_some();
        if !filtered && !cur.is_empty() {
            *self.full_devices.lock().unwrap() = cur.clone();
        }
        let full = self.full_devices.lock().unwrap().clone();
        if full.is_empty() {
            cur
        } else {
            full
        }
    }

    /// 兼容旧接口：Vulkan 设备 (index, name)。
    pub fn vulkan_devices(&self) -> Vec<(usize, String)> {
        self.devices()
            .into_iter()
            .filter(|d| d.backend == "Vulkan")
            .map(|d| (d.index, d.name))
            .collect()
    }

    /// 实际计算后端摘要（CUDA / Vulkan / CPU）。
    /// 以最近一次启动打印的 "Devices:" 块为准，避免历史日志把已隐藏的后端算进来。
    pub fn backend_summary(&self) -> Option<String> {
        let logs = self.logs.lock().unwrap().clone();
        if logs.is_empty() {
            return None;
        }
        if let Some(pos) = logs.iter().rposition(|l| l.contains("Devices:")) {
            let raw: Vec<String> = logs[pos..]
                .iter()
                .map(|l| l.trim_start_matches("[rpc] ").to_string())
                .collect();
            let devs = crate::common::device::parse_list_devices(&raw.join("
"));
            if let Some(d) = devs.iter().find(|d| d.backend == "CUDA") {
                return Some(format!("CUDA: {}", d.name));
            }
            if let Some(d) = devs.iter().find(|d| d.backend == "Vulkan") {
                return Some(format!("Vulkan: {}", d.name));
            }
            return Some("CPU — 本次启动未暴露 GPU 设备（见诊断）".into());
        }
        // 老版本日志没有 Devices 块：退回按后端日志行判断
        let cuda = crate::common::device::parse_cuda_log_devices(&logs);
        if let Some(d) = cuda.first() {
            return Some(format!("CUDA: {}", d.name));
        }
        let devs = self.vulkan_devices();
        if let Some((_, name)) = devs.first() {
            return Some(format!("Vulkan: {name}"));
        }
        let low = logs.join("
").to_lowercase();
        let vk_dll_loaded = low.contains("load_backend: loaded vulkan backend");
        let cuda_dll_loaded = low.contains("load_backend: loaded cuda backend");
        if cuda_dll_loaded {
            Some("CPU — CUDA DLL 在但初始化失败（检查驱动或 cublas 运行库，详见诊断）".into())
        } else if vk_dll_loaded {
            Some("CPU — Vulkan DLL 在但初始化失败（装显卡驱动后重启可启用核显，详见诊断）".into())
        } else if low.contains("loaded cpu backend") {
            Some("CPU — 未检测到可用 GPU 设备（装显卡驱动后重启可启用核显，详见诊断）".into())
        } else {
            None
        }
    }

    /// 启动（若已运行则直接返回 Ok(false)）。
    /// `choice`：持久化的物理适配器 + 后端偏好；`mode`：0 自动 / 1 CPU / 2 GPU。
    pub fn ensure_running(
        self: &Arc<Self>,
        port: u16,
        choice: &DeviceChoice,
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
        *self.last_choice.lock().unwrap() = choice.clone();
        self.last_mode.store(mode, Ordering::Relaxed);

        let exe = paths::runtime_dir()
            .ok_or("未找到 llama.cpp 运行时（runtime/ggml-rpc-server.exe）")?
            .join("ggml-rpc-server.exe");
        if !exe.exists() {
            return Err(format!("未找到 ggml-rpc-server：{}", exe.display()));
        }

        let mut cmd = base_command(&exe);
        cmd.arg("-H").arg("0.0.0.0").arg("-p").arg(port.to_string()).arg("-c");

        // —— 设备/后端选择（环境变量） ——
        let cmode = crate::common::compute_mode::ComputeMode::from_i64(mode);
        let mut applied: Option<(String, usize)> = None;
        if cmode == crate::common::compute_mode::ComputeMode::Cpu {
            // 仅 CPU：屏蔽两个 GPU 后端。实测空串 CUDA_VISIBLE_DEVICES 会被忽略，
            // 必须用 -1；Vulkan 用 GGML_VK_VISIBLE_DEVICES 空串（GGML_DISABLE_VULKAN 对 rpc-server 无效）。
            cmd.env("GGML_DISABLE_VULKAN", "1");
            cmd.env("CUDA_VISIBLE_DEVICES", "-1");
            cmd.env("GGML_VK_VISIBLE_DEVICES", "");
            self.push_log("[后端] CPU 计算模式：已禁用 Vulkan/CUDA".into());
        } else {
            let devices = self.devices();
            let adapters = agent_adapters();
            let resolved = crate::common::device::resolve_choice(
                choice,
                &devices,
                &adapters,
                0,
                None,
            );
            let picked = resolved.device.clone();
            // 以「实际解析到的设备」为准：锁定 CUDA 但本机 CUDA 不可用时，
            // resolve_choice 会把同一张卡降级到 Vulkan，此时必须用 Vulkan 的环境变量，
            // 否则会把唯一可用的后端也隐藏掉。
            let backend = picked
                .as_ref()
                .map(|d| d.backend.clone())
                .or_else(|| choice.backend.clone());
            match backend.as_deref() {
                Some("CUDA") => {
                    cmd.env("GGML_DISABLE_VULKAN", "1");
                    cmd.env("GGML_VK_VISIBLE_DEVICES", "");
                    if let Some(d) = &picked {
                        cmd.env("CUDA_VISIBLE_DEVICES", d.index.to_string());
                        applied = Some(("CUDA".into(), d.index));
                    }
                    self.push_log(
                        match &picked {
                            Some(d) => format!(
                                "[设备] 固定 CUDA 后端 · {}（本次索引 {}，已禁用 Vulkan）",
                                d.name, d.index
                            ),
                            None => "[设备] 固定 CUDA 后端（当前未枚举到设备，等待驱动就绪）".into(),
                        },
                    );
                }
                Some("Vulkan") => {
                    cmd.env("CUDA_VISIBLE_DEVICES", "-1");
                    if let Some(d) = &picked {
                        cmd.env("GGML_VK_VISIBLE_DEVICES", d.index.to_string());
                        applied = Some(("Vulkan".into(), d.index));
                    }
                    self.push_log(
                        match &picked {
                            Some(d) => format!(
                                "[设备] 固定 Vulkan 后端 · {}（本次索引 {}，已禁用 CUDA）",
                                d.name, d.index
                            ),
                            None => "[设备] 固定 Vulkan 后端（当前未枚举到设备）".into(),
                        },
                    );
                }
                Some("CPU") => {
                    cmd.env("GGML_DISABLE_VULKAN", "1");
                    cmd.env("CUDA_VISIBLE_DEVICES", "-1");
                    cmd.env("GGML_VK_VISIBLE_DEVICES", "");
                    self.push_log("[设备] 已固定 CPU 后端".into());
                }
                _ => {
                    // 自动：NVIDIA 优先 CUDA（cublas 运行库修复后可用），否则交给运行时
                    let has_nvidia = crate::common::sysinfo::gpu_info()
                        .name
                        .as_deref()
                        .map(|n| n.to_lowercase().contains("nvidia"))
                        .unwrap_or(false);
                    if has_nvidia {
                        // rpc-server 不认 GGML_DISABLE_VULKAN，用空的可见列表隐藏 Vulkan
                        cmd.env("GGML_DISABLE_VULKAN", "1");
                        cmd.env("GGML_VK_VISIBLE_DEVICES", "");
                        self.push_log(
                            "[后端] 检测到 NVIDIA GPU，自动模式优先 CUDA（已隐藏 Vulkan）".into(),
                        );
                    }
                }
            }
            if let Some(n) = &resolved.note {
                self.push_log(format!("[设备] {n}"));
            }
        }
        *self.last_applied.lock().unwrap() = applied;

        cmd.env("LLAMA_CACHE", paths::cache_dir());
        cmd.current_dir(exe.parent().unwrap_or(std::path::Path::new(".")));

        let (child, managed) = spawn_managed(cmd)?;
        let dev_note = match &*self.last_applied.lock().unwrap() {
            Some((b, i)) => format!("backend={b} index={i}"),
            None => "backend=自动".to_string(),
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
                        // 沿用崩溃前的选择
                        let choice = this.last_choice.lock().unwrap().clone();
                        let mode = this.last_mode.load(Ordering::Relaxed);
                        if let Err(e) = this.ensure_running(port, &choice, mode) {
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

/// 物理适配器（DXGI，过滤虚拟显示驱动），用于把后端设备关联回真实显卡。
pub fn agent_adapters() -> Vec<AdapterId> {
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
