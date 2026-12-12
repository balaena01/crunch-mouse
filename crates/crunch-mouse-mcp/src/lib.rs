#![recursion_limit = "256"]

pub mod server;
mod stdio;
pub mod tools;

pub use server::{handle_jsonrpc_message, serve_stdio, spawn_loopback_http, MCP_PROTOCOL_VERSION};
pub use stdio::serve_stdio_responsive;
pub use tools::{call_tool, tool_definitions};
