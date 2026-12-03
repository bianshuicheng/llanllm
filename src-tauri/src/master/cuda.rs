//! 主控侧 CUDA 组件管理：本机组件 + 逐节点授权/下载/转发（不含基础包内置）。
//!
//! 所有下载均由用户明确触发；自动选卡/启动/节点上线不会调用这里。
//! 节点侧以自身清单校验，主控转发的包也必须由节点重新计算 SHA-256。

use crate::common::cuda_component::{
    probe_runtime, free_space, CudaComponent, CudaComponentStatus, CudaManifest, DownloadProgress,
    InstallOutcome,
};
use crate::master::state::AppState;
use serde::Serialize;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use tauri::{AppHandle, Emitter};

#[derive(Debug, Clone, Serialize, Default)]
pub struct CudaTask {
    pub active: bool,
    /// download | install | relay
    pub kind: String,
    pub component_id: Option<String>,
    pub bytes: u64,
    pub total: u64,
    pub speed_bps: u64,
    /// idle | downloading | verifying | installing | pending | done | failed | cancelled
    pub state: String,
    pub message: Option<String>,
    pub pending_activation: bool,
}

#[derive(Serialize)]
pub struct CudaLocalView {
    #[serde(flatten)]
    pub component: CudaComponentStatus,
    pub task: CudaTask,
    pub actual_cuda: bool,
    pub pending_activation: bool,
    pub consistency_note: Option<String>,
}

struct ActiveTaskGuard<'a> {
    mgr: &'a CudaManager,
}

impl Drop for ActiveTaskGuard<'_> {
    fn drop(&mut self) {
        let mut t = self.mgr.task.lock().unwrap();
        if t.active {
            t.active = false;
            t.state = "failed".into();
            if t.message.is_none() {
                t.message = Some("任务中断：请查看错误提示后重试（断点保留）".into());
            }
            *self.mgr.cancel.lock().unwrap() = None;
        }
    }
}

pub struct CudaManager {
    task: Mutex<CudaTask>,
    cancel: Mutex<Option<Arc<AtomicBool>>>,
    note: Mutex<Option<String>>,
}

impl Default for CudaManager {
    fn default() -> Self {
        Self::new()
    }
}

impl CudaManager {
    pub fn new() -> Self {
        CudaManager {
            task: Mutex::new(CudaTask::default()),
            cancel: Mutex::new(None),
            note: Mutex::new(None),
        }
    }

    fn component() -> Result<CudaComponent, String> {
        let runtime = crate::common::paths::runtime_dir()
            .ok_or("未找到 llama.cpp 运行时目录，无法管理 CUDA 组件")?;
        Ok(CudaComponent::new(runtime, crate::common::paths::data_dir()))
    }

    /// 启动时处理旧版内置 CUDA 残留（复用完全匹配的文件，否则清理）。
    pub fn ensure_consistent(&self) {
        if let Ok(c) = Self::component() {
            let rep = c.ensure_consistent();
            if rep.adopted || !rep.removed.is_empty() {
                *self.note.lock().unwrap() = rep.note.clone();
                if let Some(n) = rep.note {
                    eprintln!("[cuda] {n}");
                }
            }
        }
    }

    pub fn local_status(&self, state: &AppState) -> CudaLocalView {
        let component = Self::component().ok();
        let manifest = component
            .as_ref()
            .map(|c| c.manifest())
            .unwrap_or_else(|| Err("未找到运行时".into()));
        let busy = state.llama.lock().unwrap().is_some();
        let view = state.llama_status();
        let actual_cuda = view
            .backend_evidence
            .assignment
            .as_deref()
            .map(|a| a.starts_with("CUDA"))
            .unwrap_or(false)
            || view.backend_evidence.initialized.as_deref() == Some("CUDA");
        let status = component
            .map(|c| {
                let pending = c
                    .manifest()
                    .ok()
                    .map(|m| c_staging_exists(&c, &m))
                    .unwrap_or(false);
                let mut st = c.status(manifest, busy, actual_cuda);
                if pending && !st.installed {
                    st.note = Some("组件已下载并校验，等待停止推理后激活".into());
                } else if st.installed && !actual_cuda {
                    st.note = Some("CUDA 组件已安装；重启推理服务后生效".into());
                }
                st
            })
            .unwrap_or_else(|| {
                let mut st = CudaComponentStatus::default();
                st.note = Some("未找到 llama.cpp 运行时目录".into());
                st
            });
        let task = self.task.lock().unwrap().clone();
        CudaLocalView {
            pending_activation: task.pending_activation,
            component: status,
            task,
            actual_cuda,
            consistency_note: self.note.lock().unwrap().clone(),
        }
    }

    /// 用户明确点击「下载并安装」后调用；不做自动触发。
    pub fn start_local_download(
        self: &Arc<Self>,
        app: AppHandle,
        state: Arc<AppState>,
    ) -> Result<String, String> {
        {
            let t = self.task.lock().unwrap();
            if t.active {
                return Err(format!(
                    "已有 CUDA 任务在进行（{}），请等待或先取消",
                    t.state
                ));
            }
        }
        let comp = Self::component()?;
        let manifest = comp.manifest()?;
        let nvidia = crate::common::cuda_component::nvidia_device_name();
        if nvidia.is_none() {
            return Err("未检测到 NVIDIA 显卡，不需要下载 CUDA 组件（CPU/Vulkan 可正常使用）".into());
        }
        let pkg = comp.package_path(&manifest);
        // 需要：下载包 + 解压 staging + 写入 runtime 的峰值空间
        let need = if pkg.exists() {
            manifest.install_bytes * 2 + 128 * 1024 * 1024
        } else {
            manifest.size + manifest.install_bytes * 2 + 128 * 1024 * 1024
        };
        let free = free_space(&crate::common::paths::data_dir());
        if free < need {
            return Err(format!(
                "磁盘空间不足：下载+安装预计需要约 {} MB，可用 {} MB。可清理缓存后重试。",
                need / 1048576,
                free / 1048576
            ));
        }
        let flag = Arc::new(AtomicBool::new(false));
        *self.cancel.lock().unwrap() = Some(flag.clone());
        {
            let mut t = self.task.lock().unwrap();
            *t = CudaTask {
                active: true,
                kind: "download".into(),
                component_id: Some(manifest.id.clone()),
                total: manifest.size,
                state: "downloading".into(),
                ..Default::default()
            };
        }
        let manager = Arc::clone(self);
        tauri::async_runtime::spawn(async move {
            manager
                .run_install(app, state, comp, manifest, flag)
                .await;
        });
        Ok("已开始下载 CUDA 组件（仅在你点击后触发）".into())
    }

    async fn run_install(
        self: &Arc<Self>,
        app: AppHandle,
        state: Arc<AppState>,
        comp: CudaComponent,
        manifest: CudaManifest,
        cancel: Arc<AtomicBool>,
    ) {
        let task = Arc::clone(self);
        let progress_task = Arc::clone(&task);
        let dl = comp
            .download_package(&manifest, &cancel, move |p: DownloadProgress| {
                let mut t = progress_task.task.lock().unwrap();
                t.kind = "download".into();
                t.state = "downloading".into();
                t.bytes = p.bytes;
                t.total = p.total;
                t.speed_bps = p.speed_bps;
                t.message = if p.resumed_from > 0 {
                    Some(format!("断点续传：从 {} 字节继续", p.resumed_from))
                } else {
                    None
                };
            })
            .await;
        let outcome = match dl {
            Ok(o) => o,
            Err(e) => {
                let mut t = task.task.lock().unwrap();
                t.active = false;
                t.state = if e.contains("取消") { "cancelled".into() } else { "failed".into() };
                t.message = Some(e.clone());
                t.speed_bps = 0;
                *task.cancel.lock().unwrap() = None;
                app.emit("cuda-status", serde_json::json!({"error": e})).ok();
                return;
            }
        };
        {
            let mut t = task.task.lock().unwrap();
            t.kind = "install".into();
            t.state = "verifying".into();
            t.bytes = outcome.bytes;
            t.total = manifest.size;
            t.speed_bps = 0;
            t.message = Some(if outcome.reused {
                "复用已校验的组件缓存".into()
            } else {
                "组件包下载完成，正在校验/解压".into()
            });
        }
        let busy = state.llama.lock().unwrap().is_some();
        let runtime = comp.runtime_dir.clone();
        let probe = move || {
            let r = probe_runtime(&runtime)?;
            if r.cuda_visible {
                Ok(())
            } else {
                Err("运行时未枚举到 CUDA 设备（检查 NVIDIA 驱动/设备）".to_string())
            }
        };
        let install = comp.install(&manifest, &outcome.path, busy, &probe);
        let mut t = task.task.lock().unwrap();
        t.active = false;
        t.speed_bps = 0;
        match install {
            Ok(InstallOutcome::Activated) => {
                invalidate_devices();
                t.state = "done".into();
                t.pending_activation = false;
                t.message = Some("CUDA 组件已安装并通过运行时探测；下次启动推理即可使用".into());
                *task.note.lock().unwrap() =
                    Some("本机 CUDA 组件已安装（运行时探测通过）".into());
            }
            Ok(InstallOutcome::PendingActivation) => {
                t.state = "pending".into();
                t.pending_activation = true;
                t.message = Some(
                    "组件已下载并校验；推理服务正在运行，停止推理后点击「激活」即可（不会自动停止模型）"
                        .into(),
                );
            }
            Err(e) => {
                t.state = "failed".into();
                t.message = Some(e.clone());
            }
        }
        *task.cancel.lock().unwrap() = None;
        app.emit(
            "cuda-status",
            serde_json::json!({"state": t.state.clone(), "message": t.message.clone()}),
        )
        .ok();
    }

    pub fn cancel(&self) -> Result<String, String> {
        let t = self.task.lock().unwrap();
        if !t.active {
            return Ok("当前没有进行中的 CUDA 任务".into());
        }
        if let Some(f) = self.cancel.lock().unwrap().as_ref() {
            f.store(true, Ordering::Relaxed);
        }
        Ok("已请求取消：下载会保留断点，校验/安装阶段无法中断".into())
    }

    pub fn activate(&self, state: &Arc<AppState>, app: &AppHandle) -> Result<String, String> {
        let comp = Self::component()?;
        let manifest = comp.manifest()?;
        let busy = state.llama.lock().unwrap().is_some();
        if busy {
            return Err("推理服务正在运行：为避免中断模型，请先停止推理，再激活 CUDA 组件".into());
        }
        let pkg = comp.package_path(&manifest);
        if !pkg.exists() {
            return Err("组件包尚未下载，请先点击「下载并安装」".into());
        }
        let need = manifest.install_bytes * 2 + 128 * 1024 * 1024;
        if free_space(&crate::common::paths::data_dir()) < need {
            return Err(format!(
                "磁盘空间不足：安装需要约 {} MB，请清理空间后重试",
                need / 1048576
            ));
        }
        let runtime = comp.runtime_dir.clone();
        let probe = move || {
            let r = probe_runtime(&runtime)?;
            if r.cuda_visible {
                Ok(())
            } else {
                Err("运行时未枚举到 CUDA 设备".to_string())
            }
        };
        comp.install(&manifest, &pkg, false, &probe)?;
        invalidate_devices();
        {
            let mut t = self.task.lock().unwrap();
            t.active = false;
            t.state = "done".into();
            t.pending_activation = false;
            t.message = Some("CUDA 组件已激活".into());
        }
        app.emit("cuda-status", serde_json::json!({"state": "done"})).ok();
        Ok("CUDA 组件已激活（运行时探测通过）；下次启动推理服务使用 CUDA".into())
    }

    pub fn remove(&self, state: &Arc<AppState>) -> Result<String, String> {
        let comp = Self::component()?;
        let manifest = comp.manifest()?;
        let busy = state.llama.lock().unwrap().is_some();
        let removed = comp.remove_component(&manifest, busy)?;
        invalidate_devices();
        if removed.is_empty() {
            Ok("本机没有已激活的 CUDA 组件".into())
        } else {
            Ok(format!(
                "已移除本机 CUDA 组件文件：{}。基础 CPU/Vulkan 后端不受影响。",
                removed.join(", ")
            ))
        }
    }

    pub fn clear_cache(&self) -> Result<String, String> {
        let comp = Self::component()?;
        let bytes = comp.clear_cache()?;
        Ok(format!("已清理 CUDA 组件缓存（{} MB）", bytes / 1048576))
    }

    /// 主控下载并转发给指定节点（仍受节点下载许可约束）。
    pub async fn relay_to_node(
        self: &Arc<Self>,
        app: AppHandle,
        state: Arc<AppState>,
        node_id: String,
    ) -> Result<String, String> {
        {
            let t = self.task.lock().unwrap();
            if t.active {
                return Err(format!("已有 CUDA 任务在进行（{}）", t.state));
            }
        }
        let session = state
            .ctl_sessions
            .lock()
            .unwrap()
            .get(&node_id)
            .map(Arc::clone)
            .ok_or("节点未连接（需要节点主动连接主控）")?;
        let hostname = state
            .nodes
            .lock()
            .unwrap()
            .get(&node_id)
            .map(|n| n.info.hostname.clone())
            .unwrap_or_else(|| node_id.clone());
        // 节点自身状态：版本/许可/已安装
        let st = session
            .request("cuda.status", serde_json::json!({}))
            .await
            .map_err(|e| {
                if e.contains("未知") || e.contains("unknown") || e.contains("method") {
                    format!("节点 {hostname} 版本过旧，不支持 CUDA 组件管理，请先升级节点")
                } else {
                    format!("读取节点 {hostname} CUDA 状态失败：{e}")
                }
            })?;
        let allowed = st
            .get("download_allowed")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        if !allowed {
            return Err(format!(
                "节点 {hostname} 未授权下载 CUDA 组件：请先打开该节点的「允许下载 CUDA」"
            ));
        }
        if st.get("installed").and_then(|v| v.as_bool()).unwrap_or(false) {
            return Err(format!("节点 {hostname} 已安装 CUDA 组件，无需传输"));
        }
        let comp = Self::component()?;
        let manifest = comp.manifest()?;
        if st.get("manifest_id").and_then(|v| v.as_str()) != Some(manifest.id.as_str()) {
            return Err(format!(
                "节点 {hostname} 的运行时版本/组件清单与主控不一致，请先升级节点到同版本"
            ));
        }
        let flag = Arc::new(AtomicBool::new(false));
        *self.cancel.lock().unwrap() = Some(flag.clone());
        {
            let mut t = self.task.lock().unwrap();
            *t = CudaTask {
                active: true,
                kind: "relay".into(),
                component_id: Some(manifest.id.clone()),
                total: manifest.size,
                state: "downloading".into(),
                message: Some(format!("正在为节点 {hostname} 准备组件包")),
                ..Default::default()
            };
        }
        let _guard = ActiveTaskGuard { mgr: self.as_ref() };
        // 先确保主控缓存有可校验的包（与主控本机是否安装无关）
        let progress_task = Arc::clone(self);
        let pkg = comp
            .download_package(&manifest, &flag, move |p| {
                let mut t = progress_task.task.lock().unwrap();
                t.bytes = p.bytes;
                t.total = p.total;
                t.speed_bps = p.speed_bps;
                t.message = Some("正在下载组件包到主控缓存".into());
            })
            .await?;
        let begin = session
            .request(
                "cuda.relay.begin",
                serde_json::json!({
                    "component_id": manifest.id,
                    "size": manifest.size,
                }),
            )
            .await
            .map_err(|e| format!("节点拒绝接收：{e}"))?;
        let mut offset = begin.get("offset").and_then(|v| v.as_u64()).unwrap_or(0);
        if offset > manifest.size {
            offset = 0;
        }
        use base64::Engine as _;
        use std::io::{Read, Seek, SeekFrom};
        let mut file = std::fs::File::open(&pkg.path).map_err(|e| format!("读取缓存包失败：{e}"))?;
        file.seek(SeekFrom::Start(offset))
            .map_err(|e| format!("定位缓存包失败：{e}"))?;
        let mut buf = vec![0u8; 512 * 1024];
        let mut sent = offset;
        {
            let mut t = self.task.lock().unwrap();
            t.state = "relaying".into();
            t.bytes = sent;
        }
        loop {
            if flag.load(Ordering::Relaxed) {
                let _ = session.request("cuda.relay.abort", serde_json::json!({})).await;
                let mut t = self.task.lock().unwrap();
                t.active = false;
                t.state = "cancelled".into();
                t.message = Some("已取消转发（节点保留断点）".into());
                *self.cancel.lock().unwrap() = None;
                return Err("已取消转发".into());
            }
            let n = file.read(&mut buf).map_err(|e| format!("读取缓存包失败：{e}"))?;
            if n == 0 {
                break;
            }
            let b64 = base64::engine::general_purpose::STANDARD.encode(&buf[..n]);
            session
                .request("cuda.relay.chunk", serde_json::json!({ "data": b64 }))
                .await
                .map_err(|e| format!("转发失败：{e}（节点保留断点，可重试）"))?;
            sent += n as u64;
            let mut t = self.task.lock().unwrap();
            t.bytes = sent;
            t.message = Some(format!("正在传给节点 {hostname}"));
        }
        let committed = session
            .request("cuda.relay.commit", serde_json::json!({}))
            .await
            .map_err(|e| format!("节点校验/安装失败：{e}"))?;
        {
            let mut t = self.task.lock().unwrap();
            t.active = false;
            t.bytes = manifest.size;
            t.state = "done".into();
            t.message = Some(format!(
                "已传送到节点 {hostname}；节点状态：{}",
                committed
                    .get("state")
                    .and_then(|v| v.as_str())
                    .unwrap_or("已接收")
            ));
            t.pending_activation = committed
                .get("pending_activation")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            *self.cancel.lock().unwrap() = None;
        }
        app.emit("cuda-status", serde_json::json!({"state": "done"})).ok();
        Ok(format!("CUDA 组件已转发给节点 {hostname}"))
    }
}

fn c_staging_exists(c: &CudaComponent, m: &CudaManifest) -> bool {
    c.staging_files_ready(m)
}

#[tauri::command]
pub fn cuda_local_status(state: tauri::State<'_, Arc<AppState>>) -> CudaLocalView {
    state.cuda.local_status(state.inner())
}

#[tauri::command]
pub fn cuda_local_download(
    app: AppHandle,
    state: tauri::State<'_, Arc<AppState>>,
) -> Result<String, String> {
    state.inner().cuda.start_local_download(app, state.inner().clone())
}

#[tauri::command]
pub fn cuda_local_cancel(state: tauri::State<'_, Arc<AppState>>) -> Result<String, String> {
    state.cuda.cancel()
}

#[tauri::command]
pub fn cuda_local_activate(
    app: AppHandle,
    state: tauri::State<'_, Arc<AppState>>,
) -> Result<String, String> {
    state.cuda.activate(state.inner(), &app)
}

#[tauri::command]
pub fn cuda_local_remove(state: tauri::State<'_, Arc<AppState>>) -> Result<String, String> {
    state.cuda.remove(state.inner())
}

#[tauri::command]
pub fn cuda_local_clear_cache(state: tauri::State<'_, Arc<AppState>>) -> Result<String, String> {
    state.cuda.clear_cache()
}

#[tauri::command]
pub async fn cuda_relay_to_node(
    app: AppHandle,
    state: tauri::State<'_, Arc<AppState>>,
    node_id: String,
) -> Result<String, String> {
    state
        .inner()
        .cuda
        .relay_to_node(app, state.inner().clone(), node_id)
        .await
}

fn invalidate_devices() {
    crate::master::invalidate_device_cache();
}
