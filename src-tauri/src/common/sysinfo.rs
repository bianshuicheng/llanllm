//! 本机信息：主机名、IP、GPU（类型/显存/利用率）、CPU/内存/网络指标、运行时自检。
//!
//! GPU 检测用 DXGI 枚举（零依赖、能拿到专用/共享显存大小）：
//! - 独显（NVIDIA 全部 / 专用显存 > 4GB 的 AMD）：nvidia-smi 补充利用率数据
//! - **核显**（Intel iGPU / APU）：标注「核显（共享内存）」——显存显示为共享
//!   系统内存额度，无独立利用率接口，UI 显示 "—"（不做假数据）
//! 运行时换 Vulkan 包后（v0.1.3），NVIDIA/AMD/Intel 核显统一走 GPU 计算路径。

use serde::Serialize;
use std::net::Ipv4Addr;

#[derive(Debug, Clone, Serialize, Default)]
pub struct GpuInfo {
    pub name: Option<String>,
    /// "dedicated" | "integrated"（核显/共享内存）
    pub kind: Option<String>,
    /// 专用显存（核显通常为 0 或极小）
    pub vram_dedicated_mb: Option<u64>,
    /// 共享系统内存额度（核显的实际工作区）
    pub vram_shared_mb: Option<u64>,
    pub vram_total_mb: Option<u64>,
    pub vram_free_mb: Option<u64>,
    /// DXGI LUID（物理适配器指纹，同一启动内稳定）
    #[serde(default)]
    pub luid: Option<String>,
    #[serde(default)]
    pub vendor_id: Option<u32>,
    #[serde(default)]
    pub device_id: Option<u32>,
}

impl GpuInfo {
    pub fn is_integrated(&self) -> bool {
        self.kind.as_deref() == Some("integrated")
    }
}

/// 节点监控快照（CPU/内存/网络速率）
#[derive(Debug, Clone, Serialize, Default)]
pub struct Metrics {
    pub cpu_pct: f32,
    pub mem_used_mb: u64,
    pub mem_total_mb: u64,
    pub net_rx_bps: u64,
    pub net_tx_bps: u64,
}

/// GPU 实时利用率（仅 NVIDIA 有数据；核显返回 None）
#[derive(Debug, Clone, Serialize, Default)]
pub struct GpuMetrics {
    pub util_pct: Option<u32>,
    pub mem_used_mb: Option<u64>,
}/// llama.cpp 运行时自检结果
#[derive(Debug, Clone, Serialize)]
pub struct RuntimeCheck {
    pub ok: bool,
    pub message: String,
    pub llama_server: bool,
    pub rpc_server: bool,
}

pub fn hostname() -> String {
    hostname::get()
        .map(|h| h.to_string_lossy().into_owned())
        .unwrap_or_else(|_| "unknown-host".into())
}

pub fn local_ips() -> Vec<String> {
    let mut ips: Vec<String> = if_addrs::get_if_addrs()
        .unwrap_or_default()
        .into_iter()
        .filter_map(|i| match i.addr.ip() {
            std::net::IpAddr::V4(v4) if !v4.is_loopback() => Some(v4.to_string()),
            _ => None,
        })
        .collect();
    ips.sort();
    ips.dedup();
    ips
}

/// 推断“主用网卡”的 IP：与默认路由同网段的私网地址。
pub fn primary_ip() -> Option<String> {
    let ips = local_ips();
    ips.iter()
        .map(|s| (s, ip_score(s)))
        .max_by_key(|(_, sc)| *sc)
        .filter(|(_, sc)| *sc >= 0)
        .map(|(s, _)| s.clone())
}

fn ip_score(s: &str) -> i32 {
    let v4: Ipv4Addr = match s.parse() {
        Ok(v) => v,
        Err(_) => return -100,
    };
    let o = v4.octets();
    match (o[0], o[1]) {
        (10, 0..=1) => 90,
        (192, 168) if o[2] != 56 => 90,
        (172, 16..=31) if !(17..=31).contains(&o[1]) || o[1] == 16 => 85,
        (192, 168) => 40,
        (172, 17..=31) => 40,
        (169, 254) => 10,
        _ => 30,
    }
}

/// 心跳应使用的广播地址列表。
pub fn broadcast_targets() -> Vec<std::net::SocketAddr> {
    let mut out = vec![(
        std::net::IpAddr::V4(Ipv4Addr::BROADCAST),
        crate::common::protocol::DISCOVERY_PORT,
    )];
    for iface in if_addrs::get_if_addrs()
        .unwrap_or_default()
        .into_iter()
        .filter_map(|i| match i.addr {
            if_addrs::IfAddr::V4(v4) => Some(v4),
            _ => None,
        })
        .filter(|v4| !v4.ip.is_loopback())
    {
        let bcast = iface.broadcast.unwrap_or(iface.ip);
        out.push((std::net::IpAddr::V4(bcast), crate::common::protocol::DISCOVERY_PORT));
    }
    out.sort();
    out.dedup();
    out.into_iter()
        .map(|(ip, port)| std::net::SocketAddr::new(ip, port))
        .collect()
}

pub fn app_version() -> String {
    env!("CARGO_PKG_VERSION").to_string()
}

// ———————— GPU（DXGI 枚举 + nvidia-smi 利用率） ————————

/// DXGI 枚举全部显示适配器（排除软件渲染）。CI/无显卡机器返回空。
#[cfg(windows)]
pub fn dxgi_gpus() -> Vec<GpuInfo> {
    use windows::Win32::Graphics::Dxgi::{
        CreateDXGIFactory1, IDXGIFactory1, DXGI_ADAPTER_FLAG_SOFTWARE,
    };
    let factory: IDXGIFactory1 = match unsafe { CreateDXGIFactory1() } {
        Ok(f) => f,
        Err(_) => return vec![],
    };
    let mut out = Vec::new();
    for i in 0..16u32 {
        let adapter = match unsafe { factory.EnumAdapters1(i) } {
            Ok(a) => a,
            Err(_) => break,
        };
        // windows 0.62：GetDesc1 无参、返回 Result<DESC1>
        let desc = match unsafe { adapter.GetDesc1() } {
            Ok(d) => d,
            Err(_) => continue,
        };
        if desc.Flags & (DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32) != 0 {
            continue; // Microsoft Basic Render Driver 等软件适配器
        }
        let name = String::from_utf16_lossy(&desc.Description)
            .trim_end_matches('\0')
            .trim()
            .to_string();
        if name.is_empty() {
            continue;
        }
        // DedicatedVideoMemory/SharedSystemMemory 在 windows 0.62 里是 usize
        let dedicated_mb = desc.DedicatedVideoMemory as u64 / 1048576;
        let shared_mb = desc.SharedSystemMemory as u64 / 1048576;
        let vendor = desc.VendorId;
        let kind = if vendor == 0x10DE {
            "dedicated" // NVIDIA 全部按独显处理
        } else if dedicated_mb <= 4096 {
            "integrated" // Intel iGPU / AMD APU：专用显存极小，工作区是共享内存
        } else {
            "dedicated"
        };
        // LUID：同一启动内唯一的物理适配器指纹（"high:low" 十六进制）
        let luid = format!("{:08x}:{:08x}", desc.AdapterLuid.HighPart as u32, desc.AdapterLuid.LowPart);
        out.push(GpuInfo {
            name: Some(name),
            kind: Some(kind.into()),
            vram_dedicated_mb: Some(dedicated_mb),
            vram_shared_mb: Some(shared_mb),
            vram_total_mb: Some(if dedicated_mb > 0 { dedicated_mb } else { shared_mb }),
            vram_free_mb: None,
            luid: Some(luid),
            vendor_id: Some(vendor),
            device_id: Some(desc.DeviceId),
        });
    }
    out
}

#[cfg(not(windows))]
pub fn dxgi_gpus() -> Vec<GpuInfo> {
    vec![]
}

/// 虚拟显示驱动黑名单：远程控制/投屏软件装的显示驱动会被 DXGI/CIM 枚举为
/// "显卡"（如 Mirage Driver = 远程桌面类软件），且常常排在真实 GPU 之前。
const VIRTUAL_DISPLAY_PATTERNS: &[&str] = &[
    "mirage", "virtual", "indirect", "parity", "spaced", "duet", "displaylink",
    "splashtop", "todesk", "sunlogin", "anydesk", "teamviewer", "basic render",
    "hyper-v", "remote", "ipv4", "vcp",
];

fn is_virtual_display(name: &str) -> bool {
    let n = name.to_lowercase();
    VIRTUAL_DISPLAY_PATTERNS.iter().any(|p| n.contains(p))
}

/// 主 GPU 选择：NVIDIA 优先（有利用率数据）→ 有真实专用显存的适配器 →
/// 第一个非虚拟显示适配器 → CIM 兜底（同样过滤虚拟显示驱动）。
pub fn gpu_info() -> GpuInfo {
    let gpus = dxgi_gpus();
    let real: Vec<GpuInfo> = gpus
        .into_iter()
        .filter(|g| {
            g.name
                .as_deref()
                .map(|n| !is_virtual_display(n))
                .unwrap_or(false)
        })
        .collect();
    // NVIDIA 优先
    let nvidia = real
        .iter()
        .find(|g| g.name.as_deref().map(|n| n.contains("NVIDIA")).unwrap_or(false));
    if let Some(nv) = nvidia {
        return nv.clone();
    }
    // 有专用显存的优先（独显/大显存核显）；Mirage 类虚驱专用显存通常为 0
    if let Some(g) = real
        .iter()
        .find(|g| g.vram_dedicated_mb.unwrap_or(0) >= 256)
    {
        return g.clone();
    }
    if let Some(g) = real.first() {
        return g.clone();
    }
    gpu_info_cim_filtered().unwrap_or_default()
}

fn gpu_info_cim_filtered() -> Option<GpuInfo> {
    gpu_info_cim().filter(|g| {
        g.name
            .as_deref()
            .map(|n| !is_virtual_display(n))
            .unwrap_or(false)
    })
}

/// 当前进程是否以管理员身份运行（启动后缓存；提权状态进程生命周期内不变）。
/// 被控端 UI 显示「管理员权限」状态，让 requireAdministrator 清单的效果可验证。
pub fn is_elevated() -> bool {
    static ELEV: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ELEV.get_or_init(|| {
        let ps = "([Security.Principal.WindowsPrincipal][Security.Principal.WindowsIdentity]::GetCurrent()).IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)";
        std::process::Command::new("powershell")
            .args(["-NoProfile", "-NonInteractive", "-Command", ps])
            .creation_flags_hide_window()
            .output()
            .map(|o| String::from_utf8_lossy(&o.stdout).trim() == "True")
            .unwrap_or(false)
    })
}

/// Vulkan 运行环境探测：loader（vulkan-1.dll）+ 已注册 ICD 列表 + GPU 驱动版本。
/// **ICD 缺失 = 显卡驱动没装（或只有 Windows 基本显示驱动）**——
/// 这是「核显不参与运算、共享显存零占用」的第一大根因：
/// Vulkan 构建的 rpc-server 枚举到 0 个设备时会静默回退 CPU。
#[derive(Debug, Clone, Serialize, Default)]
pub struct VulkanEnv {
    /// Vulkan loader（Windows 10 较新版本自带；老系统/Server 可能没有）
    pub loader_present: bool,
    /// 已注册的 ICD（安装的显卡驱动提供的 Vulkan 驱动描述文件路径）
    pub icds: Vec<String>,
    pub intel_icd: bool,
    pub nvidia_icd: bool,
    pub amd_icd: bool,
    /// 显示驱动版本（CIM；基本显示适配器的版本号是旧格式）
    pub gpu_driver_version: Option<String>,
    pub gpu_name: Option<String>,
}

fn query_icds(key: &str) -> Vec<String> {
    let out = std::process::Command::new("reg")
        .args(["query", key])
        .creation_flags_hide_window()
        .output();
    let Ok(out) = out else {
        return vec![];
    };
    if !out.status.success() {
        return vec![]; // 键不存在 = 该处无 ICD
    }
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(|l| {
            let t = l.trim();
            // 行格式："    <icd json 路径>    REG_SZ    <值>"——取第一列
            if t.starts_with("HKEY_") || t.is_empty() {
                None
            } else {
                t.split_whitespace().next().map(|s| s.to_string())
            }
        })
        .filter(|s| s.to_lowercase().ends_with(".json"))
        .collect()
}

pub fn vulkan_env() -> VulkanEnv {
    let root = std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".into());
    let loader = std::path::PathBuf::from(&root).join("System32").join("vulkan-1.dll");
    let mut icds = query_icds(r"HKLM\SOFTWARE\Khronos\Vulkan\ExplicitLayers");
    icds.extend(query_icds(r"HKLM\SOFTWARE\WOW6432Node\Khronos\Vulkan\ExplicitLayers"));
    let joined = icds.join(" ").to_lowercase();
    VulkanEnv {
        loader_present: loader.exists(),
        intel_icd: joined.contains("intel") || joined.contains("igvk"),
        nvidia_icd: joined.contains("nvidia") || joined.contains("nvoglv"),
        amd_icd: joined.contains("amd") || joined.contains("ati"),
        icds,
        gpu_driver_version: None,
        gpu_name: None,
    }
    .with_driver_info()
}

impl VulkanEnv {
    fn with_driver_info(mut self) -> Self {
        let ps = "Get-CimInstance Win32_VideoController | Select-Object -First 1 Name,DriverVersion,Status | ConvertTo-Json -Compress";
        if let Ok(out) = std::process::Command::new("powershell")
            .args(["-NoProfile", "-NonInteractive", "-Command", ps])
            .creation_flags_hide_window()
            .output()
        {
            if out.status.success() {
                if let Ok(v) = serde_json::from_str::<serde_json::Value>(&String::from_utf8_lossy(&out.stdout)) {
                    self.gpu_name = v.get("Name").and_then(|x| x.as_str()).map(String::from);
                    self.gpu_driver_version = v
                        .get("DriverVersion")
                        .and_then(|x| x.as_str())
                        .map(String::from);
                }
            }
        }
        self
    }
}

/// 自动选择最优 Vulkan 设备：与「专用显存最大的真实显卡」（独显优先）做名字匹配，
/// 匹配不到则退而求其次（NVIDIA 优先，再退第一个）。
/// 核显共享内存带宽远低于独显专用显存——这就是「默认跑了核显明显变慢」的原因。
pub fn pick_auto_device(devices: &[(usize, String)]) -> usize {
    let normalize = |s: &str| s.to_lowercase().replace(['(', ')', ' ', '-'], "");
    let dgpus = dxgi_gpus();
    // 专用显存最大的真实显卡（独显通常远大于核显共享）
    let best_dxgi = dgpus
        .iter()
        .filter(|g| g.vram_dedicated_mb.unwrap_or(0) >= 256)
        .max_by_key(|g| g.vram_dedicated_mb.unwrap_or(0));
    if let Some(p) = best_dxgi {
        if let Some(name) = &p.name {
            let pn = normalize(name);
            if let Some((idx, _)) = devices
                .iter()
                .find(|(_, vn)| {
                    let n = normalize(vn);
                    n.contains(&pn) || pn.contains(&n)
                })
            {
                return *idx;
            }
        }
    }
    // 兜底：独显特征名优先，再退第一个
    devices
        .iter()
        .find(|(_, n)| {
            let n = n.to_lowercase();
            n.contains("nvidia") || n.contains("radeon") || n.contains("arc")
        })
        .or_else(|| devices.first())
        .map(|(i, _)| *i)
        .unwrap_or(0)
}

/// GPU 实时利用率：NVIDIA 用 nvidia-smi；核显无接口 → None（UI 显示 "—"）。
#[derive(Debug, Clone, Serialize, Default)]
pub struct GpuLive {
    pub util_pct: Option<u32>,
    pub mem_used_mb: Option<u64>,
    pub mem_free_mb: Option<u64>,
    pub mem_total_mb: Option<u64>,
}

pub fn gpu_live_metrics() -> GpuLive {
    let out = std::process::Command::new("nvidia-smi")
        .args([
            "--query-gpu=utilization.gpu,memory.used,memory.free,memory.total",
            "--format=csv,noheader,nounits",
        ])
        .creation_flags_hide_window()
        .output();
    let Ok(out) = out else {
        return GpuLive::default();
    };
    if !out.status.success() {
        return GpuLive::default();
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let first = text.lines().next().unwrap_or("").trim().to_string();
    let mut parts = first.split(',').map(|s| s.trim().to_string());
    GpuLive {
        util_pct: parts.next().and_then(|s| s.parse::<u32>().ok()),
        mem_used_mb: parts.next().and_then(|s| s.parse::<u64>().ok()),
        mem_free_mb: parts.next().and_then(|s| s.parse::<u64>().ok()),
        mem_total_mb: parts.next().and_then(|s| s.parse::<u64>().ok()),
    }
}

/// 非 NVIDIA 机器兜底：PowerShell 查 Win32_VideoController。
fn gpu_info_cim() -> Option<GpuInfo> {
    let ps = "Get-CimInstance Win32_VideoController | Where-Object { $_.Name -and $_.Name -notmatch 'Basic|Hyper-V' } | Sort-Object -Property @{e={[math]::Round($_.AdapterRAM/1MB)}} -Descending | Select-Object -First 1 Name,@{n='MB';e={[math]::Round($_.AdapterRAM/1MB)}} | ConvertTo-Json -Compress";
    let out = std::process::Command::new("powershell")
        .args(["-NoProfile", "-NonInteractive", "-Command", ps])
        .creation_flags_hide_window()
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if text.is_empty() {
        return None;
    }
    let v: serde_json::Value = serde_json::from_str(&text).ok()?;
    let name = v
        .get("Name")
        .and_then(|x| x.as_str())
        .map(|s| s.to_string());
    let mb = v.get("MB").and_then(|x| x.as_f64()).map(|f| f as u64);
    Some(GpuInfo {
        name,
        kind: None,
        vram_dedicated_mb: mb,
        vram_shared_mb: None,
        vram_total_mb: mb,
        vram_free_mb: None,
        luid: None,
        vendor_id: None,
        device_id: None,
    })
}

// ———————— CPU / 内存 / 网络（sysinfo crate） ————————

/// 一次性采集（主控同步命令用；CPU 采样需 ~220ms 窗口）。
pub fn quick_metrics() -> Metrics {
    let mut sys = sysinfo::System::new();
    sys.refresh_cpu_usage();
    sys.refresh_memory();
    std::thread::sleep(std::time::Duration::from_millis(220));
    sys.refresh_cpu_usage();
    sys.refresh_memory();
    Metrics {
        cpu_pct: sys.global_cpu_usage(),
        mem_used_mb: sys.used_memory() / 1048576,
        mem_total_mb: sys.total_memory() / 1048576,
        net_rx_bps: 0,
        net_tx_bps: 0,
    }
}

/// 常驻采集器（被控端心跳用）：持有 System/Networks 实例，
/// 每 2s 调一次 refresh_snapshot，CPU 读数是两次采样间隔的均值。
pub struct MetricsCollector {
    sys: sysinfo::System,
    nets: sysinfo::Networks,
    last_rx: u64,
    last_tx: u64,
    last_instant: Option<std::time::Instant>,
}

impl Default for MetricsCollector {
    fn default() -> Self {
        let mut sys = sysinfo::System::new();
        sys.refresh_cpu_usage(); // 首帧采样基线
        let nets = sysinfo::Networks::new_with_refreshed_list();
        let mut last_rx = 0u64;
        let mut last_tx = 0u64;
        for (_, data) in &nets {
            last_rx += data.total_received();
            last_tx += data.total_transmitted();
        }
        MetricsCollector {
            sys,
            nets,
            last_rx,
            last_tx,
            last_instant: Some(std::time::Instant::now()),
        }
    }
}

impl MetricsCollector {
    /// 采样一次并返回当前指标（网络速率 = 距上次采样的均值）。
    pub fn snapshot(&mut self) -> Metrics {
        self.sys.refresh_cpu_usage();
        self.sys.refresh_memory();
        self.nets.refresh(true);

        let mut rx = 0u64;
        let mut tx = 0u64;
        for (_, data) in &self.nets {
            // 只统计非回环物理流量（sysinfo 已排除回环）
            rx += data.total_received();
            tx += data.total_transmitted();
        }
        let now = std::time::Instant::now();
        let elapsed = self
            .last_instant
            .map(|t| now.duration_since(t).as_secs_f64())
            .filter(|d| *d > 0.2)
            .unwrap_or(2.0);
        let rx_bps = rx.saturating_sub(self.last_rx) as f64 / elapsed * 8.0;
        let tx_bps = tx.saturating_sub(self.last_tx) as f64 / elapsed * 8.0;
        self.last_rx = rx;
        self.last_tx = tx;
        self.last_instant = Some(now);

        Metrics {
            cpu_pct: self.sys.global_cpu_usage(),
            mem_used_mb: self.sys.used_memory() / 1048576,
            mem_total_mb: self.sys.total_memory() / 1048576,
            net_rx_bps: rx_bps as u64,
            net_tx_bps: tx_bps as u64,
        }
    }
}

// ———————— 运行时自检 ————————

/// llama.cpp 运行时自检（按角色）：
/// - **被控端只需要 ggml-rpc-server.exe；主控端只需要 llama-server.exe**
/// - 先查 VC++ 运行库，缺库直接给中文原因；只有库在位才做真实冒烟
pub fn runtime_selfcheck() -> RuntimeCheck {
    let is_agent = crate::common::paths::ROLE == "agent";
    let primary = if is_agent { "ggml-rpc-server.exe" } else { "llama-server.exe" };
    let mut llama_server = false;
    let mut rpc_server = false;
    let Some(d) = crate::common::paths::runtime_dir() else {
        return RuntimeCheck {
            ok: false,
            message: "未找到 llama.cpp 运行时目录（runtime/）".into(),
            llama_server,
            rpc_server,
        };
    };
    llama_server = d.join("llama-server.exe").exists();
    rpc_server = d.join("ggml-rpc-server.exe").exists();
    if !d.join(primary).exists() {
        return RuntimeCheck {
            ok: false,
            message: format!("缺少 {primary}（{}）", d.display()),
            llama_server,
            rpc_server,
        };
    }

    let vc_bundled = d.join("vcruntime140.dll").exists()
        && d.join("vcruntime140_1.dll").exists()
        && d.join("msvcp140.dll").exists();
    if !vc_bundled && !system32_vc_present() {
        return RuntimeCheck {
            ok: false,
            message: "缺 VC++ 运行库（MSVCP140/VCRUNTIME140）。\
                      安装 Microsoft Visual C++ 2015-2022 Redistributable (x64) 后重启程序即可；\
                      或重新安装最新版安装包（已内置运行库与自动安装）。"
                .into(),
            llama_server,
            rpc_server,
        };
    }

    if !is_agent {
        let exe = d.join("llama-server.exe");
        match std::process::Command::new(&exe)
            .arg("--version")
            .creation_flags_hide_window()
            .output()
        {
            Ok(out) if out.status.success() => {}
            Ok(out) => {
                return RuntimeCheck {
                    ok: false,
                    message: format!(
                        "llama-server 启动失败（{}）。请重装最新版主控台；或安装 \
                         Microsoft Visual C++ 2015-2022 Redistributable (x64) 后重试。",
                        out.status.code().unwrap_or(-1)
                    ),
                    llama_server,
                    rpc_server,
                }
            }
            Err(e) => {
                return RuntimeCheck {
                    ok: false,
                    message: format!("llama-server 无法启动：{e}"),
                    llama_server,
                    rpc_server,
                }
            }
        }
        if !d.join("ggml-rpc.dll").exists() {
            return RuntimeCheck {
                ok: true,
                message: "运行时就绪（缺 ggml-rpc.dll，分布式模式不可用）".into(),
                llama_server,
                rpc_server,
            };
        }
    }
    RuntimeCheck { ok: true, message: "运行时就绪".into(), llama_server, rpc_server }
}

fn system32_vc_present() -> bool {
    #[cfg(windows)]
    {
        let root = std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".into());
        let s32 = std::path::PathBuf::from(root).join("System32");
        s32.join("vcruntime140.dll").exists() && s32.join("msvcp140.dll").exists()
    }
    #[cfg(not(windows))]
    {
        true
    }
}

/// 隐藏控制台窗口的小扩展（仅 Windows 生效）。
trait HideWindow {
    fn creation_flags_hide_window(&mut self) -> &mut Self;
}

impl HideWindow for std::process::Command {
    fn creation_flags_hide_window(&mut self) -> &mut Self {
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            self.creation_flags(CREATE_NO_WINDOW);
        }
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn basic_sysinfo() {
        assert!(!hostname().is_empty());
        println!("ips: {:?}", local_ips());
        println!("primary: {:?}", primary_ip());
        println!("broadcasts: {:?}", broadcast_targets());
        let g = gpu_info();
        println!("gpu: {:?}", g);
        println!("gpu live: {:?}", gpu_live_metrics());
        let m = quick_metrics();
        assert!(m.mem_total_mb > 0);
        println!("metrics: {:?}", m);
    }

    #[test]
    fn metrics_collector_rates_are_sane() {
        let mut c = MetricsCollector::default();
        std::thread::sleep(std::time::Duration::from_millis(250));
        let m = c.snapshot();
        assert!(m.mem_total_mb > 0);
        // 首帧之后速率有限（测试环境无大流量）
        assert!(m.net_rx_bps < 10_000_000_000);
    }

    #[test]
    fn ip_scoring_prefers_lan_over_virtual() {
        assert!(ip_score("192.168.1.5") > ip_score("192.168.56.1"));
        assert!(ip_score("10.0.0.227") > ip_score("172.17.0.1"));
    }
}
