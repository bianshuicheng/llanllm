//! CUDA 可选组件：清单校验、下载/续传、解压校验、原子启用、移除与运行时探测。
//!
//! 设计约束（对应需求）：
//! - 基础安装包不带任何 CUDA 专属 DLL；组件独立下载，只有用户明确触发才下载。
//! - 清单随安装包分发（受信），下载源/哈希/文件列表由清单决定；拒绝 build/平台/哈希不符。
//! - 下载到临时 `.part`，校验整包 SHA-256 后原子改名；安装先解压到 staging 并逐文件校验，
//!   再以 `.new` + 备份替换的方式启用，探测失败自动回滚，避免半套 DLL。
//! - v0.1.15/16 残留的内置 CUDA：只有与当前清单逐文件哈希一致时才复用（adopt），
//!   否则视为残留并清理；只操作 runtime 目录中清单/已知文件名，不碰系统或其他应用文件。

use crate::common::device::{parse_list_devices, BackendDevice};
use futures_util::StreamExt;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::fs::{File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// 与发布工作流固定使用的 llama.cpp 运行时构建号一致。
pub const LLAMA_RUNTIME_BUILD: &str = "b12318";
pub const MANIFEST_FILE: &str = "cuda-manifest.json";
pub const MARKER_FILE: &str = "cuda-installed.json";
/// 旧版内置 / 曾经出现过的 CUDA 文件；仅用于清理 runtime 目录内的残留。
const LEGACY_CUDA_FILES: &[&str] = &[
    "ggml-cuda.dll",
    "cublas64_13.dll",
    "cublasLt64_13.dll",
    "cudart64_13.dll",
];

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CudaPackageFile {
    pub name: String,
    pub size: u64,
    pub sha256: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CudaManifest {
    /// 组件 ID，例如 cuda-13.5-b12318-win-x64
    pub id: String,
    /// 必须与 LLAMA_RUNTIME_BUILD 一致
    pub runtime_build: String,
    /// windows-x64
    pub platform: String,
    pub cuda_version: String,
    /// 组件 zip 的 HTTPS 下载地址（受信清单内）
    pub url: String,
    /// 组件 zip 的大小 / SHA-256
    pub size: u64,
    pub sha256: String,
    /// 解压后占用（用于安装前磁盘检查）
    pub install_bytes: u64,
    pub files: Vec<CudaPackageFile>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InstalledMarker {
    pub id: String,
    pub runtime_build: String,
    pub installed_at: i64,
    pub files: Vec<CudaPackageFile>,
}

#[derive(Debug, Clone, Serialize)]
pub struct CudaManifestSummary {
    pub id: String,
    pub runtime_build: String,
    pub cuda_version: String,
    pub url: String,
    pub size: u64,
    pub install_bytes: u64,
    pub files: Vec<CudaPackageFile>,
}

#[derive(Debug, Clone, Serialize, Default)]
pub struct CudaComponentStatus {
    pub manifest: Option<CudaManifestSummary>,
    pub installed: bool,
    pub installed_id: Option<String>,
    pub installed_at: Option<i64>,
    pub package_cached: bool,
    pub cache_bytes: u64,
    pub free_bytes: u64,
    pub nvidia_device: bool,
    pub nvidia_name: Option<String>,
    pub driver_present: bool,
    /// 当前运行时是否真的枚举到 CUDA（由角色侧探测/日志证据提供）
    pub cuda_visible: bool,
    pub runtime_busy: bool,
    pub files_dir: String,
    pub note: Option<String>,
}

#[derive(Debug, Clone, Serialize, Default)]
pub struct DownloadProgress {
    pub bytes: u64,
    pub total: u64,
    pub speed_bps: u64,
    pub resumed_from: u64,
}

#[derive(Debug, Clone)]
pub struct DownloadOutcome {
    pub path: PathBuf,
    pub reused: bool,
    pub bytes: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum InstallOutcome {
    Activated,
    PendingActivation,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct ConsistencyReport {
    pub adopted: bool,
    pub removed: Vec<String>,
    pub note: Option<String>,
}

#[derive(Debug, Clone)]
pub struct ProbeResult {
    pub cuda_visible: bool,
    pub devices: Vec<BackendDevice>,
    pub output: String,
}

#[derive(Debug, Clone)]
pub struct CudaComponent {
    pub runtime_dir: PathBuf,
    pub data_dir: PathBuf,
}

impl CudaComponent {
    pub fn new(runtime_dir: PathBuf, data_dir: PathBuf) -> Self {
        CudaComponent { runtime_dir, data_dir }
    }

    fn cache_dir(&self) -> PathBuf {
        self.data_dir.join("cuda-cache")
    }

    pub fn package_path(&self, manifest: &CudaManifest) -> PathBuf {
        self.cache_dir().join(&manifest.id).join("package.zip")
    }

    pub fn part_path(&self, manifest: &CudaManifest) -> PathBuf {
        self.cache_dir().join(&manifest.id).join("package.zip.part")
    }

    fn staging_dir(&self, manifest: &CudaManifest) -> PathBuf {
        self.data_dir.join("cuda-stage").join(&manifest.id)
    }

    fn marker_path(&self) -> PathBuf {
        self.runtime_dir.join(MARKER_FILE)
    }

    pub fn manifest(&self) -> Result<CudaManifest, String> {
        let p = self.runtime_dir.join(MANIFEST_FILE);
        let bytes = std::fs::read(&p).map_err(|e| {
            format!(
                "运行时未提供 CUDA 组件清单（{}）：{e}。请安装新版主控/被控程序。",
                p.display()
            )
        })?;
        let m: CudaManifest =
            serde_json::from_slice(&bytes).map_err(|e| format!("CUDA 组件清单格式错误：{e}"))?;
        m.validate()?;
        Ok(m)
    }

    pub fn marker(&self) -> Option<InstalledMarker> {
        let bytes = std::fs::read(self.marker_path()).ok()?;
        serde_json::from_slice(&bytes).ok()
    }

    /// 快速检查（只校验存在与大小；完整哈希在安装/adopt 时做一次）。
    fn files_ok(&self, files: &[CudaPackageFile]) -> bool {
        files.iter().all(|f| {
            std::fs::metadata(self.runtime_dir.join(&f.name))
                .map(|m| m.is_file() && m.len() == f.size)
                .unwrap_or(false)
        })
    }

    pub fn installed(&self, manifest: &CudaManifest) -> bool {
        let Some(marker) = self.marker() else {
            return false;
        };
        marker.id == manifest.id && self.files_ok(&manifest.files)
    }

    pub fn cache_bytes(&self, manifest: &CudaManifest) -> u64 {
        std::fs::metadata(self.package_path(manifest))
            .map(|m| m.len())
            .unwrap_or(0)
    }

    pub fn status(&self, manifest: Result<CudaManifest, String>, runtime_busy: bool, cuda_visible: bool) -> CudaComponentStatus {
        let nvidia_name = nvidia_device_name();
        let mut st = CudaComponentStatus {
            nvidia_device: nvidia_name.is_some(),
            nvidia_name,
            driver_present: cuda_driver_present(),
            cuda_visible,
            runtime_busy,
            free_bytes: free_space(&self.data_dir),
            files_dir: self.runtime_dir.to_string_lossy().into_owned(),
            ..Default::default()
        };
        match manifest {
            Ok(m) => {
                let marker = self.marker();
                st.installed_at = marker.as_ref().map(|x| x.installed_at);
                st.installed_id = marker.as_ref().map(|x| x.id.clone());
                st.installed = self.installed(&m);
                st.package_cached = self.cache_bytes(&m) == m.size;
                st.cache_bytes = self.cache_bytes(&m);
                st.manifest = Some(CudaManifestSummary {
                    id: m.id.clone(),
                    runtime_build: m.runtime_build.clone(),
                    cuda_version: m.cuda_version.clone(),
                    url: m.url.clone(),
                    size: m.size,
                    install_bytes: m.install_bytes,
                    files: m.files.clone(),
                });
                if st.package_cached {
                    st.note = Some("组件包已在本地缓存（可复用，不必重复下载）".into());
                }
            }
            Err(e) => st.note = Some(e),
        }
        st
    }

    /// 启动时的一致性处理：
    /// 1) 清理 `.new` / `.old-*` 半成品；
    /// 2) 旧版内置 CUDA 若与当前清单逐文件哈希一致 → 直接复用（写 marker）；
    /// 3) 否则删除清单内文件与已知 CUDA 残留，防止被动态加载器误用。
    pub fn ensure_consistent(&self) -> ConsistencyReport {
        let mut rep = ConsistencyReport::default();
        self.cleanup_swap_artifacts();
        let Ok(m) = self.manifest() else {
            return rep;
        };
        if let Some(marker) = self.marker() {
            if marker.id == m.id && self.files_ok(&m.files) {
                return rep;
            }
            let _ = std::fs::remove_file(self.marker_path());
        }
        let names = self.managed_names(&m);
        let present: Vec<String> = names
            .iter()
            .filter(|n| self.runtime_dir.join(n).exists())
            .cloned()
            .collect();
        if present.is_empty() {
            return rep;
        }
        // 清单内文件全部存在且哈希一致 → 复用（典型：从 v0.1.15/16 覆盖升级，旧内置文件仍在）
        if m.files.iter().all(|f| self.runtime_dir.join(&f.name).exists())
            && m.files.iter().all(|f| self.file_matches(&m, &f.name))
        {
            if self.write_marker(&m).is_ok() {
                // 清单外的旧 CUDA 文件（如 cudart64）不参与加载，顺手清掉避免混淆
                for n in LEGACY_CUDA_FILES {
                    if !m.files.iter().any(|f| f.name == *n) {
                        let _ = std::fs::remove_file(self.runtime_dir.join(n));
                    }
                }
                rep.adopted = true;
                rep.note = Some("检测到与当前清单完全一致的旧版 CUDA 文件，已复用（无需下载）".into());
                return rep;
            }
        }
        for n in present {
            let p = self.runtime_dir.join(&n);
            if std::fs::remove_file(&p).is_ok() {
                rep.removed.push(n);
            }
        }
        let _ = std::fs::remove_file(self.marker_path());
        if !rep.removed.is_empty() {
            rep.note = Some(format!(
                "已清理不兼容的 CUDA 残留文件：{}（避免被误加载）",
                rep.removed.join(", ")
            ));
        }
        rep
    }

    fn managed_names(&self, m: &CudaManifest) -> Vec<String> {
        let mut names: Vec<String> = m.files.iter().map(|f| f.name.clone()).collect();
        for n in LEGACY_CUDA_FILES {
            if !names.iter().any(|x| x == n) {
                names.push((*n).to_string());
            }
        }
        names
    }

    fn cleanup_swap_artifacts(&self) {
        let Ok(rd) = std::fs::read_dir(&self.runtime_dir) else {
            return;
        };
        for e in rd.flatten() {
            let name = e.file_name().to_string_lossy().to_string();
            if name.ends_with(".new") || name.contains(".old-") {
                let _ = std::fs::remove_file(e.path());
            }
        }
    }

    fn file_matches(&self, m: &CudaManifest, name: &str) -> bool {
        let Some(f) = m.files.iter().find(|f| f.name == name) else {
            return false;
        };
        let p = self.runtime_dir.join(name);
        match std::fs::metadata(&p) {
            Ok(md) if md.is_file() && md.len() == f.size => {
                sha256_file(&p).map(|h| h == f.sha256).unwrap_or(false)
            }
            _ => false,
        }
    }

    fn write_marker(&self, m: &CudaManifest) -> Result<(), String> {
        let marker = InstalledMarker {
            id: m.id.clone(),
            runtime_build: m.runtime_build.clone(),
            installed_at: now_secs(),
            files: m.files.clone(),
        };
        let data = serde_json::to_vec_pretty(&marker).map_err(|e| e.to_string())?;
        let tmp = self.runtime_dir.join(format!("{MARKER_FILE}.tmp"));
        std::fs::write(&tmp, data).map_err(|e| format!("写组件标记失败：{e}"))?;
        std::fs::rename(&tmp, self.marker_path()).map_err(|e| format!("启用组件标记失败：{e}"))
    }

    /// 下载组件包到缓存：支持 Range 续传、取消（保留 .part）、整包 SHA-256 校验。
    pub async fn download_package<F>(
        &self,
        manifest: &CudaManifest,
        cancel: &AtomicBool,
        mut progress: F,
    ) -> Result<DownloadOutcome, String>
    where
        F: FnMut(DownloadProgress),
    {
        let pkg = self.package_path(manifest);
        if let Ok(md) = std::fs::metadata(&pkg) {
            if md.len() == manifest.size {
                if sha256_file(&pkg).map(|h| h == manifest.sha256).unwrap_or(false) {
                    progress(DownloadProgress {
                        bytes: manifest.size,
                        total: manifest.size,
                        speed_bps: 0,
                        resumed_from: manifest.size,
                    });
                    return Ok(DownloadOutcome { path: pkg, reused: true, bytes: manifest.size });
                }
            }
            let _ = std::fs::remove_file(&pkg);
        }
        let part = self.part_path(manifest);
        if let Some(dir) = part.parent() {
            std::fs::create_dir_all(dir).map_err(|e| format!("创建组件缓存目录失败：{e}"))?;
        }
        let mut have = std::fs::metadata(&part).map(|m| m.len()).unwrap_or(0);
        if have > manifest.size {
            let _ = std::fs::remove_file(&part);
            have = 0;
        }
        let need = manifest.size.saturating_sub(have) + 64 * 1024 * 1024;
        let free = free_space(&self.data_dir);
        if free < need {
            return Err(format!(
                "磁盘空间不足：需要约 {} MB（含临时余量），可用 {} MB。可清理缓存后重试。",
                need / 1048576,
                free / 1048576
            ));
        }

        if have == manifest.size {
            return self.finish_download(manifest, &part, &pkg, progress);
        }

        let client = reqwest::Client::builder()
            .user_agent(format!("llanllm/{}", env!("CARGO_PKG_VERSION")))
            .build()
            .map_err(|e| format!("创建下载客户端失败：{e}"))?;
        let mut req = client.get(&manifest.url);
        if have > 0 {
            req = req.header(reqwest::header::RANGE, format!("bytes={have}-"));
        }
        let resp = req.send().await.map_err(|e| format!("下载请求失败：{e}"))?;
        if !resp.status().is_success() {
            return Err(format!("下载失败：HTTP {}", resp.status()));
        }
        let append = have > 0 && resp.status() == reqwest::StatusCode::PARTIAL_CONTENT;
        if !append {
            have = 0;
        }
        let total = resp
            .content_length()
            .map(|n| have + n)
            .unwrap_or(manifest.size);
        if have > 0 && total != manifest.size {
            // 服务器返回的大小与清单不符：重新从 0 下载
            have = 0;
        }
        let mut file = if append {
            OpenOptions::new()
                .append(true)
                .open(&part)
                .map_err(|e| format!("打开断点文件失败：{e}"))?
        } else {
            File::create(&part).map_err(|e| format!("创建临时文件失败：{e}"))?
        };
        let mut stream = resp.bytes_stream();
        let mut done = have;
        let resumed_from = have;
        let mut last_report = Instant::now() - Duration::from_secs(1);
        let mut last_bytes = done;
        while let Some(chunk) = stream.next().await {
            if cancel.load(Ordering::Relaxed) {
                let _ = file.flush();
                return Err("下载已取消（断点已保留，可重试续传）".into());
            }
            let chunk = chunk.map_err(|e| format!("下载中断：{e}（断点已保留，可重试续传）"))?;
            file.write_all(&chunk)
                .map_err(|e| format!("写入组件包失败：{e}"))?;
            done += chunk.len() as u64;
            if last_report.elapsed() >= Duration::from_millis(300) {
                let secs = last_report.elapsed().as_secs_f64().max(0.001);
                let speed = ((done.saturating_sub(last_bytes)) as f64 / secs) as u64;
                progress(DownloadProgress {
                    bytes: done,
                    total: manifest.size,
                    speed_bps: speed,
                    resumed_from,
                });
                last_report = Instant::now();
                last_bytes = done;
            }
        }
        file.flush().map_err(|e| format!("刷新组件包失败：{e}"))?;
        drop(file);
        if done != manifest.size {
            return Err(format!(
                "下载不完整（{done}/{} 字节），断点已保留，可重试续传",
                manifest.size
            ));
        }
        self.finish_download(manifest, &part, &pkg, progress)
    }

    fn finish_download<F>(
        &self,
        manifest: &CudaManifest,
        part: &Path,
        pkg: &Path,
        mut progress: F,
    ) -> Result<DownloadOutcome, String>
    where
        F: FnMut(DownloadProgress),
    {
        progress(DownloadProgress {
            bytes: manifest.size,
            total: manifest.size,
            speed_bps: 0,
            resumed_from: manifest.size,
        });
        let hash = sha256_file(part).map_err(|e| format!("校验组件包失败：{e}"))?;
        if !hash.eq_ignore_ascii_case(&manifest.sha256) {
            let _ = std::fs::remove_file(part);
            return Err("组件包 SHA-256 校验失败，已删除临时文件；请重试".into());
        }
        std::fs::rename(part, pkg).map_err(|e| format!("保存组件包失败：{e}"))?;
        Ok(DownloadOutcome { path: pkg.to_path_buf(), reused: false, bytes: manifest.size })
    }

    /// 校验 zip 并解压到 staging（逐文件大小 + SHA-256）。只解压清单列出的文件。
    pub fn extract_package(
        &self,
        manifest: &CudaManifest,
        package: &Path,
    ) -> Result<PathBuf, String> {
        let md = std::fs::metadata(package).map_err(|e| format!("组件包不可用：{e}"))?;
        if md.len() != manifest.size {
            return Err(format!(
                "组件包大小不符（{}，期望 {}），请重新下载",
                md.len(),
                manifest.size
            ));
        }
        let hash = sha256_file(package).map_err(|e| format!("校验组件包失败：{e}"))?;
        if !hash.eq_ignore_ascii_case(&manifest.sha256) {
            return Err("组件包 SHA-256 校验失败，请重新下载".into());
        }
        let staging = self.staging_dir(manifest);
        let _ = std::fs::remove_dir_all(&staging);
        std::fs::create_dir_all(&staging).map_err(|e| format!("创建解压目录失败：{e}"))?;
        let file = File::open(package).map_err(|e| format!("打开组件包失败：{e}"))?;
        let mut zip = zip::ZipArchive::new(file).map_err(|e| format!("组件包不是有效 zip：{e}"))?;
        for spec in &manifest.files {
            if spec.name.contains('/')
                || spec.name.contains('\\')
                || spec.name.contains("..")
            {
                return Err(format!("清单文件名为非法路径：{}", spec.name));
            }
            let mut entry = zip
                .by_name(&spec.name)
                .map_err(|e| format!("组件包缺少文件 {}：{e}", spec.name))?;
            if entry.is_dir() || entry.size() != spec.size {
                return Err(format!("组件包文件 {} 大小不符", spec.name));
            }
            let out = staging.join(&spec.name);
            {
                let mut f = File::create(&out).map_err(|e| format!("解压失败：{e}"))?;
                std::io::copy(&mut entry, &mut f).map_err(|e| format!("写入解压文件失败：{e}"))?;
            }
            let h = sha256_file(&out).map_err(|e| format!("校验解压文件失败：{e}"))?;
            if !h.eq_ignore_ascii_case(&spec.sha256) {
                let _ = std::fs::remove_dir_all(&staging);
                return Err(format!("组件文件 {} SHA-256 校验失败", spec.name));
            }
        }
        Ok(staging)
    }

    /// 解压校验并在空闲时激活；运行时正在推理则只准备 staging，返回 PendingActivation。
    pub fn install(
        &self,
        manifest: &CudaManifest,
        package: &Path,
        runtime_busy: bool,
        probe: &dyn Fn() -> Result<(), String>,
    ) -> Result<InstallOutcome, String> {
        self.extract_package(manifest, package)?;
        if runtime_busy {
            return Ok(InstallOutcome::PendingActivation);
        }
        self.activate_staging(manifest, probe)?;
        Ok(InstallOutcome::Activated)
    }

    /// staging 是否已有完整（大小正确）的待激活文件。
    pub fn staging_files_ready(&self, manifest: &CudaManifest) -> bool {
        let staging = self.staging_dir(manifest);
        manifest.files.iter().all(|f| {
            std::fs::metadata(staging.join(&f.name))
                .map(|m| m.len() == f.size)
                .unwrap_or(false)
        })
    }

    pub fn activate_staging(
        &self,
        manifest: &CudaManifest,
        probe: &dyn Fn() -> Result<(), String>,
    ) -> Result<(), String> {
        let staging = self.staging_dir(manifest);
        for spec in &manifest.files {
            let p = staging.join(&spec.name);
            let md = std::fs::metadata(&p)
                .map_err(|_| "组件尚未下载/解压完成，请先下载".to_string())?;
            if md.len() != spec.size {
                return Err(format!("待安装文件 {} 大小不符，请重新下载", spec.name));
            }
            let h = sha256_file(&p).map_err(|e| format!("校验待安装文件失败：{e}"))?;
            if !h.eq_ignore_ascii_case(&spec.sha256) {
                return Err(format!("待安装文件 {} 校验失败，请重新下载", spec.name));
            }
        }
        // 1) 先复制 .new，不触碰现有文件
        for spec in &manifest.files {
            let src = staging.join(&spec.name);
            let new = self.runtime_dir.join(format!("{}.new", spec.name));
            std::fs::copy(&src, &new).map_err(|e| {
                format!("复制组件文件失败（{}）：{e}；请停止推理后重试", spec.name)
            })?;
        }
        // 2) 备份并原子替换
        let pid = std::process::id();
        let mut swapped: Vec<(String, Option<PathBuf>)> = Vec::new();
        let mut err: Option<String> = None;
        for spec in &manifest.files {
            let target = self.runtime_dir.join(&spec.name);
            let new = self.runtime_dir.join(format!("{}.new", spec.name));
            let backup = if target.exists() {
                let b = self.runtime_dir.join(format!("{}.old-{pid}", spec.name));
                let _ = std::fs::remove_file(&b);
                if let Err(e) = std::fs::rename(&target, &b) {
                    err = Some(format!(
                        "替换 {} 失败：{e}；CUDA 文件可能正被推理进程占用，请停止推理后重试",
                        spec.name
                    ));
                    break;
                }
                Some(b)
            } else {
                None
            };
            if let Err(e) = std::fs::rename(&new, &target) {
                if let Some(b) = &backup {
                    let _ = std::fs::rename(b, &target);
                }
                err = Some(format!("启用 {} 失败：{e}", spec.name));
                break;
            }
            swapped.push((spec.name.clone(), backup));
        }
        if let Some(e) = err {
            self.rollback(&swapped, pid);
            return Err(e);
        }
        // 3) 用当前运行时真实探测；失败回滚
        if let Err(e) = probe() {
            self.rollback(&swapped, pid);
            return Err(format!(
                "CUDA 试加载失败，已回滚到安装前状态：{e}。基础 CPU/Vulkan 后端仍可用。"
            ));
        }
        if let Err(e) = self.write_marker(manifest) {
            self.rollback(&swapped, pid);
            return Err(e);
        }
        for (_, b) in &swapped {
            if let Some(b) = b {
                let _ = std::fs::remove_file(b);
            }
        }
        let _ = std::fs::remove_dir_all(&staging);
        Ok(())
    }

    fn rollback(&self, swapped: &[(String, Option<PathBuf>)], _pid: u32) {
        for (name, backup) in swapped.iter().rev() {
            let target = self.runtime_dir.join(name);
            let _ = std::fs::remove_file(&target);
            if let Some(b) = backup {
                let _ = std::fs::rename(b, &target);
            }
        }
        // 清理所有 .new
        for f in LEGACY_CUDA_FILES {
            let _ = std::fs::remove_file(self.runtime_dir.join(format!("{f}.new")));
        }
    }

    /// 移除本设备上由本清单管理的 CUDA 组件（不动包缓存）。
    pub fn remove_component(&self, manifest: &CudaManifest, runtime_busy: bool) -> Result<Vec<String>, String> {
        if runtime_busy {
            return Err("推理服务正在运行，无法移除 CUDA 组件；请先停止推理".into());
        }
        let mut removed = Vec::new();
        for name in self.managed_names(manifest) {
            let p = self.runtime_dir.join(&name);
            if !p.exists() {
                continue;
            }
            std::fs::remove_file(&p).map_err(|e| {
                format!("删除 {name} 失败：{e}（文件可能被占用；请停止推理/其他程序后重试）")
            })?;
            removed.push(name);
        }
        let _ = std::fs::remove_file(self.marker_path());
        self.cleanup_swap_artifacts();
        Ok(removed)
    }

    pub fn clear_cache(&self) -> Result<u64, String> {
        let dir = self.cache_dir();
        let bytes = dir_size(&dir);
        if dir.exists() {
            std::fs::remove_dir_all(&dir).map_err(|e| format!("清理 CUDA 缓存失败：{e}"))?;
        }
        Ok(bytes)
    }
}

impl CudaManifest {
    pub fn validate(&self) -> Result<(), String> {
        if self.id.trim().is_empty() {
            return Err("清单缺少组件 ID".into());
        }
        if self.runtime_build != LLAMA_RUNTIME_BUILD {
            return Err(format!(
                "组件运行时版本不符：清单 {}，本程序 {}",
                self.runtime_build, LLAMA_RUNTIME_BUILD
            ));
        }
        if self.platform != "windows-x64" {
            return Err(format!("组件平台不符：{}（需要 windows-x64）", self.platform));
        }
        if !self.url.starts_with("https://") {
            return Err("组件下载地址必须是 HTTPS".into());
        }
        if self.size < 1024 * 1024 || self.install_bytes < self.size {
            return Err("组件大小信息异常".into());
        }
        if !is_sha256(&self.sha256) {
            return Err("组件包 SHA-256 格式错误".into());
        }
        if self.files.is_empty() {
            return Err("组件清单没有文件".into());
        }
        for f in &self.files {
            if f.name.trim().is_empty()
                || f.name.contains('/')
                || f.name.contains('\\')
                || f.name.contains("..")
            {
                return Err(format!("组件文件名非法：{}", f.name));
            }
            if f.size == 0 || !is_sha256(&f.sha256) {
                return Err(format!("组件文件 {} 的大小/哈希异常", f.name));
            }
        }
        Ok(())
    }
}

pub fn is_sha256(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

pub fn sha256_file(path: &Path) -> Result<String, String> {
    let mut f = File::open(path).map_err(|e| format!("打开文件失败：{e}"))?;
    let mut h = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = f.read(&mut buf).map_err(|e| format!("读取文件失败：{e}"))?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
    }
    Ok(hex::encode(h.finalize()))
}

fn now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

pub fn free_space(path: &Path) -> u64 {
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        use windows::core::PCWSTR;
        use windows::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
        // 目录可能尚未创建（下载缓存目录）：向上找到存在的祖先
        let mut p = path;
        while !p.exists() {
            match p.parent() {
                Some(parent) if !parent.as_os_str().is_empty() => p = parent,
                _ => break,
            }
        }
        let wide: Vec<u16> = p.as_os_str().encode_wide().chain(Some(0)).collect();
        let mut avail = 0u64;
        let mut total = 0u64;
        let mut free = 0u64;
        let ok = unsafe {
            GetDiskFreeSpaceExW(
                PCWSTR(wide.as_ptr()),
                Some(&mut avail as *mut u64),
                Some(&mut total as *mut u64),
                Some(&mut free as *mut u64),
            )
            .is_ok()
        };
        if ok && avail > 0 {
            return avail;
        }
    }
    // 非 Windows / API 失败的兜底
    let disks = sysinfo::Disks::new_with_refreshed_list();
    let target = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let mut best = None;
    for d in disks.iter() {
        if target.starts_with(d.mount_point()) {
            let score = d.mount_point().as_os_str().len();
            if best.map(|(s, _)| score > s).unwrap_or(true) {
                best = Some((score, d.available_space()));
            }
        }
    }
    best.map(|(_, a)| a)
        .unwrap_or_else(|| disks.iter().map(|d| d.available_space()).max().unwrap_or(0))
}

fn dir_size(p: &Path) -> u64 {
    let mut total = 0u64;
    if let Ok(rd) = std::fs::read_dir(p) {
        for e in rd.flatten() {
            match e.file_type() {
                Ok(t) if t.is_dir() => total += dir_size(&e.path()),
                _ => total += e.metadata().map(|m| m.len()).unwrap_or(0),
            }
        }
    }
    total
}

/// 是否存在 NVIDIA 物理显卡（按 DXGI 厂商号 0x10DE 或名称判断；混合显卡逐设备判断）。
pub fn nvidia_device_name() -> Option<String> {
    crate::common::sysinfo::dxgi_gpus().into_iter().find_map(|g| {
        let name = g.name?;
        let low = name.to_lowercase();
        if low.contains("virtual") || low.contains("mirage") {
            return None;
        }
        if g.vendor_id == Some(0x10DE) || low.contains("nvidia") {
            Some(name)
        } else {
            None
        }
    })
}

/// NVIDIA 驱动（用户态 CUDA 驱动接口）是否存在。CUDA 组件不安装驱动。
pub fn cuda_driver_present() -> bool {
    #[cfg(windows)]
    {
        Path::new("C:\\Windows\\System32\\nvcuda.dll").exists()
    }
    #[cfg(not(windows))]
    {
        false
    }
}

/// 用当前运行时真实枚举设备（llama-server --list-devices），确认 CUDA DLL 可加载。
pub fn probe_runtime(runtime_dir: &Path) -> Result<ProbeResult, String> {
    let exe = runtime_dir.join("llama-server.exe");
    if !exe.exists() {
        return Err(format!("运行时缺少探测程序：{}", exe.display()));
    }
    let mut cmd = std::process::Command::new(&exe);
    cmd.arg("--list-devices");
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    let out = cmd.output().map_err(|e| format!("运行设备探测失败：{e}"))?;
    let mut text = String::from_utf8_lossy(&out.stdout).into_owned();
    text.push('\n');
    text.push_str(&String::from_utf8_lossy(&out.stderr));
    let devices = parse_list_devices(&text);
    let cuda_visible = devices.iter().any(|d| d.backend == "CUDA");
    if !out.status.success() && !cuda_visible {
        return Err(format!(
            "设备探测失败（退出码 {:?}）：{}",
            out.status.code(),
            text.chars().rev().take(300).collect::<String>().chars().rev().collect::<String>()
        ));
    }
    Ok(ProbeResult { cuda_visible, devices, output: text })
}

#[cfg(test)]
mod tests {
    use super::*;
    fn tmp(name: &str) -> PathBuf {
        let p = std::env::temp_dir().join(format!(
            "llan-cuda-{name}-{}-{}",
            std::process::id(),
            now_secs()
        ));
        let _ = std::fs::remove_dir_all(&p);
        std::fs::create_dir_all(&p).unwrap();
        p
    }

    fn file_spec(name: &str, data: &[u8]) -> CudaPackageFile {
        CudaPackageFile {
            name: name.into(),
            size: data.len() as u64,
            sha256: crate::common::crypto::sha256_hex(data),
        }
    }

    fn manifest_with(files: Vec<CudaPackageFile>) -> CudaManifest {
        CudaManifest {
            id: "cuda-test".into(),
            runtime_build: LLAMA_RUNTIME_BUILD.into(),
            platform: "windows-x64".into(),
            cuda_version: "13.5".into(),
            url: "https://example.com/cuda.zip".into(),
            size: 2 * 1024 * 1024,
            sha256: "a".repeat(64),
            install_bytes: 3 * 1024 * 1024,
            files,
        }
    }

    #[test]
    fn manifest_validation_rejects_bad_build_and_paths() {
        let ok = manifest_with(vec![file_spec("ggml-cuda.dll", b"x")]);
        assert!(ok.validate().is_ok());
        let mut bad = ok.clone();
        bad.runtime_build = "b99999".into();
        assert!(bad.validate().unwrap_err().contains("版本不符"));
        let mut bad = ok.clone();
        bad.files[0].name = "../evil.dll".into();
        assert!(bad.validate().unwrap_err().contains("非法"));
        let mut bad = ok.clone();
        bad.url = "http://insecure/x".into();
        assert!(bad.validate().unwrap_err().contains("HTTPS"));
    }

    #[test]
    fn adopts_matching_legacy_files_and_drops_corrupt_ones() {
        let root = tmp("adopt");
        let runtime = root.join("runtime");
        std::fs::create_dir_all(&runtime).unwrap();
        let data = root.join("data");
        let f1 = b"cuda-dll";
        let f2 = b"cublas";
        let m = manifest_with(vec![
            file_spec("ggml-cuda.dll", f1),
            file_spec("cublas64_13.dll", f2),
        ]);
        std::fs::write(runtime.join(MANIFEST_FILE), serde_json::to_vec(&m).unwrap()).unwrap();
        std::fs::write(runtime.join("ggml-cuda.dll"), f1).unwrap();
        std::fs::write(runtime.join("cublas64_13.dll"), f2).unwrap();
        let c = CudaComponent::new(runtime.clone(), data.clone());
        let rep = c.ensure_consistent();
        assert!(rep.adopted, "一致文件应被复用：{:?}", rep);
        assert!(c.marker().is_some());

        // 其中一个文件损坏 → 全部清理，不能误判为可用
        std::fs::write(runtime.join("ggml-cuda.dll"), b"corrupt").unwrap();
        let rep = c.ensure_consistent();
        assert!(!rep.removed.is_empty());
        assert!(!c.installed(&m));
        assert!(!runtime.join("ggml-cuda.dll").exists());
        assert!(!runtime.join("cublas64_13.dll").exists());
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn extracts_and_verifies_zip_then_activates() {
        let root = tmp("install");
        let runtime = root.join("runtime");
        std::fs::create_dir_all(&runtime).unwrap();
        let data = root.join("data");
        std::fs::create_dir_all(&data).unwrap();
        let payload = b"fake-cuda-dll-content";
        let m = manifest_with(vec![file_spec("ggml-cuda.dll", payload)]);
        std::fs::write(runtime.join(MANIFEST_FILE), serde_json::to_vec(&m).unwrap()).unwrap();
        // 造一个真实 zip，并修正清单的整包大小/哈希
        let pkg = root.join("pkg.zip");
        {
            let f = File::create(&pkg).unwrap();
            let mut zw = zip::ZipWriter::new(f);
            let opt = zip::write::SimpleFileOptions::default();
            zw.start_file("ggml-cuda.dll", opt).unwrap();
            zw.write_all(payload).unwrap();
            zw.finish().unwrap();
        }
        let md = std::fs::metadata(&pkg).unwrap();
        let mut m = m;
        m.size = md.len();
        m.install_bytes = md.len() + 1024;
        m.sha256 = sha256_file(&pkg).unwrap();
        std::fs::write(runtime.join(MANIFEST_FILE), serde_json::to_vec(&m).unwrap()).unwrap();
        let c = CudaComponent::new(runtime.clone(), data.clone());
        // 试加载成功 → 激活
        let out = c.install(&m, &pkg, false, &(|| Ok::<(), String>(()))).unwrap();
        assert_eq!(out, InstallOutcome::Activated);
        assert!(c.installed(&m));
        assert_eq!(std::fs::read(runtime.join("ggml-cuda.dll")).unwrap(), payload);
        assert!(c.marker().is_some());
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn probe_failure_rolls_back() {
        let root = tmp("rollback");
        let runtime = root.join("runtime");
        std::fs::create_dir_all(&runtime).unwrap();
        let data = root.join("data");
        let payload = b"new";
        let old = b"old";
        let m = manifest_with(vec![file_spec("ggml-cuda.dll", payload)]);
        std::fs::write(runtime.join(MANIFEST_FILE), serde_json::to_vec(&m).unwrap()).unwrap();
        std::fs::write(runtime.join("ggml-cuda.dll"), old).unwrap();
        let pkg = root.join("pkg.zip");
        {
            let f = File::create(&pkg).unwrap();
            let mut zw = zip::ZipWriter::new(f);
            let opt = zip::write::SimpleFileOptions::default();
            zw.start_file("ggml-cuda.dll", opt).unwrap();
            zw.write_all(payload).unwrap();
            zw.finish().unwrap();
        }
        let md = std::fs::metadata(&pkg).unwrap();
        let mut m = m;
        m.size = md.len();
        m.install_bytes = md.len() + 10;
        m.sha256 = sha256_file(&pkg).unwrap();
        std::fs::write(runtime.join(MANIFEST_FILE), serde_json::to_vec(&m).unwrap()).unwrap();
        let c = CudaComponent::new(runtime.clone(), data);
        let err = c
            .install(&m, &pkg, false, &(|| Err::<(), String>("no cuda device".into())))
            .unwrap_err();
        assert!(err.contains("试加载失败"));
        assert_eq!(std::fs::read(runtime.join("ggml-cuda.dll")).unwrap(), old);
        assert!(!c.installed(&m));
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn removes_only_managed_files() {
        let root = tmp("remove");
        let runtime = root.join("runtime");
        std::fs::create_dir_all(&runtime).unwrap();
        let m = manifest_with(vec![file_spec("ggml-cuda.dll", b"x")]);
        std::fs::write(runtime.join("ggml-cuda.dll"), b"x").unwrap();
        std::fs::write(runtime.join("llama-server.exe"), b"keep").unwrap();
        std::fs::write(runtime.join("cublasLt64_13.dll"), b"legacy").unwrap();
        let c = CudaComponent::new(runtime.clone(), root.join("data"));
        let removed = c.remove_component(&m, false).unwrap();
        assert!(removed.contains(&"ggml-cuda.dll".to_string()));
        assert!(removed.contains(&"cublasLt64_13.dll".to_string()));
        assert!(runtime.join("llama-server.exe").exists(), "不能删非 CUDA 文件");
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn free_space_and_nvidia_detection_sane() {
        let root = tmp("space");
        assert!(free_space(&root) > 0);
        let _ = std::fs::remove_dir_all(root);
        // 仅打印，硬件相关（CI 无 GPU 时为 None）
        println!("nvidia: {:?}, driver: {}", nvidia_device_name(), cuda_driver_present());
    }
}
