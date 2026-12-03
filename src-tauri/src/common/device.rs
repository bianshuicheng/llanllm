//! 两层设备映射：物理适配器（跨枚举尽量稳定）↔ 运行时后端设备（仅本次枚举有效）。
//!
//! 设计要点（对应规格「建立两层设备映射」）：
//! - 物理层用 `AdapterId`（名称+专用/共享显存+LUID+厂商/设备号）标识；
//! - 后端层 `BackendDevice`（backend+index）只在本次枚举内有效，**不得持久化索引作为身份**；
//! - 持久化用户选择时保存「物理适配器 + 后端偏好」，重启/重排/同名双卡时不串卡；
//! - 旧版只有整数索引时，仅在能唯一确定物理显卡时迁移，否则「待确认」并说明原因。

use serde::{Deserialize, Serialize};

/// 物理适配器指纹（来自 DXGI）。LUID 同一启动内稳定，跨重启通常稳定但不保证；
/// 名称+显存用于与运行时设备名做自然关联。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
pub struct AdapterId {
    pub name: String,
    pub dedicated_mb: u64,
    pub shared_mb: u64,
    #[serde(default)]
    pub luid: String,
    #[serde(default)]
    pub vendor_id: u32,
    #[serde(default)]
    pub device_id: u32,
}

impl AdapterId {
    /// "dedicated" | "integrated"：以专用显存判定（独显专用显存通常 ≥1GB，
    /// 核显为 0 或极小，工作区是共享系统内存）
    pub fn kind(&self) -> &'static str {
        if self.dedicated_mb >= 1024 { "dedicated" } else { "integrated" }
    }
    pub fn norm_name(&self) -> String {
        normalize_name(&self.name)
    }
}

/// 运行时后端设备（`--list-devices` / rpc-server 启动日志的本次枚举结果）。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct BackendDevice {
    /// "CUDA" | "Vulkan" | "SYCL" | "CPU"
    pub backend: String,
    /// 本次枚举内的后端索引（跨重启可能变化，不可作为持久身份）
    pub index: usize,
    pub name: String,
    #[serde(default)]
    pub vram_mb: Option<u64>,
    #[serde(default)]
    pub vram_free_mb: Option<u64>,
}

impl BackendDevice {
    /// `--device` 参数值（例如 CUDA0 / Vulkan1）
    pub fn arg(&self) -> String {
        format!("{}{}", self.backend, self.index)
    }
    pub fn is_gpu(&self) -> bool {
        matches!(self.backend.as_str(), "CUDA" | "Vulkan" | "SYCL")
    }
}

/// 持久化的用户选择。`pinned=false` 表示自动（自动探测结果绝不写入这里）。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
pub struct DeviceChoice {
    /// 手动锁定的后端偏好（None = 不限制）
    pub backend: Option<String>,
    /// 手动锁定的物理适配器
    pub adapter: Option<AdapterId>,
    pub pinned: bool,
    /// 迁移/匹配失败时的待确认说明（界面原样展示）
    pub pending_reason: Option<String>,
}

impl DeviceChoice {
    pub fn auto() -> Self {
        Self::default()
    }
    pub fn pinned_to(adapter: AdapterId, backend: Option<String>) -> Self {
        DeviceChoice {
            backend,
            adapter: Some(adapter),
            pinned: true,
            pending_reason: None,
        }
    }
}

/// 解析结果（界面三态展示用）
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DeviceResolution {
    pub device: Option<BackendDevice>,
    pub adapter: Option<AdapterId>,
    /// "pinned" | "auto" | "unresolved"
    pub mode: String,
    /// 用户选择/自动选择的中文说明（如「手动：RTX 5070 · CUDA」）
    pub requested: String,
    /// 匹配失败/降级说明
    pub note: Option<String>,
    /// 手动锁定失败时的可用替代项
    pub alternatives: Vec<BackendDevice>,
}

/// 同一物理适配器：LUID 可用时以 LUID 为准（同名双卡区分），否则名称+专用显存。
fn same_adapter(a: &AdapterId, b: &AdapterId) -> bool {
    if !a.luid.is_empty() && !b.luid.is_empty() {
        a.luid.eq_ignore_ascii_case(&b.luid)
    } else {
        a.norm_name() == b.norm_name() && a.dedicated_mb == b.dedicated_mb
    }
}

fn normalize_name(s: &str) -> String {
    s.to_lowercase()
        .replace(['(', ')', ' ', '-', '_', '\t'], "")
        .replace("(r)", "")
        .replace("(tm)", "")
        .replace("corporation", "")
        .replace("inc.", "")
}

/// 解析 `llama-server --list-devices` 输出（b12318 真实样本）：
/// ```text
/// Available devices:
///   Vulkan0: NVIDIA GeForce RTX 5070 Laptop GPU (7891 MiB, 7123 MiB free)
///   Vulkan1: AMD Radeon(TM) 610M (32221 MiB, 30610 MiB free)
/// ```
/// 无可用后端时输出 `  (none)`。
pub fn parse_list_devices(text: &str) -> Vec<BackendDevice> {
    let mut out = Vec::new();
    for raw in text.lines() {
        let line = raw.trim();
        if line.is_empty() || line.eq_ignore_ascii_case("available devices:") {
            continue;
        }
        if line.contains("(none)") {
            continue;
        }
        let Some((backend, index, rest)) = split_backend_prefix(line) else {
            continue;
        };
        let name = rest.split(" (").next().unwrap_or("").trim().to_string();
        if name.is_empty() {
            continue;
        }
        // 名字里可能先出现 (R)/(TM)，显存括号在最后：必须用 rfind
        let (vram, free) = rest
            .rfind('(')
            .map(|p| parse_mib_pair(&rest[p..]))
            .unwrap_or((None, None));
        out.push(BackendDevice { backend, index, name, vram_mb: vram, vram_free_mb: free });
    }
    out
}

fn split_backend_prefix(line: &str) -> Option<(String, usize, String)> {
    for b in ["CUDA", "Vulkan", "SYCL", "CPU", "METAL", "ROCM", "OPENCL"] {
        let low = line.to_lowercase();
        let bl = b.to_lowercase();
        if let Some(pos) = low.find(&bl) {
            // 前缀必须出现在行首（允许前导空格）
            if pos > 0 {
                continue;
            }
            let after = &line[pos + b.len()..];
            let digits: String = after.chars().take_while(|c| c.is_ascii_digit()).collect();
            let idx = if digits.is_empty() { 0 } else { digits.parse().ok()? };
            let rest = after[digits.len()..].trim_start_matches(':').trim();
            return Some((b.to_string(), idx, rest.to_string()));
        }
    }
    None
}

/// 从 "(7891 MiB, 7123 MiB free)" 提取 (总量, 空闲)
fn parse_mib_pair(s: &str) -> (Option<u64>, Option<u64>) {
    let nums: Vec<u64> = s
        .split(|c: char| !c.is_ascii_digit())
        .filter(|t| !t.is_empty())
        .filter_map(|t| t.parse().ok())
        .collect();
    (nums.first().copied(), nums.get(1).copied())
}

/// 解析被控 rpc-server 启动日志中的 Vulkan 设备行（真实样本）：
/// `ggml_vulkan: 0 = NVIDIA GeForce RTX 5070 Laptop GPU (NVIDIA Corporation) | ...`
pub fn parse_vulkan_log_devices(lines: &[String]) -> Vec<BackendDevice> {
    let mut out: Vec<BackendDevice> = Vec::new();
    for line in lines {
        let low = line.to_lowercase();
        if !low.contains("ggml_vulkan") {
            continue;
        }
        let Some((idx, rest)) = parse_log_device_line(line) else {
            continue;
        };
        let name = rest.split(" (").next().unwrap_or("").trim().to_string();
        if !name.is_empty() || rest.contains("Graphics") {
            let name = if name.is_empty() { rest.trim().to_string() } else { name };
            if !out.iter().any(|d| d.index == idx) {
                out.push(BackendDevice {
                    backend: "Vulkan".into(),
                    index: idx,
                    name,
                    vram_mb: None,
                    vram_free_mb: None,
                });
            }
        }
    }
    out.sort_by_key(|d| d.index);
    out
}

/// 解析 CUDA 设备行（b12318 真实日志格式，两种都接受）：
/// - `ggml_cuda: found 1 CUDA devices (Total VRAM: 7891 MiB):`
/// - `ggml_cuda:   Device 0: NVIDIA GeForce RTX 5070 Laptop GPU, compute capability 12.0, VMM: 1, VRAM: 7891 MiB`
/// - 老格式 `ggml_cuda:   Device 0: NVIDIA GeForce RTX 5070 Laptop GPU`
pub fn parse_cuda_log_devices(lines: &[String]) -> Vec<BackendDevice> {
    let mut out: Vec<BackendDevice> = Vec::new();
    for line in lines {
        let low = line.to_lowercase();
        if !low.contains("ggml_cuda") && !low.contains("cuda devices") {
            continue;
        }
        let Some(pos) = low.find("device ") else { continue };
        let after = &line[pos + "device ".len()..];
        let digits: String = after.chars().take_while(|c| c.is_ascii_digit()).collect();
        if digits.is_empty() {
            continue;
        }
        let idx: usize = digits.parse().unwrap_or(0);
        let rest = after[digits.len()..].trim_start_matches(':').trim();
        let name = rest.split(", compute capability").next().unwrap_or("").trim();
        if name.is_empty() {
            continue;
        }
        let vram = rest
            .find("VRAM:")
            .and_then(|p| parse_mib_pair(&rest[p + 5..]).0);
        if !out.iter().any(|d| d.index == idx) {
            out.push(BackendDevice {
                backend: "CUDA".into(),
                index: idx,
                name: name.to_string(),
                vram_mb: vram.or_else(|| {
                    rest.find("VRAM:").and_then(|p| parse_mib_pair(&rest[p..]).0)
                }),
                vram_free_mb: None,
            });
        }
    }
    out.sort_by_key(|d| d.index);
    out
}

fn parse_log_device_line(line: &str) -> Option<(usize, String)> {
    // 形如 "...: 0 = Name (Vendor) | ..."
    let eq = line.find(" = ")?;
    let before = &line[..eq];
    let idx_str: String = before
        .chars()
        .rev()
        .take_while(|c| c.is_ascii_digit())
        .collect::<String>()
        .chars()
        .rev()
        .collect();
    let idx = idx_str.parse().ok()?;
    let rest = &line[eq + 3..];
    Some((idx, rest.to_string()))
}

/// 将运行时后端设备关联到物理适配器：名称归一化唯一匹配；
/// 同名多卡时用显存（总量）区分；无法唯一匹配返回 None。
pub fn match_adapter(dev: &BackendDevice, adapters: &[AdapterId]) -> Option<AdapterId> {
    let dn = normalize_name(&dev.name);
    if dn.is_empty() {
        return None;
    }
    let by_name: Vec<&AdapterId> = adapters
        .iter()
        .filter(|a| {
            let an = a.norm_name();
            !an.is_empty() && (an == dn || an.contains(&dn) || dn.contains(&an))
        })
        .collect();
    if by_name.len() == 1 {
        return Some(by_name[0].clone());
    }
    if by_name.len() > 1 {
        // 同名双卡：用显存总量区分（运行时上报的 VRAM 与 DXGI 专用显存比对，误差 10%）
        if let Some(v) = dev.vram_mb {
            let mut cands: Vec<&AdapterId> = by_name
                .iter()
                .cloned()
                .filter(|a| {
                    let d = a.dedicated_mb.max(1) as f64;
                    ((d - v as f64) / d).abs() < 0.10
                })
                .collect();
            cands.dedup_by(|a, b| a.luid == b.luid && a.name == b.name);
            if cands.len() == 1 {
                return Some(cands[0].clone());
            }
        }
        return None; // 同名且无法用显存区分 → 不猜
    }
    None
}

/// 自动候选排序：过滤资源明显不足的候选；同条件成功记录优先；
/// 否则按「专用显存足够 > 专用显存 > 共享内存」排序，同档优先 CUDA。
/// `need_vram_mb`：估算需要放在 GPU 上的量（权重，不含 KV/计算缓冲）。
/// `last_success`：上次成功配置（backend, adapter）。
pub fn rank_candidates(
    devices: &[BackendDevice],
    adapters: &[AdapterId],
    need_vram_mb: u64,
    last_success: Option<(&str, &AdapterId)>,
) -> Vec<(BackendDevice, Option<AdapterId>, bool)> {
    let mut cands: Vec<(BackendDevice, Option<AdapterId>, bool)> = devices
        .iter()
        .filter(|d| d.is_gpu())
        .map(|d| {
            let a = match_adapter(d, adapters);
            let enough = match (d.vram_free_mb.or(d.vram_mb), &a) {
                (Some(free), _) => free >= need_vram_mb,
                (None, Some(a)) => a.dedicated_mb.max(a.shared_mb) >= need_vram_mb,
                (None, None) => true, // 未知 → 不过滤
            };
            (d.clone(), a, enough)
        })
        .collect();

    if let Some((lb, la)) = last_success {
        // 同条件成功记录：完全匹配则置顶
        cands.sort_by_key(|(d, a, enough)| {
            let reuse = d.backend == lb && a.as_ref().map(|x| x.luid == la.luid && x.name == la.name).unwrap_or(false);
            (!reuse, !*enough, 0)
        });
        if let Some((_, a, _)) = cands.first() {
            let reuse = a.as_ref().map(|x| x.luid == la.luid && x.name == la.name).unwrap_or(false);
            if reuse {
                return cands;
            }
        }
    }

    cands.sort_by_key(|(d, a, enough)| {
        let dedicated = a.as_ref().map(|x| x.kind() == "dedicated").unwrap_or(false);
        let cuda_first = d.backend == "CUDA";
        (!*enough, !dedicated, !cuda_first, d.index)
    });
    cands
}

/// 旧版只有整数索引（Vulkan 语义，GGML_VK_VISIBLE_DEVICES）。
/// 仅在能唯一确定物理显卡时迁移；否则返回 pending 选择并说明原因。
pub fn migrate_legacy_index(
    legacy: i64,
    devices: &[BackendDevice],
    adapters: &[AdapterId],
) -> DeviceChoice {
    if legacy < 0 {
        return DeviceChoice::auto();
    }
    let legacy = legacy as usize;
    if devices.is_empty() {
        return DeviceChoice {
            pinned: false,
            pending_reason: Some(
                "旧版设置只保存了设备索引，但当前运行时没有枚举到任何 GPU 设备（可能缺驱动或后端 DLL），无法迁移。请先修复驱动/运行时后重新选择。"
                    .into(),
            ),
            ..Default::default()
        };
    }
    // 物理适配器数（按 LUID/名称去重）
    let mut uniq: Vec<&AdapterId> = Vec::new();
    for a in adapters {
        let dup = uniq.iter().any(|x| {
            (!x.luid.is_empty() && x.luid == a.luid) || x.norm_name() == a.norm_name()
        });
        if !dup {
            uniq.push(a);
        }
    }
    if uniq.len() != 1 {
        return DeviceChoice {
            pinned: false,
            pending_reason: Some(format!(
                "旧版设置只记录了 Vulkan 设备索引 {}，本机有 {} 张物理显卡，无法确定对应哪一张。已恢复为「自动」，请重新选择。",
                legacy,
                uniq.len()
            )),
            ..Default::default()
        };
    }
    let dev = devices.iter().find(|d| d.backend == "Vulkan" && d.index == legacy);
    match dev {
        Some(d) => {
            let a = match_adapter(d, adapters).unwrap_or_else(|| uniq[0].clone());
            DeviceChoice::pinned_to(a, Some("Vulkan".into()))
        }
        None => DeviceChoice {
            pinned: false,
            pending_reason: Some(format!(
                "旧版设置中的 Vulkan 设备索引 {} 在当前枚举中不存在（本机仅一张显卡，可能驱动更新导致重排）。已恢复为「自动」，请重新选择。",
                legacy
            )),
            ..Default::default()
        },
    }
}

/// 解析用户选择并给出本次运行应使用的后端设备。
pub fn resolve_choice(
    choice: &DeviceChoice,
    devices: &[BackendDevice],
    adapters: &[AdapterId],
    need_vram_mb: u64,
    last_success: Option<(&str, &AdapterId)>,
) -> DeviceResolution {
    if choice.pinned {
        if let Some(want) = &choice.adapter {
            // 先按「后端偏好 + 适配器」精确匹配，再允许同一物理卡换后端
            let candidates: Vec<&BackendDevice> = devices
                .iter()
                .filter(|d| {
                    d.is_gpu()
                        && match_adapter(d, adapters)
                            .as_ref()
                            .map(|a| same_adapter(a, want))
                            .unwrap_or(false)
                })
                .collect();
            let preferred = candidates.iter().find(|d| {
                choice.backend.as_deref().map(|b| d.backend == b).unwrap_or(true)
            });
            let picked = preferred.or_else(|| candidates.first());
            match picked {
                Some(d) => {
                    let note = if choice.backend.as_deref().map(|b| b != d.backend).unwrap_or(false) {
                        Some(format!(
                            "所选 {} 后端在此显卡上不可用，已改用同一张显卡的 {} 后端。",
                            choice.backend.clone().unwrap_or_default(), d.backend
                        ))
                    } else {
                        None
                    };
                    return DeviceResolution {
                        device: Some((*d).clone()),
                        adapter: match_adapter(d, adapters),
                        mode: "pinned".into(),
                        requested: format!(
                            "手动：{} · {}{}",
                            want.name,
                            choice.backend.clone().unwrap_or_default(),
                            if choice.backend.is_none() { "（自动后端）" } else { "" }
                        ),
                        note,
                        alternatives: Vec::new(),
                    };
                }
                None => {
                    return DeviceResolution {
                        device: rank_candidates(devices, adapters, need_vram_mb, None)
                            .first()
                            .map(|(d, _, _)| d.clone()),
                        adapter: None,
                        mode: "unresolved".into(),
                        requested: format!("手动：{}（当前不可见）", want.name),
                        note: Some(format!(
                            "所选显卡「{}」在当前运行时不可见（驱动更新、设备移除或后端未加载）。已临时使用可用的替代设备；修复后请重新选择以恢复锁定。",
                            want.name
                        )),
                        alternatives: devices.iter().filter(|d| d.is_gpu()).cloned().collect(),
                    };
                }
            }
        }
        // 仅锁后端（无适配器）：取该后端第一个设备
        let backend = choice.backend.clone().unwrap_or_default();
        if let Some(d) = devices.iter().find(|d| d.backend == backend) {
            return DeviceResolution {
                device: Some(d.clone()),
                adapter: match_adapter(d, adapters),
                mode: "pinned".into(),
                requested: format!("手动：{backend} 后端"),
                note: None,
                alternatives: Vec::new(),
            };
        }
        return DeviceResolution {
            device: None,
            adapter: None,
            mode: "unresolved".into(),
            requested: format!("手动：{backend} 后端（不可用）"),
            note: Some(format!("所选 {backend} 后端当前不可用，已恢复自动选择。")),
            alternatives: devices.iter().filter(|d| d.is_gpu()).cloned().collect(),
        };
    }

    // 自动
    let ranked = rank_candidates(devices, adapters, need_vram_mb, last_success);
    if ranked.is_empty() {
        return DeviceResolution {
            device: None,
            adapter: None,
            mode: "auto".into(),
            requested: "自动：未枚举到 GPU 设备".into(),
            note: Some(
                "当前运行时未枚举到任何 GPU 设备（可能缺少显卡驱动或后端 DLL）。将在 CPU 上运行；装有对应驱动后可重新启动以获得 GPU 加速。"
                    .into(),
            ),
            alternatives: Vec::new(),
        };
    }
    let (d, a, enough) = ranked[0].clone();
    let note = if !enough {
        Some(format!(
            "自动选择：可用显存可能不足以容纳全部 GPU 层（约需 {need_vram_mb} MiB）。加载阶段若显存不足会自动降低层数重试，或手动降低层数/上下文。"
        ))
    } else if a.as_ref().map(|x| x.kind() == "integrated").unwrap_or(false)
        && need_vram_mb > a.as_ref().map(|x| x.dedicated_mb).unwrap_or(0)
    {
        Some(format!(
            "自动选择：独显可用显存不足（约需 {need_vram_mb} MiB），已使用核显共享内存；实际可用量受系统内存与其他程序影响。"
        ))
    } else {
        None
    };
    DeviceResolution {
        device: Some(d.clone()),
        adapter: a,
        mode: "auto".into(),
        requested: format!("自动：{}（{}）", d.name, d.arg()),
        note,
        alternatives: ranked.iter().skip(1).map(|(x, _, _)| x.clone()).collect(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn vulkan_2gpu_sample() -> &'static str {
        "Available devices:\n  Vulkan0: NVIDIA GeForce RTX 5070 Laptop GPU (7891 MiB, 7123 MiB free)\n  Vulkan1: AMD Radeon(TM) 610M (32221 MiB, 30610 MiB free)\n"
    }
    fn none_sample() -> &'static str { "Available devices:\n  (none)\n" }

    fn adapters_2gpu() -> Vec<AdapterId> {
        vec![
            AdapterId { name: "NVIDIA GeForce RTX 5070 Laptop GPU".into(), dedicated_mb: 7891, shared_mb: 0, luid: "0:1a2b".into(), vendor_id: 0x10DE, device_id: 1 },
            AdapterId { name: "AMD Radeon(TM) 610M".into(), dedicated_mb: 512, shared_mb: 32221, luid: "0:2c3d".into(), vendor_id: 0x1002, device_id: 2 },
        ]
    }

    #[test]
    fn parse_real_vulkan_list_devices() {
        let devs = parse_list_devices(vulkan_2gpu_sample());
        assert_eq!(devs.len(), 2);
        assert_eq!(devs[0].backend, "Vulkan");
        assert_eq!(devs[0].index, 0);
        assert_eq!(devs[0].name, "NVIDIA GeForce RTX 5070 Laptop GPU");
        assert_eq!(devs[0].vram_mb, Some(7891));
        assert_eq!(devs[0].vram_free_mb, Some(7123));
        assert_eq!(devs[1].index, 1);
    }

    /// 真实 rpc-server 启动日志（b12318，CUDA + Vulkan 双后端）
    #[test]
    fn parse_rpc_server_devices_block() {
        let text = "ggml_cuda_init: found 1 CUDA devices (Total VRAM: 8123 MiB):
  Device 0: NVIDIA GeForce RTX 5070 Laptop GPU, compute capability 12.0, VMM: yes, VRAM: 8123 MiB
ggml_vulkan: Found 2 Vulkan devices:
  Devices:
  CUDA0: NVIDIA GeForce RTX 5070 Laptop GPU (8123 MiB, 7013 MiB free)
  Vulkan0: NVIDIA GeForce RTX 5070 Laptop GPU (7891 MiB, 7013 MiB free)
  Vulkan1: AMD Radeon(TM) 610M (32221 MiB, 30610 MiB free)
  transport      : TCP
";
        let devs = parse_list_devices(text);
        assert_eq!(devs.len(), 3);
        assert_eq!(devs[0].backend, "CUDA");
        assert_eq!(devs[0].name, "NVIDIA GeForce RTX 5070 Laptop GPU");
        assert_eq!(devs[2].name, "AMD Radeon(TM) 610M");
        assert_eq!(devs[2].vram_free_mb, Some(30610));
    }

    #[test]
    fn parse_none_sample() {
        assert!(parse_list_devices(none_sample()).is_empty());
    }

    #[test]
    fn parse_cuda_log_lines() {
        let lines = vec![
            "load_backend: loaded CUDA backend from E:\\rt\\ggml-cuda.dll".to_string(),
            "ggml_cuda: found 1 CUDA devices (Total VRAM: 7891 MiB):".to_string(),
            "ggml_cuda:   Device 0: NVIDIA GeForce RTX 5070 Laptop GPU, compute capability 12.0, VMM: 1, VRAM: 7891 MiB".to_string(),
        ];
        let devs = parse_cuda_log_devices(&lines);
        assert_eq!(devs.len(), 1);
        assert_eq!(devs[0].backend, "CUDA");
        assert_eq!(devs[0].name, "NVIDIA GeForce RTX 5070 Laptop GPU");
        assert_eq!(devs[0].vram_mb, Some(7891));
    }

    #[test]
    fn parse_agent_vulkan_log() {
        let lines = vec![
            "[rpc] ggml_vulkan: 0 = NVIDIA GeForce RTX 5070 Laptop GPU (NVIDIA Corporation) | ...".to_string(),
            "[rpc] ggml_vulkan: 1 = AMD Radeon(TM) 610M (AMD) | ...".to_string(),
        ];
        let devs = parse_vulkan_log_devices(&lines);
        assert_eq!(devs.len(), 2);
        assert_eq!(devs[0].name, "NVIDIA GeForce RTX 5070 Laptop GPU");
        assert_eq!(devs[1].index, 1);
    }

    #[test]
    fn pinned_survives_reorder() {
        // 用户锁的是 RTX（Vulkan1），重启后枚举变成 CUDA0=AMD, CUDA1=RTX
        let want = adapters_2gpu()[0].clone();
        let choice = DeviceChoice::pinned_to(want.clone(), Some("Vulkan".into()));
        let devs = vec![
            BackendDevice { backend: "CUDA".into(), index: 0, name: "AMD Radeon(TM) 610M".into(), vram_mb: Some(512), vram_free_mb: None },
            BackendDevice { backend: "CUDA".into(), index: 1, name: "NVIDIA GeForce RTX 5070 Laptop GPU".into(), vram_mb: Some(7891), vram_free_mb: None },
        ];
        let r = resolve_choice(&choice, &devs, &adapters_2gpu(), 5000, None);
        assert_eq!(r.mode, "pinned");
        assert_eq!(r.device.unwrap().index, 1, "不能按旧索引串到 AMD 卡");
    }

    #[test]
    fn duplicate_names_disambiguated_by_vram() {
        let a1 = AdapterId { name: "NVIDIA GeForce RTX 4090".into(), dedicated_mb: 24564, shared_mb: 0, luid: "0:aa".into(), ..Default::default() };
        let a2 = AdapterId { name: "NVIDIA GeForce RTX 4090".into(), dedicated_mb: 12282, shared_mb: 0, luid: "0:bb".into(), ..Default::default() };
        let devs = vec![
            BackendDevice { backend: "CUDA".into(), index: 0, name: "NVIDIA GeForce RTX 4090".into(), vram_mb: Some(12282), vram_free_mb: None },
            BackendDevice { backend: "CUDA".into(), index: 1, name: "NVIDIA GeForce RTX 4090".into(), vram_mb: Some(24564), vram_free_mb: None },
        ];
        let choice = DeviceChoice::pinned_to(a1.clone(), Some("CUDA".into()));
        let r = resolve_choice(&choice, &devs, &[a1, a2], 1000, None);
        assert_eq!(r.device.unwrap().index, 1, "24G 卡对应 vram=24564 的设备");
    }

    #[test]
    fn legacy_index_single_gpu_migrates() {
        let adapters = vec![adapter_nv()];
        let devs = vec![BackendDevice { backend: "Vulkan".into(), index: 0, name: "NVIDIA GeForce RTX 5070 Laptop GPU".into(), vram_mb: Some(7891), vram_free_mb: None }];
        let c = migrate_legacy_index(0, &devs, &adapters);
        assert!(c.pinned);
        assert_eq!(c.backend.as_deref(), Some("Vulkan"));
        assert!(c.pending_reason.is_none());
    }

    #[test]
    fn legacy_index_multi_gpu_pending() {
        let c = migrate_legacy_index(0, &parse_list_devices(vulkan_2gpu_sample()), &adapters_2gpu());
        assert!(!c.pinned);
        assert!(c.pending_reason.as_deref().unwrap_or("").contains("无法确定"));
    }

    #[test]
    fn auto_prefers_dedicated_when_enough() {
        let devs = parse_list_devices(vulkan_2gpu_sample());
        let r = resolve_choice(&DeviceChoice::auto(), &devs, &adapters_2gpu(), 5000, None);
        assert_eq!(r.device.unwrap().name, "NVIDIA GeForce RTX 5070 Laptop GPU");
    }

    #[test]
    fn auto_uses_igpu_when_dgpu_insufficient() {
        let devs = parse_list_devices(vulkan_2gpu_sample());
        // 需要 9000MiB：独显 7123 不够，核显共享 30610 够
        let r = resolve_choice(&DeviceChoice::auto(), &devs, &adapters_2gpu(), 9000, None);
        assert!(r.device.unwrap().name.contains("AMD"), "应退回共享内存更大的核显");
        assert!(r.note.is_some(), "不足应给出说明");
    }

    #[test]
    fn auto_reuses_last_success() {
        let devs = parse_list_devices(vulkan_2gpu_sample());
        let igpu = adapters_2gpu()[1].clone();
        let r = resolve_choice(&DeviceChoice::auto(), &devs, &adapters_2gpu(), 100, Some(("Vulkan", &igpu)));
        assert!(r.device.unwrap().name.contains("AMD"), "同条件成功记录优先复用");
    }

    fn adapter_nv() -> AdapterId {
        adapters_2gpu()[0].clone()
    }
}
