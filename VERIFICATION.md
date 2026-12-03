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

> v0.2.0 起 CUDA 已移出基础包，改为可选组件；本节保留 v0.1.15 的修复记录。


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

## 8. CUDA 可选组件（v0.2.0）

### 8.1 包体积（实际构建产物）

| 产物 | v0.1.15 对照 | v0.2.0 | 变化 |
|---|---|---|---|
| 主控安装包 | 1138.90 MiB（1,194,230,559 B） | **87.37 MiB（91,611,521 B）** | −92.3% |
| 被控模板 / 导出的被控安装包 | 561.33 MiB | **43.36 MiB（45,469,173 B）** | −92.3% |
| 独立 CUDA 组件包 | 无（内置，约 2×426MB 压缩） | **551.52 MiB（578,303,126 B）** | 按需下载 |
| 组件清单 | 无 | 875 B | HTTPS/大小/哈希/文件列表 |

发布：[v0.2.0](https://github.com/bianshuicheng/llanllm/releases/tag/v0.2.0)。主控安装包内嵌同版本被控模板；
导出被控安装包 = 模板 + 注入配置尾，不读取主控 runtime 下的任何 DLL（`export.rs` 仅读
`agent-installer.exe`），因此「主控装没装 CUDA」导出的基础包一致 [代码审查]。

### 8.2 基础包零 CUDA 验证

- CI 运行时目录断言：`runtime-master` / `runtime-agent` 不含 `ggml-cuda*` / `cublas*` / `cudart*`；
  两个运行时都含 `cuda-manifest.json`、Vulkan 后端与被控探测用 `llama-server.exe`。
- CI 安装器内容检查（7z 列出 NSIS 文件表）：主控安装包与被控安装包均无 CUDA 专属 DLL。
- E2E 真实静默安装（release run 47081095784，10.62s）：安装目录 `runtime` 中
  `ggml-rpc-server.exe` / `llama-server.exe` / `cuda-manifest.json` 在位，
  `ggml-cuda.dll`、`cublas64_13.dll`、`cublasLt64_13.dll`、`cudart64_13.dll` 均不存在；
  直接运行安装目录里的 `llama-server --list-devices` 退出码 0（无 CUDA 组件也能启动）。
- 真实硬件（RTX 5070 Laptop + AMD 610M）基础运行时枚举：
  `Vulkan0: NVIDIA GeForce RTX 5070 Laptop GPU`、`Vulkan1: AMD Radeon(TM) 610M`，无 CUDA 行。
- 基础 Vulkan 推理（同一模型）：`using device Vulkan0`、`offloaded 43/43 layers`、
  生成 10.44 tok/s；证明断网/无组件时 CPU/Vulkan 路径可用 [真实硬件]。

### 8.3 组件包与清单验证

- 发布资产 SHA-256 = 清单 `sha256` = `a384fc23356108ff9e379ee2f82962eec08116acef06fa6abb243e061b5dcf6a`。
- zip 内容恰好 3 个文件，大小/哈希与清单逐项一致：
  `cublas64_13.dll` 55,212,656 B、`cublasLt64_13.dll` 499,102,832 B、`ggml-cuda.dll` 167,821,824 B。
- v0.1.15/16 内置的同名文件哈希与当前清单完全一致 [真实文件]；代码在启动时仅当逐文件哈希一致才复用
  （adopt），否则清理。单元测试 `adopts_matching_legacy_files_and_drops_corrupt_ones` 覆盖复用与损坏清理。
- 清单校验拒绝 runtime_build/平台/HTTPS/文件名/哈希格式不符：`manifest_validation_rejects_bad_build_and_paths`。

### 8.4 真实硬件：基础后端 → 安装组件 → CUDA

用发布清单中的 3 个文件组装运行时（模拟组件激活），同一模型、同一机器：

| 阶段 | 实际设备 | 层分配 | 生成速度 |
|---|---|---|---|
| 基础包（无 CUDA DLL） | Vulkan0 RTX 5070 | 43/43 | 10.44 tok/s |
| 放入组件文件后 | CUDA0 RTX 5070 | 43/43 | **68.86 tok/s**（6.6×） |

证据行：`using device CUDA0`、`skipping device Vulkan0 ... already using CUDA0`、
`load_tensors: CUDA0 model buffer size = 2868.05 MiB`；GPU 显存约 4.5GB。
说明：这是 CLI 级真实硬件验证；安装器 UI 的点击流程未在本机安装新版验证 [待验证]。

### 8.5 按需下载约束与流程

- 触发审计：`start_local_download` 只被 `cuda_local_download` 命令调用；
  `start_download` 只被节点控制指令 `cuda.download` 调用；启动/检测/节点上线/自动选卡/升级路径均无调用
  （grep 结果已核对）[代码审查]。
- 主控本机：设置页检测到 NVIDIA 才显示下载卡；下载前确认显示预计下载/安装占用/目标设备；
  未点按钮不联网；下载缓存与是否安装相互独立。
- 节点：`允许下载 CUDA` 只是许可（节点 DB 持久化）；关闭许可取消任务并保留 `.part`，
  不卸载已安装组件、不中断推理；`cuda.relay.begin/chunk/commit` 同样检查许可。
- 下载：HTTPS + Range 续传 + `.part` + 整包/逐文件 SHA-256 + 磁盘峰值检查 + 取消/重试；
  zip 解压到 staging，`.new` + 备份替换，`--list-devices` 探测通过后才写 marker；失败回滚。
- 运行中激活：`runtime_busy` 时下载/校验完成返回 pending，提示停止推理后激活；不会自动停止模型。
- 移除：只删除清单/已知 CUDA 文件与 marker，保留基础后端和组件缓存；单元测试
  `removes_only_managed_files` 验证不会删除 `llama-server.exe` 等非 CUDA 文件。

### 8.6 多节点 / 异常场景

| 场景 | 实现/验证 | 状态 |
|---|---|---|
| 节点 A 授权下载、节点 B 不受影响 | 许可与任务状态为每节点 AgentState/DB | [待验证]（需两台被控） |
| 重启后许可保留 | `cuda_download_allowed` 写 agent DB | [单元/代码审查] |
| 离线节点 | 主控 UI 显示「离线（状态未知）」，按钮禁用 | [代码审查] |
| 旧版节点 | 未知指令 → UI 提示升级 | [代码审查] |
| 传输中撤销许可 | 节点取消、保留 `.part` | [代码审查] |
| 主控代下转发 | 控制通道分块 + 节点重新校验/探测 | [待验证]（需真实配对节点） |
| 错误版本/损坏包 | 清单校验 + SHA-256 + rollback 测试 | 单元测试 |
| 磁盘不足 | 下载前按下载量+2×安装占用检查 | [代码审查] |
| 下载中断/续传 | Range + `.part`（未做真实断网注入） | [待验证] |
| 推理中激活 | busy → pending，不停止模型 | [代码审查] |
| v0.1.15/16 覆盖升级 | 哈希一致 adopt / 否则清理 | 单元测试 + 真实文件哈希 |

### 8.7 构建/测试

- Release run [47081095784](https://github.com/bianshuicheng/llanllm/actions/runs/47081095784)：
  主控 75 / 被控 70 个单元测试通过，E2E 1 个通过；安装器内容检查通过。
- 组件包/清单/主控安装包已作为 v0.2.0 资产发布。

## 9. 外部 AI 接入 + 页面原地刷新（v0.2.2）

### 9.1 MCP 只读服务

主控启动时在 `127.0.0.1` 随机端口提供只读 HTTP（/status、/nodes、/errors、/models），
随机令牌只写入 `%LOCALAPPDATA%\com.llanllm.master\data\mcp-bridge.json`；
`llanllm-master.exe --mcp-stdio` 为 stdio MCP 适配器（GUI 进程继承管道，已验证）。

| 验证 | 结果 | 状态 |
|---|---|---|
| MCP `initialize` / `tools/list` | `llanllm-master`；工具 `llan_master_status`、`llan_nodes_summary`、`llan_last_error`、`llan_models` | 真实进程冒烟（CI） |
| 只读状态调用 | 返回采样时间/来源/运行状态/后端证据/节点计数；无写操作 | 真实进程冒烟（CI） |
| 主控接口不可达 | `isError=true`，返回“启动主控台/重新复制配置”下一步，不静默失败 | 真实进程冒烟（CI） |
| 真实主控 API + 适配器全链路 | `--mcp-api-serve`（真实 AppState + 本机 HTTP）↔ `--mcp-stdio`：握手、枚举 4 个工具、调用 status/nodes 成功；采样来源=`llanllm 主控本地接口` | CI run [47113216251](https://github.com/bianshuicheng/llanllm/actions/runs/47113216251) |
| 鉴权 | 无 token → 401；正确 token → 200 + JSON | 单元测试 `local_api_requires_token_and_returns_sampled_status` |
| 脱敏 | /errors 不含原始日志/端点；/nodes 不含 IP；/models 不含路径 | 代码审查 + 响应字段断言 |

**未完成：** 未在用户的 Claude Desktop / Cursor 等真实外部 AI 客户端中写入配置并重启客户端；
因此“真实客户端注册 → 工具枚举 → AI 主对话调用”仍为 [待验证]。未在用户不知情时修改其客户端配置。

### 9.2 模型 API

当前运行实例真实测试（主控本机发起，端口 8080）：

- Base URL：`http://10.0.0.227:8080/v1`（局域网地址；远端复制时不会使用 127.0.0.1）
- `GET /models` → 200，模型 ID：`E:\AImodels\lmstudio-community\gemma-4-E4B-it-GGUF\gemma-4-E4B-it-Q4_K_M.gguf`
- `POST /chat/completions`（128 tokens）→ `连接成功`
- 客户端机器能否访问该地址、客户端自身的模型发现/对话仍需客户端侧验证 [待验证]。

### 9.3 两份真实提示词样例（已脱敏，不含令牌/密钥）

MCP（客户端：Cursor；路径取当前安装位置，应用运行时自动替换为实际 exe 路径）：

````text
请帮我把 llanllm 主控台添加到「Cursor（mcpServers）」，让我可以直接问“哪些节点在线、当前模型是否就绪”。

这是本机生成的 MCP 配置：
```json
{
  "mcpServers": {
    "llanllm": {
      "command": "D:\APP\LLM主控台\llanllm-master.exe",
      "args": ["--mcp-stdio"]
    }
  }
}
```

配置中的 command 是本机绝对路径（可能含空格/中文）。请按该客户端的要求合并到现有 MCP 配置，保留其他服务，不要改动无关条目。

加载后请：1) 列出实际可用工具；2) 调用一次 llan_master_status（只读）；3) 告诉我返回的采样时间、在线节点数和当前模型状态。
成功标准：工具列表中出现 llan_master_status / llan_nodes_summary / llan_last_error / llan_models，且调用返回 isError=false。

如果你不能修改配置文件，请给出准确的图形界面步骤和可粘贴配置；不要猜测配置文件位置。该 MCP 只读，不提供执行命令、改防火墙或升级节点。
````

模型 API（客户端：Cursor；客户端位于另一台局域网电脑）：

```text
请在「Cursor」中添加我的本地模型服务。Base URL 为 http://10.0.0.227:8080/v1，模型 ID 为 E:\AImodels\lmstudio-community\gemma-4-E4B-it-GGUF\gemma-4-E4B-it-Q4_K_M.gguf。

请保留已有供应商，从客户端所在机器发起：1) 查询 http://10.0.0.227:8080/v1/models 并确认能看到该模型 ID；2) 发一句“请回复连接成功”。
如果失败，请区分：地址不可达、服务未就绪（404/空列表）、鉴权失败（401/403）、模型 ID 错误。

可用配置字段：
{
  "base_url": "http://10.0.0.227:8080/v1",
  "model": "E:\AImodels\lmstudio-community\gemma-4-E4B-it-GGUF\gemma-4-E4B-it-Q4_K_M.gguf",
  "api_key": "",
  "note": "llama-server 默认未启用 API Key；如客户端必填，请按客户端要求安全输入，不要使用配对密钥。"
}

如果客户端不支持自定义 OpenAI 兼容供应商，请说明支持条件；不要假设普通云端聊天网页可以直接访问我电脑上的地址。
```

### 9.4 页面原地刷新

| 优先落点 | 实现 | 验证 |
|---|---|---|
| 节点详情 | `detailId` + 从最新 `nodes` 派生；GPU/CUDA/自启请求序号；离线保留最后数据并标时间；重连原地恢复；切换节点先清空 | 代码审查；无 UI 自动化测试 [待验证] |
| 模型库/推理页 | 后端 `models-changed`（导入/下载完成/移除/重新定位/目录变更）；页面激活补查；保留有效选择，失效提示 | 后端事件代码审查；CI 构建；[待验证] 实际下载切页 |
| 缓存 | 激活/聚焦刷新；节点上线只补查该节点；远端查询并发 3；批量清理逐台统计；最后采样时间 | 代码审查 [待验证] |
| 设置/AI/CUDA | 激活/聚焦重读 AI 与 CUDA；CUDA 不再常驻 2s 定时器；本地 MCP 草稿输入时不被后台覆盖 | 代码审查 |
| 推理日志 | 仅在激活时轮询；底部时跟随，向上阅读保留位置并提供「回到最新」；失败保留最后数据并标时间 | 代码审查 [待验证] |

**未完成：** 无本机安装新版后的 UI 自动化/人工点击回归；节点 A/B 慢响应、切页 20 次、下载中切页等验收项
目前为代码级序号/生命周期保护，未做真机 UI 验证 [待验证]。

### 9.5 构建与测试

- CI run [47113216251](https://github.com/bianshuicheng/llanllm/actions/runs/47113216251)：
  master 81 / agent 73 个单元测试通过；真实 MCP 适配器冒烟与真实主控 API 链路冒烟通过；前端 `vite build` 通过。
- Release [v0.2.3](https://github.com/bianshuicheng/llanllm/releases/tag/v0.2.3)
  （run [47118639067](https://github.com/bianshuicheng/llanllm/actions/runs/47118639067)）：
  主控安装包 91,732,820 B（87.48 MiB），被控端 45,454,735 B（43.35 MiB），
  安装器内容检查无 CUDA DLL；E2E 静默安装通过；MCP 适配器冒烟与真实主控 API 链路冒烟均通过。
