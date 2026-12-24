mod error;
mod handler;
pub mod notification;
mod protocol;
pub mod proxy;
mod server;
mod tools;

pub use error::{McpError, Result};
pub use handler::{
    CancelToken, CompactWarnToolHandler, CompositeToolHandler, ContextRefreshRequest, ContextRefreshToolHandler,
    NotificationToolHandler, PtyToolHandler, ReplayToolHandler, SchedulerToolHandler,
    ScratchpadToolHandler, SharedCompactWarnPercent, SharedContextRefreshQueue, SharedNotificationRegistry,
    SharedScheduler, SharedScratchpad, SharedSessionManager, SharedSidebarMessages,
    SharedStartupDoneSignal, SharedTuiState, SidebarDirtyFlag, SidebarMessageToolHandler,
    StartupDoneSignal, StartupDoneToolHandler, ToolHandler, TuiHighlight, TuiState, TuiToolHandler,
};
pub use protocol::{JsonRpcError, JsonRpcRequest, JsonRpcResponse};
pub use server::McpServer;
pub use tools::{
    compact_warn_tool_definitions, context_refresh_tool_definitions, notification_tool_definitions, pty_tool_definitions,
    replay_tool_definitions, scheduler_tool_definitions, scratchpad_tool_definitions,
    sidebar_tool_definitions, startup_tool_definitions, tui_tool_definitions,
};
