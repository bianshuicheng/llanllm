<script setup lang="ts">
import { computed, onActivated, onDeactivated, onMounted, onUnmounted, ref } from "vue";
import { ElMessage, ElMessageBox } from "element-plus";
import { api, listenEvent } from "../../api";
import { fmtBps, fmtBytes, fmtPct, gpuKindLabel } from "../../types";
import type { BackendDevice, BootstrapToken, CudaStatus, DeviceChoice, NodeView, PinInfo } from "../../types";

const NL = String.fromCharCode(10);
const nodes = ref<NodeView[]>([]);
const loading = ref(false);
const discoveryError = ref("");

// 配对对话框
const pairDialog = ref(false);
const pin = ref("");
const pairMsg = ref("");
const pairingNodeId = ref("");

let unlisteners: Array<() => void> = [];
let pollTimer: number | undefined;

let refreshInFlight: Promise<void> | null = null;
async function refresh(silent = false) {
  if (refreshInFlight) return refreshInFlight;
  refreshInFlight = (async () => {
  if (!silent) loading.value = true;
  try {
    nodes.value = await api.getNodes();
    if (!masterVersion.value) {
      masterVersion.value = (await api.getMasterInfo()).version;
    }
    tokens.value = await api.listBootstrapTokens();
    // 配对弹窗打开时轮询到目标已配对 → 自动收尾（事件不可靠时的兜底）
    if (pairDialog.value && pairingNodeId.value) {
      const t = nodes.value.find((n) => n.id === pairingNodeId.value);
      if (t?.paired) {
        ElMessage.success(`已与「${t.hostname}」完成配对`);
        pairDialog.value = false;
        pairingNodeId.value = "";
      }
    }
  } catch (e) {
    if (!silent) ElMessage.error(`获取节点失败：${e}`);
  } finally {
    if (!silent) loading.value = false;
  }
  })();
  try {
    await refreshInFlight;
  } finally {
    refreshInFlight = null;
  }
}

async function startPair(node: NodeView) {
  try {
    const info: PinInfo = await api.createPairPin(node.id);
    pin.value = info.pin;
    pairingNodeId.value = node.id;
    pairMsg.value = `请在「${node.hostname}」的被控端窗口输入此 PIN（5 分钟内有效）`;
    pairDialog.value = true;
  } catch (e) {
    ElMessage.error(`发起配对失败：${e}`);
  }
}

function cancelPair() {
  api.cancelPairPin().catch(() => {});
  pairDialog.value = false;
}

async function removeNode(node: NodeView) {
  try {
    await ElMessageBox.confirm(
      `确定删除「${node.hostname}」的配对记录？被控端将不再信任本主控（可在被控端解除配对）。`,
      "删除节点",
      { type: "warning" },
    );
    const msg = await api.removeNode(node.id);
    ElMessage.success(msg);
    refresh();
  } catch {
    /* 取消 */
  }
}

// 手动开关节点：是否参与推理
async function toggleEnabled(node: NodeView, enabled: boolean) {
  try {
    const msg = await api.setNodeEnabled(node.id, enabled);
    ElMessage.success(msg);
  } catch (e) {
    ElMessage.error(String(e));
  }
  refresh(true);
}

// 节点详情：rpc-server 启停（跨加密控制通道）
async function rpcCtl(node: NodeView | null, method: "rpc.start" | "rpc.stop") {
  if (!node) return;
  try {
    await api.nodeRequest(node.id, method, {});
    ElMessage.success(
      method === "rpc.start" ? "rpc-server 已启动/已在运行" : "rpc-server 已停止",
    );
  } catch (e) {
    ElMessage.error(String(e));
  }
}

// 节点详情：远程设置计算 GPU（主控下发，被控存设置并重启 rpc）
const detailGpu = ref<{
  devices: BackendDevice[];
  choice?: DeviceChoice;
  current: number;
  applied?: [string, number] | null;
} | null>(null);
const detailGpuLoading = ref(false);

async function allowFirewall() {
  try {
    const msg = await api.allowDiscoveryFirewall();
    ElMessage.success(msg);
  } catch (e) {
    ElMessage.error(String(e));
  }
}

// —— 推送被控端更新 ——
const masterVersion = ref("");
const updateDialog = ref(false);
const updateNode = ref<NodeView | null>(null);
const updateProgress = ref({ sent: 0, total: 0 });
const updatePhase = ref<"pushing" | "waiting">("pushing");
const updating = ref(false);

function verKey(v: string): number[] {
  return v.split(/[.\-]/).map((x) => parseInt(x) || 0);
}

function isUpdatable(n: NodeView): boolean {
  if (!masterVersion.value || !n.version) return false;
  const a = verKey(n.version);
  const b = verKey(masterVersion.value);
  for (let i = 0; i < 3; i++) {
    if ((a[i] ?? 0) < (b[i] ?? 0)) return true;
    if ((a[i] ?? 0) > (b[i] ?? 0)) return false;
  }
  return false;
}

async function pushUpdate(n: NodeView) {
  try {
    await ElMessageBox.confirm(
      `向「${n.hostname}」推送 v${masterVersion.value} 被控端更新？\n\n全程静默：推送完成后被控端自动覆盖安装并重启，配对信息保留。若该节点正在参与推理，重启期间会短暂离线后自动恢复。`,
      "推送更新",
      { type: "warning" },
    );
  } catch {
    return;
  }
  updateNode.value = n;
  updateProgress.value = { sent: 0, total: 0 };
  updatePhase.value = "pushing";
  updateDialog.value = true;
  updating.value = true;
  try {
    await api.pushAgentUpdate(n.id);
    // 版本核验（评审 #8：只有节点回报目标版本才显示「更新完成」）
    updatePhase.value = "waiting";
    const target = masterVersion.value;
    let verified = false;
    for (let i = 0; i < 60; i++) {
      await new Promise((r) => setTimeout(r, 2000));
      try {
        const list = await api.getNodes();
        const t = list.find((x) => x.id === n.id);
        if (t && t.online && t.version === target) {
          verified = true;
          break;
        }
      } catch {
        /* 忽略瞬时错误 */
      }
    }
    updateDialog.value = false;
    if (verified) {
      ElMessage.success(`「${n.hostname}」已更新到 v${target}（版本已核验）并重新上线`);
    } else {
      ElMessage.warning(
        `推送完成，但 2 分钟内未收到节点回报的新版本——可能正在重启，请稍后在节点列表确认版本`,
      );
    }
    refresh(true);
  } catch (e) {
    updateDialog.value = false;
    const msg = String(e);
    ElMessage.error(
      msg.includes("未知指令")
        ? `该被控端版本过旧（v${n.version}），不支持在线更新——请在其本机手动安装新版本一次。`
        : msg,
    );
  } finally {
    updating.value = false;
  }
}

function startMainPoll() {
  if (pollTimer) window.clearInterval(pollTimer);
  pollTimer = window.setInterval(() => refresh(true), 2000);
}
const onWinFocus = () => {
  refresh(true);
  const d = detail.value;
  if (d) loadDetailCuda(d);
};
onMounted(async () => {
  await refresh();
  window.addEventListener("focus", onWinFocus);
  // 轮询兜底（事件在某些环境下不可靠；仅页面激活时运行）
  startMainPoll();
  unlisteners.push(
    await listenEvent<NodeView[]>("nodes-changed", (list) => {
      nodes.value = list;
    }),
  );
  unlisteners.push(
    await listenEvent<{ state: string; message: string }>("pair-progress", (p) => {
      pairMsg.value = p.message;
    }),
  );
  unlisteners.push(
    await listenEvent<{ message: string }>("pair-success", (p) => {
      ElMessage.success(p.message);
      pairDialog.value = false;
      refresh();
    }),
  );
  unlisteners.push(
    await listenEvent<string>("discovery-error", (msg) => {
      discoveryError.value = msg;
    }),
  );
  unlisteners.push(
    await listenEvent<{ node_id: string; sent: number; total: number }>("update-progress", (p) => {
      if (updateNode.value?.id === p.node_id) {
        updateProgress.value = { sent: p.sent, total: p.total };
      }
    }),
  );
});

onActivated(() => {
  refresh(true);
  startMainPoll();
  const d = detail.value;
  if (d) {
    loadDetailGpu(d);
    loadDetailAutostart(d);
    loadDetailCuda(d);
    stopCudaPoll();
    cudaTimer = window.setInterval(() => {
      const cur = detail.value;
      if (cur) loadDetailCuda(cur);
    }, 1500);
  }
});
onDeactivated(() => {
  if (pollTimer) window.clearInterval(pollTimer);
  pollTimer = undefined;
  stopCudaPoll();
});
onUnmounted(() => {
  window.removeEventListener("focus", onWinFocus);
  stopCudaPoll();
  if (pollTimer) window.clearInterval(pollTimer);
  unlisteners.forEach((u) => u());
  unlisteners = [];
});

function vramText(n: NodeView): string {
  if (n.gpu_kind === "integrated") {
    // 核显：工作区是共享系统内存，专用显存近乎 0
    return `共享 ${n.vram_shared_mb != null ? `${n.vram_shared_mb} MB` : "-"}`;
  }
  if (!n.vram_total_mb) return "-";
  const free = n.vram_free_mb != null ? ` / 空闲 ${n.vram_free_mb} MB` : "";
  return `${n.vram_total_mb} MB${free}`;
}

// 详情弹窗：只保存节点 ID，所有展示都从最新 nodes 列表派生。
// 心跳替换列表后详情原地更新；节点移除时自动关闭。
const detailId = ref<string | null>(null);
const detail = computed(() => nodes.value.find((n) => n.id === detailId.value) || null);

let cudaTimer: number | undefined;
function stopCudaPoll() {
  if (cudaTimer) {
    window.clearInterval(cudaTimer);
    cudaTimer = undefined;
  }
}

function openDetail(n: NodeView) {
  detailId.value = n.id;
  // 切换节点时先清空上一个节点的数据，避免 A 的旧值短暂显示在 B 下
  detailGpu.value = null;
  detailGpuError.value = "";
  detailGpuAt.value = null;
  detailCuda.value = null;
  detailCudaError.value = "";
  detailCudaAt.value = null;
  detailAutostart.value = null;
  const cur = detail.value;
  if (!cur) return;
  loadDetailGpu(cur);
  loadDetailAutostart(cur);
  stopCudaPoll();
  loadDetailCuda(cur);
  cudaTimer = window.setInterval(() => {
    const d = detail.value;
    if (d) loadDetailCuda(d);
  }, 1500);
}

// —— 远程自启开关（评审 #8：详情补上「登录 Windows 后自动运行」并回读） ——
const detailAutostart = ref<boolean | null>(null);
const detailAutostartLoading = ref(false);

let detailAutostartSeq = 0;
async function loadDetailAutostart(n: NodeView) {
  const id = n.id;
  const seq = ++detailAutostartSeq;
  detailAutostartLoading.value = true;
  try {
    const r = (await api.nodeRequest(id, "autostart.get", {})) as { enabled: boolean };
    if (detailId.value !== id || seq !== detailAutostartSeq) return;
    detailAutostart.value = r.enabled;
  } catch {
    if (detailId.value === id && seq === detailAutostartSeq) detailAutostart.value = null;
  } finally {
    if (detailId.value === id && seq === detailAutostartSeq) detailAutostartLoading.value = false;
  }
}

async function toggleDetailAutostart(v: boolean) {
  if (!detail.value) return;
  try {
    const r = (await api.nodeRequest(detail.value.id, "autostart.set", { enabled: v })) as {
      enabled: boolean;
    };
    detailAutostart.value = r.enabled;
    ElMessage.success(r.enabled ? "该节点已开启开机自启" : "该节点已关闭开机自启");
  } catch (e) {
    ElMessage.error(String(e));
  }
}

// —— 导出被控端（从「缓存与维护」移入节点管理：添加电脑的入口就在这里） ——
const exportDialog = ref(false);
const exportLabel = ref("");
const exporting = ref(false);
const tokens = ref<BootstrapToken[]>([]);

function openExportDialog() {
  exportLabel.value = "";
  exportDialog.value = true;
}

async function doExport() {
  exporting.value = true;
  try {
    const msg = await api.exportAgentInstaller(exportLabel.value.trim() || undefined);
    exportDialog.value = false;
    ElMessageBox.alert(msg, "导出成功", { confirmButtonText: "好的" }).catch(() => {});
    refresh(true);
  } catch (e) {
    if (String(e) !== "已取消") ElMessage.error(String(e));
  } finally {
    exporting.value = false;
  }
}

function fmtTime(ts: number): string {
  return new Date(ts * 1000).toLocaleString("zh-CN");
}
function fmtSample(ts: number | null): string {
  return ts ? new Date(ts).toLocaleTimeString("zh-CN") : "";
}

async function revokeToken(t: BootstrapToken) {
  try {
    await ElMessageBox.confirm(
      `作废该引导码（${t.label || "无备注"}）？用它导出的安装包将无法自动入网；已装好并配对的节点不受影响。`,
      "作废引导码",
      { type: "warning" },
    );
    const msg = await api.revokeBootstrapToken(t.id);
    ElMessage.success(msg);
    refresh(true);
  } catch {
    /* 取消 */
  }
}

// —— 显卡状态判定（评审 #1：不能用 contains("Vulkan")——"Vulkan DLL 在但
// 初始化失败 → CPU" 的文案也含 Vulkan 字样，会被误标绿。结构化前缀判定） ——
function backendOk(b: string | null | undefined): boolean {
  return !!b && (b.startsWith("Vulkan: ") || b.startsWith("CUDA: "));
}

let detailGpuSeq = 0;
const detailGpuError = ref("");
const detailGpuAt = ref<number | null>(null);

async function loadDetailGpu(n: NodeView) {
  const id = n.id;
  const seq = ++detailGpuSeq;
  detailGpuLoading.value = true;
  try {
    const r = (await api.nodeRequest(id, "device.list", {})) as {
      devices: BackendDevice[];
      choice?: DeviceChoice;
      current: number;
      applied?: [string, number] | null;
    };
    // 快速从 A 切到 B：A 的慢响应不能覆盖 B
    if (detailId.value !== id || seq !== detailGpuSeq) return;
    detailGpu.value = r;
    detailGpuError.value = "";
    detailGpuAt.value = Date.now();
  } catch (e) {
    if (detailId.value !== id || seq !== detailGpuSeq) return;
    detailGpuError.value = `设备列表读取失败：${e}`;
  } finally {
    if (detailId.value === id && seq === detailGpuSeq) detailGpuLoading.value = false;
  }
}

async function setDetailGpu(value: string) {
  if (!detail.value) return;
  if (value === "cuda-missing") {
    try {
      await ElMessageBox.confirm(
        "该节点检测到 NVIDIA 显卡，但 CUDA 组件未安装。" +
          NL + NL +
          "下载后节点可使用 CUDA 后端；也可以先改用可用的 CPU/Vulkan 后端。",
        "节点 CUDA 组件未安装",
        {
          confirmButtonText: "由节点下载",
          cancelButtonText: "改用可用后端",
          distinguishCancelAndClose: true,
          type: "info",
        },
      );
      await nodeCudaDownload();
    } catch (action) {
      if (action === "cancel") {
        try {
          await api.nodeRequest(detail.value.id, "device.auto", {});
          ElMessage.info("节点已改用自动选择（CPU/Vulkan 可用后端）");
          loadDetailGpu(detail.value);
        } catch (e) {
          ElMessage.error(String(e));
        }
      }
    }
    return;
  }
  try {
    if (value === "auto") {
      await api.nodeRequest(detail.value.id, "device.auto", {});
      ElMessage.success("已切换为自动选择，rpc-server 正在重启");
    } else {
      const [backend, idx] = value.split(":");
      await api.nodeRequest(detail.value.id, "device.set", {
        backend,
        index: Number(idx),
      });
      ElMessage.success(`已切换至 ${backend}#${idx}，rpc-server 正在重启`);
    }
  } catch (e) {
    ElMessage.error(String(e));
  }
}

function currentDetailDevice(): string {
  const c = detailGpu.value?.choice;
  const devs = detailGpu.value?.devices || [];
  if (!c?.pinned || !c.backend) return "auto";
  const norm = (x: string) => x.toLowerCase().replace(/[^a-z0-9]/g, "");
  const m = c.adapter
    ? devs.find(
        (d) =>
          d.backend === c.backend &&
          (norm(d.name).includes(norm(c.adapter!.name)) ||
            norm(c.adapter!.name).includes(norm(d.name))),
      )
    : undefined;
  const fallback = m || (!c.adapter ? devs.find((d) => d.backend === c.backend) : undefined);
  return fallback ? `${fallback.backend}:${fallback.index}` : "auto";
}

// —— 节点 CUDA 可选组件（逐台授权/下载/转发；状态由节点运行时探测） ——
const detailCuda = ref<CudaStatus | null>(null);
const detailCudaError = ref("");
const detailCudaAt = ref<number | null>(null);
let detailCudaSeq = 0;
const detailCudaPct = computed(() => {
  const t = detailCuda.value?.task;
  if (!t || !t.total) return 0;
  return Math.min(99.99, (t.bytes / t.total) * 100);
});

async function loadDetailCuda(n: NodeView) {
  const id = n.id;
  const seq = ++detailCudaSeq;
  if (!n.online) {
    detailCudaError.value = "节点离线：以下为最后已知数据（可能过期）。节点重连后会原地恢复刷新。";
    return;
  }
  try {
    const r = (await api.nodeRequest(id, "cuda.status", {})) as CudaStatus;
    if (detailId.value !== id || seq !== detailCudaSeq) return;
    detailCuda.value = r;
    detailCudaError.value = "";
    detailCudaAt.value = Date.now();
  } catch (e) {
    if (detailId.value !== id || seq !== detailCudaSeq) return;
    const msg = String(e);
    detailCudaError.value =
      msg.includes("未知指令") || msg.toLowerCase().includes("unknown")
        ? "节点版本过旧，不支持 CUDA 组件管理。请先在「更新」中升级该节点到新版。"
        : `读取节点 CUDA 状态失败：${msg}（保留最后已知数据）`;
  }
}

async function toggleCudaPermission(v: boolean) {
  if (!detail.value) return;
  const id = detail.value.id;
  try {
    const r = (await api.nodeRequest(id, "cuda.permission.set", {
      allowed: v,
    })) as CudaStatus;
    if (detailId.value !== id) return;
    detailCuda.value = r;
    ElMessage.success(
      v ? "已允许该节点下载 CUDA 组件（仅授权，不会自动下载）" : "已禁止下载（进行中的任务会取消并保留断点）",
    );
  } catch (e) {
    ElMessage.error(String(e));
  }
}

async function nodeCudaDownload() {
  if (!detail.value || !detailCuda.value?.manifest) return;
  const m = detailCuda.value.manifest;
  try {
    await ElMessageBox.confirm(
      "由节点「" +
        detail.value.hostname +
        "」自行下载 CUDA 组件：" +
        NL +
        "预计下载 " +
        fmtBytes(m.size) +
        "，安装占用约 " +
        fmtBytes(m.install_bytes) +
        "。" +
        NL +
        (detailCuda.value.download_allowed
          ? "该节点已授权下载。"
          : "该节点尚未授权下载，请先打开「允许下载 CUDA」。") +
        NL + NL +
        "只有这次点击会触发下载，不会自动重试。",
      "节点下载并安装 CUDA",
      { confirmButtonText: "开始下载", cancelButtonText: "取消", type: "warning" },
    );
  } catch {
    return;
  }
  try {
    await api.nodeRequest(detail.value.id, "cuda.download", { component_id: m.id });
    ElMessage.success("节点已开始下载（可关闭此窗口，任务在节点后台继续）");
    loadDetailCuda(detail.value);
  } catch (e) {
    ElMessage.error(String(e));
  }
}

async function relayCudaToNode() {
  if (!detail.value) return;
  try {
    await ElMessageBox.confirm(
      "由主控下载并转发给节点「" +
        detail.value.hostname +
        "」？" +
        NL + NL +
        "适用于节点无法访问下载源的内网环境。主控会先校验组件包，再经加密控制通道分块传输；" +
        "节点会重新计算 SHA-256 并做运行时探测。传输同样需要目标节点的下载许可。",
      "主控代下并转发",
      { confirmButtonText: "开始", cancelButtonText: "取消", type: "warning" },
    );
    const msg = await api.cudaRelayToNode(detail.value.id);
    ElMessage.success(msg);
    loadDetailCuda(detail.value);
  } catch (e) {
    if (String(e) !== "cancel" && String(e) !== "close") ElMessage.error(String(e));
  }
}

async function cancelNodeCuda() {
  if (!detail.value) return;
  try {
    const r = (await api.nodeRequest(detail.value.id, "cuda.cancel", {})) as { message?: string };
    ElMessage.success(r.message || "已请求取消");
    loadDetailCuda(detail.value);
  } catch (e) {
    ElMessage.error(String(e));
  }
}

async function activateNodeCuda() {
  if (!detail.value) return;
  try {
    const r = (await api.nodeRequest(detail.value.id, "cuda.activate", {})) as { message?: string };
    ElMessage.success(r.message || "已激活");
    loadDetailCuda(detail.value);
  } catch (e) {
    ElMessage.error(String(e));
  }
}

async function removeNodeCuda() {
  if (!detail.value) return;
  try {
    await ElMessageBox.confirm(
      `移除节点「${detail.value.hostname}」上的 CUDA 组件文件？CPU/Vulkan 推理不受影响，组件包缓存保留。`,
      "移除节点 CUDA 组件",
      { type: "warning", confirmButtonText: "移除", cancelButtonText: "取消" },
    );
    const r = (await api.nodeRequest(detail.value.id, "cuda.remove", {})) as { message?: string };
    ElMessage.success(r.message || "已移除");
    loadDetailCuda(detail.value);
  } catch (e) {
    if (String(e) !== "cancel" && String(e) !== "close") ElMessage.error(String(e));
  }
}

async function restartNodeRpc() {
  if (!detail.value) return;
  try {
    await api.nodeRequest(detail.value.id, "rpc.restart", {});
    ElMessage.success("节点 rpc-server 已重启，CUDA 组件将在此后生效");
    loadDetailCuda(detail.value);
  } catch (e) {
    ElMessage.error(String(e));
  }
}

// —— 诊断结论摘要（评审 #10：先给原因与下一步，原始 JSON 可展开） ——
const diagDialog = ref(false);
const diagText = ref("");
const diagSummaryText = ref("");
const diagHostname = ref("");
const diagLoading = ref(false);

function diagSummary(d: Record<string, unknown>): string {
  const cb = String(d.compute_backend || "");
  const ve = (d.vulkan_env || {}) as {
    loader_present?: boolean;
    intel_icd?: boolean;
    icds?: string[];
    gpu_name?: string;
    gpu_driver_version?: string;
  };
  const lines: string[] = [];
  if (backendOk(cb)) {
    lines.push(`✅ GPU 正在参与计算（${cb}）`);
  } else {
    lines.push(`❌ 当前回退 CPU 计算（${cb || "未知"}）`);
    if (ve.loader_present === false) {
      lines.push("结论：系统缺 Vulkan loader → 升级 Windows 或安装系统更新");
    } else if (!ve.icds || ve.icds.length === 0) {
      lines.push(
        "结论：显卡驱动缺 Vulkan 组件（ICD 未注册）→ 安装显卡厂商官方完整驱动后重启这台电脑",
      );
    } else {
      lines.push(
        "结论：驱动有 Vulkan ICD 但 rpc-server 枚举失败 → 查看下方 rpc 日志中 ggml_vulkan 行，或更新驱动",
      );
    }
  }
  lines.push(`显卡：${ve.gpu_name || d.gpu_detected ? String(ve.gpu_name || "（见下方原始数据）") : "?"}`);
  lines.push(`驱动版本：${ve.gpu_driver_version || "未知"}`);
  lines.push(
    `Vulkan loader：${ve.loader_present ? "在" : "缺"} · 已注册 ICD：${ve.icds?.length ?? "?"} 个`,
  );
  lines.push(`管理员权限：${d.is_admin ? "已提权 ✓" : "未提权（重启被控端可获得）"}`);
  lines.push(`被控版本：v${d.version || "?"}`);
  return lines.join("\n");
}

async function pullDiag(n: NodeView) {
  diagHostname.value = n.hostname;
  diagLoading.value = true;
  diagDialog.value = true;
  try {
    const d = (await api.nodeRequest(n.id, "diag.collect", {})) as Record<string, unknown>;
    diagSummaryText.value = diagSummary(d);
    diagText.value = JSON.stringify(d, null, 2);
  } catch (e) {
    diagSummaryText.value = "";
    diagText.value = `拉取失败：${e}`;
  } finally {
    diagLoading.value = false;
  }
}
const detailOpen = computed({
  get: () => !!detail.value,
  set: (v: boolean) => {
    if (!v) {
      stopCudaPoll();
      detailId.value = null;
      detailGpu.value = null;
      detailCuda.value = null;
      detailCudaError.value = "";
      detailCudaAt.value = null;
      detailGpuError.value = "";
      detailGpuAt.value = null;
      detailAutostart.value = null;
    }
  },
});

async function copyDiag() {
  try {
    await navigator.clipboard.writeText(
      diagSummaryText.value + "\n\n--- 原始数据 ---\n" + diagText.value,
    );
    ElMessage.success("已复制摘要与原始数据");
  } catch {
    ElMessage.warning("复制失败，请手动选择文本复制");
  }
}

function cpuText(n: NodeView): string {
  return n.cpu_pct != null ? `${n.cpu_pct.toFixed(0)}%` : "-";
}
function memText(n: NodeView): string {
  if (n.mem_total_mb == null) return "-";
  const used = n.mem_used_mb != null ? `${n.mem_used_mb}` : "?";
  return `${used} / ${n.mem_total_mb} MB`;
}
function netText(n: NodeView): string {
  if (n.net_rx_bps == null && n.net_tx_bps == null) return "-";
  return `↓ ${fmtBps(n.net_rx_bps)} · ↑ ${fmtBps(n.net_tx_bps)}`;
}
function gpuUtilText(n: NodeView): string {
  if (n.gpu_kind === "integrated") return "—（核显无利用率接口）";
  if (n.gpu_util_pct == null) return "-";
  return `${n.gpu_util_pct}%`;
}
function gpuMemText(n: NodeView): string {
  if (n.gpu_kind === "integrated") return "共享（见显存列）";
  if (n.gpu_mem_used_mb == null) return "-";
  const total = n.vram_total_mb != null ? ` / ${n.vram_total_mb} MB` : "";
  return `${n.gpu_mem_used_mb} MB${total}`;
}
</script>

<template>
  <div class="page">
    <el-alert
      type="warning"
      :closable="false"
      title="安全提示：本工具仅限家庭/办公局域网内使用，严禁将相关端口暴露到公网（无鉴权协议，存在安全风险）。"
      style="margin-bottom: 12px"
    />

    <el-alert
      v-if="discoveryError"
      type="error"
      :closable="false"
      :title="discoveryError"
      style="margin-bottom: 12px"
    />

    <div class="toolbar">
      <el-button type="primary" @click="refresh" :loading="loading">刷新列表</el-button>
      <el-button @click="allowFirewall">重试放行主控端口（防火墙）</el-button>
      <span class="hint">被控端每 2 秒广播心跳，收到主控存在应答后会主动连接本机完成配对/控制。</span>
    </div>

    <el-table :data="nodes" style="width: 100%" v-loading="loading">
      <el-table-column label="状态" width="80">
        <template #default="{ row }">
          <span :class="['node-dot', row.online ? 'online' : 'offline']" />
          {{ row.online ? "在线" : "离线" }}
        </template>
      </el-table-column>
      <el-table-column prop="hostname" label="主机名" min-width="130" show-overflow-tooltip />
      <el-table-column label="GPU" min-width="170">
        <template #default="{ row }">
          {{ row.gpu || "未检测到" }}
          <el-tag v-if="row.gpu_kind === 'integrated'" size="small" type="info">核显</el-tag>
        </template>
      </el-table-column>
      <el-table-column label="计算后端" min-width="170">
        <template #default="{ row }">
          <span :style="backendOk(row.compute_backend) ? 'color: var(--el-color-success); font-weight: 600' : 'color: var(--el-color-danger)'">
            {{ row.compute_backend || "-" }}
          </span>
        </template>
      </el-table-column>
      <el-table-column label="参与推理" width="90">
        <template #default="{ row }">
          <el-switch
            v-if="row.paired"
            :model-value="row.enabled"
            inline-prompt
            active-text="参与"
            inactive-text="停用"
            @change="(v: boolean) => toggleEnabled(row, v)"
          />
          <span v-else class="hint">-</span>
        </template>
      </el-table-column>
      <el-table-column label="资源" min-width="150">
        <template #default="{ row }">
          CPU {{ cpuText(row) }} · 内存 {{ memText(row) }}
          <div class="hint">{{ netText(row) }}</div>
        </template>
      </el-table-column>
      <el-table-column label="操作" width="200" fixed="right">
        <template #default="{ row }">
          <el-button size="small" @click="openDetail(row)">详情</el-button>
          <el-button
            v-if="isUpdatable(row)"
            size="small"
            type="warning"
            plain
            :disabled="!row.online || !row.paired || updating"
            @click="pushUpdate(row)"
          >
            更新
          </el-button>
          <el-button v-if="row.paired" size="small" type="danger" plain @click="removeNode(row)">
            删除
          </el-button>
          <el-button
            v-if="!row.paired"
            size="small"
            type="primary"
            :disabled="!row.online"
            @click="startPair(row)"
          >
            配对
          </el-button>
        </template>
      </el-table-column>
    </el-table>

    <p class="hint" style="margin-top: 8px">
      IP / 版本 / 显存占用 / 网络速率 / rpc 启停 / 远程换卡 / 完整诊断都在「详情」里。
      参与推理开关停用的节点，主控下次启动推理时不会拨号它。
    </p>

    <!-- 导出被控端：添加一台电脑的第一步（评审 #4：入口放节点管理） -->
    <el-card shadow="never" style="margin-top: 14px">
      <template #header>
        <div class="head">
          <span>添加一台电脑（导出被控端安装包）</span>
          <el-button size="small" @click="refresh(true)">刷新记录</el-button>
        </div>
      </template>
      <p class="desc">
        生成自带主控地址与长期引导码的被控端安装包，拷到其他电脑双击安装即自动入网（无需输 PIN）。
        每个安装包独立引导码，可随时作废。
      </p>
      <el-button type="primary" @click="openExportDialog">导出被控端安装包…</el-button>

      <el-dialog v-model="exportDialog" title="导出被控端安装包" width="460px">
        <el-alert
          type="info"
          :closable="false"
          show-icon
          title="安装包会自动放行被控防火墙（仅允许本主控访问），并把引导码注入包内。"
          style="margin-bottom: 14px"
        />
        <el-input v-model="exportLabel" placeholder="备注（可选），如「机房 3 号机」" maxlength="60" />
        <template #footer>
          <el-button @click="exportDialog = false">取消</el-button>
          <el-button type="primary" :loading="exporting" @click="doExport">
            选择保存位置并导出
          </el-button>
        </template>
      </el-dialog>
    </el-card>

    <el-card shadow="never" style="margin-top: 14px">
      <template #header>导出记录（引导码）</template>
      <el-table v-if="tokens.length" :data="tokens" size="small">
        <el-table-column prop="label" label="备注" min-width="120">
          <template #default="{ row }">{{ row.label || "-" }}</template>
        </el-table-column>
        <el-table-column label="创建时间" min-width="150">
          <template #default="{ row }">{{ fmtTime(row.created_at) }}</template>
        </el-table-column>
        <el-table-column label="状态" width="90">
          <template #default="{ row }">
            <el-tag v-if="row.expires_at === 0" type="success" size="small">长期有效</el-tag>
            <el-tag v-else-if="row.expires_at * 1000 > Date.now()" size="small">未过期</el-tag>
            <el-tag v-else type="info" size="small">已过期</el-tag>
          </template>
        </el-table-column>
        <el-table-column label="已使用" width="150">
          <template #default="{ row }">
            {{ row.use_count }} 次{{ row.last_used_at ? ` · 最近 ${fmtTime(row.last_used_at)}` : "" }}
          </template>
        </el-table-column>
        <el-table-column label="操作" width="90">
          <template #default="{ row }">
            <el-button size="small" type="danger" plain @click="revokeToken(row)">作废</el-button>
          </template>
        </el-table-column>
      </el-table>
      <p v-else class="desc" style="text-align: center; padding: 10px 0">还没有导出记录</p>
    </el-card>

    <el-dialog v-model="detailOpen" title="节点详情" width="640px">
      <el-descriptions v-if="detail" :column="2" size="small" border>
        <el-descriptions-item label="主机名">{{ detail.hostname }}</el-descriptions-item>
        <el-descriptions-item label="IP">{{ detail.ip }}</el-descriptions-item>
        <el-descriptions-item label="GPU">{{ detail.gpu || "未检测到" }}</el-descriptions-item>
        <el-descriptions-item label="GPU 类型">{{ gpuKindLabel(detail.gpu_kind) || "-" }}</el-descriptions-item>
        <el-descriptions-item label="显存">{{ vramText(detail) }}</el-descriptions-item>
        <el-descriptions-item label="显存占用">{{ gpuMemText(detail) }}</el-descriptions-item>
        <el-descriptions-item label="GPU 利用率">{{ gpuUtilText(detail) }}</el-descriptions-item>
        <el-descriptions-item label="CPU 利用率">{{ cpuText(detail) }}</el-descriptions-item>
        <el-descriptions-item label="内存">{{ memText(detail) }}</el-descriptions-item>
        <el-descriptions-item label="网络">{{ netText(detail) }}</el-descriptions-item>
        <el-descriptions-item label="计算后端" :span="2">
          <span :style="detail.compute_backend?.startsWith('Vulkan: ') ? 'color: var(--el-color-success)' : 'color: var(--el-color-danger)'">
            {{ detail.compute_backend || "未知（等待 rpc 日志）" }}
          </span>
        </el-descriptions-item>
        <el-descriptions-item label="RPC 端口">{{ detail.rpc_port }}</el-descriptions-item>
        <el-descriptions-item label="版本">{{ detail.version }}</el-descriptions-item>        <el-descriptions-item label="在线状态">
          {{ detail.online ? "在线" : "离线（心跳超 7 秒）" }}
        </el-descriptions-item>
        <el-descriptions-item label="配对状态">
          {{ detail.paired ? "已配对" : "未配对" }}
        </el-descriptions-item>
        <el-descriptions-item label="登录自启" :span="2">
          <el-switch
            v-loading="detailAutostartLoading"
            :model-value="detailAutostart ?? false"
            :disabled="!detail.online || detailAutostart == null"
            active-text="登录 Windows 后自动运行（最高权限，静默无弹窗）"
            @change="(v: boolean) => toggleDetailAutostart(v)"
          />
        </el-descriptions-item>
      </el-descriptions>
      <p class="hint" style="margin-top: 10px">
        数据来自被控端心跳（每 2 秒刷新）。核显的显存为共享系统内存额度，无独立利用率接口（显示 —）。
        「计算后端」来自 rpc-server 日志：Vulkan 后有设备名 = GPU 在算；显示 CPU = 没在用 GPU。
      </p>
      <div style="margin-top: 10px; display: flex; align-items: center; gap: 8px; flex-wrap: wrap">
        <span class="hint" style="flex-shrink: 0">计算 GPU</span>
        <el-select
          v-loading="detailGpuLoading"
          :model-value="currentDetailDevice()"
          size="small"
          style="width: 340px"
          placeholder="等待 rpc 日志枚举设备…"
          @change="(v: string) => setDetailGpu(v)"
        >
          <el-option label="自动（专用显存优先，CUDA 优先）" value="auto" />
          <el-option
            v-if="detailCuda?.nvidia_device && !detailCuda?.installed"
            label="CUDA（节点未安装组件，选择后可下载）"
            value="cuda-missing"
          />
          <el-option
            v-for="d in detailGpu?.devices || []"
            :key="`${d.backend}:${d.index}`"
            :label="`${d.backend}#${d.index} · ${d.name}${d.vram_mb ? `（${d.vram_mb} MiB）` : ''}`"
            :value="`${d.backend}:${d.index}`"
          />
        </el-select>
        <span class="hint">
          保存物理显卡指纹，重排不串卡；被控端会自动重启 rpc-server
        </span>
      </div>
      <el-alert
        v-if="detailGpu?.choice?.pending_reason"
        type="warning"
        :closable="false"
        :title="`设备设置待确认：${detailGpu.choice.pending_reason}`"
        style="margin-top: 8px"
      />
      <el-alert
        v-if="detailGpuError"
        type="warning"
        :closable="false"
        :title="`${detailGpuError}${detailGpuAt ? '（最后成功 ' + fmtSample(detailGpuAt) + '）' : ''}`"
        style="margin-top: 8px"
      />
      <el-card shadow="never" style="margin-top: 12px">
        <template #header>
          <div style="display: flex; justify-content: space-between; align-items: center">
            <span>CUDA 组件（可选，逐节点独立管理）</span>
            <el-tag v-if="detailCuda?.installed" type="success" size="small">组件已安装</el-tag>
            <el-tag v-else type="info" size="small">未安装</el-tag>
          </div>
        </template>
        <el-alert
          v-if="detailCudaError"
          :type="detail.online ? 'error' : 'info'"
          :closable="false"
          :title="detailCudaError"
          :description="detailCudaAt ? `最后成功采样：${fmtSample(detailCudaAt)}` : ''"
        />
        <template v-else-if="detailCuda">
          <el-alert
            v-if="!detailCuda.nvidia_device"
            type="info"
            :closable="false"
            title="该节点未检测到 NVIDIA 显卡：不需要 CUDA 组件，CPU/Vulkan 可正常参与推理。"
          />
          <template v-else>
            <div
              style="display: flex; align-items: center; justify-content: space-between; margin-bottom: 8px"
            >
              <span class="hint">允许下载 CUDA（仅授予许可，不会自动下载；关闭会取消进行中的任务）</span>
              <el-switch
                :model-value="!!detailCuda.download_allowed"
                :disabled="!detail.online"
                @change="(v: boolean) => toggleCudaPermission(v)"
              />
            </div>
            <el-descriptions :column="2" size="small" border>
              <el-descriptions-item label="已授权下载">
                <el-tag :type="detailCuda.download_allowed ? 'success' : 'info'" size="small">
                  {{ detailCuda.download_allowed ? "已授权" : "未授权" }}
                </el-tag>
              </el-descriptions-item>
              <el-descriptions-item label="组件已安装">
                <el-tag :type="detailCuda.installed ? 'success' : 'info'" size="small">
                  {{ detailCuda.installed ? detailCuda.installed_id || "已安装" : "未安装" }}
                </el-tag>
              </el-descriptions-item>
              <el-descriptions-item label="驱动及设备可用">
                <el-tag :type="detailCuda.driver_present ? 'success' : 'warning'" size="small">
                  {{ detailCuda.driver_present ? "驱动已就绪" : "未检测到驱动（不安装驱动）" }}
                </el-tag>
              </el-descriptions-item>
              <el-descriptions-item label="本次实际使用 CUDA">
                <el-tag :type="detailCuda.actual_cuda ? 'success' : 'info'" size="small">
                  {{ detailCuda.actual_cuda ? "是" : "否（当前 CPU/Vulkan）" }}
                </el-tag>
              </el-descriptions-item>
              <el-descriptions-item label="NVIDIA 设备">
                {{ detailCuda.nvidia_name || "-" }}
              </el-descriptions-item>
              <el-descriptions-item label="组件版本">
                {{ detailCuda.manifest ? `${detailCuda.manifest.id} · CUDA ${detailCuda.manifest.cuda_version}` : "-" }}
              </el-descriptions-item>
              <el-descriptions-item label="预计下载 / 安装占用">
                {{ detailCuda.manifest ? `${fmtBytes(detailCuda.manifest.size)} / ${fmtBytes(detailCuda.manifest.install_bytes)}` : "-" }}
              </el-descriptions-item>
              <el-descriptions-item label="节点缓存 / 磁盘可用">
                {{ detailCuda.package_cached ? fmtBytes(detailCuda.cache_bytes) : "无缓存" }} /
                {{ fmtBytes(detailCuda.free_bytes) }}
              </el-descriptions-item>
            </el-descriptions>

            <div v-if="detailCuda.task?.active" style="margin-top: 8px">
              <div class="hint" style="margin-bottom: 4px">
                {{ detailCuda.task.state }} · {{ detailCuda.task.message }} ·
                {{ fmtBytes(detailCuda.task.bytes) }} / {{ fmtBytes(detailCuda.task.total) }} ·
                {{ fmtBytes(detailCuda.task.speed_bps) }}/s
              </div>
              <el-progress
                :percentage="detailCudaPct"
                :format="() => `${fmtPct(detailCudaPct, false)}%`"
              />
            </div>
            <p v-else-if="detailCuda.task?.message" class="hint">
              {{ detailCuda.task.state }}：{{ detailCuda.task.message }}
            </p>
            <p v-if="detailCuda.note" class="hint">{{ detailCuda.note }}</p>

            <div style="margin-top: 8px; display: flex; gap: 8px; flex-wrap: wrap">
              <el-button
                size="small"
                type="primary"
                :disabled="!detail.online || !detailCuda.download_allowed || !!detailCuda.task?.active"
                @click="nodeCudaDownload"
              >
                节点下载并安装
              </el-button>
              <el-button
                size="small"
                :disabled="!detail.online || !detailCuda.download_allowed || !!detailCuda.task?.active"
                @click="relayCudaToNode"
              >
                主控代下并转发
              </el-button>
              <el-button
                size="small"
                :disabled="!detail.online || !detailCuda.task?.active"
                @click="cancelNodeCuda"
              >
                取消
              </el-button>
              <el-button
                size="small"
                :disabled="!detail.online || !detailCuda.pending_activation || detailCuda.runtime_busy"
                @click="activateNodeCuda"
              >
                激活（需节点空闲）
              </el-button>
              <el-button
                size="small"
                type="danger"
                plain
                :disabled="!detail.online || !detailCuda.installed || detailCuda.runtime_busy"
                @click="removeNodeCuda"
              >
                移除此节点的 CUDA
              </el-button>
              <el-button size="small" :disabled="!detail.online" @click="restartNodeRpc">
                重启节点 RPC
              </el-button>
            </div>
            <p class="hint">
              下载完成 ≠ CUDA 可用：节点会校验 SHA-256、解压并做运行时探测；探测通过才算安装成功。
              推理运行中只下载不激活，避免中断模型。
            </p>
          </template>
        </template>
        <div v-else class="hint">正在读取节点 CUDA 状态…</div>
      </el-card>

      <div style="margin-top: 10px; display: flex; gap: 8px; flex-wrap: wrap">
        <el-button
          size="small"
          type="primary"
          plain
          :disabled="!detail.online"
          @click="pullDiag(detail)"
        >
          拉取完整诊断（rpc 日志 + 驱动探测）
        </el-button>
        <el-button size="small" :disabled="!detail.online" @click="rpcCtl(detail, 'rpc.start')">
          启动 rpc-server
        </el-button>
        <el-button size="small" :disabled="!detail.online" @click="rpcCtl(detail, 'rpc.stop')">
          停止 rpc-server
        </el-button>
      </div>
      <p class="hint" style="margin-top: 6px">
        rpc-server 的启停也可从本机被控端窗口操作；停用「参与推理」后主控启动推理时不会拨号该节点。
      </p>
    </el-dialog>

    <el-dialog v-model="diagDialog" :title="`「${diagHostname}」诊断`" width="720px">
      <div v-loading="diagLoading" style="min-height: 80px">
        <el-alert
          v-if="diagSummaryText"
          :type="diagSummaryText.includes('✅') ? 'success' : 'error'"
          :closable="false"
          :title="diagSummaryText.includes('✅') ? 'GPU 正常参与计算' : '当前回退 CPU 计算'"
          style="margin-bottom: 10px"
        />
        <pre v-if="diagSummaryText" class="diag-pre" style="white-space: pre-wrap">{{ diagSummaryText }}</pre>
        <details style="margin-top: 10px">
          <summary class="hint" style="cursor: pointer">展开原始诊断数据（供现场人员核查）</summary>
          <pre class="diag-pre" style="margin-top: 8px">{{ diagText || "等待数据…" }}</pre>
        </details>
      </div>
      <template #footer>
        <el-button @click="copyDiag">复制全部（含摘要）</el-button>
        <el-button type="primary" @click="diagDialog = false">关闭</el-button>
      </template>
    </el-dialog>

    <el-dialog v-model="pairDialog" title="配对进行中" width="440px" :close-on-click-modal="false">
      <div style="text-align: center">
        <div style="font-size: 40px; font-weight: 700; letter-spacing: 12px">{{ pin }}</div>
        <p style="color: var(--el-text-color-secondary); font-size: 13px">{{ pairMsg }}</p>
      </div>
      <template #footer>
        <el-button @click="cancelPair">取消配对</el-button>
      </template>
    </el-dialog>
    <el-dialog
      v-model="updateDialog"
      :title="`更新「${updateNode?.hostname}」`"
      width="440px"
      :close-on-click-modal="false"
    >
      <template v-if="updatePhase === 'pushing'">
        <el-progress
          :percentage="updateProgress.total ? Math.round((updateProgress.sent / updateProgress.total) * 100) : 0"
          :stroke-width="14"
          striped
          striped-flow
        />
        <p class="hint" style="margin-top: 10px">
          块 {{ updateProgress.sent }} / {{ updateProgress.total }} —— 全程静默，被控端无需任何操作
        </p>
      </template>
      <template v-else>
        <el-progress :percentage="100" :stroke-width="14" striped striped-flow status="warning" />
        <p class="hint" style="margin-top: 10px">
          推送完成，正在等待被控端完成安装并重新上线（自动覆盖安装，配对信息保留）…
        </p>
      </template>
    </el-dialog>
  </div>
</template>

<style scoped>
.toolbar {
  display: flex;
  align-items: center;
  gap: 8px;
  margin-bottom: 12px;
  flex-wrap: wrap;
}
.hint {
  color: var(--el-text-color-secondary);
  font-size: 12px;
}
.diag-pre {
  background: var(--el-fill-color-light);
  font-family: Consolas, monospace;
  font-size: 11.5px;
  line-height: 1.5;
  padding: 10px 12px;
  border-radius: 6px;
  max-height: 420px;
  overflow: auto;
  white-space: pre-wrap;
  word-break: break-all;
  margin: 0;
}
</style>
