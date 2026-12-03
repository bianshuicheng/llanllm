//! 被控端 CUDA 组件：仅由已认证主控经控制通道触发；本地持久化「允许下载」许可。
//!
//! 节点自己下载时从受信清单的 HTTPS 地址拉取；主控代传时同样逐块落盘，
//! 最终都在本机重新计算 SHA-256 并解压校验/试加载，传输完成 ≠ CUDA 可用。

use crate::agent::state::AgentState;
use crate::common::cuda_component::{
    free_space, probe_runtime, sha256_file, CudaComponent, CudaManifest, DownloadProgress,
    InstallOutcome,
};
use serde::Serialize;
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

#[derive(Debug, Clone, Serialize, Default)]
pub struct AgentCudaTask {
    pub active: bool,
    /// download | relay | install
    pub kind: String,
    pub bytes: u64,
    pub total: u64,
    pub speed_bps: u64,
    /// idle | downloading | relaying | verifying | installing | pending | done | failed | cancelled
    pub state: String,
    pub message: Option<String>,
    pub pending_activation: bool,
}

pub struct RelaySession {
    pub manifest: CudaManifest,
    pub file: File,
    pub path: PathBuf,
    pub written: u64,
}

pub struct AgentCuda {
    task: Mutex<AgentCudaTask>,
    cancel: Mutex<Option<Arc<AtomicBool>>>,
    relay: Mutex<Option<RelaySession>>,
    allowed: AtomicBool,
    note: Mutex<Option<String>>,
}

impl AgentCuda {
    pub fn new(allowed: bool) -> Self {
        AgentCuda {
            task: Mutex::new(AgentCudaTask::default()),
            cancel: Mutex::new(None),
            relay: Mutex::new(None),
            allowed: AtomicBool::new(allowed),
            note: Mutex::new(None),
        }
    }

    fn component() -> Result<CudaComponent, String> {
        let runtime = crate::common::paths::runtime_dir()
            .ok_or("未找到 llama.cpp 运行时目录，无法管理 CUDA 组件")?;
        Ok(CudaComponent::new(
            runtime,
            crate::common::paths::data_dir(),
        ))
    }

    pub fn ensure_consistent(&self) {
        if let Ok(c) = Self::component() {
            let rep = c.ensure_consistent();
            if rep.adopted || !rep.removed.is_empty() {
                *self.note.lock().unwrap() = rep.note.clone();
            }
        }
    }

    pub fn allowed(&self) -> bool {
        self.allowed.load(Ordering::Relaxed)
    }

    pub fn set_allowed(&self, state: &Arc<AgentState>, allowed: bool) {
        self.allowed.store(allowed, Ordering::Relaxed);
        let _ = state
            .db
            .set_setting("cuda_download_allowed", if allowed { "true" } else { "false" });
        if !allowed {
            // 取消进行中的下载/转发，但保留 .part 可续传；不卸载已安装组件
            if let Some(f) = self.cancel.lock().unwrap().as_ref() {
                f.store(true, Ordering::Relaxed);
            }
            self.abort_relay("许可被关闭，已取消接收（断点保留）");
            let mut t = self.task.lock().unwrap();
            if t.active {
                t.active = false;
                t.state = "cancelled".into();
                t.message = Some("主控关闭了「允许下载 CUDA」：任务已取消，断点保留".into());
            }
        }
        state.conn_log(format!(
            "CUDA 组件下载许可：{}（由已认证主控设置）",
            if allowed { "允许" } else { "禁止" }
        ));
    }

    pub fn status_json(&self, state: &AgentState) -> serde_json::Value {
        let busy = state.rpc.status().0;
        let summary = state.rpc.backend_summary();
        let actual_cuda = summary
            .as_deref()
            .map(|s| s.starts_with("CUDA"))
            .unwrap_or(false)
            || state
                .rpc
                .devices()
                .iter()
                .any(|d| d.backend == "CUDA");
        let manifest_res = Self::component().and_then(|c| c.manifest());
        let mut st = match Self::component() {
            Ok(c) => c.status(manifest_res, busy, actual_cuda),
            Err(e) => {
                let mut s = crate::common::cuda_component::CudaComponentStatus::default();
                s.note = Some(e);
                s
            }
        };
        let task = self.task.lock().unwrap().clone();
        let relay_active = self.relay.lock().unwrap().is_some();
        if st.installed && !actual_cuda {
            st.note = Some("CUDA 组件已安装；重启 rpc-server 后生效".into());
        }
        if task.pending_activation {
            st.note = Some("组件已下载并校验，等待空闲后激活（不会停止正在进行的推理）".into());
        }
        let mut v = serde_json::to_value(&st).unwrap_or_default();
        if let Some(o) = v.as_object_mut() {
            o.insert(
                "manifest_id".into(),
                serde_json::json!(st.manifest.as_ref().map(|m| m.id.clone())),
            );
            o.insert("download_allowed".into(), serde_json::json!(self.allowed()));
            o.insert("actual_cuda".into(), serde_json::json!(actual_cuda));
            o.insert("relay_active".into(), serde_json::json!(relay_active));
            o.insert("task".into(), serde_json::to_value(&task).unwrap_or_default());
            o.insert(
                "note".into(),
                serde_json::json!(st.note.clone().or_else(|| self.note.lock().unwrap().clone())),
            );
        }
        v
    }

    pub fn start_download(
        self: &Arc<Self>,
        state: &Arc<AgentState>,
        expected_id: Option<&str>,
    ) -> Result<String, String> {
        if !self.allowed() {
            return Err("主控未授权本节点下载 CUDA 组件（请主控先打开「允许下载 CUDA」）".into());
        }
        {
            let t = self.task.lock().unwrap();
            if t.active {
                return Err(format!("已有 CUDA 任务在进行（{}）", t.state));
            }
        }
        let comp = Self::component()?;
        let manifest = comp.manifest()?;
        if let Some(want) = expected_id {
            if want != manifest.id {
                return Err(format!(
                    "组件 ID 不符（请求 {want}，本机清单 {}）",
                    manifest.id
                ));
            }
        }
        if crate::common::cuda_component::nvidia_device_name().is_none() {
            return Err("本机未检测到 NVIDIA 显卡，不需要 CUDA 组件".into());
        }
        let pkg = comp.package_path(&manifest);
        let need = if pkg.exists() {
            manifest.install_bytes * 2 + 128 * 1024 * 1024
        } else {
            manifest.size + manifest.install_bytes * 2 + 128 * 1024 * 1024
        };
        let free = free_space(&crate::common::paths::data_dir());
        if free < need {
            return Err(format!(
                "节点磁盘空间不足：下载+安装预计需要约 {} MB，可用 {} MB",
                need / 1048576,
                free / 1048576
            ));
        }
        let flag = Arc::new(AtomicBool::new(false));
        *self.cancel.lock().unwrap() = Some(flag.clone());
        {
            let mut t = self.task.lock().unwrap();
            *t = AgentCudaTask {
                active: true,
                kind: "download".into(),
                total: manifest.size,
                state: "downloading".into(),
                ..Default::default()
            };
        }
        let this = Arc::clone(self);
        let st = Arc::clone(state);
        tauri::async_runtime::spawn(async move {
            this.run_download(st, comp, manifest, flag).await;
        });
        Ok("已开始下载 CUDA 组件".into())
    }

    async fn run_download(
        self: Arc<Self>,
        state: Arc<AgentState>,
        comp: CudaComponent,
        manifest: CudaManifest,
        cancel: Arc<AtomicBool>,
    ) {
        state.conn_log("开始下载 CUDA 组件（主控触发，节点直连下载源）");
        let t2 = Arc::clone(&self);
        let dl = comp
            .download_package(&manifest, &cancel, move |p: DownloadProgress| {
                let mut t = t2.task.lock().unwrap();
                t.bytes = p.bytes;
                t.total = p.total;
                t.speed_bps = p.speed_bps;
                t.state = "downloading".into();
                if p.resumed_from > 0 {
                    t.message = Some(format!("断点续传：从 {} 字节继续", p.resumed_from));
                }
            })
            .await;
        let outcome = match dl {
            Ok(o) => o,
            Err(e) => {
                let mut t = self.task.lock().unwrap();
                t.active = false;
                t.speed_bps = 0;
                t.state = if e.contains("取消") { "cancelled".into() } else { "failed".into() };
                t.message = Some(e.clone());
                *self.cancel.lock().unwrap() = None;
                state.conn_log(format!("CUDA 组件下载失败：{e}"));
                return;
            }
        };
        {
            let mut t = self.task.lock().unwrap();
            t.kind = "install".into();
            t.state = "verifying".into();
            t.speed_bps = 0;
            t.bytes = outcome.bytes;
            t.message = Some("组件包已下载，正在校验/解压".into());
        }
        let busy = state.rpc.status().0;
        let runtime = comp.runtime_dir.clone();
        let probe = move || {
            let r = probe_runtime(&runtime)?;
            if r.cuda_visible {
                Ok(())
            } else {
                Err("运行时未枚举到 CUDA 设备（检查 NVIDIA 驱动）".to_string())
            }
        };
        let res = comp.install(&manifest, &outcome.path, busy, &probe);
        let mut t = self.task.lock().unwrap();
        t.active = false;
        t.speed_bps = 0;
        match res {
            Ok(InstallOutcome::Activated) => {
                t.state = "done".into();
                t.pending_activation = false;
                t.message = Some("CUDA 组件已安装并通过探测；重启 rpc-server 后生效".into());
                state.conn_log("CUDA 组件安装完成（运行时探测通过）；等待 rpc-server 重启");
            }
            Ok(InstallOutcome::PendingActivation) => {
                t.state = "pending".into();
                t.pending_activation = true;
                t.message = Some(
                    "组件已下载并校验；rpc-server 正在运行，待空闲后由主控点击「激活」".into(),
                );
                state.conn_log("CUDA 组件已下载校验，rpc-server 运行中，等待激活");
            }
            Err(e) => {
                t.state = "failed".into();
                t.message = Some(e.clone());
                state.conn_log(format!("CUDA 组件安装失败：{e}"));
            }
        }
        *self.cancel.lock().unwrap() = None;
    }

    pub fn cancel(&self, state: &AgentState) -> String {
        let active = self.task.lock().unwrap().active || self.relay.lock().unwrap().is_some();
        if !active {
            return "当前没有进行中的 CUDA 任务".into();
        }
        if let Some(f) = self.cancel.lock().unwrap().as_ref() {
            f.store(true, Ordering::Relaxed);
        }
        self.abort_relay("已取消接收（断点保留）");
        state.conn_log("主控取消了 CUDA 组件任务（断点保留可续传）");
        "已请求取消（断点保留可续传）".into()
    }

    pub fn activate(&self, state: &Arc<AgentState>) -> Result<String, String> {
        let comp = Self::component()?;
        let manifest = comp.manifest()?;
        if state.rpc.status().0 {
            return Err("rpc-server 正在运行：请先停止/重启节点 RPC，避免中断推理".into());
        }
        let pkg = comp.package_path(&manifest);
        if !pkg.exists() {
            return Err("组件包不存在，请先让节点下载或由主控转发".into());
        }
        let need = manifest.install_bytes * 2 + 128 * 1024 * 1024;
        if free_space(&crate::common::paths::data_dir()) < need {
            return Err(format!(
                "节点磁盘空间不足：安装需要约 {} MB，请清理后重试",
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
        let mut t = self.task.lock().unwrap();
        t.active = false;
        t.state = "done".into();
        t.pending_activation = false;
        t.message = Some("CUDA 组件已激活；重启 rpc-server 后生效".into());
        state.conn_log("CUDA 组件已激活（运行时探测通过）");
        Ok("CUDA 组件已激活；重启 rpc-server 后生效".into())
    }

    pub fn remove(&self, state: &Arc<AgentState>) -> Result<String, String> {
        let comp = Self::component()?;
        let manifest = comp.manifest()?;
        let busy = state.rpc.status().0;
        let removed = comp.remove_component(&manifest, busy)?;
        state.conn_log(format!("CUDA 组件已移除：{removed:?}"));
        Ok(format!("已移除 CUDA 组件文件（{} 个）", removed.len()))
    }

    pub fn relay_begin(
        &self,
        state: &AgentState,
        component_id: &str,
        size: u64,
    ) -> Result<serde_json::Value, String> {
        if !self.allowed() {
            return Err("主控未授权本节点下载 CUDA 组件".into());
        }
        if self.relay.lock().unwrap().is_some() {
            return Err("已有接收会话，请先完成或取消".into());
        }
        let comp = Self::component()?;
        let manifest = comp.manifest()?;
        if component_id != manifest.id {
            return Err(format!(
                "组件 ID 不符：请求 {component_id}，本机清单 {}",
                manifest.id
            ));
        }
        if size != manifest.size {
            return Err("组件包大小与清单不符".into());
        }
        let part = comp.part_path(&manifest);
        if let Some(dir) = part.parent() {
            std::fs::create_dir_all(dir).map_err(|e| format!("创建接收目录失败：{e}"))?;
        }
        let mut offset = std::fs::metadata(&part).map(|m| m.len()).unwrap_or(0);
        if offset > manifest.size {
            let _ = std::fs::remove_file(&part);
            offset = 0;
        }
        let need = manifest.size.saturating_sub(offset)
            + manifest.install_bytes * 2
            + 128 * 1024 * 1024;
        let free = free_space(&crate::common::paths::data_dir());
        if free < need {
            return Err(format!(
                "节点磁盘空间不足：需要约 {} MB，可用 {} MB",
                need / 1048576,
                free / 1048576
            ));
        }
        let file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&part)
            .map_err(|e| format!("创建接收文件失败：{e}"))?;
        *self.relay.lock().unwrap() = Some(RelaySession {
            manifest: manifest.clone(),
            file,
            path: part,
            written: offset,
        });
        {
            let mut t = self.task.lock().unwrap();
            *t = AgentCudaTask {
                active: true,
                kind: "relay".into(),
                bytes: offset,
                total: manifest.size,
                speed_bps: 0,
                state: "relaying".into(),
                message: Some("主控正在传送 CUDA 组件".into()),
                pending_activation: false,
            };
        }
        state.conn_log(format!(
            "开始接收主控转发的 CUDA 组件（偏移 {} / {} 字节）",
            offset, manifest.size
        ));
        Ok(serde_json::json!({
            "offset": offset,
            "size": manifest.size,
            "component_id": manifest.id,
        }))
    }

    pub fn relay_chunk(&self, state: &AgentState, data_b64: &str) -> Result<u64, String> {
        if !self.allowed() {
            self.abort_relay("许可被关闭，接收已取消（断点保留）");
            return Err("主控未授权下载，接收已取消".into());
        }
        use base64::Engine as _;
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(data_b64)
            .map_err(|e| format!("数据解码失败：{e}"))?;
        let mut guard = self.relay.lock().unwrap();
        let s = guard.as_mut().ok_or("没有进行中的接收会话")?;
        if s.written + bytes.len() as u64 > s.manifest.size {
            return Err("数据超出声明大小".into());
        }
        s.file
            .write_all(&bytes)
            .map_err(|e| format!("写入组件文件失败：{e}"))?;
        s.written += bytes.len() as u64;
        let written = s.written;
        drop(guard);
        let mut t = self.task.lock().unwrap();
        t.bytes = written;
        t.speed_bps = 0;
        Ok(written)
    }

    pub fn relay_commit(&self, state: &Arc<AgentState>) -> Result<serde_json::Value, String> {
        let session = self
            .relay
            .lock()
            .unwrap()
            .take()
            .ok_or("没有进行中的接收会话")?;
        let manifest = session.manifest;
        if session.written != manifest.size {
            let mut t = self.task.lock().unwrap();
            t.active = false;
            t.state = "failed".into();
            t.message = Some(format!(
                "接收不完整（{}/{} 字节），可重试续传",
                session.written, manifest.size
            ));
            return Err(format!(
                "接收不完整（{}/{} 字节），断点已保留",
                session.written, manifest.size
            ));
        }
        drop(session.file);
        state.conn_log("CUDA 组件接收完成，正在校验 SHA-256");
        let hash = sha256_file(&session.path).map_err(|e| format!("校验失败：{e}"))?;
        if !hash.eq_ignore_ascii_case(&manifest.sha256) {
            let _ = std::fs::remove_file(&session.path);
            let mut t = self.task.lock().unwrap();
            t.active = false;
            t.state = "failed".into();
            t.message = Some("组件包 SHA-256 校验失败，已删除临时文件".into());
            return Err("组件包 SHA-256 校验失败".into());
        }
        let comp = Self::component()?;
        let pkg = comp.package_path(&manifest);
        if let Some(dir) = pkg.parent() {
            std::fs::create_dir_all(dir).ok();
        }
        std::fs::rename(&session.path, &pkg).map_err(|e| format!("保存组件包失败：{e}"))?;
        let busy = state.rpc.status().0;
        let runtime = comp.runtime_dir.clone();
        let probe = move || {
            let r = probe_runtime(&runtime)?;
            if r.cuda_visible {
                Ok(())
            } else {
                Err("运行时未枚举到 CUDA 设备".to_string())
            }
        };
        let res = comp.install(&manifest, &pkg, busy, &probe);
        let mut t = self.task.lock().unwrap();
        t.active = false;
        t.bytes = manifest.size;
        t.speed_bps = 0;
        let (state_name, msg, pending) = match res {
            Ok(InstallOutcome::Activated) => (
                "done",
                "组件已安装并通过探测；重启 rpc-server 后生效".to_string(),
                false,
            ),
            Ok(InstallOutcome::PendingActivation) => (
                "pending",
                "组件已接收校验；rpc-server 运行中，待空闲后激活".to_string(),
                true,
            ),
            Err(e) => ("failed", e, false),
        };
        t.state = state_name.into();
        t.pending_activation = pending;
        t.message = Some(msg.clone());
        state.conn_log(format!("主控转发的 CUDA 组件处理结果：{msg}"));
        Ok(serde_json::json!({
            "state": state_name,
            "pending_activation": pending,
            "message": msg,
        }))
    }

    pub fn abort_relay(&self, why: &str) {
        let mut guard = self.relay.lock().unwrap();
        if let Some(s) = guard.take() {
            drop(s.file);
            // 保留 .part 文件用于续传，进度写回任务
            let mut t = self.task.lock().unwrap();
            if t.kind == "relay" {
                t.active = false;
                t.state = "cancelled".into();
                t.message = Some(why.to_string());
            }
        }
    }

    pub fn task(&self) -> AgentCudaTask {
        self.task.lock().unwrap().clone()
    }
}
