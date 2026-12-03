<script setup lang="ts">
import { onActivated, onDeactivated, onMounted, onUnmounted, ref } from "vue";
import { ElMessage, ElMessageBox } from "element-plus";
import { api, listenEvent } from "../../api";
import type { NodeView } from "../../types";

const masterCache = ref<{ bytes: number; path: string; human: string } | null>(null);
const nodes = ref<NodeView[]>([]);
const nodeCache = ref<Record<string, string>>({});
const busy = ref<Record<string, boolean>>({});
const masterAt = ref<number | null>(null);
const nodesAt = ref<number | null>(null);
const nodeAt = ref<Record<string, number>>({});
let refreshInFlight: Promise<void> | null = null;

async function refresh() {
  if (refreshInFlight) return refreshInFlight;
  refreshInFlight = (async () => {
    try {
      const [mc, ns] = await Promise.all([api.masterCacheInfo(), api.getNodes()]);
      masterCache.value = mc;
      masterAt.value = Date.now();
      nodes.value = ns.filter((n) => n.paired);
      nodesAt.value = Date.now();
    } catch (e) {
      ElMessage.error(`刷新失败：${e}`);
    } finally {
      refreshInFlight = null;
    }
  })();
  return refreshInFlight;
}

async function refreshOnlineCaches(concurrency = 3) {
  const list = nodes.value.filter((n) => n.online);
  let idx = 0;
  const worker = async () => {
    while (idx < list.length) {
      const n = list[idx++];
      await refreshNodeCache(n, true);
    }
  };
  await Promise.all(Array.from({ length: Math.min(concurrency, list.length) }, worker));
}

async function refreshNodeCache(n: NodeView, silent = false) {
  if (!n.online) {
    if (!silent) ElMessage.warning(`节点「${n.hostname}」离线，无法查询`);
    return;
  }
  busy.value = { ...busy.value, [n.id]: true };
  try {
    const res = (await api.nodeRequest(n.id, "cache.info", {})) as { bytes: number };
    nodeCache.value = {
      ...nodeCache.value,
      [n.id]: fmt(res.bytes),
    };
    nodeAt.value = { ...nodeAt.value, [n.id]: Date.now() };
  } catch (e) {
    if (!silent) ElMessage.error(`查询「${n.hostname}」缓存失败：${e}`);
  } finally {
    busy.value = { ...busy.value, [n.id]: false };
  }
}

function fmtSample(ts: number | null | undefined): string {
  return ts ? new Date(ts).toLocaleTimeString("zh-CN") : "";
}

function fmt(n: number): string {
  if (n >= 1024 ** 3) return (n / 1024 ** 3).toFixed(2) + " GB";
  if (n >= 1024 ** 2) return (n / 1024 ** 2).toFixed(1) + " MB";
  return n + " B";
}

async function clearMaster() {
  try {
    await ElMessageBox.confirm(
      "清理主控本地 rpc 缓存目录？清理后下次启动模型需重新向被控端传输权重。",
      "清理主控缓存",
      { type: "warning" },
    );
    const msg = await api.clearMasterCache();
    ElMessage.success(msg);
    refresh();
  } catch (e) {
    if (e !== "cancel" && String(e) !== "cancel") ElMessage.error(String(e));
  }
}

async function clearNode(n: NodeView) {
  try {
    await ElMessageBox.confirm(
      `清理被控端「${n.hostname}」的 rpc 缓存？清理后下次启动需重新传输模型层。`,
      "清理被控缓存",
      { type: "warning" },
    );
    busy.value = { ...busy.value, [n.id]: true };
    const msg = await api.clearNodeCache(n.id);
    ElMessage.success(`「${n.hostname}」：${msg}`);
    nodeCache.value = { ...nodeCache.value, [n.id]: "0 B" };
  } catch (e) {
    if (String(e) !== "cancel") ElMessage.error(String(e));
  } finally {
    busy.value = { ...busy.value, [n.id]: false };
  }
}

async function clearAllNodes() {
  try {
    await ElMessageBox.confirm(
      "清理全部已配对被控端的 rpc 缓存？",
      "清理全部被控缓存",
      { type: "warning" },
    );
    let ok = 0;
    let failed = 0;
    const offline = nodes.value.filter((x) => !x.online).length;
    for (const n of nodes.value.filter((x) => x.online)) {
      try {
        await api.clearNodeCache(n.id);
        ok += 1;
        nodeCache.value = { ...nodeCache.value, [n.id]: "0 B" };
        nodeAt.value = { ...nodeAt.value, [n.id]: Date.now() };
      } catch (e) {
        failed += 1;
        ElMessage.error(`「${n.hostname}」清理失败：${e}`);
      }
    }
    ElMessage.success(`批量清理完成：成功 ${ok} 台，失败 ${failed} 台，离线跳过 ${offline} 台`);
    refresh();
  } catch {
    /* 取消 */
  }
}

// —— 导出功能已移至「节点管理」页（评审 #4：添加电脑的入口应在节点列表） ——

let isActive = false;
let unlistenNodes: (() => void) | null = null;
const onWinFocus = () => {
  if (isActive) {
    refresh();
    refreshOnlineCaches();
  }
};
onMounted(() => {
  refresh();
  window.addEventListener("focus", onWinFocus);
  listenEvent("nodes-changed", (list) => {
    if (!isActive) return;
    const wasOnline = new Set(nodes.value.filter((n) => n.online).map((n) => n.id));
    const next = (list as NodeView[]).filter((n) => n.paired);
    nodes.value = next;
    nodesAt.value = Date.now();
    // 节点新上线：只补查该节点的缓存，不整批重扫
    for (const n of next) {
      if (n.online && !wasOnline.has(n.id)) refreshNodeCache(n, true);
    }
  }).then((u) => (unlistenNodes = u));
});
onActivated(() => {
  isActive = true;
  refresh();
  refreshOnlineCaches();
});
onDeactivated(() => {
  isActive = false;
});
onUnmounted(() => {
  unlistenNodes?.();
  unlistenNodes = null;
  window.removeEventListener("focus", onWinFocus);
});
</script>

<template>
  <div class="page">
    <el-alert
      type="warning"
      :closable="false"
      title="清理缓存后，下次启动模型时权重需重新通过网络传输到各节点（首次启动会明显变慢）。"
      style="margin-bottom: 14px"
    />

    <el-row :gutter="16">
      <el-col :span="10">
        <el-card shadow="never">
          <template #header>主控本地缓存</template>
          <div class="cache-path">{{ masterCache?.path || "-" }}</div>
          <div class="cache-size">占用：{{ masterCache?.human || "-" }}</div>
          <div class="hint">最后采样：{{ masterAt ? new Date(masterAt).toLocaleString("zh-CN") : "尚未成功" }}</div>
          <div style="margin-top: 12px">
            <el-button type="danger" plain @click="clearMaster">清理主控缓存</el-button>
            <el-button @click="refresh">刷新</el-button>
          </div>
        </el-card>
      </el-col>
      <el-col :span="14">
        <el-card shadow="never">
          <template #header>
            <div class="head">
              <span>被控端缓存</span>
              <el-button size="small" @click="clearAllNodes" :disabled="!nodes.some((n) => n.online)">
                清理全部在线被控
              </el-button>
            </div>
          </template>
          <el-table :data="nodes" size="small">
            <el-table-column prop="hostname" label="节点" min-width="120" />
            <el-table-column label="状态" width="80">
              <template #default="{ row }">
                <span :class="['node-dot', row.online ? 'online' : 'offline']" />
                {{ row.online ? "在线" : "离线" }}
              </template>
            </el-table-column>
            <el-table-column label="缓存占用" min-width="110">
              <template #default="{ row }">
                {{ nodeCache[row.id] || "未查询" }}
                <div v-if="nodeAt[row.id]" class="hint">
                  {{ fmtSample(nodeAt[row.id]) }}{{ row.online ? "" : "（离线，可能过期）" }}
                </div>
              </template>
            </el-table-column>
            <el-table-column label="操作" width="170">
              <template #default="{ row }">
                <el-button
                  size="small"
                  :loading="busy[row.id]"
                  :disabled="!row.online"
                  @click="refreshNodeCache(row)"
                >
                  查询
                </el-button>
                <el-button
                  size="small"
                  type="danger"
                  plain
                  :disabled="!row.online || busy[row.id]"
                  @click="clearNode(row)"
                >
                  清理
                </el-button>
              </template>
            </el-table-column>
          </el-table>
        </el-card>
      </el-col>
    </el-row>

    <el-alert
      type="info"
      :closable="false"
      title="导出被控端安装包已移至「节点管理」页——添加一台电脑的入口就在节点列表下方。"
      style="margin-bottom: 14px"
    />
  </div>
</template>

<style scoped>
.cache-path {
  font-family: Consolas, monospace;
  font-size: 12px;
  color: var(--el-text-color-secondary);
  word-break: break-all;
}
.cache-size {
  font-size: 15px;
  margin-top: 6px;
}
.head {
  display: flex;
  justify-content: space-between;
  align-items: center;
}
.desc {
  color: var(--el-text-color-secondary);
  font-size: 13px;
}
</style>
