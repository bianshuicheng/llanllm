#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]
// 主控端可执行入口（bin: llanllm-master，required-features = master）

fn main() {
    // 外部 AI 客户端也可直接以 `LLM主控台.exe --mcp-stdio` 启动只读 MCP 适配器；
    // 正式安装包优先使用 runtime/llan-mcp.exe（console 子系统）。
    if std::env::args().any(|a| a == "--mcp-stdio") {
        llanllm_lib::common::mcp_bridge::run_stdio();
        return;
    }
    if std::env::args().any(|a| a == "--mcp-api-serve") {
        // 联调/自动化：只启动主控状态 + 本机只读 MCP HTTP 接口，不开 Tauri/端口/防火墙。
        let rt = tokio::runtime::Runtime::new().expect("tokio runtime");
        rt.block_on(async {
            llanllm_lib::common::paths::ensure_dirs().expect("ensure dirs");
            let db_path = llanllm_lib::common::paths::data_dir().join("master.db");
            let db = llanllm_lib::common::db::Db::open(&db_path).expect("open db");
            let state = std::sync::Arc::new(llanllm_lib::master::state::AppState::new(db));
            match llanllm_lib::master::mcp_api::start(state).await {
                Ok(info) => eprintln!("[mcp-api-serve] ready port={} config={}", info.port, info.config_path),
                Err(e) => {
                    eprintln!("[mcp-api-serve] failed: {e}");
                    std::process::exit(1);
                }
            }
            loop {
                tokio::time::sleep(std::time::Duration::from_secs(3600)).await;
            }
        });
        return;
    }
    llanllm_lib::master::run();
}
