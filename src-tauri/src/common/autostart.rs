//! 开机自启：
//! - **被控端（requireAdministrator 常驻管理员）**：用「登录触发的计划任务」
//!   （/RL HIGHEST）替代 HKCU Run——Run 键启动提权程序每次开机都会弹 UAC，
//!   计划任务以最高权限静默启动，**开机零弹窗**。兼容清理旧版遗留的 Run 键。
//! - 主控端（asInvoker，无提权需求）：HKCU Run 键即可。
//! 键名/任务名用主程序 exe 文件名（去扩展名），主控/被控天然区分。

use crate::common::paths;
use std::path::Path;

const RUN_KEY: &str = r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run";
const TASK_NAME: &str = "LLanLLM Agent Autostart";

fn reg(args: &[&str]) -> Result<String, String> {
    let out = std::process::Command::new("reg")
        .args(args)
        .creation_flags_hide()
        .output()
        .map_err(|e| format!("无法运行 reg: {e}"))?;
    let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
        return Err(if stderr.is_empty() { stdout } else { stderr });
    }
    Ok(stdout)
}

fn schtasks(args: &[&str]) -> Result<String, String> {
    let out = std::process::Command::new("schtasks")
        .args(args)
        .creation_flags_hide()
        .output()
        .map_err(|e| format!("无法运行 schtasks: {e}"))?;
    let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
        return Err(if stderr.is_empty() { stdout } else { stderr });
    }
    Ok(stdout)
}

trait HideWin {
    fn creation_flags_hide(&mut self) -> &mut Self;
}

impl HideWin for std::process::Command {
    fn creation_flags_hide(&mut self) -> &mut Self {
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            self.creation_flags(CREATE_NO_WINDOW);
        }
        self
    }
}

fn is_agent() -> bool {
    paths::ROLE == "agent"
}

/// exe 路径（带引号，支持空格）
fn exe_quoted() -> Result<String, String> {
    let exe = std::env::current_exe()
        .map_err(|e| format!("无法定位本程序: {e}"))?
        .to_string_lossy()
        .replace('"', "");
    Ok(format!("\"{exe}\""))
}

fn run_key_name() -> Result<String, String> {
    let exe = std::env::current_exe().map_err(|e| format!("无法定位本程序: {e}"))?;
    exe.file_stem()
        .and_then(|s| s.to_str())
        .map(|s| s.to_string())
        .ok_or_else(|| "程序名含非法字符".into())
}

// —— Run 键（主控 / 旧版被控遗留） ——

fn run_key_exists() -> bool {
    let Ok(name) = run_key_name() else {
        return false;
    };
    reg(&["query", RUN_KEY, "/v", &name]).map(|s| s.contains(&name)).unwrap_or(false)
}

fn set_run_key() -> Result<(), String> {
    let name = run_key_name()?;
    let exe = exe_quoted()?;
    reg(&[
        "add", RUN_KEY, "/v", &name, "/t", "REG_SZ", "/d", &exe, "/f",
    ])
    .map(|_| ())
    .map_err(|e| format!("设置开机自启失败: {e}"))
}

fn delete_run_key() {
    if let Ok(name) = run_key_name() {
        let _ = reg(&["delete", RUN_KEY, "/v", &name, "/f"]);
    }
}

// —— 计划任务（被控：登录触发 + 最高权限 = 开机零弹窗） ——

fn task_exists() -> bool {
    // schtasks 动作参数必须带斜杠（/Query）——漏斜杠会报「无效参数/选项 'Query'」
    schtasks(&["/Query", "/TN", TASK_NAME]).is_ok()
}

fn create_task() -> Result<(), String> {
    let exe = exe_quoted()?;
    // ONLOGON + HIGHEST：登录即以最高权限静默启动（requireAdministrator 程序
    // 走 Run 键每次开机都弹 UAC，计划任务不弹）。
    // 创建 /RL HIGHEST 任务需要管理员——被控端 requireAdministrator 常驻满足。
    schtasks(&[
        "/Create", "/TN", TASK_NAME, "/TR", &exe, "/SC", "ONLOGON",
        "/RL", "HIGHEST", "/F",
    ])
    .map(|_| ())
    .map_err(|e| format!("创建自启计划任务失败: {e}"))
}

fn delete_task() {
    let _ = schtasks(&["/Delete", "/TN", TASK_NAME, "/F"]);
}

// —— 对外接口 ——

/// 当前是否已设置开机自启（被控同时检查任务与旧版 Run 键）
pub fn is_enabled() -> bool {
    if is_agent() {
        task_exists() || run_key_exists()
    } else {
        run_key_exists()
    }
}

/// 设置/取消开机自启。被控端切换到计划任务并清理旧 Run 键。
pub fn set_enabled(on: bool) -> Result<(), String> {
    if is_agent() {
        if on {
            create_task()?;
            delete_run_key(); // 迁移：Run 键每次开机弹 UAC，弃用
        } else {
            delete_task();
            delete_run_key();
        }
        Ok(())
    } else {
        match on {
            true => set_run_key(),
            false => {
                delete_run_key();
                Ok(())
            }
        }
    }
}

/// 从任意 exe 路径查询（诊断/测试用）
pub fn is_enabled_for(_exe: &Path) -> bool {
    is_enabled()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn query_succeeds_without_panic() {
        let _ = is_enabled();
        let _ = run_key_exists();
        let _ = task_exists();
    }
}
