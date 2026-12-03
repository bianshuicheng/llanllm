<script setup lang="ts">
import { computed, nextTick, onActivated, onDeactivated, onMounted, onUnmounted, ref } from "vue";
import { ElMessage } from "element-plus";
import { api, listenEvent } from "../../api";
import {
  fmtBps,
  fmtPct,
  fmtUptime,
  type LlamaStatus,
  type ModelRow,
  type NodeProgress,
  type NodeView,
} from "../../types";

const models = ref<ModelRow[]>([]);
const nodes = ref<NodeView[]>([]);
const selectedModel = ref("");
const ctxSize = ref(4096);
const ngl = ref(99);
const port = ref(8080);
const status = ref<LlamaStatus | null>(null);

// 加载进度
const nodeProgress = ref<NodeProgress[]>([]);

// 思考控制
const thinkingEnabled = ref(true);
const thinkingBudget = ref(0); // 0 = 不限制
const budgetOptions = [
  { label: "不限制（思考到自然结束）", value: 0 },
  { label: "短思考（1024 tokens）", value: 1024 },
  { label: "中思考（4096 tokens）", value: 4096 },
  { label: "长思考（8192 tokens）", value: 8192 },
  { label: "超长思考（16384 tokens）", value: 16384 },
];

// 聊天（流式）：status = 空闲 | thinking | outputting
interface ChatMsg {
  role: "user" | "assistant" | "error";
  content: string;
  reasoning?: string;
  done?: boolean;
}
const chat = ref<ChatMsg[]>([]);
const chatInput = ref("");
const chatting = ref(false);
const chatPhase = ref<"" | "thinking" | "outputting">("");
let abortController: AbortController | null = null;

// 聊天记录持久化：页面切换由 KeepAlive 保内存；程序重启从 localStorage 恢复
const CHAT_KEY = "llanllm-serve-chat";

function saveChat() {
  try {
    localStorage.setItem(CHAT_KEY, JSON.stringify(chat.value.slice(-100)));
  } catch {
    /* 存储满时静默 */
  }
}

function loadChat() {
  try {
    const raw = localStorage.getItem(CHAT_KEY);
    if (raw) chat.value = JSON.parse(raw);
  } catch {
    /* 损坏数据忽略 */
  }
}

const chatReady = computed(() => !!status.value?.chat_ready);
const loadingPhase = computed(() => status.value?.progress ?? null);
const progressPct = computed(() => {
  const p = loadingPhase.value?.percent;
  if (p == null || !Number.isFinite(p)) return 0;
  return Math.min(99.99, Math.max(0, p));
});
const onlinePairedNodes = computed(() => nodes.value.filter((n) => n.paired && n.online));

const STAGE_LABELS: Record<string, string> = {
  backend_init: "GPU 后端初始化",
  weight_load: "权重装载",
  kv_cache: "KV 缓存分配",
  compute_buffer: "计算缓冲分配",
  warmup: "预热",
  node_lost: "节点连接中断",
  model_invalid: "模型文件无效",
  unknown: "原因待确认",
};
const KIND_LABELS: Record<string, string> = {
  device: "显存不足",
  shared: "核显共享内存不足",
  system: "整机内存/提交不足",
  node_device: "远端节点资源不足",
  unknown: "资源类型未确认",
};
function stageLabel(stage: string): string {
  return STAGE_LABELS[stage] || stage;
}
function kindLabel(kind: string): string {
  return KIND_LABELS[kind] || kind;
}
function failureLocation(): string {
  const f = status.value?.failure;
  if (!f) return "";
  if (f.endpoint) return `节点 ${f.endpoint}`;
  const req = status.value?.backend_evidence?.requested;
  return req ? `本机（${req}）` : "本机";
}

let refreshInFlight: Promise<void> | null = null;
async function refreshModels(warnOnInvalid = false) {
  const prev = selectedModel.value;
  const list = await api.listModels();
  models.value = list;
  if (!selectedModel.value || !list.some((m) => m.id === selectedModel.value && m.status === "ok")) {
    const ok = list.find((m) => m.status === "ok");
    if (ok) selectedModel.value = ok.id;
    if (warnOnInvalid && prev && ok) {
      ElMessage.warning(`之前选择的模型已不可用，已切换到「${ok.name}」`);
    }
  }
}

async function refresh() {
  if (refreshInFlight) return refreshInFlight;
  refreshInFlight = (async () => {
    try {
      await refreshModels(false);
      nodes.value = await api.getNodes();
      status.value = await api.llamaStatus();
    } catch (e) {
      ElMessage.error(`刷新失败：${e}`);
    } finally {
      refreshInFlight = null;
    }
  })();
  return refreshInFlight;
}

async function pollNodeProgress() {
  if (!status.value?.running || status.value.chat_ready) {
    nodeProgress.value = [];
    return;
  }
  try {
    nodeProgress.value = await api.llamaNodesProgress();
  } catch {
    nodeProgress.value = [];
  }
}

async function start() {
  if (!selectedModel.value) {
    ElMessage.warning("请先选择模型（需状态为「可用」）");
    return;
  }
  // 启动前风险提示：高 ngl + 多节点 + 大模型，核显机器容易 OOM
  const activeNodes = onlinePairedNodes.value.filter((n) => n.enabled);
  const hasIgpu = activeNodes.some((n) => n.gpu_kind === "integrated");
  if (hasIgpu && ngl.value >= 60 && activeNodes.length >= 2) {
    try {
      await ElMessageBox.confirm(
        `检测到 ${activeNodes.length} 台参与节点中有核显机器，而当前 GPU 层数为 ${ngl.value}。\
         核显（共享内存）容易在加载时显存不足而退出。\n\n建议先将层数降到 20~30，或在「节点管理」停用核显节点。是否仍按当前设置启动？`,
        "显存风险提示",
        { type: "warning", confirmButtonText: "仍要启动", cancelButtonText: "返回调整" },
      );
    } catch {
      return;
    }
  }
  try {
    status.value = await api.llamaStart(selectedModel.value, ctxSize.value, ngl.value, port.value);
    nodeProgress.value = [];
    // 不清空聊天：历史对话是持久的，与推理服务启停解耦（评审 #7）
    ElMessage.success("推理服务已启动，正在加载模型…");
  } catch (e) {
    ElMessage.error(String(e));
  }
}

async function stop() {
  try {
    status.value = await api.llamaStop();
    nodeProgress.value = [];
    ElMessage.success("已停止");
  } catch (e) {
    ElMessage.error(String(e));
  }
}

function chatTemplateKwargs(): Record<string, unknown> | null {
  if (!thinkingEnabled.value) return { enable_thinking: false };
  if (thinkingBudget.value > 0) return { enable_thinking: true, thinking_budget: thinkingBudget.value };
  return { enable_thinking: true };
}

function historyPayload() {
  // 只传已完成的轮次（user + assistant 正文），思考内容不回传
  return chat.value
    .filter((m) => m.role === "user" || (m.role === "assistant" && m.done))
    .map((m) => ({ role: m.role as string, content: m.content }));
}

async function sendChat(retried = false) {
  const text = chatInput.value.trim();
  if (!text || chatting.value || !chatReady.value) return;
  chatInput.value = "";
  chat.value.push({ role: "user", content: text });
  chat.value.push({ role: "assistant", content: "", reasoning: "", done: false });
  // 关键：push 后必须取回数组里的 **reactive 代理对象**。
  // 持有原始对象引用累加文字不会触发渲染——这正是
  // 「思考/正文一次性全部出现」的根因（v0.1.5 前的 bug）。
  const reply = chat.value[chat.value.length - 1] as ChatMsg;
  chatting.value = true;
  chatPhase.value = "thinking";
  abortController = new AbortController();
  await nextTick(scrollBottom);

  const body: Record<string, unknown> = {
    messages: [...historyPayload()],
    max_tokens: 4096,
    temperature: 0.7,
    stream: true,
  };
  // 重试轮（模型不支持思考参数）不再携带思考参数
  const kwargs = retried ? null : chatTemplateKwargs();
  if (kwargs) body.chat_template_kwargs = kwargs;

  try {
    const resp = await fetch(`${status.value!.base_url}/v1/chat/completions`, {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify(body),
      signal: abortController.signal,
    });
    if (!resp.ok || !resp.body) {
      // 思考参数不被当前模型支持：**真实重发一次**（不带思考参数），而不是
      // 只改文案让用户重新输入（评审 #7：重试复用同一轮）
      if (!retried && kwargs && (resp.status === 400 || resp.status === 500)) {
        chat.value.splice(-2, 2); // 移除本轮 user + assistant 占位
        chatInput.value = text;
        chatting.value = false;
        chatPhase.value = "";
        ElMessage.warning("当前模型不支持思考参数，已自动以默认方式重发");
        await sendChat(true);
        return;
      }
      const t = await resp.text().catch(() => "");
      throw new Error(`HTTP ${resp.status}：${t.slice(0, 300)}`);
    }

    // 解析 SSE 流
    const reader = resp.body.getReader();
    const decoder = new TextDecoder();
    let buf = "";
    for (;;) {
      const { done, value } = await reader.read();
      if (done) break;
      buf += decoder.decode(value, { stream: true });
      const lines = buf.split("\n");
      buf = lines.pop() ?? "";
      for (const line of lines) {
        const t = line.trim();
        if (!t.startsWith("data:")) continue;
        const payload = t.slice(5).trim();
        if (payload === "[DONE]") continue;
        let j: any;
        try {
          j = JSON.parse(payload);
        } catch {
          continue;
        }
        const delta = j?.choices?.[0]?.delta ?? {};
        if (typeof delta.reasoning_content === "string" && delta.reasoning_content) {
          reply.reasoning += delta.reasoning_content;
          chatPhase.value = "thinking";
        }
        if (typeof delta.content === "string" && delta.content) {
          reply.content += delta.content;
          chatPhase.value = "outputting";
        }
        scrollBottom();
      }
    }
    reply.done = true;
    if (!reply.content && !reply.reasoning) reply.content = "(空响应)";
  } catch (e: any) {
    reply.done = true;
    if (e?.name === "AbortError") {
      reply.content += "\n（已停止生成）";
    } else {
      const msg = String(e);
      chat.value.push({
        role: "error",
        content: msg.includes("fetch") || msg.includes("Failed")
          ? "无法连接推理服务：请确认状态为「可对话」后重试。"
          : msg,
      });
    }
  } finally {
    saveChat();
    chatting.value = false;
    chatPhase.value = "";
    abortController = null;
    await nextTick(scrollBottom);
  }
}

function stopGeneration() {
  abortController?.abort();
}

function clearChat() {
  if (chatting.value) stopGeneration();
  chat.value = [];
  saveChat();
}

function scrollBottom() {
  const box = document.getElementById("chat-box");
  if (box) box.scrollTop = box.scrollHeight;
}

const phaseText = computed(() => {
  if (!chatting.value) return "";
  return chatPhase.value === "thinking"
    ? "思考中…（可随时停止）"
    : "输出中…";
});

// 秒级评测（模型已加载后的短请求，几秒出结果）
const benchResult = ref<{
  first_token_ms: number | null;
  total_ms: number;
  tokens_approx: number;
  tokens_per_sec: number;
  note: string;
} | null>(null);
const benching = ref(false);

async function quickBench() {
  benching.value = true;
  benchResult.value = null;
  try {
    benchResult.value = await api.quickBench();
    ElMessage.success(`评测完成：首字 ${benchResult.value.first_token_ms ?? "-"} ms`);
  } catch (e) {
    ElMessage.error(String(e));
  } finally {
    benching.value = false;
  }
}

async function onComputeModeChange(v: number) {
  try {
    ElMessage.success(await api.setComputeMode(v));
  } catch (e) {
    ElMessage.error(String(e));
  }
}

const COMPUTE_MODES = [
  { label: "自动（按硬件能力推荐）", value: 0 },
  { label: "CPU 计算（不用显卡）", value: 1 },
  { label: "GPU 计算（Vulkan）", value: 2 },
];

let pollTimer: number | undefined;
let lastExitReasonShown: string | null = null;

// OOM 后弹窗：一键「以一半层数重试」或打开节点管理停用核显节点
async function offerOomRetry(reason: string) {
  try {
    await ElMessageBox.confirm(
      `${reason}\n\n是否现在以一半 GPU 层数（${Math.max(0, Math.floor(ngl.value / 2))}）重新启动？也可先到「节点管理」停用核显节点再启动。`,
      "显存不足 · 快速恢复",
      {
        type: "warning",
        confirmButtonText: `用 ${Math.max(0, Math.floor(ngl.value / 2))} 层重试`,
        cancelButtonText: "稍后手动处理",
        distinguishCancelAndClose: true,
      },
    );
    ngl.value = Math.max(0, Math.floor(ngl.value / 2));
    await start();
  } catch {
    /* 用户选择稍后处理 */
  }
}

let isActive = false;
let polling = false;
let dirtyModels = false;
let unlistenModels: (() => void) | null = null;
let onFocus: (() => void) | null = null;
const logFollow = ref(true);
const statusAt = ref<number | null>(null);
const statusError = ref("");

function onLogScroll(e: Event) {
  const el = e.target as HTMLElement;
  logFollow.value = el.scrollHeight - el.scrollTop - el.clientHeight < 30;
}
function scrollLogToBottom() {
  const el = document.getElementById("llama-log-panel");
  if (el) el.scrollTop = el.scrollHeight;
}
function backToLatestLog() {
  logFollow.value = true;
  scrollLogToBottom();
}

async function pollStatus() {
  if (polling) return;
  polling = true;
  try {
    status.value = await api.llamaStatus();
    statusAt.value = Date.now();
    statusError.value = "";
    const reason = status.value?.last_exit_reason;
    if (reason && reason !== lastExitReasonShown && !status.value?.running) {
      lastExitReasonShown = reason;
      offerOomRetry(reason);
    }
    if (!reason) lastExitReasonShown = null;
  } catch (e) {
    statusError.value = `状态刷新失败：${e}（保留最后已知数据）`;
  } finally {
    polling = false;
  }
  await pollNodeProgress();
  if (logFollow.value) nextTick(scrollLogToBottom);
}

function startPoll() {
  stopPoll();
  pollTimer = window.setInterval(pollStatus, 1500);
}
function stopPoll() {
  if (pollTimer) window.clearInterval(pollTimer);
  pollTimer = undefined;
}

onMounted(async () => {
  loadChat();
  await refresh();
  startPoll();
  listenEvent("models-changed", () => {
    if (isActive) refreshModels(true);
    else dirtyModels = true;
  }).then((u) => (unlistenModels = u));
  listenEvent("llama-status", () => {
    if (isActive) pollStatus();
  }).then((u) => {
    const prev = unlistenModels;
    unlistenModels = () => {
      prev?.();
      u();
    };
  });
  onFocus = () => {
    if (isActive) refresh();
  };
  window.addEventListener("focus", onFocus);
});

onActivated(() => {
  isActive = true;
  if (dirtyModels) {
    dirtyModels = false;
    refreshModels(true);
  }
  refresh();
  pollStatus();
  startPoll();
});
onDeactivated(() => {
  isActive = false;
  stopPoll();
});

onUnmounted(() => {
  stopPoll();
  unlistenModels?.();
  unlistenModels = null;
  if (onFocus) window.removeEventListener("focus", onFocus);
  onFocus = null;
});
</script>

<template>
  <div class="page">
    <el-row :gutter="16">
      <el-col :span="14">
        <el-card shadow="never">
          <template #header>
            <div class="card-head">
              <span>推理服务控制</span>
              <el-tag v-if="chatReady" type="success">可对话</el-tag>
              <el-tag v-else-if="status?.running" type="warning">
                {{ loadingPhase?.phase || "加载中" }} {{ fmtPct(loadingPhase?.percent, false) }}%
              </el-tag>
              <el-tag v-else type="info">未运行</el-tag>
            </div>
          </template>

          <div v-if="statusError || statusAt" class="hint" style="margin-bottom: 8px">
            {{ statusError || `最后更新 ${new Date(statusAt).toLocaleTimeString("zh-CN")}` }}
          </div>
          <el-progress
            v-if="status?.running && !chatReady && loadingPhase"
            :percentage="progressPct"
            :format="() => `${fmtPct(loadingPhase?.percent, false)}%`"
            :stroke-width="14"
            striped
            striped-flow
            style="margin-bottom: 14px"
          />
          <div
            v-if="status?.running && !chatReady && loadingPhase"
            class="hint"
            style="margin-bottom: 14px"
          >
            {{ loadingPhase.phase }} · 已耗时 {{ fmtUptime(status.uptime_s) }}（就绪判定来自
            /health 探测，不是估算）
          </div>

          <el-alert
            v-if="status?.failure"
            type="error"
            :closable="false"
            style="margin-bottom: 14px"
          >
            <template #title>
              <b>启动失败：{{ stageLabel(status.failure.stage) }}（{{ kindLabel(status.failure.kind) }}）</b>
            </template>
            <div class="failure-body">
              <div><b>哪台电脑：</b>{{ failureLocation() }}</div>
              <div>
                <b>哪张卡/后端：</b>{{ status.backend_evidence?.requested || "见下方日志与证据" }}
              </div>
              <div><b>哪一阶段：</b>{{ stageLabel(status.failure.stage) }} · {{ status.failure.summary }}</div>
              <div>
                <b>证据：</b>
                <ul v-if="status.failure.evidence.length" class="evidence">
                  <li v-for="(e, i) in status.failure.evidence" :key="i"><code>{{ e }}</code></li>
                </ul>
                <span v-else class="hint">日志未包含可引用的错误行</span>
              </div>
              <div>
                <b>可执行动作：</b>
                <ul>
                  <li v-for="(s, i) in status.failure.suggestions" :key="i">{{ s }}</li>
                </ul>
              </div>
              <div>
                <b>下一步：</b>
                {{
                  status.plan_history?.length
                    ? status.plan_history[status.plan_history.length - 1]
                    : "修正上述问题后重新启动；完整日志在页面底部。"
                }}
              </div>
            </div>
          </el-alert>
          <el-alert
            v-else-if="status?.last_exit_reason && !status?.running"
            type="error"
            :closable="false"
            title="上次运行失败"
            :description="status.last_exit_reason"
            style="margin-bottom: 14px"
          />

          <div
            v-if="
              status &&
              (status.running || status.backend_evidence?.initialized || status.backend_evidence?.requested)
            "
            style="margin-bottom: 14px"
          >
            <div class="card-head" style="margin-bottom: 6px">
              <span>后端证据（请求 / 已初始化 / 本次分配）</span>
              <span class="hint">来自真实启动日志，未知项显示「等待上报」</span>
            </div>
            <el-descriptions :column="3" size="small" border>
              <el-descriptions-item label="请求">
                {{ status.backend_evidence?.requested || "等待上报" }}
              </el-descriptions-item>
              <el-descriptions-item label="已初始化">
                {{ status.backend_evidence?.initialized || "等待上报" }}
              </el-descriptions-item>
              <el-descriptions-item label="本次分配">
                {{ status.backend_evidence?.assignment || "等待上报" }}
              </el-descriptions-item>
            </el-descriptions>
            <div v-if="status.backend_evidence?.note" class="hint" style="margin-top: 6px">
              ⚠️ {{ status.backend_evidence.note }}
            </div>
          </div>

          <div v-if="status?.plan_history?.length" style="margin-bottom: 14px">
            <div class="card-head" style="margin-bottom: 6px">
              <span>本次启动计划记录（原方案 → 自动调整 → 最终配置）</span>
            </div>
            <ul class="plan-history">
              <li v-for="(p, i) in status.plan_history" :key="i">{{ p }}</li>
            </ul>
          </div>

          <el-form label-width="110px" label-position="left">
            <el-form-item label="模型">
              <el-select v-model="selectedModel" placeholder="选择可用模型" style="width: 100%">
                <el-option
                  v-for="m in models"
                  :key="m.id"
                  :value="m.id"
                  :label="`${m.name}（${m.status === 'ok' ? '可用' : '不可用'}）`"
                  :disabled="m.status !== 'ok'"
                />
              </el-select>
            </el-form-item>
            <el-form-item label="上下文大小">
              <el-input-number v-model="ctxSize" :min="512" :max="131072" :step="1024" />
            </el-form-item>
            <el-form-item label="GPU 层数">
              <el-slider v-model="ngl" :min="0" :max="999" show-input style="width: 100%" />
              <span class="hint">-ngl 99 表示尽量全部放 GPU；分布式模式下各节点按显存自动分配</span>
            </el-form-item>
            <el-form-item label="计算模式">
              <el-select
                :model-value="status?.compute_mode ?? 0"
                style="width: 100%"
                :disabled="!!status?.running"
                @change="(v: number) => onComputeModeChange(v)"
              >
                <el-option
                  v-for="m in COMPUTE_MODES"
                  :key="m.value"
                  :label="m.label"
                  :value="m.value"
                />
              </el-select>
              <span class="hint">CPU 模式用 --device none + -ngl 0；GPU 模式自动选择 CUDA / Vulkan；下次启动生效</span>
            </el-form-item>
            <el-form-item label="服务端口">
              <el-input-number v-model="port" :min="1024" :max="65535" />
            </el-form-item>
            <el-form-item label="思考模式">
              <div class="thinking-row">
                <el-switch v-model="thinkingEnabled" active-text="开启思考" />
                <el-select
                  v-model="thinkingBudget"
                  :disabled="!thinkingEnabled"
                  style="width: 240px"
                  size="small"
                >
                  <el-option
                    v-for="o in budgetOptions"
                    :key="o.value"
                    :label="o.label"
                    :value="o.value"
                  />
                </el-select>
              </div>
              <span class="hint">对思考型模型生效（如 Qwen3 / Gemma 思考版）；不支持时自动回退默认行为</span>
            </el-form-item>
          </el-form>

          <div class="actions">
            <el-button type="primary" :disabled="!!status?.running" @click="start">
              启动服务
            </el-button>
            <el-button type="danger" :disabled="!status?.running" @click="stop">
              停止服务
            </el-button>
            <el-button
              :disabled="!chatReady || benching"
              :loading="benching"
              @click="quickBench"
            >
              快速评测（几秒）
            </el-button>
            <el-button :disabled="!chatReady" @click="clearChat">清空对话</el-button>
          </div>

          <el-alert
            v-if="benchResult"
            type="success"
            :closable="false"
            style="margin-top: 12px"
            :title="`评测结果：首字 ${benchResult.first_token_ms ?? '-'} ms · 生成速度 ${benchResult.tokens_per_sec} tok/s（近似）· 总耗时 ${(benchResult.total_ms / 1000).toFixed(1)}s`"
            :description="benchResult.note"
          />

          <el-descriptions
            v-if="status"
            :column="2"
            size="small"
            border
            style="margin-top: 14px"
          >
            <el-descriptions-item label="服务地址">
              {{ status.running ? `${status.base_url}（本机+局域网）` : "-" }}
            </el-descriptions-item>
            <el-descriptions-item label="运行时长">
              {{ status.running ? fmtUptime(status.uptime_s) : "-" }}
            </el-descriptions-item>
            <el-descriptions-item label="当前模型">
              {{ status.model_name || "-" }}
            </el-descriptions-item>
            <el-descriptions-item label="RPC 节点">
              {{ status.rpc_targets.length ? status.rpc_targets.join(", ") : "仅本机" }}
            </el-descriptions-item>
          </el-descriptions>

          <!-- 各节点加载进度 -->
          <div v-if="status?.running && status.rpc_targets.length" style="margin-top: 14px">
            <div class="card-head" style="margin-bottom: 8px">
              <span class="hint">各节点权重接收进度</span>
              <el-tag size="small" :type="chatReady ? 'success' : 'warning'">
                {{ chatReady ? "全部就绪" : "分发中" }}
              </el-tag>
            </div>
            <div v-for="n in nodeProgress" :key="n.id" class="node-progress-row">
              <span class="node-progress-name">{{ n.hostname }}</span>
              <el-progress
                :percentage="Math.min(chatReady ? 100 : 99.99, Math.max(0, n.pct ?? 0))"
                :format="() => `${fmtPct(n.pct, chatReady)}%`"
                :stroke-width="10"
                :status="chatReady ? 'success' : undefined"
                style="flex: 1"
              />
            </div>
            <div v-if="!nodeProgress.length" class="hint">正在收集节点进度…</div>
          </div>
        </el-card>
      </el-col>

      <el-col :span="10">
        <el-card shadow="never">
          <template #header>
            <div class="card-head">
              <span>测试对话</span>
              <span v-if="phaseText" class="phase-text">
                <el-icon class="is-loading" style="vertical-align: -2px"><i /></el-icon>
                {{ phaseText }}
              </span>
              <span v-else class="hint">调用本机 {{ status?.base_url }}/v1 验证可用</span>
            </div>
          </template>
          <div id="chat-box" class="chat-box">
            <div v-if="!chat.length" class="chat-msg assistant">
              服务状态变为「可对话」后，在这里输入内容测试。
            </div>
            <div v-for="(m, i) in chat" :key="i" :class="['chat-msg', m.role]">
              <details v-if="m.reasoning" class="reasoning" :open="!m.done">
                <summary>思考过程（{{ m.reasoning.length }} 字）</summary>
                <div class="reasoning-body">{{ m.reasoning }}</div>
              </details>
              <template v-if="m.content || m.done || !m.reasoning">{{ m.content }}<span v-if="!m.done && !chatPhase" class="cursor">▌</span></template>
              <span v-else-if="!m.done" class="cursor">▌</span>
            </div>
          </div>
          <div style="display: flex; gap: 8px">
            <el-input
              v-model="chatInput"
              placeholder="输入测试内容…"
              :disabled="!chatReady || chatting"
              @keyup.enter="sendChat"
            />
            <el-button
              v-if="!chatting"
              type="primary"
              :disabled="!chatReady"
              @click="sendChat"
            >
              发送
            </el-button>
            <el-button v-else type="danger" plain @click="stopGeneration">停止</el-button>
          </div>
        </el-card>
      </el-col>
    </el-row>

    <el-card shadow="never" style="margin-top: 16px">
      <template #header>
        <div class="card-head">
          <span>llama-server 实时日志</span>
          <div style="display: flex; gap: 8px; align-items: center">
            <span class="hint">分布式层分配信息会出现在这里</span>
            <el-button v-if="!logFollow" size="small" type="primary" plain @click="backToLatestLog">
              回到最新
            </el-button>
          </div>
        </div>
      </template>
      <div id="llama-log-panel" class="log-panel" style="height: 300px" @scroll="onLogScroll">
        {{ status?.logs?.join("\n") || "暂无日志" }}
      </div>
    </el-card>
  </div>
</template>

<style scoped>
.card-head {
  display: flex;
  justify-content: space-between;
  align-items: center;
  gap: 8px;
}
.hint {
  color: var(--el-text-color-secondary);
  font-size: 12px;
  font-weight: 400;
}
.actions {
  display: flex;
  gap: 10px;
}
.failure-body {
  font-size: 13px;
  line-height: 1.7;
}
.failure-body ul {
  margin: 2px 0 2px 18px;
  padding: 0;
}
.evidence code {
  font-size: 11px;
  word-break: break-all;
  white-space: pre-wrap;
}
.plan-history {
  margin: 0;
  padding-left: 18px;
  font-size: 12px;
  color: var(--el-text-color-secondary);
  line-height: 1.7;
}
.thinking-row {
  display: flex;
  gap: 12px;
  align-items: center;
  width: 100%;
}
.node-progress-row {
  display: flex;
  align-items: center;
  gap: 10px;
  margin-bottom: 6px;
}
.node-progress-name {
  width: 130px;
  font-size: 12px;
  color: var(--el-text-color-regular);
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
}
.phase-text {
  color: var(--el-color-primary);
  font-size: 12px;
}
.reasoning {
  margin: 4px 0;
  font-size: 12px;
}
.reasoning summary {
  cursor: pointer;
  color: var(--el-text-color-secondary);
}
.reasoning-body {
  white-space: pre-wrap;
  color: var(--el-text-color-secondary);
  border-left: 2px solid var(--el-border-color);
  padding-left: 8px;
  margin: 6px 0;
}
.cursor {
  display: inline-block;
  animation: blink 1s step-start infinite;
  color: var(--el-color-primary);
}
@keyframes blink {
  50% { opacity: 0; }
}
</style>
