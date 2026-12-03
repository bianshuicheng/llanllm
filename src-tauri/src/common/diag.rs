//! 加载失败归因：按失败阶段分类日志证据，输出中文原因与可操作建议。
//!
//! 规格要求区分：后端初始化、权重装载、KV 缓存、计算缓冲（预热）、核显共享预算、
//! 系统内存、节点失联、模型损坏；不把单个节点失联直接判成 OOM。
//! 回归测试使用真实 llama.cpp 日志样本（见 tests）。

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct FailureDiag {
    /// backend_init | weight_load | kv_cache | compute_buffer | warmup | node_lost | model_invalid | unknown
    pub stage: String,
    /// device（本地显存）| shared（核显共享预算）| system（整机内存/提交）| node_device（远端节点资源）| unknown
    pub kind: String,
    pub summary: String,
    pub suggestions: Vec<String>,
    /// 证据行（截断、最多 4 条）
    pub evidence: Vec<String>,
    /// 涉及端点（远端节点资源失败时）
    pub endpoint: Option<String>,
}

fn has_any(lines: &[String], pats: &[&str]) -> bool {
    let low: Vec<String> = lines.iter().map(|l| l.to_lowercase()).collect();
    pats.iter().any(|p| low.iter().any(|l| l.contains(*p)))
}

fn find_line<'a>(lines: &'a [String], pats: &[&str]) -> Option<&'a String> {
    lines
        .iter()
        .find(|l| {
            let low = l.to_lowercase();
            pats.iter().any(|p| low.contains(*p))
        })
}

fn evidence(lines: &[String], pats: &[&str]) -> Vec<String> {
    lines
        .iter()
        .filter(|l| {
            let low = l.to_lowercase();
            pats.iter().any(|p| low.contains(*p))
        })
        .rev()
        .take(4)
        .map(|l| {
            let s = l.trim();
            if s.chars().count() > 300 {
                s.chars().take(300).collect::<String>() + "…"
            } else {
                s.to_string()
            }
        })
        .collect()
}

/// 提取日志中的 RPC 端点（如 10.16.20.112:50052）
fn extract_endpoint(lines: &[String]) -> Option<String> {
    for l in lines {
        for key in ["endpoint: ", "endpoint="] {
            if let Some(p) = l.to_lowercase().find(key) {
                let rest = &l[p + key.len()..];
                let tok: String = rest
                    .chars()
                    .take_while(|c| c.is_ascii_digit() || *c == '.' || *c == ':' || *c == '[' || *c == ']')
                    .collect();
                if tok.contains(':') && tok.len() > 3 {
                    return Some(tok);
                }
            }
        }
    }
    None
}

/// `chosen_is_integrated`：本次选择的设备是否为核显（共享内存预算）
pub fn classify(lines: &[String], chosen_is_integrated: bool) -> Option<FailureDiag> {
    if lines.is_empty() {
        return None;
    }
    let endpoint = extract_endpoint(lines);
    // 只有 RPC 分配失败才算节点资源不足；-lv 4 成功日志里也有 RPC0[...] buffer size。
    let node_alloc = lines.iter().any(|l| {
        let low = l.to_lowercase();
        (low.contains("ggml_backend_rpc_buffer_type_alloc_buffer") && low.contains("fail"))
            || low.contains("failed to allocate rpc")
    });
    let oom = has_any(
        lines,
        &[
            "erroroutofdevicememory",
            "failed to allocate",
            "allocation failed",
            "out of memory",
            "cudamalloc failed",
            "allocateMemory".to_lowercase().as_str(),
            "errordevicememoryallocationfailed",
        ],
    );
    let model_invalid = has_any(
        lines,
        &[
            "invalid magic",
            "not a gguf",
            "unsupported gguf version",
            "failed to load model from file",
            "unknown model architecture",
        ],
    );
    let node_lost = has_any(
        lines,
        &[
            "connection reset",
            "connection closed",
            "broken pipe",
            "rpc_server: failed to connect",
            "failed to connect to",
            "timed out",
        ],
    );
    let backend_init = has_any(
        lines,
        &[
            "failed to initialize cuda",
            "failed to initialize vulkan",
            "failed to load",
            "backend is not supported",
            "no usable gpu",
            "failed to find device",
            "ggml_backend_load",
        ],
    ) && has_any(lines, &["backend", "ggml-cuda", "ggml-vulkan", "cuda", "vulkan"]);
    // 注意：成功日志里也有 "KV buffer size = ..." / "compute buffer size = ..."，
    // 不能只看这些词；必须是失败短语，或出现 OOM 时才算该阶段失败。
    let kv = has_any(
        lines,
        &[
            "failed to allocate kv",
            "failed to initialize kv",
            "kv cache buffer allocation",
            "error allocating kv",
        ],
    ) || (has_any(lines, &["kv cache", "kv_cache", "kv buffer"]) && oom);
    let compute = has_any(
        lines,
        &[
            "graph_reserve: failed",
            "failed to allocate compute",
            "ggml_gallocr_reserve_n_impl",
            "failed to allocate rpc",
        ],
    ) || (has_any(lines, &["compute buffer", "compute_buffer"]) && oom);
    let warmup = has_any(lines, &["warmup", "warm up"]);

    let kind = if node_alloc {
        "node_device".to_string()
    } else if chosen_is_integrated {
        "shared".to_string()
    } else if has_any(lines, &["commit", "paging file", "pagefile", "virtual memory"]) {
        "system".to_string()
    } else if oom {
        "device".to_string()
    } else {
        "unknown".to_string()
    };

    if model_invalid {
        return Some(FailureDiag {
            stage: "model_invalid".into(),
            kind: "unknown".into(),
            summary: "模型文件损坏或格式不受支持（GGUF 头校验失败）。".into(),
            suggestions: vec![
                "确认文件完整（大小与下载/导入时一致）".into(),
                "重新下载或重新定位模型文件".into(),
                "确认该量化格式被当前 llama.cpp 版本支持".into(),
            ],
            evidence: evidence(lines, &["invalid magic", "not a gguf", "unsupported gguf", "failed to load model"]),
            endpoint,
        });
    }
    if node_lost && !oom {
        return Some(FailureDiag {
            stage: "node_lost".into(),
            kind: "unknown".into(),
            summary: "远端节点连接中断/超时（主控只观察到 RPC 断开，节点是否内存不足尚未确认）。".into(),
            suggestions: vec![
                "在「节点管理」确认该节点在线并拉取节点日志".into(),
                "检查节点是否休眠/重启/网络断开".into(),
                "重连后重新启动服务".into(),
            ],
            evidence: evidence(lines, &["connection", "timed out", "broken pipe", "rpc"]),
            endpoint,
        });
    }
    if backend_init && !oom {
        return Some(FailureDiag {
            stage: "backend_init".into(),
            kind: "unknown".into(),
            summary: "GPU 后端初始化失败（驱动缺失/版本过旧或后端 DLL 未加载）。".into(),
            suggestions: vec![
                "安装/更新显卡厂商官方完整驱动（含 Vulkan 或 CUDA 组件）".into(),
                "在节点详情「拉取完整诊断」查看已注册的 ICD".into(),
                "可先切换到 CPU 计算模式验证模型可运行".into(),
            ],
            evidence: evidence(lines, &["failed to initialize", "failed to load", "backend", "cuda", "vulkan"]),
            endpoint,
        });
    }
    if kv {
        return Some(FailureDiag {
            stage: "kv_cache".into(),
            kind: kind.clone(),
            summary: format!("创建 KV 缓存失败（上下文 {}）。", "过大"),
            suggestions: vec![
                "降低上下文大小（如 4096 → 2048）".into(),
                "减少 GPU 层数，把部分层留在 CPU".into(),
                "关闭占用显存/内存的其他程序".into(),
            ],
            evidence: evidence(lines, &["kv", "cache", "failed to allocate"]),
            endpoint,
        });
    }
    if compute || (oom && warmup) {
        let mut summary = String::from("计算缓冲分配失败（预热/图分配阶段）。");
        if let Some(ep) = &endpoint {
            summary = format!(
                "节点 {ep} 计算缓冲分配失败（{}），加载阶段显存/共享内存不足。",
                if node_alloc { "远端节点资源不足" } else { "本机或节点资源不足" }
            );
        }
        return Some(FailureDiag {
            stage: if warmup { "warmup".into() } else { "compute_buffer".into() },
            kind,
            summary,
            suggestions: vec![
                "降低 GPU 层数（如减半）后重试".into(),
                "降低上下文大小".into(),
                "在「节点管理」停用显存/共享内存较小的节点".into(),
                "核显节点请确认已安装显卡驱动；共享内存预算不足时关闭占用内存的程序".into(),
            ],
            evidence: evidence(lines, &["graph_reserve", "compute buffer", "failed to allocate", "outofdevicememory", "endpoint"]),
            endpoint,
        });
    }
    if oom {
        return Some(FailureDiag {
            stage: "weight_load".into(),
            kind,
            summary: "装载模型权重时显存/内存分配失败。".into(),
            suggestions: vec![
                "降低 GPU 层数（如 99 → 25）".into(),
                "改用更小的量化版本".into(),
                "停用核显/小显存节点，或释放显存后重试".into(),
            ],
            evidence: evidence(lines, &["failed to allocate", "outofdevicememory", "load_tensors", "tensor"]),
            endpoint,
        });
    }
    // 兜底：有错误但无法分类
    if has_any(lines, &["error", "failed", "abort", "exit code"]) {
        return Some(FailureDiag {
            stage: "unknown".into(),
            kind: "unknown".into(),
            summary: "运行失败，原因待确认（日志未包含可归因的分配/连接错误）。".into(),
            suggestions: vec![
                "查看下方原始日志与「拉取完整诊断」".into(),
                "尝试降低 GPU 层数或切换 CPU 模式排除硬件因素".into(),
            ],
            evidence: evidence(lines, &["error", "failed", "abort"]),
            endpoint,
        });
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(v: &[&str]) -> Vec<String> {
        v.iter().map(|x| x.to_string()).collect()
    }

    /// 真实用户日志回放（v0.1.12 装驱动后 OOM，节选）
    #[test]
    fn real_oom_log_classified_as_compute_buffer_node_device() {
        let lines = s(&[
            "[llama] 0.41.114.454 W resolve_fused_ops: layer 31 is assigned to device Vulkan0 but Flash Attention over K/V rows is assigned to device RPC2",
            "[llama] 0.41.173.835 W [ggml_backend_rpc_buffer_type_alloc_buffer] endpoint: 10.16.20.112:50052, device: 0, size: 1023.23 MiB -> failed",
            "[llama] 0.41.174.316 E ggml_gallocr_reserve_n_impl: failed to allocate RPC0[10.16.20.112:50052] buffer of size 1185046528",
            "[llama] 0.41.174.353 E graph_reserve: failed to allocate compute buffers",
            "[llama] ggml_vulkan: Device memory allocation of size 263168 failed.",
            "[llama] ggml_vulkan: vk::Device::allocateMemory: ErrorOutOfDeviceMemory",
        ]);
        let d = classify(&lines, false).expect("应识别");
        assert_eq!(d.stage, "compute_buffer");
        assert_eq!(d.kind, "node_device");
        assert_eq!(d.endpoint.as_deref(), Some("10.16.20.112:50052"));
        assert!(d.summary.contains("10.16.20.112"));
        assert!(d.suggestions.iter().any(|x| x.contains("层数")));
    }

    #[test]
    fn node_disconnect_not_oom() {
        let lines = s(&[
            "[llama] srv  update_slots: rpc_server: failed to connect to 10.0.0.9:50052",
            "[llama] srv  update_slots: connection reset by peer",
        ]);
        let d = classify(&lines, false).expect("应识别");
        assert_eq!(d.stage, "node_lost");
        assert_ne!(d.kind, "device", "断开不能被判成显存不足");
        assert!(d.summary.contains("尚未确认"));
    }

    #[test]
    fn kv_failure_stage() {
        let lines = s(&[
            "[llama] llama_kv_cache: failed to allocate kv cache buffer",
            "[llama] llama_init_from_model: failed to initialize KV cache",
        ]);
        let d = classify(&lines, false).expect("应识别");
        assert_eq!(d.stage, "kv_cache");
        assert!(d.suggestions.iter().any(|x| x.contains("上下文")));
    }

    #[test]
    fn backend_init_failure() {
        let lines = s(&[
            "[llama] load_backend: failed to load E:\\rt\\ggml-cuda.dll: 找不到指定的模块。",
            "[llama] ggml_cuda: failed to initialize CUDA: 35",
        ]);
        let d = classify(&lines, false).expect("应识别");
        assert_eq!(d.stage, "backend_init");
        assert!(d.suggestions.iter().any(|x| x.contains("驱动")));
    }

    #[test]
    fn integrated_shared_memory_kind() {
        let lines = s(&[
            "[llama] ggml_vulkan: Device memory allocation of size 263168 failed.",
            "[llama] ErrorOutOfDeviceMemory",
        ]);
        let d = classify(&lines, true).expect("应识别");
        assert_eq!(d.kind, "shared");
    }

    #[test]
    fn model_corrupt() {
        let lines = s(&["[llama] error loading model: invalid magic, not a GGUF file"]);
        let d = classify(&lines, false).expect("应识别");
        assert_eq!(d.stage, "model_invalid");
    }

    #[test]
    fn unknown_but_errorish() {
        let lines = s(&["[llama] some internal error occurred"]);
        let d = classify(&lines, false).expect("应识别为未知");
        assert_eq!(d.stage, "unknown");
        assert!(d.summary.contains("待确认"));
    }

    /// 真实 b12318 成功日志 + 一个无关错误：不能误判成 KV/计算缓冲阶段
    #[test]
    fn real_success_buffer_lines_not_misclassified() {
        let lines = s(&[
            "[llama] llama_kv_cache:      CUDA0 KV buffer size =    64.00 MiB",
            "[llama] sched_reserve:      CUDA0 compute buffer size =   134.63 MiB",
            "[llama] load_tensors: offloaded 43/43 layers to GPU",
            "[llama] some internal error occurred",
        ]);
        let d = classify(&lines, false).expect("应识别为未知");
        assert_eq!(d.stage, "unknown");
    }

    /// 真实 CUDA 显存不足：计算缓冲分配失败（设备证据行来自 -lv 4 实测）
    #[test]
    fn real_cuda_oom_compute_buffer() {
        let lines = s(&[
            "[llama] cmn  common_param:   - CUDA0   : NVIDIA GeForce RTX 5070 Laptop GPU (8123 MiB, 7013 MiB free)",
            "[llama] llama_prepare_model_devices: using device CUDA0 (NVIDIA GeForce RTX 5070 Laptop GPU)",
            "[llama] load_tensors: offloaded 43/43 layers to GPU",
            "[llama] load_tensors: RPC0[10.0.0.9:50052] model buffer size =   512.00 MiB",
            "[llama] sched_reserve: failed to allocate compute buffers",
            "[llama] ggml_cuda: CUDA error: out of memory",
        ]);
        let d = classify(&lines, false).expect("应识别");
        assert_eq!(d.stage, "compute_buffer");
        assert_eq!(d.kind, "device");
    }

    #[test]
    fn empty_logs_no_diag() {
        assert!(classify(&[], false).is_none());
    }
}
