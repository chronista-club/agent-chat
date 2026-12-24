//! ACP（Agent Client Protocol、protocol v1）の client host。設計は `docs/design/01-acp-client-host.md`。
//!
//! - 純関数（calculations）: [`translate`]・[`attachment`]・[`config`]・[`session_meta`]・[`permission`]・[`history`]
//! - actions: [`host`]（process の起動、接続、命令のループ）・[`fork`]（使い捨ての process での分岐）
pub mod attachment;
pub mod config;
pub mod elicitation;
pub mod fork;
pub mod history;
pub mod host;
pub mod permission;
pub mod session_meta;
pub mod subagent;
pub mod translate;

pub use attachment::{PromptAttachment, PromptCapabilities};
pub use config::{AcpConfigChoice, AcpConfigOption, AcpConfigView};
pub use fork::{fork_session_at, fork_session_with};
pub use history::{HistoryLimits, HistorySnapshot};
pub use host::{
    AcpClientHost, Connector, HostError, HostOptions, LaunchContext, LoadFallback,
    ParentTranscriptPath, ProcessConnector, PromptImage,
};
pub use permission::PermissionDecision;
