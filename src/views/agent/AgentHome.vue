<script setup lang="ts">
import { computed, onMounted, onUnmounted, ref } from "vue";
import { ElMessage, ElMessageBox } from "element-plus";
import { api } from "../../api";
import { fmtBytes, type AgentStatusView } from "../../types";

const st = ref<AgentStatusView | null>(null);
const pin = ref("");
const submitting = ref(false);
const manualIp = ref("");
const manualPort = ref(47891);

const hintText = computed(() => {
  const h = st.value?.addr_hint;
  return h ? `${h.ip}:${h.port}` : "无（等待广播发现）";
});
const presenceText = computed(() => {
  const s = st.value?.last_presence_s_ago;
  return s == null ? "尚未收到主控应答" : `${s} 秒前`;
});
const lastConnErrorText = computed(() => {
  const e = st.value?.last_conn_error;
  if (!e) return "";
  return `${new Date(e[0]).toLocaleString()} · ${e[1]}`;
});

function masterLabel(m: { master_id: string; ip: string; port: number }): string {
  return `${m.master_id.slice(0, 8)}… @ ${m.ip}:${m.port}`;
}
function candidateLabel(c: { ip: string; port: number; source: string; failures: number }): string {
  return `${c.ip}:${c.port} · ${c.source}（失败 ${c.failures} 次）`;
}

async function saveMasterAddr() {
  const ip = manualIp.value.trim();
  if (!ip) {
    ElMessage.warning("请输入主控电脑的 IP（可在主控台状态页看到）");
    return;
  }
  try {
    ElMessage.success(await api.setAgentMasterAddr(ip, manualPort.value));
    refresh();
  } catch (e) {
    ElMessage.error(String(e));
  }
}

async function clearMasterAddr() {
  try {
    ElMessage.success(await api.clearAgentMasterAddr());
    manualIp.value = "";
    refresh();
  } catch (e) {
    ElMessage.error(String(e));
  }
}

function openLogDir() {
  api.openAgentLogDir().catch((e) => ElMessage.error(String(e)));
}

async function copyDiag() {
  try {
    const d = await api.agentDiag();
    await navigator.clipboard.writeText(JSON.stringify(d, null, 2));
    ElMessage.success("诊断信息已复制（含连接候选与最近连接日志）");
  } catch (e) {
    ElMessage.error(`复制失败：${e}`);
  }
}

const paired = computed(() => !!st.value?.paired);

async function refresh() {
  try {
    st.value = await api.agentStatus();
  } catch {
    /* 忽略瞬时错误 */
  }
}

async function submitPin() {
  const p = pin.value.trim();
  if (p.length !== 6) {
    ElMessage.warning("请输入主控显示的 6 位 PIN");
    return;
  }
  submitting.value = true;
  try {
    const msg = await api.submitPairPin(p);
    ElMessage.success(msg);
    pin.value = "";
  } catch (e) {
    ElMessage.error(String(e));
  } finally {
    submitting.value = false;
  }
}

async function unpair() {
  try {
    await ElMessageBox.confirm(
      "解除配对后本机将退出主控的节点列表，需重新输入 PIN 才能入网。确定？",
      "解除配对",
      { type: "warning" },
    );
    const msg = await api.unpair();
    ElMessage.success(msg);
    refresh();
  } catch {
    /* 取消 */
  }
}

async function restartRpc() {
  try {
    const msg = await api.rpcRestart();
    ElMessage.success(msg);
    refresh();
  } catch (e) {
    ElMessage.error(String(e));
  }
}

async function stopRpc() {
  try {
    const msg = await api.rpcStop();
    ElMessage.success(msg);
    refresh();
  } catch (e) {
    ElMessage.error(String(e));
  }
}

async function clearCache() {
  try {
    await ElMessageBox.confirm(
      "清理本机 rpc 权重缓存？清理后下次加入推理时需重新传输。",
      "清理缓存",
      { type: "warning" },
    );
    const msg = await api.clearAgentCache();
    ElMessage.success(msg);
    refresh();
  } catch {
    /* 取消 */
  }
}

function openCache() {
  api.openAgentCacheDir().catch((e) => ElMessage.error(String(e)));
}

async function toggleAutostart(v: boolean) {
  try {
    const on = await api.agentAutostartSet(v);
    ElMessage.success(on ? "已开启开机自启" : "已关闭开机自启");
    refresh();
  } catch (e) {
    ElMessage.error(String(e));
  }
}

async function setGpuDevice(value: string) {
  try {
    if (value === "auto") {
      ElMessage.success(await api.setAgentDeviceAuto());
    } else {
      const [backend, idx] = value.split(":");
      ElMessage.success(await api.setAgentDevice(backend, Number(idx)));
    }
    refresh();
  } catch (e) {
    ElMessage.error(String(e));
  }
}

function currentDeviceValue(): string {
  const c = st.value?.device_choice;
  const devs = st.value?.devices || [];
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

async function setComputeMode(mode: number) {
  try {
    ElMessage.success(await api.setAgentComputeMode(mode));
    refresh();
  } catch (e) {
    ElMessage.error(String(e));
  }
}

const COMPUTE_MODES = [
  { label: "自动（按硬件能力推荐）", value: 0 },
  { label: "CPU 计算（不用显卡）", value: 1 },
  { label: "GPU 计算（自动 CUDA/Vulkan）", value: 2 },
];

let timer: number | undefined;
onMounted(() => {
  refresh();
  timer = window.setInterval(refresh, 2000);
});
onUnmounted(() => {
  if (timer) window.clearInterval(timer);
});
</script>

<template>
  <div class="page">
    <div class="head">
      <div>
        <div class="title">LLM 被控端</div>
        <div class="sub">
          {{ st?.hostname }} · {{ st?.version }}
          <el-tag v-if="paired" type="success" style="margin-left: 8px">已配对</el-tag>
          <el-tag v-else type="warning" style="margin-left: 8px">未配对</el-tag>
        </div>
      </div>
      <span :class="['node-dot', st?.rpc_running ? 'online' : 'offline']" style="transform: scale(1.6)" />
    </div>

    <!-- 连接诊断：广播/发现/候选/最近错误/手动主控地址 -->
    <el-card shadow="never" style="margin-top: 14px">
      <template #header>
        <div style="display: flex; justify-content: space-between; align-items: center">
          <span>连接诊断</span>
          <el-tag :type="st?.ctl_connected ? 'success' : 'warning'" size="small">
            {{ st?.ctl_connected ? "控制通道已连接" : "控制通道未连接" }}
          </el-tag>
        </div>
      </template>
      <el-descriptions :column="2" size="small" border>
        <el-descriptions-item label="本机 IP">
          {{ (st?.ips || []).join(", ") || "-" }}
        </el-descriptions-item>
        <el-descriptions-item label="广播目标">
          {{ (st?.broadcast_targets || []).join(", ") || "等待心跳启动" }}
        </el-descriptions-item>
        <el-descriptions-item label="指定主控地址">{{ hintText }}</el-descriptions-item>
        <el-descriptions-item label="最近主控应答">{{ presenceText }}</el-descriptions-item>
        <el-descriptions-item label="已发现主控" :span="2">
          <div v-for="m in st?.discovered_masters || []" :key="m.master_id">
            {{ masterLabel(m) }}
          </div>
          <span v-if="!(st?.discovered_masters || []).length" class="hint">
            无。若两台电脑能 ping 通，最常见原因是主控端防火墙未放行入站 UDP 47890（广播应答），
            或两台电脑不在同一子网/VLAN（广播跨不过路由器）。
          </span>
        </el-descriptions-item>
        <el-descriptions-item label="连接候选" :span="2">
          <div v-for="(c, i) in st?.master_candidates || []" :key="i">{{ candidateLabel(c) }}</div>
          <span v-if="!(st?.master_candidates || []).length" class="hint">
            暂无候选：等待广播发现，或在下方手动填写主控 IP。
          </span>
        </el-descriptions-item>
      </el-descriptions>

      <el-alert
        v-if="lastConnErrorText"
        type="error"
        :closable="false"
        :title="`最近连接错误：${lastConnErrorText}`"
        style="margin-top: 10px"
      />

      <div style="display: flex; align-items: center; gap: 8px; flex-wrap: wrap; margin-top: 12px">
        <el-input
          v-model="manualIp"
          placeholder="主控 IP，例如 192.168.1.10"
          size="small"
          style="width: 220px"
          @keyup.enter="saveMasterAddr"
        />
        <el-input-number
          v-model="manualPort"
          :min="1"
          :max="65535"
          size="small"
          controls-position="right"
          style="width: 130px"
        />
        <el-button type="primary" size="small" @click="saveMasterAddr">保存并重连</el-button>
        <el-button size="small" @click="clearMasterAddr">清除手动地址</el-button>
        <el-button size="small" @click="openLogDir">打开日志目录</el-button>
        <el-button size="small" @click="copyDiag">复制诊断</el-button>
      </div>
      <p class="hint" style="margin-top: 8px">
        两台电脑能 ping 通但连不上时：① 在主控端放行入站 TCP 47891 与 UDP 47890
        （本程序的防火墙规则只放行本地子网，跨网段会被拦）；② 跨网段/VLAN 时广播不通，
        直接填写主控 IP 即可；③ 连接日志也会写入
        <code>{{ st?.conn_log_path || "数据目录/agent-connection.log" }}</code>。
      </p>
    </el-card>

    <!-- 未配对：PIN 输入（安装包注入引导码时隐藏——自动配对进行中，评审 #9） -->
    <el-card v-if="!paired && !st?.bootstrap_pending" shadow="never" style="margin-top: 14px">
      <template #header>加入主控</template>
      <p class="desc">
        1. 在主控端「节点管理」页点击本机对应的「配对」按钮，会显示 6 位 PIN。<br />
        2. 把 PIN 输入到下面，配对会在几秒内自动完成。
      </p>
      <div style="display: flex; gap: 10px; margin-top: 12px">
        <el-input
          v-model="pin"
          maxlength="6"
          placeholder="6 位数字 PIN"
          style="width: 200px; font-size: 20px; text-align: center; letter-spacing: 8px"
          @keyup.enter="submitPin"
        />
        <el-button type="primary" :loading="submitting" @click="submitPin">开始配对</el-button>
      </div>
      <p class="hint">PIN 5 分钟内有效。本机信息（主机名/GPU/显存）会通过局域网广播供主控发现。</p>
      <el-alert
        v-if="st?.bootstrap_pending"
        type="success"
        :closable="false"
        style="margin-top: 10px"
        title="检测到安装包内置的引导码：正在自动连接主控，无需手动输入 PIN。若长时间未入网，请确认主控端已启动且与本机在同一局域网。"
      />
    </el-card>

    <!-- 已配对：状态 -->
    <template v-if="paired && st">
      <el-card shadow="never" style="margin-top: 14px">
        <template #header>运行状态</template>
        <el-descriptions :column="2" size="small" border>
          <el-descriptions-item label="主控">{{ st.master_name }}（{{ st.master_ip }}）</el-descriptions-item>
          <el-descriptions-item label="GPU">
            {{ st.gpu || "未检测到" }}
            <el-tag v-if="st.gpu_kind === 'integrated'" size="small" type="info" style="margin-left: 4px">
              核显（共享内存）
            </el-tag>
          </el-descriptions-item>
          <el-descriptions-item label="显存">
            {{ st.gpu_kind === 'integrated'
              ? `共享 ${st.vram_shared_mb ?? "-"} MB`
              : st.vram_total_mb ? `${st.vram_total_mb} MB` : "-" }}
            {{ st.vram_free_mb != null && st.gpu_kind !== 'integrated' ? `（空闲 ${st.vram_free_mb} MB）` : "" }}
          </el-descriptions-item>
          <el-descriptions-item label="GPU 利用率">
            {{ st.gpu_util_pct != null ? `${st.gpu_util_pct}%` : st.gpu_kind === 'integrated' ? "—（核显无利用率接口）" : "-" }}
          </el-descriptions-item>
          <el-descriptions-item label="计算后端">
            <span :style="st.compute_backend?.startsWith('Vulkan: ') ? 'color: var(--el-color-success)' : ''">
              {{ st.compute_backend || "-" }}
            </span>
          </el-descriptions-item>
          <el-descriptions-item label="管理员权限">
            <el-tag :type="st.is_admin ? 'success' : 'warning'" size="small">
              {{ st.is_admin ? "已提权 ✓" : "未提权（重启本程序后生效）" }}
            </el-tag>
          </el-descriptions-item>
          <el-descriptions-item label="本机 IP">{{ st.ips.join(" / ") }}</el-descriptions-item>
          <el-descriptions-item label="rpc-server">
            <el-tag :type="st.rpc_running ? 'success' : 'danger'" size="small">
              {{ st.rpc_running ? `运行中（端口 ${st.rpc_port}）` : "已停止" }}
            </el-tag>
            <span v-if="st.rpc_running" class="hint" style="margin-left: 6px">
              pid {{ st.rpc_pid }} · 已运行 {{ st.rpc_uptime_s }} 秒
            </span>
          </el-descriptions-item>
          <el-descriptions-item label="权重缓存">
            {{ fmtBytes(st.cache_bytes) }}
          </el-descriptions-item>
        </el-descriptions>
        <div style="margin-top: 14px; display: flex; gap: 10px; flex-wrap: wrap; align-items: center">
          <el-button size="small" @click="restartRpc">重启 rpc-server</el-button>
          <el-button size="small" @click="stopRpc">停止</el-button>
          <el-button size="small" @click="clearCache">清理缓存</el-button>
          <el-button size="small" @click="openCache">打开缓存目录</el-button>
          <el-button size="small" type="danger" plain @click="unpair">解除配对</el-button>
          <span style="display: flex; align-items: center; gap: 6px; margin-left: auto">
            <span class="hint">开机自启</span>
            <el-switch
              :model-value="st.autostart"
              @change="(v: boolean) => toggleAutostart(v)"
            />
          </span>
        </div>
        <div style="margin-top: 12px; display: flex; align-items: center; gap: 8px">
          <span class="hint" style="flex-shrink: 0">计算模式</span>
          <el-select
            :model-value="st.compute_mode ?? 0"
            size="small"
            style="width: 210px"
            @change="(v: number) => setComputeMode(v)"
          >
            <el-option v-for="m in COMPUTE_MODES" :key="m.value" :label="m.label" :value="m.value" />
          </el-select>
          <span class="hint" v-if="st.capability?.recommend != null">
            硬件推荐：{{ COMPUTE_MODES[st.capability.recommend]?.label }}（{{ st.capability.reason }}）
          </span>
        </div>
        <div style="margin-top: 12px; display: flex; align-items: center; gap: 8px">
          <span class="hint" style="flex-shrink: 0">计算 GPU</span>
          <el-select
            :model-value="currentDeviceValue()"
            size="small"
            style="width: 340px"
            @change="(v: string) => setGpuDevice(v)"
          >
            <el-option label="自动（专用显存优先，CUDA 优先）" value="auto" />
            <el-option
              v-for="d in st.devices || []"
              :key="`${d.backend}:${d.index}`"
              :label="`${d.backend}#${d.index} · ${d.name}${d.vram_mb ? `（${d.vram_mb} MiB）` : ''}`"
              :value="`${d.backend}:${d.index}`"
            />
          </el-select>
          <span class="hint">保存物理显卡指纹，重排不串卡；更改后自动重启 rpc-server</span>
        </div>
        <div
          v-if="st.cuda"
          style="margin-top: 12px; display: flex; align-items: center; gap: 8px; flex-wrap: wrap"
        >
          <span class="hint">CUDA 组件（由主控统一管理）</span>
          <el-tag size="small" :type="st.cuda.installed ? 'success' : 'info'">
            {{ st.cuda.installed ? "组件已安装" : "组件未安装" }}
          </el-tag>
          <el-tag size="small" :type="st.cuda.download_allowed ? 'success' : 'info'">
            {{ st.cuda.download_allowed ? "已授权下载" : "未授权下载" }}
          </el-tag>
          <el-tag size="small" :type="st.cuda.driver_present ? 'success' : 'warning'">
            {{ st.cuda.driver_present ? "驱动可用" : "驱动未检测到" }}
          </el-tag>
          <el-tag size="small" :type="st.cuda.actual_cuda ? 'success' : 'info'">
            {{ st.cuda.actual_cuda ? "本次使用 CUDA" : "当前 CPU/Vulkan" }}
          </el-tag>
        </div>
        <p v-if="st.cuda?.note" class="hint" style="margin-top: 6px">{{ st.cuda.note }}</p>
        <el-alert
          v-if="st.device_choice?.pending_reason"
          type="warning"
          :closable="false"
          :title="`设备设置待确认：${st.device_choice.pending_reason}`"
          style="margin-top: 8px"
        />
      </el-card>

      <el-alert
        v-if="!st.firewall_ok"
        type="warning"
        :closable="false"
        style="margin-top: 14px"
        title="检测到防火墙规则尚未生效：主控可能无法连接本机 50052 端口。可在主控端重新发起配对，或本机手动放行。"
      />
      <el-alert
        v-if="!st.runtime_ok"
        type="error"
        :closable="false"
        style="margin-top: 14px"
        :title="`llama.cpp 运行时不可用：${st.runtime_message || '未检测到 runtime 目录'}`"
        description="通常缺 VC++ 运行库。安装 Microsoft Visual C++ 2015-2022 Redistributable (x64) 后重启本程序即可；或重新安装最新版被控端（已内置）。"
        show-icon
      />
    </template>

    <el-card shadow="never" style="margin-top: 14px">
      <template #header>事件日志</template>
      <div class="log-panel" style="max-height: 200px">
        {{ st?.logs?.length ? st.logs.slice().reverse().join("\n") : "暂无日志" }}
      </div>
    </el-card>

    <el-alert
      class="security-note"
      type="info"
      :closable="false"
      title="本程序仅响应配对主控的指令；rpc 端口已通过防火墙限制为仅主控 IP 可访问。请勿用于公网环境。"
    />
  </div>
</template>

<style scoped>
.head {
  display: flex;
  justify-content: space-between;
  align-items: center;
}
.title {
  font-size: 18px;
  font-weight: 600;
}
.sub {
  color: var(--el-text-color-secondary);
  font-size: 13px;
  margin-top: 2px;
}
.desc {
  color: var(--el-text-color-regular);
  font-size: 13px;
  line-height: 2;
  margin: 0;
}
.hint {
  color: var(--el-text-color-secondary);
  font-size: 12px;
}
</style>
