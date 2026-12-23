//! agentkit-gateway — talk to agentkit from a chat client.
//!
//! ```text
//! chat client ── Channel ── one thread per chat ──ACP/stdio── agentkit acp
//! ```
//!
//! The crate does not link the agent core. It is an ordinary client of the
//! Agent Client Protocol, so every feature of `agentkit acp` (approvals,
//! corrections during a run, plan mode) is available without a second
//! implementation. A new chat client implements [`Channel`] and nothing else.

mod agent;
mod channel;
mod chat;
mod config;
mod files;
mod gateway;
#[cfg(feature = "telegram")]
pub mod telegram;

pub use agent::AgentCommand;
pub use channel::{Channel, FileRef, Inbound, InboundEvent, Outbound, Style};
pub use chat::PERMISSION_TIMEOUT;
pub use config::{Config, TelegramConfig};
pub use gateway::{run, Access};
