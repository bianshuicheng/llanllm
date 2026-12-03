import { invoke } from "@tauri-apps/api/core";
import { listen, type UnlistenFn } from "@tauri-apps/api/event";
import type {
  AgentStatusView,
  BootstrapToken,
  AiConnectionInfo,
  CudaStatus,
  DeviceList,
  McpConfigPreview,
  LlamaStatus,
  MasterInfo,
  ModelRow,
  NodeProgress,
  NodeView,
  PinInfo,
} from "./types";

export const api = {
  getRole: () => invoke<string>("get_role"),

  // —— 主控 ——
  getMasterInfo: () => invoke<MasterInfo>("get_master_info"),
  getNodes: () => invoke<NodeView[]>("get_nodes"),
  createPairPin: (nodeId: string) =>
    invoke<PinInfo>("create_pair_pin", { nodeId }),
  cancelPairPin: () => invoke<void>("cancel_pair_pin"),
  removeNode: (nodeId: string) => invoke<string>("remove_node", { nodeId }),
  setNodeEnabled: (nodeId: string, enabled: boolean) =>
    invoke<string>("set_node_enabled", { nodeId, enabled }),
  importModelDialog: () => invoke<ModelRow>("import_model_dialog"),
  importModel: (path: string) => invoke<ModelRow>("import_model", { path }),
  listModels: () => invoke<ModelRow[]>("list_models"),
  relocateModelDialog: (id: string) => invoke<ModelRow>("relocate_model_dialog", { id }),
  relocateModel: (id: string, newPath: string) =>
    invoke<ModelRow>("relocate_model", { id, newPath }),
  removeModel: (id: string, deleteFile: boolean) =>
    invoke<string>("remove_model", { id, deleteFile }),
  getModelsDir: () => invoke<string>("get_models_dir"),
  setModelsDir: (newDir: string, moveFiles: boolean) =>
    invoke<{ moved: number; dir: string; message: string }>("set_models_dir", {
      newDir,
      moveFiles,
    }),
  openDir: (path: string) => invoke<void>("open_dir", { path }),
  llamaStart: (modelId: string, ctxSize: number, ngl: number, port: number) =>
    invoke<LlamaStatus>("llama_start", { modelId, ctxSize, ngl, port }),
  llamaStop: () => invoke<LlamaStatus>("llama_stop"),
  llamaStatus: () => invoke<LlamaStatus>("llama_status"),
  llamaNodesProgress: () => invoke<NodeProgress[]>("llama_nodes_progress"),
  quickBench: (prompt?: string) =>
    invoke<{
      first_token_ms: number | null;
      total_ms: number;
      tokens_approx: number;
      tokens_per_sec: number;
      note: string;
    }>("quick_bench", { prompt: prompt ?? null }),
  setComputeMode: (mode: number) => invoke<string>("set_compute_mode", { mode }),
  getMcpConfig: () =>
    invoke<{ path: string; exists: boolean; json_preview: string }>("get_mcp_config"),
  setMcpConfig: (path: string) => invoke<string>("set_mcp_config", { path }),
  nodeRequest: (nodeId: string, method: string, params: object) =>
    invoke<unknown>("node_request", { nodeId, method, params }),
  clearNodeCache: (nodeId: string) => invoke<string>("clear_node_cache", { nodeId }),
  clearMasterCache: () => invoke<string>("clear_master_cache"),
  masterCacheInfo: () => invoke<{ bytes: number; path: string; human: string }>("master_cache_info"),
  allowDiscoveryFirewall: () => invoke<string>("allow_discovery_firewall"),
  exportAgentInstaller: (label?: string) =>
    invoke<string>("export_agent_installer", { label: label ?? null }),
  listBootstrapTokens: () => invoke<BootstrapToken[]>("list_bootstrap_tokens"),
  revokeBootstrapToken: (id: string) => invoke<string>("revoke_bootstrap_token", { id }),

  // —— 开机自启 / 被控更新 ——
  autostartStatus: () => invoke<boolean>("autostart_status"),
  autostartSet: (enabled: boolean) => invoke<boolean>("autostart_set", { enabled }),
  pushAgentUpdate: (nodeId: string) => invoke<string>("push_agent_update", { nodeId }),
  agentAutostartSet: (enabled: boolean) => invoke<boolean>("agent_autostart_set", { enabled }),
  setAgentGpuDevice: (index: number) =>
    invoke<string>("set_agent_gpu_device", { index }),
  setAgentComputeMode: (mode: number) =>
    invoke<string>("set_agent_compute_mode", { mode }),
  masterGpuDevices: () => invoke<DeviceList>("master_gpu_devices"),
  setMasterGpuDevice: (index: number) => invoke<string>("set_master_gpu_device", { index }),
  setMasterGpuChoice: (backend: string, index: number) =>
    invoke<string>("set_master_gpu_choice", { backend, index }),
  setMasterGpuAuto: () => invoke<string>("set_master_gpu_auto"),
  setAutoAdapt: (enabled: boolean) => invoke<string>("set_auto_adapt", { enabled }),
  setLlamaLocks: (lockCtx: boolean, lockNgl: boolean) =>
    invoke<string>("set_llama_locks", { lockCtx, lockNgl }),
  setAgentDevice: (backend: string, index: number) =>
    invoke<string>("set_agent_device", { backend, index }),
  setAgentDeviceAuto: () => invoke<string>("set_agent_device_auto"),
  setAgentMasterAddr: (ip: string, port?: number) =>
    invoke<string>("set_agent_master_addr", { ip, port: port ?? null }),
  clearAgentMasterAddr: () => invoke<string>("clear_agent_master_addr"),
  openAgentLogDir: () => invoke<void>("open_agent_log_dir"),
  agentDiag: () => invoke<Record<string, unknown>>("agent_diag"),
  cudaLocalStatus: () => invoke<CudaStatus>("cuda_local_status"),
  cudaLocalDownload: () => invoke<string>("cuda_local_download"),
  cudaLocalCancel: () => invoke<string>("cuda_local_cancel"),
  cudaLocalActivate: () => invoke<string>("cuda_local_activate"),
  cudaLocalRemove: () => invoke<string>("cuda_local_remove"),
  cudaLocalClearCache: () => invoke<string>("cuda_local_clear_cache"),
  cudaRelayToNode: (nodeId: string) => invoke<string>("cuda_relay_to_node", { nodeId }),
  aiConnectionInfo: () => invoke<AiConnectionInfo>("ai_connection_info"),
  aiTestModelApi: (baseUrl: string, modelId: string) =>
    invoke<{
      ok: boolean;
      probe_origin: string;
      base_url: string;
      model: string;
      models: string[];
      reply: string;
      latency_ms: number;
      note: string;
    }>("ai_test_model_api", { baseUrl, modelId }),
  aiTestMcp: () =>
    invoke<{
      ok: boolean;
      adapter_path: string;
      tools: string[];
      called_tool: string;
      status_preview: string;
      note: string;
    }>("ai_test_mcp"),
  pickMcpConfigFile: () => invoke<string>("pick_mcp_config_file"),
  mcpConfigPreview: (path: string) => invoke<McpConfigPreview>("mcp_config_preview", { path }),
  llamaRestart: () => invoke<unknown>("llama_restart"),

  // —— HF 下载 ——
  hfListFiles: (repoId: string) =>
    invoke<{ path: string; size: number }[]>("hf_list_files", { repoId }),
  hfDownload: (repoId: string, files: { path: string; size: number }[]) =>
    invoke<string>("hf_download", { repoId, files }),
  hfCancel: () => invoke<void>("hf_cancel"),
  hfStatus: () =>
    invoke<{
      repo: string;
      file: string;
      file_index: number;
      file_total: number;
      bytes_done: number;
      bytes_total: number;
      speed_bps: number;
      eta_s: number | null;
      state: string;
      message: string | null;
    } | null>("hf_status"),
  getHfMirror: () => invoke<string>("get_hf_mirror"),
  setHfMirror: (mirror: string) => invoke<string>("set_hf_mirror", { mirror }),

  // —— 被控 ——
  agentStatus: () => invoke<AgentStatusView>("agent_status"),
  submitPairPin: (pin: string) => invoke<string>("submit_pair_pin", { pin }),
  unpair: () => invoke<string>("unpair"),
  rpcRestart: () => invoke<string>("rpc_restart"),
  rpcStop: () => invoke<string>("rpc_stop"),
  clearAgentCache: () => invoke<string>("clear_agent_cache"),
  openAgentCacheDir: () => invoke<void>("open_agent_cache_dir"),
  setAgentRpcPort: (port: number) => invoke<string>("set_agent_rpc_port", { port }),
};

export function listenEvent<T>(name: string, cb: (payload: T) => void): Promise<UnlistenFn> {
  return listen<T>(name, (e) => cb(e.payload));
}
