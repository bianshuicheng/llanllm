<script setup lang="ts">
import { onMounted, ref } from "vue";
import { ElMessage, ElMessageBox } from "element-plus";
import { api } from "../../api";
import type { DeviceList } from "../../types";

const info = ref<{
  master_id: string;
  master_name: string;
  models_dir: string;
  cache_dir: string;
  cache_bytes: number;
  version: string;
} | null>(null);
const dark = ref(false);
const hfMirror = ref("https://huggingface.co");
const autostart = ref(false);
const gpuSel = ref<DeviceList | null>(null);
const mcp = ref<{ path: string; exists: boolean; json_preview: string } | null>(null);

async function setMcp() {
  try {
    const { value } = await ElMessageBox.prompt(
      "输入 MCP 配置文件路径（Cursor 兼容 JSON，留空禁用）。\n格式：{\"mcpServers\":{\"名称\":{\"command\":\"可执行文件\",\"args\":[]}}}\n\n⚠️ 仅启用可信 MCP server——子进程继承 llama-server 权限。",
      "MCP server 配置",
      {
        inputValue: mcp.value?.path || "",
        inputPlaceholder: "D:\\llanllm\\mcp.json（留空=禁用）",
      },
    );
    ElMessage.success(await api.setMcpConfig(value.trim()));
    mcp.value = await api.getMcpConfig();
  } catch (e) {
    if (String(e) !== "cancel" && String(e) !== "close") ElMessage.error(String(e));
  }
}

async function setGpuChoice(value: string) {
  try {
    if (value === "auto") {
      ElMessage.success(await api.setMasterGpuAuto());
    } else {
      const [backend, idx] = value.split(":");
      ElMessage.success(await api.setMasterGpuChoice(backend, Number(idx)));
    }
    gpuSel.value = await api.masterGpuDevices();
  } catch (e) {
    ElMessage.error(String(e));
  }
}

async function toggleAutoAdapt(v: boolean) {
  try {
    ElMessage.success(await api.setAutoAdapt(v));
    gpuSel.value = await api.masterGpuDevices();
  } catch (e) {
    ElMessage.error(String(e));
  }
}

async function toggleLocks(key: "ctx" | "ngl", v: boolean) {
  try {
    const lockCtx = key === "ctx" ? v : !!gpuSel.value?.lock_ctx;
    const lockNgl = key === "ngl" ? v : !!gpuSel.value?.lock_ngl;
    ElMessage.success(await api.setLlamaLocks(lockCtx, lockNgl));
    gpuSel.value = await api.masterGpuDevices();
  } catch (e) {
    ElMessage.error(String(e));
  }
}

function currentDeviceValue(): string {
  const c = gpuSel.value?.choice;
  const devs = gpuSel.value?.devices || [];
  if (!c?.pinned || !c.backend) return "auto";
  const norm = (x: string) => x.toLowerCase().replace(/[^a-z0-9]/g, "");
  let match = c.adapter
    ? devs.find(
        (d) =>
          d.backend === c.backend &&
          (norm(d.name).includes(norm(c.adapter!.name)) ||
            norm(c.adapter!.name).includes(norm(d.name))),
      )
    : undefined;
  if (!match && !c.adapter) match = devs.find((d) => d.backend === c.backend);
  return match ? `${match.backend}:${match.index}` : "auto";
}

async function toggleAutostart(v: boolean) {
  try {
    autostart.value = await api.autostartSet(v);
    ElMessage.success(autostart.value ? "已开启开机自启（登录后自动启动主控台）" : "已关闭开机自启");
  } catch (e) {
    ElMessage.error(String(e));
    autostart.value = await api.autostartStatus().catch(() => false);
  }
}

const MIRROR_PRESETS = [
  { label: "官方 huggingface.co", value: "https://huggingface.co" },
  { label: "国内镜像 hf-mirror.com（推荐）", value: "https://hf-mirror.com" },
];

async function saveMirror(v: string) {
  try {
    const msg = await api.setHfMirror(v);
    hfMirror.value = v;
    ElMessage.success(msg);
  } catch (e) {
    ElMessage.error(String(e));
  }
}

async function refresh() {
  try {
    info.value = await api.getMasterInfo();
  } catch (e) {
    ElMessage.error(`获取设置失败：${e}`);
  }
}

async function changeModelsDir() {
  if (!info.value) return;
  try {
    const { value } = await ElMessageBox.prompt(
      "输入新的模型目录绝对路径（例如 D:\\LLM\\models）。稍后会询问是否迁移现有文件。",
      "更改模型目录",
      { inputValue: info.value.models_dir, inputPattern: /\S+/, inputErrorMessage: "路径不能为空" },
    );
    const newDir = value.trim();
    if (newDir === info.value.models_dir) {
      ElMessage.info("路径未变化");
      return;
    }
    const moveChoice = await ElMessageBox.confirm(
      `是否把旧目录（${info.value.models_dir}）内的模型文件移动到新位置？\n\n「移动文件」= 文件物理迁移 + 记录路径全部更新；「取消/关闭」= 仅更改默认目录，不动现有文件。`,
      "迁移选项",
      {
        confirmButtonText: "移动文件",
        cancelButtonText: "仅改目录不移动",
        distinguishCancelAndClose: true,
        type: "warning",
      },
    )
      .then(() => true)
      .catch((act) => (act === "cancel" ? false : null));
    if (moveChoice === null) return;
    const res = await api.setModelsDir(newDir, moveChoice);
    ElMessage.success(res.message + (moveChoice ? "，服务可正常使用新路径" : ""));
    refresh();
  } catch (e) {
    if (String(e) !== "cancel" && String(e) !== "close") ElMessage.error(String(e));
  }
}

function toggleDark(v: boolean) {
  dark.value = v;
  document.documentElement.classList.toggle("dark", v);
  localStorage.setItem("llanllm-dark", v ? "1" : "0");
}

onMounted(async () => {
  refresh();
  dark.value = localStorage.getItem("llanllm-dark") === "1";
  document.documentElement.classList.toggle("dark", dark.value);
  try {
    hfMirror.value = await api.getHfMirror();
  } catch {
    /* ignore */
  }
  try {
    autostart.value = await api.autostartStatus();
  } catch {
    /* ignore */
  }
  try {
    gpuSel.value = await api.masterGpuDevices();
  } catch {
    /* ignore */
  }
  try {
    mcp.value = await api.getMcpConfig();
  } catch {
    /* ignore */
  }
});
</script>

<template>
  <div class="page" style="max-width: 860px">
    <el-card shadow="never" style="margin-bottom: 16px">
      <template #header>本机信息</template>
      <el-descriptions :column="2" size="small" border>
        <el-descriptions-item label="主控 ID">{{ info?.master_id || "-" }}</el-descriptions-item>
        <el-descriptions-item label="主机名">{{ info?.master_name || "-" }}</el-descriptions-item>
        <el-descriptions-item label="版本">{{ info?.version || "-" }}</el-descriptions-item>
        <el-descriptions-item label="缓存目录">{{ info?.cache_dir || "-" }}</el-descriptions-item>
      </el-descriptions>
    </el-card>

    <el-card shadow="never" style="margin-bottom: 16px">
      <template #header>模型目录</template>
      <div class="row">
        <span class="path">{{ info?.models_dir || "-" }}</span>
        <el-button type="primary" plain @click="changeModelsDir">更改模型目录…</el-button>
      </div>
      <p class="hint">
        下载的模型默认保存到这里；「本地导入」的模型始终原地使用，不受此设置影响。
        更改目录时可选是否迁移现有文件（会自动更新模型列表路径）。
      </p>
    </el-card>

    <el-card shadow="never" style="margin-bottom: 16px">
      <template #header>常规</template>
      <div class="row" style="margin-bottom: 12px">
        <span>开机自启（登录 Windows 后自动启动主控台）</span>
        <el-switch :model-value="autostart" @change="(v: boolean) => toggleAutostart(v)" />
      </div>
      <div class="row" style="margin-bottom: 12px">
        <span>本机计算设备（保存物理显卡指纹 + 后端偏好，设备重排不会串卡）</span>
        <el-select
          :model-value="currentDeviceValue()"
          size="small"
          style="width: 360px"
          placeholder="等待设备枚举…"
          @change="(v: string) => setGpuChoice(v)"
        >
          <el-option label="自动（专用显存足够 > CUDA 优先 > 成功记录复用）" value="auto" />
          <el-option
            v-for="d in gpuSel?.devices || []"
            :key="`${d.backend}:${d.index}`"
            :label="`${d.backend}#${d.index} · ${d.name}${d.vram_mb ? `（${d.vram_mb} MiB）` : ''}`"
            :value="`${d.backend}:${d.index}`"
          />
        </el-select>
      </div>
      <el-alert
        v-if="gpuSel?.choice?.pending_reason"
        type="warning"
        :closable="false"
        :title="`设备设置待确认：${gpuSel.choice.pending_reason}`"
        style="margin-bottom: 12px"
      />
      <div class="row" style="margin-bottom: 12px">
        <span>失败自动适配（每次启动最多 2 次，每次只调整一类参数）</span>
        <el-switch
          :model-value="gpuSel?.auto_adapt ?? true"
          @change="(v: boolean) => toggleAutoAdapt(v)"
        />
      </div>
      <div class="row" style="margin-bottom: 12px">
        <span>锁定上下文大小（禁止自动降低）</span>
        <el-switch
          :model-value="gpuSel?.lock_ctx ?? false"
          @change="(v: boolean) => toggleLocks('ctx', v)"
        />
      </div>
      <div class="row" style="margin-bottom: 12px">
        <span>锁定 GPU 层数（禁止自动降低）</span>
        <el-switch
          :model-value="gpuSel?.lock_ngl ?? false"
          @change="(v: boolean) => toggleLocks('ngl', v)"
        />
      </div>
      <div class="row">
        <span>深色模式</span>
        <el-switch :model-value="dark" @change="(v: boolean) => toggleDark(v)" />
      </div>
    </el-card>

    <el-card shadow="never" style="margin-bottom: 16px">
      <template #header>AI MCP 工具（调试优化）</template>
      <el-alert
        type="warning"
        :closable="false"
        title="⚠️ 仅添加可信的 MCP server——MCP 子进程继承 llama-server 权限（含文件/命令访问能力）。此功能走 llama.cpp 的 --mcp-servers-config，仅本地使用。"
        style="margin-bottom: 10px"
      />
      <div class="row">
        <span>配置文件：{{ mcp?.path || "未配置" }}</span>
        <el-button size="small" @click="setMcp">设置…</el-button>
      </div>
      <pre v-if="mcp?.exists" class="mcp-preview">{{ mcp.json_preview }}</pre>
      <p class="hint">
        Cursor 兼容 JSON，例如：{"mcpServers":{"filesystem":{"command":"npx","args":["-y","@modelcontextprotocol/server-filesystem","D:\\data"]}}}
      </p>
    </el-card>

    <el-card shadow="never" style="margin-bottom: 16px">
      <template #header>网络安全</template>
      <el-alert
        type="error"
        :closable="false"
        title="llama.cpp 的 RPC 协议（端口 50052）无鉴权无加密，只能靠防火墙白名单保护。请勿将本工具的任何端口暴露到公网，仅限可信局域网使用。"
      />
      <div class="row" style="margin-top: 10px">
        <span>放行 UDP 47890 发现端口（供被控端广播心跳到达本机）</span>
        <el-button @click="api.allowDiscoveryFirewall().then((m) => ElMessage.success(m)).catch((e) => ElMessage.error(String(e)))">
          放行（需管理员）
        </el-button>
      </div>
    </el-card>

    <el-card shadow="never">
      <template #header>HuggingFace 下载源</template>
      <div class="row">
        <span>模型下载使用的站点</span>
        <el-select
          :model-value="hfMirror"
          style="width: 320px"
          @change="(v: string) => saveMirror(v)"
        >
          <el-option
            v-for="m in MIRROR_PRESETS"
            :key="m.value"
            :label="m.label"
            :value="m.value"
          />
        </el-select>
      </div>
      <p class="hint">国内网络访问官方站点经常失败，推荐 hf-mirror.com；下载失败会自动重试并保留断点。</p>
    </el-card>

    <el-card shadow="never" style="margin-top: 16px">
      <template #header>被控端管理</template>
      <div class="row" style="margin-bottom: 12px">
        <span>被控端开机自启 / 在线更新</span>
        <span class="hint">在「节点管理 → 详情/操作」中对各节点远程控制</span>
      </div>
      <p class="hint">
        被控端的「开机自启」可由本主控远程开关（走加密控制通道）；被控端版本落后时，
        节点列表会出现「更新」按钮，推送安装包后在被控端确认 UAC 即完成升级。
      </p>
    </el-card>
  </div>
</template>

<style scoped>
.row {
  display: flex;
  align-items: center;
  justify-content: space-between;
  gap: 12px;
}
.path {
  font-family: Consolas, monospace;
  font-size: 12.5px;
  word-break: break-all;
}
.hint {
  color: var(--el-text-color-secondary);
  font-size: 12.5px;
  line-height: 1.7;
}
.mcp-preview {
  background: var(--el-fill-color-light);
  border-radius: 6px;
  padding: 8px 10px;
  font-family: Consolas, monospace;
  font-size: 11px;
  max-height: 120px;
  overflow: auto;
  white-space: pre-wrap;
  word-break: break-all;
}
</style>
