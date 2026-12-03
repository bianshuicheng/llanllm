<script setup lang="ts">
import { computed, onActivated, onMounted, onUnmounted, ref, watch } from "vue";
import { ElMessage, ElMessageBox } from "element-plus";
import { api, listenEvent } from "../../api";
import {
  fmtBytes,
  fmtPct,
  type AiConnectionInfo,
  type CudaStatus,
  type DeviceList,
  type McpConfigPreview,
} from "../../types";

const info = ref<{
  master_id: string;
  master_name: string;
  models_dir: string;
  cache_dir: string;
  cache_bytes: number;
  version: string;
} | null>(null);
const dark = ref(false);
const NL = String.fromCharCode(10);
const hfMirror = ref("https://huggingface.co");
const autostart = ref(false);
const gpuSel = ref<DeviceList | null>(null);
const cuda = ref<CudaStatus | null>(null);
const cudaBusy = computed(() => !!cuda.value?.task?.active);
const cudaPct = computed(() => {
  const t = cuda.value?.task;
  if (!t || !t.total) return 0;
  return Math.min(99.99, (t.bytes / t.total) * 100);
});
const mcp = ref<{ path: string; exists: boolean; json_preview: string } | null>(null);

// —— 连接 AI 工具 ——
type AiClient = "claude" | "cursor" | "vscode" | "generic" | "other";
const AI_CLIENTS: { value: AiClient; label: string }[] = [
  { value: "claude", label: "Claude Desktop（mcpServers）" },
  { value: "cursor", label: "Cursor（mcpServers）" },
  { value: "vscode", label: "VS Code（servers / mcp.json）" },
  { value: "generic", label: "其他 MCP / OpenAI 兼容客户端（通用模板）" },
  { value: "other", label: "我不知道客户端类型（填写名称）" },
];
const ai = ref<AiConnectionInfo | null>(null);
const aiTab = ref<"mcp" | "model" | "local">("mcp");
const aiClient = ref<AiClient>("claude");
const aiClientOther = ref("");
const aiBusy = ref(false);
const aiMcpTest = ref<{
  tools: string[];
  called_tool: string;
  status_preview: string;
  adapter_path: string;
} | null>(null);
const aiModelTest = ref<{
  probe_origin: string;
  base_url: string;
  model: string;
  reply: string;
  latency_ms: number;
  note: string;
} | null>(null);
const sameMachine = ref(false);
const modelAddr = ref("");
const modelId = ref("");
const localDraft = ref("");
const localTouched = ref(false);
const localPreview = ref<McpConfigPreview | null>(null);
const copyDialog = ref(false);
const copyText = ref("");
const copyTitle = ref("复制内容");
const mcpPreviewKind = ref<"prompt" | "config">("prompt");
const modelPreviewKind = ref<"prompt" | "config">("prompt");

const aiClientName = computed(() => {
  const c = AI_CLIENTS.find((x) => x.value === aiClient.value);
  return aiClient.value === "other" ? aiClientOther.value.trim() : c?.label || "客户端";
});

const mcpConfigObject = computed(() => {
  const path = ai.value?.mcp.adapter_path;
  if (!path) return null;
  const args = ai.value?.mcp.adapter_args || [];
  if (aiClient.value === "vscode") {
    return { servers: { llanllm: { type: "stdio", command: path, args } } };
  }
  return { mcpServers: { llanllm: { command: path, args } } };
});
const mcpConfigText = computed(() =>
  mcpConfigObject.value ? JSON.stringify(mcpConfigObject.value, null, 2) : "",
);
const mcpPreviewText = computed(() =>
  mcpPreviewKind.value === "prompt" ? mcpPrompt.value : mcpConfigText.value,
);

const mcpBlockedReason = computed(() => {
  if (!ai.value) return "正在读取主控状态…";
  if (!ai.value.mcp.adapter_available) return ai.value.mcp.unavailable_reason || "未找到 MCP 适配器";
  if (!ai.value.mcp.api || ai.value.mcp.api.error) {
    return ai.value.mcp.api?.error || "主控本地只读接口未就绪";
  }
  if (aiClient.value === "other" && !aiClientOther.value.trim()) return "请先填写客户端名称";
  return "";
});

const mcpPrompt = computed(() => {
  if (!ai.value || mcpBlockedReason.value) return "";
  const tool = ai.value.mcp.tools[0] || "llan_master_status";
  return (
    "请帮我把 llanllm 主控台添加到「" +
    aiClientName.value +
    "」，让我可以直接问“哪些节点在线、当前模型是否就绪”。" +
    NL +
    NL +
    "这是本机生成的 MCP 配置：" +
    NL +
    "```json" +
    NL +
    mcpConfigText.value +
    NL +
    "```" +
    NL +
    NL +
    "配置中的 command 是本机绝对路径（可能含空格/中文）。请按该客户端的要求合并到现有 MCP 配置，保留其他服务，不要改动无关条目。" +
    NL +
    NL +
    "加载后请：1) 列出实际可用工具；2) 调用一次 " +
    tool +
    "（只读）；3) 告诉我返回的采样时间、在线节点数和当前模型状态。" +
    NL +
    "成功标准：工具列表中出现 " +
    ai.value.mcp.tools.join(" / ") +
    "，且调用返回 isError=false。" +
    NL +
    NL +
    "如果你不能修改配置文件，请给出准确的图形界面步骤和可粘贴配置；不要猜测配置文件位置。该 MCP 只读，不提供执行命令、改防火墙或升级节点。"
  );
});

const availableBaseUrls = computed(() => {
  const all = ai.value?.model_api.base_urls || [];
  return sameMachine.value ? all : all.filter((x) => !x.local_only);
});
const selectedBaseUrl = computed(() => modelAddr.value || availableBaseUrls.value[0]?.url || "");
const modelCopyBlockedReason = computed(() => {
  if (!ai.value?.model_api.running) return "推理服务未运行：请先在「推理服务」页启动";
  if (!availableBaseUrls.value.length) return sameMachine.value ? "没有可用地址" : "没有局域网地址可选";
  if (!modelId.value) return "尚未发现模型 ID";
  return "";
});
const modelPreviewText = computed(() =>
  modelPreviewKind.value === "prompt" ? modelPrompt.value : modelConfigText.value,
);
const modelConfigText = computed(() =>
  JSON.stringify(
    {
      base_url: selectedBaseUrl.value,
      model: modelId.value,
      api_key: "",
      note: "llama-server 默认未启用 API Key；如客户端必填，请按客户端要求安全输入，不要使用配对密钥。",
    },
    null,
    2,
  ),
);
const modelPrompt = computed(() => {
  if (!ai.value || modelCopyBlockedReason.value) return "";
  return (
    "请在「" +
    aiClientName.value +
    "」中添加我的本地模型服务。Base URL 为 " +
    selectedBaseUrl.value +
    "，模型 ID 为 " +
    modelId.value +
    "。" +
    NL +
    NL +
    "请保留已有供应商，从客户端所在机器发起：1) 查询 " +
    selectedBaseUrl.value +
    "/models 并确认能看到该模型 ID；2) 发一句“请回复连接成功”。" +
    NL +
    "如果失败，请区分：地址不可达、服务未就绪（404/空列表）、鉴权失败（401/403）、模型 ID 错误。" +
    NL +
    NL +
    "可用配置字段：" +
    NL +
    modelConfigText.value +
    NL +
    NL +
    "如果客户端不支持自定义 OpenAI 兼容供应商，请说明支持条件；不要假设普通云端聊天网页可以直接访问我电脑上的地址。"
  );
});

watch(sameMachine, () => {
  const urls = (ai.value?.model_api.base_urls || []).filter((x) => sameMachine.value || !x.local_only);
  if (!urls.some((x) => x.url === modelAddr.value)) {
    modelAddr.value = urls[0]?.url || "";
  }
});

async function refreshAi() {
  try {
    ai.value = await api.aiConnectionInfo();
    const urls = ai.value.model_api.base_urls.filter((x) => sameMachine.value || !x.local_only);
    if (!urls.some((x) => x.url === modelAddr.value)) {
      modelAddr.value = urls[0]?.url || "";
    }
    if (!ai.value.model_api.model_ids.includes(modelId.value)) {
      modelId.value = ai.value.model_api.model_ids[0] || "";
    }
    if (!localTouched.value && ai.value.local_mcp.saved_path) {
      localDraft.value = ai.value.local_mcp.saved_path;
      if (!localPreview.value) previewLocalMcp();
    }
  } catch {
    /* 页面轮询忽略瞬时错误 */
  }
}

async function copySafe(text: string, title: string) {
  if (!text) {
    ElMessage.warning("当前没有可复制的内容，请先按提示补齐信息");
    return;
  }
  try {
    await navigator.clipboard.writeText(text);
    ElMessage.success("已复制到剪贴板");
  } catch {
    copyText.value = text;
    copyTitle.value = title;
    copyDialog.value = true;
  }
}

async function testMcp() {
  aiBusy.value = true;
  aiMcpTest.value = null;
  try {
    const r = await api.aiTestMcp();
    aiMcpTest.value = r;
    ElMessage.success("本机 MCP 协议自测通过（工具枚举 + 一次只读调用）");
  } catch (e) {
    ElMessage.error(String(e));
  } finally {
    aiBusy.value = false;
  }
}

async function testModelApi() {
  if (!selectedBaseUrl.value || !modelId.value) {
    ElMessage.warning("请先选择地址和模型 ID");
    return;
  }
  aiBusy.value = true;
  aiModelTest.value = null;
  try {
    const r = await api.aiTestModelApi(selectedBaseUrl.value, modelId.value);
    aiModelTest.value = r;
    ElMessage.success(`模型 API 测试通过（${r.latency_ms}ms，发起方：${r.probe_origin}）`);
  } catch (e) {
    ElMessage.error(String(e));
  } finally {
    aiBusy.value = false;
  }
}

async function pickLocalMcp() {
  try {
    localDraft.value = await api.pickMcpConfigFile();
    localTouched.value = true;
    await previewLocalMcp();
  } catch (e) {
    if (String(e) !== "已取消") ElMessage.error(String(e));
  }
}

async function previewLocalMcp() {
  if (!localDraft.value.trim()) {
    localPreview.value = null;
    return;
  }
  try {
    localPreview.value = await api.mcpConfigPreview(localDraft.value.trim());
  } catch (e) {
    ElMessage.error(String(e));
  }
}

async function saveLocalMcp() {
  if (!localDraft.value.trim()) {
    ElMessage.warning("请先选择 MCP JSON 文件");
    return;
  }
  await previewLocalMcp();
  if (!localPreview.value?.valid) {
    ElMessage.error(localPreview.value?.error || "JSON 校验未通过");
    return;
  }
  try {
    ElMessage.success(await api.setMcpConfig(localDraft.value.trim()));
    localTouched.value = false;
    await refreshAi();
    mcp.value = await api.getMcpConfig();
  } catch (e) {
    ElMessage.error(String(e));
  }
}

async function restartForMcp() {
  try {
    await ElMessageBox.confirm(
      "重启推理服务会中断当前生成/对话，并在加载模型期间暂时不可用。确定立即重启以应用本地 MCP 配置？",
      "重启推理服务使 MCP 配置生效",
      { type: "warning", confirmButtonText: "重启并生效", cancelButtonText: "取消" },
    );
  } catch {
    return;
  }
  try {
    ElMessage.success("已请求重启；就绪后请重新验证 MCP 配置");
    await api.llamaRestart();
    await refreshAi();
  } catch (e) {
    ElMessage.error(String(e));
  }
}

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

async function refreshCuda() {
  try {
    cuda.value = await api.cudaLocalStatus();
  } catch {
    /* 页面轮询忽略瞬时错误 */
  }
}

async function downloadCuda(skipConfirm = false) {
  const c = cuda.value;
  if (!c?.manifest) {
    ElMessage.warning(c?.note || "未找到 CUDA 组件清单，请更新主控程序");
    return;
  }
  if (!skipConfirm) {
    try {
      await ElMessageBox.confirm(
        "目标设备：本机 " +
          (c.nvidia_name || "") +
          NL +
          "预计下载 " +
          fmtBytes(c.manifest.size) +
          "，安装后占用约 " +
          fmtBytes(c.manifest.install_bytes) +
          "。" +
          NL +
          (c.driver_present
            ? "已检测到 NVIDIA 驱动（nvcuda.dll）。"
            : "⚠️ 未检测到 NVIDIA 驱动（nvcuda.dll）：本功能不安装显卡驱动，装好驱动后 CUDA 才能启用。") +
          NL + NL +
          "CUDA 组件仅在你点击后下载，不会自动触发。",
        "下载并安装 CUDA 组件",
        { confirmButtonText: "下载并安装", cancelButtonText: "取消", type: "warning" },
      );
    } catch {
      return;
    }
  }
  try {
    ElMessage.success(await api.cudaLocalDownload());
    refreshCuda();
  } catch (e) {
    ElMessage.error(String(e));
  }
}

async function cancelCuda() {
  try {
    ElMessage.success(await api.cudaLocalCancel());
    refreshCuda();
  } catch (e) {
    ElMessage.error(String(e));
  }
}

async function activateCuda() {
  try {
    ElMessage.success(await api.cudaLocalActivate());
    refreshCuda();
    gpuSel.value = await api.masterGpuDevices();
  } catch (e) {
    ElMessage.error(String(e));
  }
}

async function removeCuda() {
  try {
    await ElMessageBox.confirm(
      "移除本机已启用的 CUDA 组件（删除 ggml-cuda.dll / cublas 等文件，释放约 " +
        fmtBytes(cuda.value?.manifest?.install_bytes || 0) +
        "）。CPU/Vulkan 推理不受影响；组件包缓存保留，可再次安装。",
      "移除此设备的 CUDA 组件",
      { type: "warning", confirmButtonText: "移除", cancelButtonText: "取消" },
    );
    ElMessage.success(await api.cudaLocalRemove());
    refreshCuda();
    gpuSel.value = await api.masterGpuDevices();
  } catch (e) {
    if (String(e) !== "cancel" && String(e) !== "close") ElMessage.error(String(e));
  }
}

async function clearCudaCache() {
  try {
    ElMessage.success(await api.cudaLocalClearCache());
    refreshCuda();
  } catch (e) {
    ElMessage.error(String(e));
  }
}

async function setGpuChoice(value: string) {
  if (value === "cuda-missing") {
    try {
      await ElMessageBox.confirm(
        "CUDA 组件尚未安装。" +
          NL + NL +
          "下载后可让本机 NVIDIA 显卡使用 CUDA 后端；也可以先改用可用的 CPU/Vulkan 后端。",
        "CUDA 组件未安装",
        {
          confirmButtonText: "下载 CUDA 组件",
          cancelButtonText: "改用可用后端",
          distinguishCancelAndClose: true,
          type: "info",
        },
      );
      downloadCuda(true);
    } catch (action) {
      if (action === "cancel") {
        try {
          await api.setMasterGpuAuto();
          ElMessage.info("已改用自动选择（CPU/Vulkan 可用后端）");
          gpuSel.value = await api.masterGpuDevices();
        } catch (e) {
          ElMessage.error(String(e));
        }
      }
    }
    return;
  }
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

let unlisteners: (() => void)[] = [];
const onWinFocus = () => {
  refreshCuda();
  refreshAi();
};
onMounted(async () => {
  refresh();
  refreshCuda();
  refreshAi();
  if (localDraft.value) previewLocalMcp();
  listenEvent("llama-status", () => refreshAi()).then((u) => unlisteners.push(u));
  listenEvent("cuda-status", () => {
    refreshCuda();
    refreshAi();
  }).then((u) => unlisteners.push(u));
  listenEvent("mcp-api-status", () => refreshAi()).then((u) => unlisteners.push(u));
  window.addEventListener("focus", onWinFocus);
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
onActivated(() => {
  refreshCuda();
  refreshAi();
});
onUnmounted(() => {
  unlisteners.forEach((u) => u());
  unlisteners = [];
  window.removeEventListener("focus", onWinFocus);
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
            v-if="cuda?.nvidia_device && !cuda?.installed"
            label="CUDA（组件未安装，选择后可下载）"
            value="cuda-missing"
          />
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
      <template #header>
        <div style="display: flex; justify-content: space-between; align-items: center">
          <span>CUDA 组件（可选，不随基础包分发）</span>
          <el-tag size="small" :type="cuda?.installed ? 'success' : 'info'">
            {{ cuda?.installed ? "已安装" : "未安装" }}
          </el-tag>
        </div>
      </template>
      <template v-if="cuda">
        <el-alert
          v-if="!cuda.nvidia_device"
          type="info"
          :closable="false"
          title="未检测到 NVIDIA 显卡：不需要 CUDA 组件，CPU/Vulkan 可正常推理。"
        />
        <template v-else>
          <el-descriptions :column="2" size="small" border>
            <el-descriptions-item label="检测到的 NVIDIA 设备">
              {{ cuda.nvidia_name || "-" }}
            </el-descriptions-item>
            <el-descriptions-item label="驱动及设备可用">
              <el-tag :type="cuda.driver_present ? 'success' : 'warning'" size="small">
                {{ cuda.driver_present ? "驱动已就绪（nvcuda.dll）" : "未检测到驱动（不安装驱动）" }}
              </el-tag>
            </el-descriptions-item>
            <el-descriptions-item label="组件已安装">
              <el-tag :type="cuda.installed ? 'success' : 'info'" size="small">
                {{ cuda.installed ? cuda.installed_id || "已安装" : "未安装" }}
              </el-tag>
            </el-descriptions-item>
            <el-descriptions-item label="本次实际使用 CUDA">
              <el-tag :type="cuda.actual_cuda ? 'success' : 'info'" size="small">
                {{ cuda.actual_cuda ? "是" : "否（当前 CPU/Vulkan）" }}
              </el-tag>
            </el-descriptions-item>
            <el-descriptions-item label="组件版本">
              {{ cuda.manifest ? `${cuda.manifest.id} · CUDA ${cuda.manifest.cuda_version}` : "-" }}
            </el-descriptions-item>
            <el-descriptions-item label="预计下载 / 安装占用">
              {{ cuda.manifest ? `${fmtBytes(cuda.manifest.size)} / ${fmtBytes(cuda.manifest.install_bytes)}` : "-" }}
            </el-descriptions-item>
            <el-descriptions-item label="本地组件包缓存">
              {{ cuda.package_cached ? `已缓存 ${fmtBytes(cuda.cache_bytes)}` : "无（下载后可用于复用/转发）" }}
            </el-descriptions-item>
            <el-descriptions-item label="缓存盘可用空间">
              {{ fmtBytes(cuda.free_bytes) }}
            </el-descriptions-item>
          </el-descriptions>

          <div v-if="cuda.task?.active" style="margin-top: 10px">
            <div class="hint" style="margin-bottom: 4px">
              {{ cuda.task.state }} · {{ cuda.task.message }} · {{ fmtBytes(cuda.task.bytes) }} /
              {{ fmtBytes(cuda.task.total) }} · {{ fmtBytes(cuda.task.speed_bps) }}/s
            </div>
            <el-progress :percentage="cudaPct" :format="() => `${fmtPct(cudaPct, false)}%`" />
          </div>
          <p v-else-if="cuda.task?.message" class="hint">
            {{ cuda.task.state }}：{{ cuda.task.message }}
          </p>
          <p v-if="cuda.note" class="hint">{{ cuda.note }}</p>
          <p v-if="cuda.consistency_note" class="hint">{{ cuda.consistency_note }}</p>

          <div class="row" style="margin-top: 10px; justify-content: flex-start; gap: 8px">
            <el-button
              type="primary"
              size="small"
              :disabled="cudaBusy || !cuda.manifest"
              @click="downloadCuda()"
            >
              下载并安装
            </el-button>
            <el-button size="small" :disabled="!cudaBusy" @click="cancelCuda">取消</el-button>
            <el-button
              size="small"
              :disabled="!cuda.pending_activation || cuda.runtime_busy"
              @click="activateCuda"
            >
              激活（需推理空闲）
            </el-button>
            <el-button
              size="small"
              type="danger"
              plain
              :disabled="!cuda.installed || cuda.runtime_busy"
              @click="removeCuda"
            >
              移除此设备的 CUDA 组件
            </el-button>
            <el-button
              size="small"
              :disabled="!cuda.package_cached || cudaBusy"
              @click="clearCudaCache"
            >
              清理组件缓存
            </el-button>
          </div>
          <p class="hint">
            基础安装包不含 CUDA DLL；只有你点击「下载并安装」才会联网下载。下载后校验 SHA-256
            并解压到临时目录，逐文件校验、运行时探测通过后才启用；失败自动回滚。
            推理运行中只下载不激活，不会自动停止模型。
          </p>
        </template>
      </template>
      <el-alert
        v-else
        type="warning"
        :closable="false"
        title="正在读取 CUDA 组件状态…"
      />
    </el-card>

    <el-card shadow="never" style="margin-bottom: 16px">
      <template #header>
        <div style="display: flex; justify-content: space-between; align-items: center; gap: 10px">
          <span>连接 AI 工具</span>
          <el-select v-model="aiClient" size="small" style="width: 260px">
            <el-option v-for="c in AI_CLIENTS" :key="c.value" :label="c.label" :value="c.value" />
          </el-select>
        </div>
      </template>
      <el-input
        v-if="aiClient === 'other'"
        v-model="aiClientOther"
        size="small"
        placeholder="请输入客户端名称（不要猜测配置文件位置）"
        style="margin-bottom: 10px; width: 360px"
      />

      <el-alert
        v-if="!ai"
        type="info"
        :closable="false"
        title="正在读取主控/AI 接入状态…"
        style="margin-bottom: 10px"
      />

      <el-tabs v-model="aiTab">
        <!-- 1. 外部 AI 查看主控台：只读 MCP -->
        <el-tab-pane label="让外部 AI 查看主控台（MCP）" name="mcp">
          <el-alert
            v-if="mcpBlockedReason"
            type="warning"
            :closable="false"
            :title="mcpBlockedReason"
            style="margin-bottom: 10px"
          />
          <el-descriptions v-if="ai" :column="2" size="small" border>
            <el-descriptions-item label="适配器（stdio）" :span="2">
              <span style="word-break: break-all">{{ ai.mcp.adapter_path || "未找到" }}</span>
            </el-descriptions-item>
            <el-descriptions-item label="本地只读接口">
              {{ ai.mcp.api ? `127.0.0.1:${ai.mcp.api.port}（仅本机）` : "未就绪" }}
            </el-descriptions-item>
            <el-descriptions-item label="工具">
              {{ ai.mcp.tools.join(" / ") }}
            </el-descriptions-item>
            <el-descriptions-item label="写操作">
              <el-tag type="info" size="small">不提供（只读）</el-tag>
            </el-descriptions-item>
            <el-descriptions-item label="令牌">
              <span class="hint">随机令牌仅写在本机数据目录，不出现在复制内容中</span>
            </el-descriptions-item>
          </el-descriptions>
          <p class="hint" style="margin-top: 8px">
            外部客户端启动该适配器后，可查询主控状态、节点摘要、最近错误与模型库；
            主控未启动时工具会返回可操作提示。不会把模型 API 地址或本地 MCP 配置文件路径当作 MCP 服务地址。
          </p>
          <div style="display: flex; gap: 8px; flex-wrap: wrap; margin-top: 8px">
            <el-button
              type="primary"
              size="small"
              :disabled="!!mcpBlockedReason"
              @click="copySafe(mcpPrompt, '给 AI 的 MCP 提示词')"
            >
              复制给 AI 的提示词
            </el-button>
            <el-button
              size="small"
              :disabled="!!mcpBlockedReason"
              @click="copySafe(mcpConfigText, 'MCP 配置')"
            >
              复制配置
            </el-button>
            <el-button size="small" :loading="aiBusy" :disabled="!!mcpBlockedReason" @click="testMcp">
              测试连接（本机协议自测）
            </el-button>
            <el-radio-group v-model="mcpPreviewKind" size="small" style="margin-left: auto">
              <el-radio-button value="prompt">提示词预览</el-radio-button>
              <el-radio-button value="config">配置预览</el-radio-button>
            </el-radio-group>
          </div>
          <pre class="mcp-preview">{{ mcpPreviewText || "请先补齐适配器/本地接口后生成" }}</pre>
          <el-alert
            v-if="aiMcpTest"
            type="success"
            :closable="false"
            style="margin-top: 8px"
            :title="`协议自测通过：工具 ${aiMcpTest.tools.join(', ')}；已调用 ${aiMcpTest.called_tool}`"
            :description="aiMcpTest.status_preview"
          />
        </el-tab-pane>

        <!-- 2. 外部 AI 使用模型 API -->
        <el-tab-pane label="让外部 AI 使用这里的模型（模型 API）" name="model">
          <el-alert
            v-if="modelCopyBlockedReason"
            type="warning"
            :closable="false"
            :title="modelCopyBlockedReason"
            style="margin-bottom: 10px"
          />
          <div style="display: flex; gap: 10px; flex-wrap: wrap; align-items: center; margin-bottom: 10px">
            <span class="hint">客户端位置</span>
            <el-radio-group v-model="sameMachine" size="small">
              <el-radio-button :value="false">另一台局域网电脑</el-radio-button>
              <el-radio-button :value="true">与主控同一台电脑</el-radio-button>
            </el-radio-group>
            <span class="hint">远端客户端不能使用 127.0.0.1</span>
          </div>
          <div style="display: flex; gap: 10px; flex-wrap: wrap; align-items: center">
            <span class="hint">Base URL</span>
            <el-select v-model="modelAddr" size="small" style="width: 360px" placeholder="等待可选地址">
              <el-option
                v-for="a in availableBaseUrls"
                :key="a.url"
                :label="`${a.label} · ${a.url}`"
                :value="a.url"
              />
            </el-select>
            <span class="hint">模型 ID</span>
            <el-select v-model="modelId" size="small" style="width: 300px" placeholder="等待发现模型">
              <el-option v-for="m in ai?.model_api.model_ids || []" :key="m" :label="m" :value="m" />
            </el-select>
          </div>
          <el-alert
            v-if="ai?.model_api.discovery_error"
            type="info"
            :closable="false"
            :title="ai.model_api.discovery_error"
            style="margin-top: 8px"
          />
          <div style="display: flex; gap: 8px; flex-wrap: wrap; margin-top: 10px">
            <el-button
              type="primary"
              size="small"
              :disabled="!!modelCopyBlockedReason"
              @click="copySafe(modelPrompt, '给 AI 的模型 API 提示词')"
            >
              复制给 AI 的提示词
            </el-button>
            <el-button
              size="small"
              :disabled="!!modelCopyBlockedReason"
              @click="copySafe(modelConfigText, '模型 API 配置')"
            >
              复制配置
            </el-button>
            <el-button
              size="small"
              :loading="aiBusy"
              :disabled="!!modelCopyBlockedReason"
              @click="testModelApi"
            >
              测试连接（从主控本机）
            </el-button>
            <el-radio-group v-model="modelPreviewKind" size="small" style="margin-left: auto">
              <el-radio-button value="prompt">提示词预览</el-radio-button>
              <el-radio-button value="config">配置预览</el-radio-button>
            </el-radio-group>
          </div>
          <pre class="mcp-preview">{{ modelPreviewText || "请先启动推理服务并发现模型" }}</pre>
          <p class="hint">
            探测发起方：主控本机。主控侧测试通过不代表远端客户端可达；请在客户端机器上再做一次模型发现与对话。
          </p>
          <el-alert
            v-if="aiModelTest"
            type="success"
            :closable="false"
            style="margin-top: 8px"
            :title="`模型 API 测试通过（${aiModelTest.latency_ms}ms，发起方：${aiModelTest.probe_origin}）`"
            :description="`模型 ${aiModelTest.model}；回复：${aiModelTest.reply || '(空)'}`"
          />
        </el-tab-pane>

        <!-- 3. 本地模型调用外部 MCP 工具 -->
        <el-tab-pane label="让本地模型调用外部 MCP 工具" name="local">
          <el-alert
            type="warning"
            :closable="false"
            title="⚠️ 仅添加可信的 MCP server——MCP 子进程继承 llama-server 权限（含文件/命令访问）。这里配置的是「本地模型 → 外部工具」，与上面的「外部 AI → 主控台」不同。"
            style="margin-bottom: 10px"
          />
          <div style="display: flex; gap: 8px; flex-wrap: wrap; align-items: center">
            <el-input
              v-model="localDraft"
              size="small"
              placeholder="选择 Cursor/Claude 兼容的 MCP JSON 文件"
              style="flex: 1; min-width: 320px"
              @change="
                () => {
                  localTouched = true;
                  previewLocalMcp();
                }
              "
            />
            <el-button size="small" @click="pickLocalMcp">选择文件…</el-button>
            <el-button size="small" :disabled="!localDraft" @click="previewLocalMcp">
              校验/预览
            </el-button>
            <el-button size="small" type="primary" :disabled="!localPreview?.valid" @click="saveLocalMcp">
              保存配置
            </el-button>
          </div>
          <el-alert
            v-if="localPreview && !localPreview.valid"
            type="error"
            :closable="false"
            style="margin-top: 8px"
            :title="`JSON 校验失败：${localPreview.error || '未知错误'}`"
            :description="localPreview.error_field || ''"
          />
          <pre v-if="localPreview?.preview" class="mcp-preview">{{ localPreview.preview }}</pre>
          <el-descriptions :column="2" size="small" border style="margin-top: 10px">
            <el-descriptions-item label="已保存路径">
              {{ ai?.local_mcp.saved_path || "未配置" }}
            </el-descriptions-item>
            <el-descriptions-item label="当前运行是否生效">
              <el-tag :type="ai?.local_mcp.effective_now ? 'success' : 'warning'" size="small">
                {{ ai?.local_mcp.effective_now ? "已生效" : "未生效（需重启）" }}
              </el-tag>
            </el-descriptions-item>
            <el-descriptions-item label="状态说明" :span="2">
              {{ ai?.local_mcp.note || "-" }}
            </el-descriptions-item>
          </el-descriptions>
          <div style="margin-top: 8px; display: flex; gap: 8px; flex-wrap: wrap">
            <el-button
              size="small"
              type="warning"
              :disabled="!ai?.local_mcp.running || !ai?.local_mcp.saved_path"
              @click="restartForMcp"
            >
              重启推理服务并生效
            </el-button>
            <span class="hint">保存只写入配置路径；“已生效”以当前运行服务的启动参数为准。</span>
          </div>
          <p class="hint">
            这里配置后，只有当前模型与聊天客户端真正支持工具调用时才会使用 MCP 工具；
            “配置已保存”不等于“模型已会调用工具”。
          </p>
        </el-tab-pane>
      </el-tabs>
    </el-card>

    <el-dialog v-model="copyDialog" :title="copyTitle" width="640px">
      <el-input v-model="copyText" type="textarea" :rows="14" readonly />
      <template #footer>
        <el-button @click="copyDialog = false">关闭</el-button>
        <span class="hint" style="margin-left: 10px">文本框已全选可用 Ctrl+A / Ctrl+C</span>
      </template>
    </el-dialog>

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
