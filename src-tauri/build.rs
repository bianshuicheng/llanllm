fn main() {
    // 被控端：启动即请求管理员权限（requireAdministrator manifest）——
    // 更新/防火墙/安装目录写入全程零 UAC 弹窗（用户要求：安装好基本不再动）。
    // 手动启动与开机自启各确认一次 UAC，之后常驻管理员。
    let agent = std::env::var("CARGO_FEATURE_AGENT").map(|v| v == "1").unwrap_or(false);
    if agent {
        let windows = tauri_build::WindowsAttributes::new()
            .app_manifest(include_str!("agent-windows-manifest.xml"));
        let attrs = tauri_build::Attributes::new().windows_attributes(windows);
        tauri_build::try_build(attrs).expect("failed to run tauri-build");
    } else {
        tauri_build::build()
    }
}
