//! Tool execution for keel.
//!
//! A tool is a name, a JSON Schema, and an async function. Everything that
//! decides *whether* a tool may run (permissions) or *where* it may run (the
//! workspace sandbox) lives outside the tool.

mod artifact;
pub mod bot_memory;
pub mod bounded_read;
pub mod builtin;
pub mod permissions;
pub mod process;
mod sandbox;
pub mod tool;
pub mod truncate;
pub mod workspace;

pub use artifact::ObservedFileChange;
pub use permissions::{PermissionDecision, PermissionGate, PermissionRequest};
pub use sandbox::{plan_sandbox_supported, sandbox_startup_warning, workspace_sandbox_supported};
pub use tool::{
    ImageAttachment, SessionState, Tool, ToolContext, ToolError, ToolFuture, ToolLimits,
    ToolOutcome, ToolRegistry, tool_spec,
};
pub use truncate::truncate_output;
pub use workspace::Workspace;
