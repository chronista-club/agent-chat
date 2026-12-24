//! 会話の分岐（`session/fork`）。設計は `docs/design/01-acp-client-host.md` の「会話の分岐」。
//!
//! - 同じ作業 directory で分岐する: [`crate::AcpClientHost::fork_session`]（生きている接続を使う）
//! - 別の作業 directory へ分岐する: [`fork_session_at`]（使い捨ての process を、その directory で起動する）
//!
//! 分ける理由（agy 1.6.4 の実測）: 生きている process に別の `cwd` で fork させると、元の会話と新しい会話の
//! 両方の prompt に、相手の directory が作業 root として載る。`session/close` しても消えない。

use std::path::Path;
use std::time::Duration;

use agent_client_protocol::schema::ProtocolVersion;
use agent_client_protocol::v1::ConnectionTo;
use agent_client_protocol::v1::schema::{
    AgentCapabilities, CloseSessionRequest, ForkSessionRequest, InitializeRequest, SessionId,
};
use agent_client_protocol::{Agent, Client};

use crate::host::{Connector, HostError, LaunchContext, ProcessConnector};

/// agent が受け付ける分岐の種類。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct ForkSupport {
    session: bool,
    /// 応答を指定した分岐（`_meta.jetbrains.air.fork`）を読むか。
    at_message: bool,
}

impl ForkSupport {
    pub(crate) fn of(capabilities: &AgentCapabilities) -> Self {
        Self {
            session: capabilities.session_capabilities.fork.is_some(),
            // 専用の宣言は無い。読まない agent は黙って最新の位置で分岐するので、確かめた agy に限る。
            at_message: capabilities
                .meta
                .as_ref()
                .is_some_and(|meta| meta.contains_key("antigravity")),
        }
    }

    /// 要求を組む。受け付けない分岐は、送らずに断る。
    pub(crate) fn request(
        self,
        session_id: SessionId,
        cwd: &Path,
        message_id: Option<&str>,
    ) -> Result<ForkSessionRequest, HostError> {
        if !self.session {
            return Err(HostError::Engine(
                "この engine は会話の分岐に対応していません".to_string(),
            ));
        }
        if message_id.is_some() && !self.at_message {
            return Err(HostError::Engine(
                "この engine は応答を指定した分岐に対応していません".to_string(),
            ));
        }
        let meta = message_id.map(|id| {
            serde_json::Map::from_iter([(
                "jetbrains".to_string(),
                serde_json::json!({"air": {"fork": {"messageId": id}}}),
            )])
        });
        Ok(ForkSessionRequest::new(session_id, cwd).meta(meta))
    }
}

/// 会話 `session_id` を、`launch.cwd` を作業 directory とする新しい会話に分岐し、その id を返す。
///
/// process を 1 つ起動して分岐だけを行い、終わったら止める。元の会話を別の process が開いていてもよい
/// （agy で実測）。`message_id` を渡せば、turn の最中でも位置はずれない。None で turn の最中だと、
/// 答えの無い発話が最後に写る。
/// `message_id` は [`agent_chat_protocol::ConversationEvent::MessageAnchor`] の id で、その応答を含む
/// turn の直後で分岐する。None なら最新の位置。
pub async fn fork_session_at(
    launch: LaunchContext,
    session_id: &str,
    message_id: Option<&str>,
    timeout: Duration,
) -> Result<String, HostError> {
    let cwd = launch.cwd.clone();
    let connector = ProcessConnector::new(launch);
    fork_session_with(connector, &cwd, session_id, message_id, timeout).await
}

/// [`fork_session_at`] の接続を差し替えたもの。
pub async fn fork_session_with<C: Connector>(
    mut connector: C,
    cwd: &Path,
    session_id: &str,
    message_id: Option<&str>,
    timeout: Duration,
) -> Result<String, HostError> {
    let transport = connector.connect().map_err(HostError::Spawn)?;
    let connection = Client
        .v1()
        .connect_with(transport, async |cx: ConnectionTo<Agent>| {
            Ok(fork_on(&cx, cwd, session_id, message_id).await)
        });
    let result = tokio::time::timeout(timeout, connection).await;
    let stderr = connector.stderr_tail();
    connector.shutdown();
    match result {
        Ok(Ok(result)) => result,
        Ok(Err(e)) => Err(HostError::Establish(crate::host::with_stderr(
            e.to_string(),
            &stderr,
        ))),
        Err(_) => Err(HostError::Establish(crate::host::with_stderr(
            format!("{timeout:?} 以内に分岐できませんでした"),
            &stderr,
        ))),
    }
}

async fn fork_on(
    cx: &ConnectionTo<Agent>,
    cwd: &Path,
    session_id: &str,
    message_id: Option<&str>,
) -> Result<String, HostError> {
    let init = cx
        .send_request(InitializeRequest::new(ProtocolVersion::V1).client_info(client_info()))
        .block_task()
        .await
        .map_err(|e| HostError::Establish(format!("initialize: {e}")))?;
    let request = ForkSupport::of(&init.agent_capabilities).request(
        SessionId::new(session_id),
        cwd,
        message_id,
    )?;
    let forked = cx
        .send_request(request)
        .block_task()
        .await
        .map_err(|e| HostError::Engine(format!("session/fork: {e}")))?
        .session_id;
    // 保存を済ませて手放してもらう。失敗しても、この後 process ごと止める。
    if let Err(e) = cx
        .send_request(CloseSessionRequest::new(forked.clone()))
        .block_task()
        .await
    {
        tracing::warn!("分岐した会話の session/close に失敗: {e}");
    }
    Ok(forked.to_string())
}

pub(crate) fn client_info() -> agent_client_protocol::v1::schema::Implementation {
    agent_client_protocol::v1::schema::Implementation::new(
        "agent-chat-acp",
        env!("CARGO_PKG_VERSION"),
    )
}
