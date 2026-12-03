#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]
// 主控端可执行入口（bin: llanllm-master，required-features = master）

fn main() {
    // 外部 AI 客户端也可直接以 `LLM主控台.exe --mcp-stdio` 启动只读 MCP 适配器；
    // 正式安装包优先使用 runtime/llan-mcp.exe（console 子系统）。
    if std::env::args().any(|a| a == "--mcp-stdio") {
        llanllm_lib::common::mcp_bridge::run_stdio();
        return;
    }
    llanllm_lib::master::run();
}
