//! 本机信息：主机名、IP 列表、GPU 概要（nvidia-smi 优先，CIM 兜底）、运行时自检。

use serde::Serialize;
use std::net::Ipv4Addr;

#[derive(Debug, Clone, Serialize, Default)]
pub struct GpuInfo {
    pub name: Option<String>,
    pub vram_total_mb: Option<u64>,
    pub vram_free_mb: Option<u64>,
}

/// llama.cpp 运行时自检结果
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
///
/// if-addrs 没有默认路由信息，用启发式排序：
/// 192.168/10.172/172.16 之类常见家用/办公网段优先，虚拟网段
/// （192.168.56.x VirtualBox / 172.17+ Docker / 26.x WSL）靠后。
/// 广播心跳按这里的每个网段各自发一份，主用 IP 用于「导出被控端」注入。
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
        (10, 0..=1) => 90,                    // 10.0/10.1 常见主网
        (192, 168) if o[2] != 56 => 90,       // 192.168.x（排除 VirtualBox 56）
        (172, 16..=31) if !(17..=31).contains(&o[1]) || o[1] == 16 => 85, // 172.16 主网（排除 Docker）
        (192, 168) => 40,                     // VirtualBox 等虚拟网段
        (172, 17..=31) => 40,                 // Docker/WSL 网段
        (169, 254) => 10,                     // APIPA（几乎一定是断网）
        _ => 30,
    }
}

/// 心跳应使用的广播地址列表：本机每个私网 IPv4 网段的定向广播 + 全局广播。
/// 多网卡机器（虚拟机/VPN/WSL）上 255.255.255.255 常走默认网卡，
/// 定向广播确保每个真实局域网网段都能收到心跳。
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
        // 网卡的定向广播地址（个别虚拟网卡可能没有，回退用本机地址占位——
        // 该网段自然收不到，不影响其他网段）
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

/// llama.cpp 运行时自检（按角色）：
/// - **被控端只需要 ggml-rpc-server.exe；主控端只需要 llama-server.exe**
///   （v0.1.2 前被控端误检 llama-server，导致已装好的被控端假报"运行时不可用"）
/// - 先查 VC++ 运行库（自带 side-by-side DLL 或 System32），缺库直接给中文原因；
///   只有库在位才做真实冒烟——避免缺库时 Windows 弹"找不到 MSVCP140.dll"对话框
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

    // VC++ 运行库：自带（runtime 目录 side-by-side）或系统级均可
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

    // 主控端做真实冒烟（--version 退出码 0）；被控端 rpc-server 一启动就监听端口，
    // 无法无副作用地冒烟——存在性 + VC 库检查已足够，真实错误由启动日志给出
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
            // --rpc 分布式依赖它；缺失只降级（单机推理仍可用）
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

/// System32 里是否已有 VC++ 运行库（机器上装过任何 VC++ 2015-2022 组件就有）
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

/// GPU 信息：优先 nvidia-smi（快），否则 PowerShell CIM（慢，数秒）。
pub fn gpu_info() -> GpuInfo {
    if let Some(g) = gpu_info_nvidia_smi() {
        return g;
    }
    gpu_info_cim().unwrap_or_default()
}

fn gpu_info_nvidia_smi() -> Option<GpuInfo> {
    let out = std::process::Command::new("nvidia-smi")
        .args([
            "--query-gpu=name,memory.total,memory.free",
            "--format=csv,noheader,nounits",
        ])
        .creation_flags_hide_window()
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let first = text.lines().next()?.trim().to_string();
    // "NVIDIA GeForce RTX 4070, 12288, 11000"
    let mut parts = first.split(',').map(|s| s.trim().to_string());
    let name = parts.next().filter(|s| !s.is_empty());
    let total = parts.next().and_then(|s| s.parse::<u64>().ok());
    let free = parts.next().and_then(|s| s.parse::<u64>().ok());
    Some(GpuInfo {
        name,
        vram_total_mb: total,
        vram_free_mb: free,
    })
}

/// 非 NVIDIA 机器兜底：PowerShell 查 Win32_VideoController（只取第一个有名字的）。
fn gpu_info_cim() -> Option<GpuInfo> {
    let ps = "Get-CimInstance Win32_VideoController | Where-Object { $_.Name -and $_.Name -notmatch 'Basic|Hyper-V' } | Select-Object -First 1 Name,@{n='MB';e={[math]::Round($_.AdapterRAM/1MB)}} | ConvertTo-Json -Compress";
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
        vram_total_mb: mb,
        vram_free_mb: None,
    })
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
        println!("gpu: {:?}", gpu_info());
    }

    #[test]
    fn ip_scoring_prefers_lan_over_virtual() {
        assert!(ip_score("192.168.1.5") > ip_score("192.168.56.1"));
        assert!(ip_score("10.0.0.227") > ip_score("172.17.0.1"));
        assert!(ip_score("169.254.10.2") < 0 || ip_score("169.254.10.2") <= 10);
    }
}
