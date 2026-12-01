<script setup lang="ts">
import { computed, onMounted, onUnmounted, ref } from "vue";
import { ElMessage, ElMessageBox } from "element-plus";
import { api, listenEvent } from "../../api";
import { fmtBps, gpuKindLabel } from "../../types";
import type { NodeView, PinInfo } from "../../types";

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

async function refresh(silent = false) {
  if (!silent) loading.value = true;
  try {
    nodes.value = await api.getNodes();
    if (!masterVersion.value) {
      masterVersion.value = (await api.getMasterInfo()).version;
    }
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
const detailGpu = ref<{ devices: { index: number; name: string }[]; current: number } | null>(null);
const detailGpuLoading = ref(false);

async function loadDetailGpu(n: NodeView) {
  detailGpu.value = null;
  detailGpuLoading.value = true;
  try {
    detailGpu.value = (await api.nodeRequest(n.id, "gpu.list", {})) as {
      devices: { index: number; name: string }[];
      current: number;
    };
  } catch {
    detailGpu.value = null;
  } finally {
    detailGpuLoading.value = false;
  }
}

async function setDetailGpu(index: number) {
  if (!detail.value) return;
  try {
    await api.nodeRequest(detail.value.id, "gpu.set", { index });
    ElMessage.success(
      index >= 0
        ? `已切换到 Vulkan#${index}，rpc-server 正在重启`
        : "已切换为自动选择，rpc-server 正在重启",
    );
  } catch (e) {
    ElMessage.error(String(e));
  }
}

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
      `向「${n.hostname}」推送 v${masterVersion.value} 被控端更新？\n\n推送完成后被控端会弹出管理员确认框（UAC），确认后自动完成安装并重启；配对信息与设置会保留。`,
      "推送更新",
      { type: "warning" },
    );
  } catch {
    return;
  }
  updateNode.value = n;
  updateProgress.value = { sent: 0, total: 0 };
  updateDialog.value = true;
  updating.value = true;
  try {
    const msg = await api.pushAgentUpdate(n.id);
    ElMessage.success(msg);
    updateDialog.value = false;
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

onMounted(async () => {
  await refresh();
  // 轮询兜底（事件在某些环境下不可靠）
  pollTimer = window.setInterval(() => refresh(true), 2000);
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

onUnmounted(() => {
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

// 详情弹窗
const detail = ref<NodeView | null>(null);

function openDetail(n: NodeView) {
  detail.value = n;
  loadDetailGpu(n);
}
const detailOpen = computed({
  get: () => !!detail.value,
  set: (v: boolean) => {
    if (!v) detail.value = null;
  },
});

// 远程诊断
const diagDialog = ref(false);
const diagText = ref("");
const diagHostname = ref("");
const diagLoading = ref(false);

async function pullDiag(n: NodeView) {
  diagHostname.value = n.hostname;
  diagLoading.value = true;
  diagDialog.value = true;
  try {
    const d = (await api.nodeRequest(n.id, "diag.collect", {})) as Record<string, unknown>;
    diagText.value = JSON.stringify(d, null, 2);
  } catch (e) {
    diagText.value = `拉取失败：${e}`;
  } finally {
    diagLoading.value = false;
  }
}

async function copyDiag() {
  try {
    await navigator.clipboard.writeText(diagText.value);
    ElMessage.success("已复制到剪贴板");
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
      <el-table-column prop="hostname" label="主机名" min-width="120" />
      <el-table-column prop="ip" label="IP" width="120" />
      <el-table-column label="GPU" min-width="160">
        <template #default="{ row }">
          {{ row.gpu || "未检测到" }}
          <el-tag v-if="row.gpu_kind === 'integrated'" size="small" type="info">核显</el-tag>
        </template>
      </el-table-column>
      <el-table-column label="显存" min-width="130">
        <template #default="{ row }">{{ vramText(row) }}</template>
      </el-table-column>
      <el-table-column label="CPU" width="70">
        <template #default="{ row }">{{ cpuText(row) }}</template>
      </el-table-column>
      <el-table-column label="内存" min-width="120">
        <template #default="{ row }">{{ memText(row) }}</template>
      </el-table-column>
      <el-table-column label="GPU 利用率" width="90">
        <template #default="{ row }">{{ gpuUtilText(row) }}</template>
      </el-table-column>
      <el-table-column label="网络" min-width="130">
        <template #default="{ row }">{{ netText(row) }}</template>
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
      <el-table-column prop="version" label="版本" width="70" />
      <el-table-column label="配对" width="90">
        <template #default="{ row }">
          <el-tag v-if="row.paired" type="success">已配对</el-tag>
          <el-tag v-else type="info">未配对</el-tag>
        </template>
      </el-table-column>
      <el-table-column label="操作" width="220" fixed="right">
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
          <el-button
            v-if="!row.paired"
            size="small"
            type="primary"
            :disabled="!row.online"
            @click="startPair(row)"
          >
            配对
          </el-button>
          <el-button v-if="row.paired" size="small" type="danger" plain @click="removeNode(row)">
            删除
          </el-button>
        </template>
      </el-table-column>
    </el-table>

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
          <span :style="detail.compute_backend?.includes('Vulkan') ? 'color: var(--el-color-success)' : ''">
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
      </el-descriptions>
      <p class="hint" style="margin-top: 10px">
        数据来自被控端心跳（每 2 秒刷新）。核显的显存为共享系统内存额度，无独立利用率接口（显示 —）。
        「计算后端」来自 rpc-server 日志：Vulkan 后有设备名 = GPU 在算；显示 CPU = 没在用 GPU。
      </p>
      <div style="margin-top: 10px; display: flex; align-items: center; gap: 8px; flex-wrap: wrap">
        <span class="hint" style="flex-shrink: 0">计算 GPU</span>
        <el-select
          v-loading="detailGpuLoading"
          :model-value="detailGpu?.current ?? -1"
          size="small"
          style="width: 300px"
          placeholder="等待 rpc 日志枚举设备…"
          @change="(v: number) => setDetailGpu(v)"
        >
          <el-option label="自动（性能优先，专用显存大的优先）" :value="-1" />
          <el-option
            v-for="d in detailGpu?.devices || []"
            :key="d.index"
            :label="`Vulkan#${d.index} · ${d.name}`"
            :value="d.index"
          />
        </el-select>
        <span class="hint">多显卡机器选独显；被控端会自动重启 rpc-server</span>
      </div>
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

    <el-dialog v-model="diagDialog" :title="`「${diagHostname}」诊断信息`" width="720px">
      <div v-loading="diagLoading" style="min-height: 80px">
        <pre class="diag-pre">{{ diagText || "等待数据…" }}</pre>
      </div>
      <template #footer>
        <el-button @click="copyDiag">复制全部</el-button>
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
      :title="`正在推送更新到「${updateNode?.hostname}」`"
      width="440px"
      :close-on-click-modal="false"
    >
      <el-progress
        :percentage="updateProgress.total ? Math.round((updateProgress.sent / updateProgress.total) * 100) : 0"
        :stroke-width="14"
        striped
        striped-flow
      />
      <p class="hint" style="margin-top: 10px">
        块 {{ updateProgress.sent }} / {{ updateProgress.total }} ——
        推送完成后被控端会弹出管理员确认框（UAC），确认后自动安装并重启。
      </p>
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
