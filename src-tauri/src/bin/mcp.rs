// 独立 stdio MCP 适配器（console 子系统，随主控安装包分发为 runtime/llan-mcp.exe）
// 只读查询主控本机 127.0.0.1 随机端口；不包含任何写操作。

fn main() {
    llanllm_lib::common::mcp_bridge::run_stdio();
}
