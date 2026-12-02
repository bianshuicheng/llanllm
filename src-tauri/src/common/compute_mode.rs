//! 计算模式：自动 / CPU / Vulkan（GPU）。
//!
//! - 主控 llama-server：`auto` = 用已选 Vulkan 设备（GGML_VK_VISIBLE_DEVICES）；
//!   `cpu` = `--device none` + `-ngl 0`；`gpu` = 显式 GPU
//! - 被控 rpc-server：`cpu` = 只加载 CPU 后端；`gpu` = 启用 Vulkan
//! - 硬件能力秒级评分（被控启动时采集，用于 auto 推荐）：
//!   专用显存 / 共享内存 / CPU 核数 / Vulkan ICD 可用性，全部本地查询，<100ms

use serde::Serialize;
use std::sync::atomic::{AtomicU8, Ordering};

/// 计算模式（持久化时用 i64：0=auto 1=cpu 2=gpu）
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum ComputeMode {
    Auto,
    Cpu,
    Gpu,
}

impl ComputeMode {
    pub fn from_i64(v: i64) -> Self {
        match v {
            1 => ComputeMode::Cpu,
            2 => ComputeMode::Gpu,
            _ => ComputeMode::Auto,
        }
    }
    pub fn as_i64(self) -> i64 {
        match self {
            ComputeMode::Auto => 0,
            ComputeMode::Cpu => 1,
            ComputeMode::Gpu => 2,
        }
    }
    pub fn label(self) -> &'static str {
        match self {
            ComputeMode::Auto => "自动（按硬件能力推荐）",
            ComputeMode::Cpu => "CPU 计算",
            ComputeMode::Gpu => "GPU 计算（Vulkan）",
        }
    }
}

/// 进程内共享的当前模式（主线程写、各后台任务读）
pub struct ComputeModeState(AtomicU8);

impl Default for ComputeModeState {
    fn default() -> Self {
        ComputeModeState(AtomicU8::new(0))
    }
}

impl ComputeModeState {
    pub fn set(&self, m: ComputeMode) {
        self.0.store(m.as_i64() as u8, Ordering::Relaxed);
    }
    pub fn get(&self) -> ComputeMode {
        ComputeMode::from_i64(self.0.load(Ordering::Relaxed) as i64)
    }
}

/// 硬件能力评分（秒级采集：无任何模型加载，纯系统查询）。
/// 分数仅用于 auto 模式推荐，不承诺实际 tok/s。
#[derive(Debug, Clone, Serialize)]
pub struct CapabilityScore {
    /// 专用显存最大者（MB）——独显通常 >> 核显
    pub vram_dedicated_mb: u64,
    /// 共享系统内存（MB）——核显的工作区
    pub vram_shared_mb: u64,
    pub cpu_cores: usize,
    pub vulkan_icds: usize,
    /// 推荐模式（auto 用）
    pub recommend: ComputeMode,
    pub reason: String,
}

pub fn capability_score() -> CapabilityScore {
    let gpus = crate::common::sysinfo::dxgi_gpus();
    let dedicated = gpus
        .iter()
        .filter_map(|g| g.vram_dedicated_mb)
        .max()
        .unwrap_or(0);
    let shared = gpus
        .iter()
        .filter_map(|g| g.vram_shared_mb)
        .max()
        .unwrap_or(0);
    let cpu_cores = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4);
    let ve = crate::common::sysinfo::vulkan_env();
    let icds = ve.icds.len();

    // 推荐：有真实专用显存（>=1GB）且有 Vulkan ICD → GPU；否则 CPU
    let (recommend, reason) = if dedicated >= 1024 && icds > 0 {
        (
            ComputeMode::Gpu,
            format!("检测到 {dedicated} MB 专用显存 + {icds} 个 Vulkan 驱动，推荐 GPU 计算"),
        )
    } else {
        (
            ComputeMode::Cpu,
            if icds == 0 {
                "未注册 Vulkan 驱动（ICD），无法使用 GPU，推荐 CPU 计算".to_string()
            } else {
                format!("无专用显存（共享内存 {shared} MB），核显共享带宽有限，推荐先试 CPU；装独显或降低层数后可切 GPU")
            },
        )
    };

    CapabilityScore {
        vram_dedicated_mb: dedicated,
        vram_shared_mb: shared,
        cpu_cores,
        vulkan_icds: icds,
        recommend,
        reason,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mode_roundtrip() {
        for m in [ComputeMode::Auto, ComputeMode::Cpu, ComputeMode::Gpu] {
            assert_eq!(ComputeMode::from_i64(m.as_i64()), m);
            assert!(!m.label().is_empty());
        }
    }

    #[test]
    fn score_is_fast_and_sane() {
        let s = capability_score();
        assert!(s.cpu_cores > 0);
        println!("capability: {:?}", s);
    }
}
