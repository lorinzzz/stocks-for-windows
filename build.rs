fn main() {
    // Element IDs/debug info are needed by the embedded MCP server
    // (get_element_tree, find_elements_by_id, @testable properties).
    // Gated by SLINT_EMIT_DEBUG_INFO so normal release builds stay lean.
    let debug = std::env::var_os("SLINT_EMIT_DEBUG_INFO").is_some();
    let config = slint_build::CompilerConfiguration::new().with_debug_info(debug);
    slint_build::compile_with_config("ui/main.slint", config).unwrap();
}
