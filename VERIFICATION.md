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
| 物理适配器指纹（LUID/厂商/设备号） | `sysinfo::dxgi_gpus` 新增 `luid/vendor_id/device_id` | 用户机器 DXGI 枚举（RTX 5070 Laptop + AMD 610M） | [真实硬件] |
| 后端设备枚举（CUDA/Vulkan/SYCL/CPU） | `device::parse_list_devices` 合并 stdout/stderr | 真实输出：`CUDA0 / Vulkan0 / Vulkan1`（见下）；`parse_real_vulkan_list_devices`、`parse_rpc_server_devices_block` | [真实硬件] + [日志回放] |
| 被控 rpc-server 日志枚举 | `parse_vulkan_log_devices` / `parse_cuda_log_devices` | `parse_cuda_log_lines`、`parse_agent_vulkan_log` | [日志回放] |
| 物理 ↔ 后端关联 | `match_adapter`：名称归一化；同名双卡按显存 10% 容差 | `duplicate_names_disambiguated_by_vram` | [日志回放] |
| 持久化选择跨重排 | `DeviceChoice { adapter, backend, pinned }`；`resolve_choice` | `pinned_survives_reorder` | [日志回放] |
| 旧整数索引迁移 | `migrate_legacy_index`：仅单卡唯一匹配迁移 | `legacy_index_single_gpu_migrates`、`legacy_index_multi_gpu_pending` | [日志回放] |
| 自动择优 | `rank_candidates`：资源足够 > 独显 > CUDA | `auto_prefers_dedicated_when_enough`、`auto_uses_igpu_when_dgpu_insufficient`、`auto_reuses_last_success` | [日志回放] |
| 主控本机设备锁定 | 环境变量（保留 RPC 设备）：CUDA→`CUDA_VISIBLE_DEVICES=N` + 隐藏 Vulkan；Vulkan→`CUDA_VISIBLE_DEVICES=-1` + `GGML_VK_VISIBLE_DEVICES=N`；CPU 用 `--device none`（无节点时） | 真实 CUDA 启动：43/43 层上 GPU（下方） | [真实硬件] |
| 被控环境变量选择 | `rpc_runner.rs` 同上；CPU 隐藏两个后端 | 真实 rpc-server 设备列表：CUDA only / Vulkan only（下方） | [真实硬件] |

### 真实硬件验证（用户机器：RTX 5070 Laptop 8GB + AMD Radeon 610M 核显）

完整运行时的设备枚举（CUDA 运行库补齐后）：

```text
Available devices:
  CUDA0: NVIDIA GeForce RTX 5070 Laptop GPU (8123 MiB, 7013 MiB free)
  Vulkan0: NVIDIA GeForce RTX 5070 Laptop GPU (7891 MiB, 7013 MiB free)
  Vulkan1: AMD Radeon(TM) 610M (32221 MiB, 30610 MiB free)
```

CUDA 端到端冒烟（`gemma-4-E4B-it-Q4_K_M` 4.97GB，`-ngl 99`，`GGML_DISABLE_VULKAN=1`）：

- `/health` = 200；`nvidia-smi` 显存占用约 5.4GB（空闲约 0.4GB）
- `-lv 4` 日志：`using device CUDA0`、`load_tensors: offloaded 43/43 layers to GPU`、
  `CUDA0 model buffer size = 2868.05 MiB`
- 生成速度 55.67 tok/s（8 tokens / 125.73ms）——CPU 不可能达到，确认 CUDA 实际生效

被控 rpc-server 的设备/禁用机制实测（b12318，用户机器）：

| 机制 | 结果 |
|---|---|
| `GGML_DISABLE_VULKAN=1` | llama-server 生效；**rpc-server 不生效**（仍加载 Vulkan） |
| `CUDA_VISIBLE_DEVICES=`（空串） | 被忽略，CUDA 仍枚举 |
| `CUDA_VISIBLE_DEVICES=-1` | CUDA 隐藏（日志出现一次 `no CUDA-capable device is detected`） |
| `GGML_VK_VISIBLE_DEVICES=`（空串） | Vulkan 全部隐藏（`Found 0 Vulkan devices`） |
| `GGML_VK_VISIBLE_DEVICES=1` | 只保留第二张 Vulkan 卡，索引重排为 Vulkan0 |

代码已按实测结果调整；主控在用户选择 Vulkan/CPU 时会过滤掉那条「主动禁用 CUDA」的
预期错误，避免误判为后端初始化失败。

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
| 根因 | `ggml-cuda.dll` 动态导入 `cublas64_13.dll` / `cublasLt64_13.dll`，cuda-13.5 包不含 | [真实硬件]（补齐后同一机器枚举出 CUDA0） |
| 修复 | CI 下载 cudart-13.5 包并复制两个 DLL 到主控/被控运行时 | 本地按同一文件布局验证 CUDA 可用；CI 打包 [待验证] |
| 冒烟 | 本地 `--list-devices` 显示 CUDA0；真实模型 43/43 层上 GPU | [真实硬件] |
| 体积 | cublasLt 约 499MB（压缩 375MB）；预算 1900MB/1000MB | [待验证]（发布构建产物） |

## 6. CI 构建

### 单元测试 / 前端构建（已通过）

- 工作流：`.github/workflows/ci.yml`（push main / PR / 手动）
- 运行：[47059690015](https://github.com/bianshuicheng/llanllm/actions/runs/47059690015)（最终代码）
- 提交：`63db5e3`（其后仅文档）
- 结果：`master` 69 passed / `agent` 61 passed / 0 failed；`vite build` 成功。
- 说明：CI 迭代暴露并修复：
  1. `device.rs` 引用克隆、`gguf.rs` match 分支类型不一致（编译错误）；
  2. 进度 99.999 被格式化成 100.00；GGUF KV 多读了一个字符串；
  3. 同名双卡需按 LUID 匹配，不能只比名称；
  4. 设备名含 `(R)/(TM)` 时显存括号必须用 `rfind`（否则 AMD 610M 的 32GB 被解析成 610M）；
  5. 真实 `-lv 4` 日志与旧日志格式不同，证据解析已按实测行补充；
  6. rpc-server 不认 `GGML_DISABLE_VULKAN`，已改用实测有效的可见列表机制。

- [x] `cargo test`（master + agent）通过
- [x] 前端 `vite build` 通过

### 安装包构建 / 真实安装 E2E（已通过）

- 工作流：`.github/workflows/release.yml`（tag `v0.1.15`）
- 运行：[47060121999](https://github.com/bianshuicheng/llanllm/actions/runs/47060121999)
- 提交：`63db5e3`
- 结果：
  - 被控端安装包 561.33 MiB（预算 1000MB）
  - 主控安装包 1.11 GiB / 1,194,230,559 bytes（预算 1900MB）
  - 真实安装 E2E：注入引导码 → 静默安装被控端 → 校验 config.json → 卸载，`installer_hook_writes_config ... ok`（59.96s）
  - 发布资产：[LLM-Master-Console_0.1.15_x64-setup.exe](https://github.com/bianshuicheng/llanllm/releases/download/v0.1.15/LLM-Master-Console_0.1.15_x64-setup.exe)
- [x] 主控/被控安装包构建通过
- [x] 真实安装 E2E 通过
- [x] 体积预算通过（1900MB / 1000MB）
- 说明：打包阶段唯一警告是 `diag::find_line` 未使用（不影响功能）。

## 7. 被控端连接诊断（v0.1.16）

**背景**：用户反馈 0.1.14 中，主控电脑本机的被控端可被发现，但同一局域网另一台电脑的被控端
无法连接主控；两台电脑可 ping 通，且手动放行过防火墙。

| 验收项 | 实现 | 测试证据 | 状态 |
|---|---|---|---|
| 持久化连接日志 | `数据目录/agent-connection.log`，>2MB 轮转 | 文件写入逻辑 | [待验证]（需真实安装） |
| 广播目标/本机 IP 记录 | 心跳启动时记录；发送失败按目标限频记录 | 编译期 + CI | [日志回放]（代码路径） |
| 主控应答记录 | 记录 master_id / IP / ctl_port；签名/版本/时间/它主控应答均给原因 | 编译期 + CI | [日志回放] |
| 无应答排查提示 | 15 秒无应答提示防火墙 UDP 47890 / 跨网段 / 主控未运行 | 编译期 + CI | [日志回放] |
| 候选排序 | 未配对：提示失败 2 次后改用发现地址；已配对：只连本主控 | `unpaired_prefers_hint_until_two_failures`、`paired_prefers_its_own_master_and_ignores_others`、`candidates_are_deduped` | 单元测试 |
| 手动主控地址 | 持久化并立即重连；配对成功后清除 | 编译期 + CI | [待验证]（UI 点击） |
| TCP 错误中文归因 | 超时/拒绝/不可达分别给出防火墙、端口、网段提示 | 编译期 + CI | [日志回放] |
| 连接诊断面板 | 状态、IP/广播、指定地址/最近应答、发现/候选、最近错误、日志按钮 | `vite build` 通过 | [待验证]（真实 UI） |

**对用户现象的可执行判断：**
- 若「已发现主控」为空 → 广播应答没有回来：优先查主控端入站 UDP 47890（规则只放行本地子网），
  或两台电脑是否跨 VLAN；此时手动填写主控 IP。
- 若「已发现主控」有值但「控制通道未连接」→ TCP 47891 被主控防火墙拦截，或主控程序未监听。
- 若候选里安装包地址连续失败、发现地址成功 → 安装包注入的 master_ip 是虚拟网卡/错误网卡，
  新版会在失败 2 次后自动改用发现地址。
- 日志与「复制诊断」包含上述全部字段，可直接发回排查。

**CI**：run [47067707062](https://github.com/bianshuicheng/llanllm/actions/runs/47067707062)
（master 69 / agent 64 passed，`vite build` 成功）。
