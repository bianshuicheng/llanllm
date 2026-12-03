# v0.1.15 验证记录（选卡 / 错误归因 / 进度格式 / 有界恢复）

基线：`562ceec`（v0.1.14 开发线）。本文件区分三种证据：

- **[真实硬件]**：在用户机器（RTX 5070 Laptop + AMD 610M 核显）真实日志/环境上验证
- **[日志回放]**：使用真实 llama.cpp 日志片段做确定性单元测试
- **[待验证]**：本轮改动已完成代码，但尚未在真实硬件/CI 上跑过

> 本轮开发环境没有安装 Rust/Node 工具链，本地无法执行 `cargo test` / `vite build`；
> 回归测试与前端构建已由新增的 GitHub Actions `CI` 工作流执行并通过（见文末）。

## 1. 选卡：两层设备映射

| 验收项 | 实现 | 测试证据 | 状态 |
|---|---|---|---|
| 物理适配器指纹（LUID/厂商/设备号） | `sysinfo::dxgi_gpus` 新增 `luid/vendor_id/device_id` | 编译期 + 真实机器 DXGI 枚举代码 | [待验证] |
| 后端设备枚举（CUDA/Vulkan/SYCL/CPU） | `device::parse_list_devices` 合并 stdout/stderr | `parse_real_vulkan_list_devices`、`parse_none_sample` | [日志回放] |
| 被控 rpc-server 日志枚举 | `parse_vulkan_log_devices` / `parse_cuda_log_devices` | `parse_cuda_log_lines`、`parse_agent_vulkan_log` | [日志回放] |
| 物理 ↔ 后端关联 | `match_adapter`：名称归一化；同名双卡按显存 10% 容差 | `duplicate_names_disambiguated_by_vram` | [日志回放] |
| 持久化选择跨重排 | `DeviceChoice { adapter, backend, pinned }`；`resolve_choice` | `pinned_survives_reorder` | [日志回放] |
| 旧整数索引迁移 | `migrate_legacy_index`：仅单卡唯一匹配迁移 | `legacy_index_single_gpu_migrates`、`legacy_index_multi_gpu_pending` | [日志回放] |
| 自动择优 | `rank_candidates`：资源足够 > 独显 > CUDA | `auto_prefers_dedicated_when_enough`、`auto_uses_igpu_when_dgpu_insufficient`、`auto_reuses_last_success` | [日志回放] |
| 主控 `--device` + 禁另一后端 | `llama.rs` 启动参数；CPU 用 `--device none` | 编译期 + 启动日志断言（下方） | [待验证] |
| 被控环境变量选择 | `rpc_runner.rs`：CUDA→`CUDA_VISIBLE_DEVICES`；Vulkan→`GGML_VK_VISIBLE_DEVICES` | 编译期 | [待验证] |

### 已知限制

- 被控端在**首次运行**时尚未枚举设备，先按后端偏好启动（不指定索引），
  枚举到设备后自动做一次「按选择限定设备」重启；之后使用缓存的全量枚举解析索引。
- CUDA 过滤后日志索引会重排，因此绝不复用过滤态索引；无全量缓存时只锁后端。
- 驱动版本未纳入成功配置作用域（当前 llama.cpp 日志不含驱动版本）。

## 2. 错误归因

| 验收故障 | 期望 | 测试 | 状态 |
|---|---|---|---|
| 真实用户 OOM（装驱动后） | compute_buffer / node_device / 端点 `10.16.20.112:50052` | `real_oom_log_classified_as_compute_buffer_node_device` | [日志回放] |
| 节点断开 | node_lost，且不得判成显存不足 | `node_disconnect_not_oom` | [日志回放] |
| KV 缓存失败 | kv_cache + 降低上下文建议 | `kv_failure_stage` | [日志回放] |
| 后端初始化失败 | backend_init + 驱动建议 | `backend_init_failure` | [日志回放] |
| 核显共享内存不足 | kind=shared | `integrated_shared_memory_kind` | [日志回放] |
| 模型损坏 | model_invalid | `model_corrupt` | [日志回放] |
| 无法归因 | unknown + 待确认文案 | `unknown_but_errorish` | [日志回放] |
| 空日志 | 不产生卡片 | `empty_logs_no_diag` | [日志回放] |

### 后端证据三态

`requested`（用户/自动选择）→ `initialized`（日志出现后端加载/设备枚举）→
`assignment`（`assigned to device`）。三项独立上报，缺失显示「等待上报」，
请求与初始化不一致时给出 note。**[待验证]**（需真实启动一次 CUDA 与 Vulkan 各一轮）。

## 3. 进度格式

| 用例 | 期望 | 测试 | 状态 |
|---|---|---|---|
| 37.456 → | 37.46 | `two_decimals` | 单元测试 |
| 8 → | 8.00 | 同上 | 单元测试 |
| None/NaN/Infinity → | 等待上报 | `unknown_values` | 单元测试 |
| 未就绪 100 → | 99.99 | `no_early_completion` | 单元测试 |
| 就绪 100 → | 100.00 | 同上 | 单元测试 |
| 越界 → | 0.00 / 100.00 | `clamped` | 单元测试 |

前端 `fmtPct` 应用于：总加载进度、每节点进度、HF 下载进度。

## 4. 自动恢复

| 用例 | 期望 | 测试 | 状态 |
|---|---|---|---|
| 第 3 次不再重试 | plan_retry 返回 None | `retry_is_bounded_to_two_attempts` | 单元测试 |
| 权重 OOM | 第 1 次减半层数，第 2 次减半上下文 | `weight_load_lowers_ngl_then_ctx` | 单元测试 |
| KV OOM | 第 1 次先降上下文 | `kv_cache_lowers_ctx_first` | 单元测试 |
| 用户锁定 | 不修改 | `locks_prevent_changes` | 单元测试 |
| 后端初始化失败 | 未固定设备时取消锁定一次 | `backend_init_unpins_device_once` | 单元测试 |
| 用户固定后端 | 永不改写 | `pinned_backend_is_never_overridden` | 单元测试 |
| 节点失联/模型损坏 | 不自动重试 | `node_lost_and_model_invalid_not_auto_retried` | 单元测试 |
| CPU 模式 OOM | 只降上下文 | `cpu_mode_adjusts_ctx_not_ngl` | 单元测试 |

运行方式（CI）：

```pwsh
cargo test --manifest-path src-tauri/Cargo.toml --features master
cargo test --manifest-path src-tauri/Cargo.toml --features agent
cargo test --manifest-path src-tauri/Cargo.toml --features master --test exported_installer
```

## 5. 运行时修复（CUDA）

| 项 | 内容 | 状态 |
|---|---|---|
| 根因 | `ggml-cuda.dll` 动态导入 `cublas64_13.dll` / `cublasLt64_13.dll`，cuda-13.5 包不含 | [真实运行时文件]（DLL 导入表检查；用户机器 `--list-devices` 输出 `(none)`） |
| 修复 | CI 下载 cudart-13.5 包并复制两个 DLL 到主控/被控运行时 | [待验证]（CI 首次构建） |
| 冒烟 | `llama-server --version` + `--list-devices` 退出码 0 | [待验证] |
| 体积 | cublasLt 约 499MB（压缩 375MB）；预算 1900MB/1000MB | [待验证]（实际构建产物） |

## 6. CI 构建

### 单元测试 / 前端构建（已通过）

- 工作流：`.github/workflows/ci.yml`（push main / PR / 手动）
- 运行：[47054800321](https://github.com/bianshuicheng/llanllm/actions/runs/47054800321)
- 提交：`fe3cb2d`
- 结果：`master` 64 passed / `agent` 58 passed / 0 failed；`vite build` 成功。
- 说明：第一轮 CI（`4398806`）暴露 3 个编译错误与 4 个逻辑错误，
  已修复并复跑通过（进度舍入、GGUF KV 解析、同名双卡 LUID 匹配、核显回退说明）。

- [x] `cargo test`（master + agent）通过
- [x] 前端 `vite build` 通过

### 安装包构建 / 真实安装 E2E（发布 tag 后执行）

- 工作流：`.github/workflows/release.yml`（tag `v*`）
- 状态：**待运行**（tag `v0.1.15`）
- [ ] 主控/被控安装包构建通过
- [ ] 真实安装 E2E（注入 → 静默安装 → config.json → 卸载）通过
- [ ] 体积预算通过（1900MB / 1000MB）
