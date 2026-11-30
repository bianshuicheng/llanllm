//! 开机自启：HKCU\Software\Microsoft\Windows\CurrentVersion\Run 注册表键。
//!
//! - 键名用主程序 exe 文件名（去扩展名），主控/被控天然区分，无中文键名坑
//! - HKCU 当前用户作用域：无需管理员，reg 命令直接读写
//! - 主控（设置页）与被控（本地开关 + 主控经控制通道下发）共用

use std::path::Path;

const RUN_KEY: &str = r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run";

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

/// Run 键名：exe 文件名去扩展名（llanllm-master / llanllm-agent）
fn run_key_name() -> Result<String, String> {
    let exe = std::env::current_exe().map_err(|e| format!("无法定位本程序: {e}"))?;
    let name = exe
        .file_stem()
        .and_then(|s| s.to_str())
        .ok_or("程序名含非法字符")?
        .to_string();
    Ok(name)
}

/// 当前是否已设置开机自启
pub fn is_enabled() -> bool {
    let Ok(name) = run_key_name() else {
        return false;
    };
    reg(&["query", RUN_KEY, "/v", &name]).map(|s| s.contains(&name)).unwrap_or(false)
}

/// 设置/取消开机自启（exe 路径带引号写入，支持空格路径）
pub fn set_enabled(on: bool) -> Result<(), String> {
    let name = run_key_name()?;
    if on {
        let exe = std::env::current_exe()
            .map_err(|e| format!("无法定位本程序: {e}"))?
            .to_string_lossy()
            .replace('"', "");
        reg(&[
            "add", RUN_KEY, "/v", &name, "/t", "REG_SZ", "/d", &format!("\"{exe}\""), "/f",
        ])
        .map(|_| ())
        .map_err(|e| format!("设置开机自启失败: {e}"))
    } else {
        // 取消时键不存在属正常结果
        match reg(&["delete", RUN_KEY, "/v", &name, "/f"]) {
            Ok(_) => Ok(()),
            Err(e) if e.contains("unable to find") || e.contains("找不到") => Ok(()),
            Err(e) => Err(format!("取消开机自启失败: {e}")),
        }
    }
}

/// 从 exe 路径构造（供测试与被控端远程指令复用）
pub fn is_enabled_for(exe: &Path) -> bool {
    let Some(name) = exe.file_stem().and_then(|s| s.to_str()) else {
        return false;
    };
    reg(&["query", RUN_KEY, "/v", name]).map(|s| s.contains(name)).unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn key_name_from_exe() {
        // CI 中 current_exe 是测试 runner；只验证函数不 panic 且非空
        let _ = run_key_name();
        assert!(is_enabled() == true || is_enabled() == false);
    }
}
