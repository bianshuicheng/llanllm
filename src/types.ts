export interface NodeView {
  id: string;
  hostname: string;
  ip: string;
  ips: string[];
  gpu: string | null;
  vram_total_mb: number | null;
  vram_free_mb: number | null;
  gpu_kind: "dedicated" | "integrated" | null;
  vram_shared_mb: number | null;
  gpu_util_pct: number | null;
  gpu_mem_used_mb: number | null;
  compute_backend: string | null;
  cpu_pct: number | null;
  mem_used_mb: number | null;
  mem_total_mb: number | null;
  net_rx_bps: number | null;
  net_tx_bps: number | null;
  version: string;
  online: boolean;
  paired: boolean;
  enabled: boolean;
  ctl_port: number;
  rpc_port: number;
}

export interface NodeProgress {
  id: string;
  hostname: string;
  pct: number | null;
}

export interface ModelRow {
  id: string;
  name: string;
  path: string;
  size: number;
  mtime: number;
  source: "import" | "download" | string;
  quant: string | null;
  hf_repo: string | null;
  added_at: number;
  status: string; // ok | missing | size_mismatch | unknown
}

export interface LlamaProgress {
  phase: string;
  percent: number;
}

export interface BackendDevice {
  backend: string;
  index: number;
  name: string;
  vram_mb: number | null;
  vram_free_mb: number | null;
}

export interface AdapterId {
  name: string;
  dedicated_mb: number;
  shared_mb: number;
  luid: string;
  vendor_id: number;
  device_id: number;
}

export interface DeviceChoice {
  backend: string | null;
  adapter: AdapterId | null;
  pinned: boolean;
  pending_reason: string | null;
}

export interface DeviceList {
  devices: BackendDevice[];
  adapters?: AdapterId[];
  choice?: DeviceChoice;
  current?: number;
  applied?: [string, number] | null;
  auto_adapt?: boolean;
  lock_ctx?: boolean;
  lock_ngl?: boolean;
}

export interface FailureDiag {
  stage: string;
  kind: string;
  summary: string;
  suggestions: string[];
  evidence: string[];
  endpoint: string | null;
}

export interface BackendEvidence {
  requested: string | null;
  initialized: string | null;
  assignment: string | null;
  note: string | null;
}

export interface LlamaStatus {
  running: boolean;
  port: number;
  model_name: string | null;
  model_path: string | null;
  uptime_s: number;
  ctx_size: number | null;
  ngl: number | null;
  rpc_targets: string[];
  logs: string[];
  base_url: string;
  progress: LlamaProgress | null;
  chat_ready: boolean;
  model_size: number | null;
  last_exit_reason: string | null;
  compute_mode: number;
  backend_evidence: BackendEvidence;
  failure: FailureDiag | null;
  plan_history: string[];
}

export interface SelfMetrics {
  cpu_pct: number;
  mem_used_mb: number;
  mem_total_mb: number;
  gpu: { name: string | null; kind: string | null; vram_total_mb: number | null };
}

export interface MasterInfo {
  master_id: string;
  master_name: string;
  models_dir: string;
  cache_dir: string;
  cache_bytes: number;
  version: string;
  runtime_ok: boolean;
  runtime_message: string;
  local_ips: string[];
  metrics: SelfMetrics | null;
}

export interface GpuDeviceOption {
  index: number;
  name: string;
  backend: string;
}

export interface AgentStatusView {
  id: string;
  hostname: string;
  ips: string[];
  gpu: string | null;
  gpu_kind: "dedicated" | "integrated" | null;
  vram_total_mb: number | null;
  vram_shared_mb: number | null;
  vram_free_mb: number | null;
  gpu_util_pct: number | null;
  gpu_mem_used_mb: number | null;
  compute_backend: string | null;
  paired: boolean;
  master_id: string | null;
  master_name: string | null;
  master_ip: string | null;
  rpc_running: boolean;
  rpc_pid: number | null;
  rpc_uptime_s: number;
  rpc_port: number;
  cache_bytes: number;
  cache_dir: string;
  logs: string[];
  rpc_logs: string[];
  version: string;
  firewall_ok: boolean;
  bootstrap_pending: boolean;
  runtime_ok: boolean;
  runtime_message: string;
  autostart: boolean;
  gpu_device: number;
  gpu_devices: GpuDeviceOption[];
  device_choice?: DeviceChoice;
  devices?: BackendDevice[];
  device_applied?: [string, number] | null;
  ctl_connected?: boolean;
  addr_hint?: { ip: string; port: number } | null;
  discovered_masters?: { master_id: string; ip: string; port: number }[];
  master_candidates?: { ip: string; port: number; source: string; failures: number }[];
  last_conn_error?: [number, string] | null;
  last_presence_s_ago?: number | null;
  broadcast_targets?: string[];
  conn_log_path?: string;
  is_admin: boolean;
  compute_mode: number;
  capability: {
    vram_dedicated_mb: number;
    vram_shared_mb: number;
    cpu_cores: number;
    vulkan_icds: number;
    recommend: number;
    reason: string;
  };
}

export interface BootstrapToken {
  id: string;
  label: string;
  created_at: number;
  expires_at: number; // 0 = 长期有效
  use_count: number;
  last_used_at: number | null;
}

export interface PinInfo {
  pin: string;
  expires_in_s: number;
}

export function fmtBytes(n: number | null | undefined): string {
  if (n == null) return "-";
  if (n >= 1024 ** 3) return (n / 1024 ** 3).toFixed(2) + " GB";
  if (n >= 1024 ** 2) return (n / 1024 ** 2).toFixed(1) + " MB";
  if (n >= 1024) return (n / 1024).toFixed(1) + " KB";
  return n + " B";
}

export function fmtUptime(s: number): string {
  if (s < 60) return `${s} 秒`;
  if (s < 3600) return `${Math.floor(s / 60)} 分 ${s % 60} 秒`;
  return `${Math.floor(s / 3600)} 时 ${Math.floor((s % 3600) / 60)} 分`;
}

export function fmtBps(bps: number | null | undefined): string {
  if (bps == null) return "-";
  if (bps >= 1024 ** 2) return `${(bps / 1024 ** 2).toFixed(1)} MB/s`;
  if (bps >= 1024) return `${(bps / 1024).toFixed(1)} KB/s`;
  return `${bps} b/s`;
}

export function gpuKindLabel(kind: string | null | undefined): string {
  if (kind === "integrated") return "核显（共享内存）";
  if (kind === "dedicated") return "独显";
  return "";
}

/** 进度百分比统一两位小数：未知显示「等待上报」，未就绪不超过 99.99 */
export function fmtPct(v: number | null | undefined, ready = false): string {
  if (v == null || !Number.isFinite(v)) return "等待上报";
  let p = Math.min(100, Math.max(0, v));
  if (!ready && p >= 100) p = 99.99;
  return p.toFixed(2);
}

export interface CudaPackageFile {
  name: string;
  size: number;
  sha256: string;
}

export interface CudaManifestSummary {
  id: string;
  runtime_build: string;
  cuda_version: string;
  url: string;
  size: number;
  install_bytes: number;
  files: CudaPackageFile[];
}

export interface CudaTask {
  active: boolean;
  kind: string;
  component_id?: string | null;
  bytes: number;
  total: number;
  speed_bps: number;
  state: string;
  message?: string | null;
  pending_activation: boolean;
}

export interface CudaStatus {
  manifest?: CudaManifestSummary | null;
  manifest_id?: string | null;
  installed: boolean;
  installed_id?: string | null;
  installed_at?: number | null;
  package_cached: boolean;
  cache_bytes: number;
  free_bytes: number;
  nvidia_device: boolean;
  nvidia_name?: string | null;
  driver_present: boolean;
  cuda_visible: boolean;
  runtime_busy: boolean;
  files_dir: string;
  note?: string | null;
  actual_cuda?: boolean;
  pending_activation?: boolean;
  consistency_note?: string | null;
  download_allowed?: boolean;
  relay_active?: boolean;
  task?: CudaTask;
}

export interface AiConnectionInfo {
  version: string;
  master_name: string;
  app_exe: string | null;
  mcp: {
    adapter_path: string | null;
    adapter_available: boolean;
    adapter_args: string[];
    api: {
      port: number;
      config_path: string;
      started_at: number;
      protocol: string;
      error: string | null;
    } | null;
    config_path: string;
    config_exists: boolean;
    config_file: string;
    protocol_note: string;
    tools: string[];
    write_operations: boolean;
    unavailable_reason: string | null;
  };
  model_api: {
    running: boolean;
    chat_ready: boolean;
    port: number;
    model_ids: string[];
    discovery_error: string | null;
    base_urls: { label: string; url: string; local_only: boolean }[];
    probe_origin: string;
    auth_note: string;
  };
  local_mcp: {
    saved_path: string | null;
    effective_path: string | null;
    effective_now: boolean;
    running: boolean;
    note: string;
  };
}

export interface McpConfigPreview {
  valid: boolean;
  error: string | null;
  error_field?: string;
  servers: string[];
  preview: string;
}
