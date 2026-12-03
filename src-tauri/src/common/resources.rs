//! 资源快照与装载估算（用于自动候选筛选与 OOM 归因）。
//!
//! 注意（规格）：核显共享内存预算与系统内存存在重叠，不能重复计入；
//! 同一物理卡的 CUDA/Vulkan 视图只计算一次；估算只用于筛选，最终以真实分配为准。

use serde::Serialize;
use std::time::{SystemTime, UNIX_EPOCH};

use crate::common::device::AdapterId;
use crate::common::gguf::GgufMeta;

#[derive(Debug, Clone, Serialize)]
pub struct ResourceSnapshot {
    /// 系统可用物理内存（MiB）
    pub mem_available_mb: u64,
    pub mem_total_mb: u64,
    /// 系统提交余量（MiB）。当前构建未采集时为 None，界面显示「该版本未上报」
    pub commit_headroom_mb: Option<u64>,
    /// 物理适配器（按 LUID/名称去重；CUDA/Vulkan 视图只记一次）
    pub adapters: Vec<AdapterId>,
    /// 采样时间（unix 秒）
    pub sampled_at: i64,
}

pub fn snapshot() -> ResourceSnapshot {
    let mut sys = sysinfo::System::new();
    sys.refresh_memory();
    let adapters = unique_adapters(crate::common::sysinfo::dxgi_gpus());
    ResourceSnapshot {
        mem_available_mb: sys.available_memory() / 1048576,
        mem_total_mb: sys.total_memory() / 1048576,
        commit_headroom_mb: None,
        adapters,
        sampled_at: SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0),
    }
}

/// 适配器去重：LUID 优先，其次名称+显存。CUDA/Vulkan 是同一物理卡的两个视图。
pub fn unique_adapters(gpus: Vec<crate::common::sysinfo::GpuInfo>) -> Vec<AdapterId> {
    let mut out: Vec<AdapterId> = Vec::new();
    for g in gpus {
        let a = AdapterId {
            name: g.name.clone().unwrap_or_default(),
            dedicated_mb: g.vram_dedicated_mb.unwrap_or(0),
            shared_mb: g.vram_shared_mb.unwrap_or(0),
            luid: g.luid.clone().unwrap_or_default(),
            vendor_id: g.vendor_id.unwrap_or(0),
            device_id: g.device_id.unwrap_or(0),
        };
        if a.name.is_empty() {
            continue;
        }
        let dup = out.iter().any(|x| {
            (!a.luid.is_empty() && x.luid == a.luid) || x.norm_name() == a.norm_name()
        });
        if !dup {
            out.push(a);
        }
    }
    out
}

#[derive(Debug, Clone, Serialize)]
pub struct LoadEstimate {
    pub weights_mb: u64,
    pub kv_mb: u64,
    pub compute_mb: u64,
    /// 需要放在 GPU 上的估算总量（权重+KV+计算缓冲）
    pub total_gpu_mb: u64,
    pub ctx: u32,
    pub layers: Option<u32>,
    /// 是否为粗略估算（缺元数据时）
    pub approximate: bool,
}

/// 估算：权重=文件大小；KV 用 GGUF 元数据（层数/嵌入/头数），缺失时按经验近似；
/// 计算缓冲经验值（与上下文相关）。数值用于筛选与提示，不承诺精确。
pub fn estimate(meta: Option<&GgufMeta>, file_bytes: u64, ctx: u32) -> LoadEstimate {
    let weights_mb = file_bytes / 1048576;
    let layers = meta.and_then(|m| m.layers);
    let approximate = meta.and_then(|m| m.layers.and_then(|_| m.embd)).is_none();

    let kv_mb = match (
        layers,
        meta.and_then(|m| m.embd),
        meta.and_then(|m| m.head_count),
        meta.and_then(|m| m.head_count_kv),
    ) {
        (Some(l), Some(e), Some(hc), Some(hkv)) if hc > 0 && e > 0 => {
            let head_dim = e as f64 / hc as f64;
            let kv_dim = head_dim * hkv as f64;
            // 每层每 token：K+V 各 kv_dim 个元素，f16=2字节 → 4*kv_dim bytes
            let bytes = l as f64 * ctx as f64 * 4.0 * kv_dim;
            (bytes / 1048576.0) as u64
        }
        (Some(l), _, _, _) => {
            // 缺嵌入信息：按每层每 4096 上下文约 4 MiB 近似
            (l as f64 * (ctx as f64 / 4096.0) * 4.0) as u64
        }
        _ => (ctx as f64 / 4096.0 * 512.0) as u64,
    };
    // 计算缓冲：基础 512 MiB + 每 4096 上下文 256 MiB
    let compute_mb = 512 + (ctx as f64 / 4096.0 * 256.0) as u64;

    LoadEstimate {
        weights_mb,
        kv_mb,
        compute_mb,
        total_gpu_mb: weights_mb + kv_mb + compute_mb,
        ctx,
        layers,
        approximate,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::common::sysinfo::GpuInfo;

    fn gpu(name: &str, dedicated: u64, shared: u64, luid: &str) -> GpuInfo {
        GpuInfo {
            name: Some(name.into()),
            kind: Some(if dedicated >= 1024 { "dedicated" } else { "integrated" }.into()),
            vram_dedicated_mb: Some(dedicated),
            vram_shared_mb: Some(shared),
            vram_total_mb: Some(dedicated),
            vram_free_mb: None,
            luid: Some(luid.into()),
            vendor_id: None,
            device_id: None,
        }
    }

    #[test]
    fn dedupes_same_physical_adapter() {
        let gpus = vec![
            gpu("NVIDIA GeForce RTX 5070 Laptop GPU", 7891, 0, "0:1"),
            gpu("NVIDIA GeForce RTX 5070 Laptop GPU", 7891, 0, "0:1"),
            gpu("AMD Radeon(TM) 610M", 512, 32221, "0:2"),
        ];
        let a = unique_adapters(gpus);
        assert_eq!(a.len(), 2);
    }

    #[test]
    fn estimate_uses_metadata() {
        let meta = GgufMeta {
            arch: Some("gemma4".into()),
            layers: Some(42),
            ctx_train: Some(131072),
            embd: Some(2560),
            head_count: Some(8),
            head_count_kv: Some(2),
            n_tensors: 0,
        };
        let e = estimate(Some(&meta), 5 * 1024 * 1024 * 1024, 4096);
        assert_eq!(e.weights_mb, 5120);
        assert!(!e.approximate);
        assert!(e.kv_mb > 0 && e.kv_mb < 4096, "KV 估算应合理: {}", e.kv_mb);
        assert!(e.total_gpu_mb > e.weights_mb);
    }

    #[test]
    fn estimate_falls_back_without_meta() {
        let e = estimate(None, 2 * 1024 * 1024 * 1024, 4096);
        assert!(e.approximate);
        assert_eq!(e.weights_mb, 2048);
    }

    #[test]
    fn snapshot_sane() {
        let s = snapshot();
        assert!(s.mem_total_mb > 0);
        assert!(s.sampled_at > 0);
        println!("snapshot: {:?}", s);
    }
}
