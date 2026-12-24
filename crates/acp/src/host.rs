//! AcpClientHost — ACP engine を公式 SDK（`agent-client-protocol`、protocol v1）で動かす host。
//!
//! 設計は `docs/design/01-acp-client-host.md`。VP の手書きの `AcpAgentHost`
//! （nightly `504859ba` の `conversation/acp_host.rs`）と同じ役割を、共有側で持つ。
//!
//! - process は自分で起動して [`ByteStreams`] に渡す（cwd・env の除去・stderr を扱うため）
//! - 1 つの task が接続と session を持ち、外の呼び手とは mpsc でつなぐ
//! - `session/load` が流す過去の会話は broadcast に流さず、履歴の控えに入れる（[`AcpClientHost::history`]）
//! - 他の書き手が会話を進めたら、[`AcpClientHost::restart`] で process を立て直す
//!
//! tokio の runtime の中で使う（task と process を起動するため）。

use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use agent_chat_protocol::{ConversationEvent, TurnUsage};
use agent_client_protocol::schema::ProtocolVersion;
use agent_client_protocol::v1::schema::{
    CancelNotification, CloseSessionRequest, ContentBlock, ImageContent, InitializeRequest,
    LoadSessionRequest, McpServer, Meta, NewSessionRequest, PromptResponse,
    RequestPermissionOutcome, RequestPermissionRequest, RequestPermissionResponse,
    SelectedPermissionOutcome, SessionConfigId, SetSessionConfigOptionRequest, TextContent,
};
use agent_client_protocol::v1::{ActiveSession, ConnectionTo, SessionMessage, SessionSetup};
use agent_client_protocol::{Agent, ByteStreams, Client, ConnectTo, Dispatch};
use futures::FutureExt as _;
use tokio::io::AsyncReadExt as _;
use tokio::process::{Child, ChildStdin, ChildStdout};
use tokio::sync::{broadcast, mpsc, oneshot, watch};
use tokio_util::compat::{Compat, TokioAsyncReadCompatExt as _, TokioAsyncWriteCompatExt as _};

use crate::attachment::{PromptAttachment, PromptCapabilities};
use crate::config::{AcpConfigOption, AcpConfigView, needs_apply, parse_config_options};
use crate::fork::ForkSupport;
use crate::history::{History, HistoryLimits, HistorySnapshot};
use crate::permission::{self, PermissionDecision};
use crate::session_meta::{
    extract_available_commands, extract_current_mode, extract_init_commands, extract_session_meta,
    extract_session_title, extract_turn_usage, extract_usage_update,
};
use crate::subagent::SubagentFollower;
use crate::translate::AcpTranslator;

/// stderr の 1 行として溜める上限。超えたら改行を待たずに渡す。
const STDERR_LINE_BYTES: usize = 8192;
/// `stop()` で止めた時の文。
const STOPPED: &str = "停止しました";
/// engine の終了の後、stderr の読み切りを待つ上限。孫 process が stderr を握ったままでも待ち続けない。
const STDERR_DRAIN_TIMEOUT: Duration = Duration::from_secs(1);
/// 保持する stderr の末尾の大きさ。
const STDERR_TAIL_BYTES: usize = 4096;
const EVENT_CAPACITY: usize = 1024;
/// agy の子（`invoke_subagent`）の transcript を読みに行く間隔。
const SUBAGENT_POLL: Duration = Duration::from_millis(150);

/// 起動の文脈。どの CLI をどう起動するかはアプリが決める。
#[derive(Debug, Clone)]
pub struct LaunchContext {
    pub program: PathBuf,
    pub args: Vec<String>,
    /// 会話の作業ディレクトリ（絶対 path）。process の cwd と ACP の `cwd` の両方に使う。
    pub cwd: PathBuf,
    /// 足す env。
    pub env: Vec<(String, String)>,
    /// 継承した env から剥がす名前。
    pub env_remove: Vec<String>,
}

/// `session/load` が失敗した時の方針。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum LoadFallback {
    /// 失敗として返し、host は終了する。黙って新規の会話に変えない。
    #[default]
    Fail,
    /// 新規の会話にする。変えた事実は `Notice` で出す。
    NewSession,
}

pub type PermissionPolicy =
    Arc<dyn Fn(&RequestPermissionRequest) -> PermissionDecision + Send + Sync>;
pub type SessionCallback = Arc<dyn Fn(&str) -> Result<(), String> + Send + Sync>;
pub type StderrCallback = Arc<dyn Fn(&str) + Send + Sync>;
pub type TitleCallback = Arc<dyn Fn(&str) + Send + Sync>;
pub type SessionMetaCallback = Arc<dyn Fn(&serde_json::Value) + Send + Sync>;

/// host の注入点。
#[derive(Clone)]
pub struct HostOptions {
    /// 再開する ACP の sessionId。None なら新規。
    pub resume: Option<String>,
    pub on_load_failed: LoadFallback,
    /// 起動から会話の確定までの上限。
    pub establish_timeout: Duration,
    /// 設定の応答を待つ上限。当て直しは全体でこの時間まで、会話中の切替は 1 回ごと。
    /// 超えても host は止めず、設定面に失敗の文を残す。agy の実測の応答は 0.1 秒ほど。
    pub config_timeout: Duration,
    /// 中断（`session/cancel`）の後、engine が turn を閉じるのを待つ上限。超えたら engine が
    /// 固まったとみなし、process を止めて host を終了してから、`TurnCompleted`（turn を閉じる）→
    /// `EngineExited` を出す。数え始めは最初の中断で、中断を重ねても延ばさない。
    /// agy の実測の応答は 2〜14 ms（設計書 01 の実測 5）。
    pub cancel_grace: Duration,
    /// 会話の確定の後に当て直す `(config id, 値)`。agy は load の後に既定へ戻る。
    pub config_intent: Vec<(String, String)>,
    /// system prompt の末尾に足す文（`_meta.antigravity.systemPrompt.append`、agy だけが読む）。
    /// `session/new` と `session/load` の両方に載せる。
    ///
    /// ⚠️ agy 1.6.4 の実測: `session/new` で渡した文は会話に保存され、分岐した会話も引き継ぐ。
    /// `session/load` で渡した文は、置き換えではなく**足され**、その process の間だけ効く。
    /// 会話や起動ごとに変わる値を書く時は、古い値と並んでも正しく読める文にする。
    pub system_prompt_append: Option<String>,
    /// `cwd` のほかに作業 root にする directory（絶対 path）。`session/new` と `session/load` に載せる。
    /// `sessionCapabilities.additionalDirectories` を名乗らない agent には送らない。
    pub additional_directories: Vec<PathBuf>,
    /// この会話のためにつなぐ MCP server。`session/new` と `session/load` に載せる。
    /// 分岐（[`AcpClientHost::fork_session`]）には載せない（元の会話の身元でつながってしまう）。
    pub mcp_servers: Vec<McpServer>,
    /// 応答の id を `MessageAnchor` で出す（[`AcpClientHost::fork_session`] に渡せる）。既定は出さない。
    pub message_anchors: bool,
    /// permission の要求への答え方。重い処理をしない（接続全体が止まる）。
    pub permission: PermissionPolicy,
    /// 会話が確定した時に sessionId を受け取る（アプリの永続化）。Err は `Error` event で出す。
    pub on_session: SessionCallback,
    /// engine の stderr を 1 行ごとに受け取る（log に出す等）。空行は来ない。UTF-8 でない byte は
    /// 置き換える。重い処理をしない。既定は何もしない。[`AcpClientHost::spawn`] で起動した
    /// process にだけ効く（[`AcpClientHost::spawn_with`] では connector の側で渡す）。
    pub on_stderr: StderrCallback,
    /// engine が付けた会話の題（`session_info_update`）を受け取る。空でない題が**変わった時だけ**呼ぶ。
    /// load の間に届いた分は、会話の確定の時に最新の 1 件だけ（[`Self::on_session`] の後）。
    /// 重い処理をしない。既定は何もしない。
    pub on_session_title: TitleCallback,
    /// `session/new` / `session/load` の応答の `_meta` を受け取る（agy は契約の tier を
    /// `antigravity.tier` に載せる）。`_meta` が無ければ呼ばない。既定は何もしない。
    pub on_session_meta: SessionMetaCallback,
    /// context の使用量を、turn の終わりを待たずに `ContextUsage` で出す。false（既定）は従来どおり
    /// `TurnCompleted` にだけ載せる。load の間は出さず、会話の確定の時に最新の 1 件を出す。
    pub live_usage: bool,
    pub history_limits: HistoryLimits,
    /// turn の最中に `submit` された発話を、turn の終わりを待たずに engine へ送る（steer）。
    /// engine が「走っている turn に後から prompt を足す」ことを受け付ける時だけ true にする
    /// （agy は公式に対応: 後の prompt を受けると前の prompt を `end_turn` で先に返し、同じ turn の
    /// 続きとして後の指示を取り込む。grok は受理して順に答える。設計書 01「steer」）。false（既定）は
    /// 従来どおり、turn の終わりを待って 1 件ずつ送る。
    pub steer: bool,
    /// 親の会話の sessionId から、その会話の transcript（agy の子の起動と配送が書かれる）の path を出す。
    /// agy 1.5.20 は `invoke_subagent` の結果に子の transcript を載せないので、ここから解決する
    /// （[`crate::subagent::SubagentFollower`]）。既定は agy の置き場（[`crate::subagent::agy_parent_transcript`]）。
    pub parent_transcript: ParentTranscriptPath,
    /// 子の transcript を親の transcript から解決するのを待つ上限。超えたら子を failed で閉じる。
    pub subagent_resolve_timeout: Duration,
}

/// 親の会話の transcript の path の出し方（[`HostOptions::parent_transcript`]）。
pub type ParentTranscriptPath = Arc<dyn Fn(&str) -> Option<PathBuf> + Send + Sync>;

impl Default for HostOptions {
    fn default() -> Self {
        Self {
            resume: None,
            on_load_failed: LoadFallback::default(),
            establish_timeout: Duration::from_secs(30),
            config_timeout: Duration::from_secs(15),
            cancel_grace: Duration::from_secs(3),
            config_intent: Vec::new(),
            system_prompt_append: None,
            additional_directories: Vec::new(),
            mcp_servers: Vec::new(),
            message_anchors: false,
            permission: Arc::new(permission::allow),
            on_session: Arc::new(|_| Ok(())),
            on_stderr: Arc::new(|_| {}),
            on_session_title: Arc::new(|_| {}),
            on_session_meta: Arc::new(|_| {}),
            live_usage: false,
            history_limits: HistoryLimits::default(),
            steer: false,
            parent_transcript: Arc::new(crate::subagent::agy_parent_transcript),
            subagent_resolve_timeout: crate::subagent::DEFAULT_RESOLVE_TIMEOUT,
        }
    }
}

impl HostOptions {
    fn session_meta(&self) -> Option<Meta> {
        let append = self.system_prompt_append.as_ref()?;
        Some(Meta::from_iter([(
            "antigravity".to_string(),
            serde_json::json!({"systemPrompt": {"append": append}}),
        )]))
    }
}

/// prompt に並べる画像（base64）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PromptImage {
    pub media_type: String,
    pub data: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HostError {
    /// process を起動できなかった。
    Spawn(String),
    /// 会話が確定しなかった（initialize / load / new の失敗、上限の超過）。
    Establish(String),
    /// engine が終了している。
    Dead(String),
    /// turn の最中にはできない。
    Busy,
    /// engine が要求を断った。
    Engine(String),
}

impl std::fmt::Display for HostError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Spawn(m) => write!(f, "engine を起動できません: {m}"),
            Self::Establish(m) => write!(f, "会話を確定できません: {m}"),
            Self::Dead(m) => write!(f, "engine は終了しています: {m}"),
            Self::Busy => write!(f, "turn の最中です"),
            Self::Engine(m) => write!(f, "{m}"),
        }
    }
}

impl std::error::Error for HostError {}

/// 接続の作り方。既定は process の起動（[`ProcessConnector`]）。テストは偽の agent をつなぐ。
pub trait Connector: Send + 'static {
    type Transport: ConnectTo<Client> + Send + 'static;
    /// 接続を 1 本作る。`restart` のたびに呼ばれる。
    fn connect(&mut self) -> Result<Self::Transport, String>;
    /// 今の接続を畳む（process を止める）。
    fn shutdown(&mut self) {}
    /// engine の stderr の末尾（終了の理由の手がかり）。
    fn stderr_tail(&self) -> String {
        String::new()
    }
    /// 今の接続の process の pid。process を持たない connector は None。
    fn pid(&self) -> Option<u32> {
        None
    }
    /// stderr を読み切るまで待つ future を返す。[`Self::stderr_tail`] の前に host が（上限つきで）待つ。
    /// engine が終了した直後は、最後に書いた分をまだ読んでいないことがある。
    fn stderr_drained(&mut self) -> std::pin::Pin<Box<dyn Future<Output = ()> + Send>> {
        Box::pin(std::future::ready(()))
    }
}

/// process を起動して stdio をつなぐ。
pub struct ProcessConnector {
    launch: LaunchContext,
    child: Option<Child>,
    /// 起動した時の pid（`Child::id` は終了を回収した後 None になるので、起動の時に控える）。
    pid: Option<u32>,
    stderr: Arc<Mutex<Vec<u8>>>,
    /// stderr を読む task。EOF まで読んだら終わる。
    stderr_reader: Option<tokio::task::JoinHandle<()>>,
    on_stderr: StderrCallback,
}

impl ProcessConnector {
    pub fn new(launch: LaunchContext) -> Self {
        Self {
            launch,
            child: None,
            pid: None,
            stderr: Arc::default(),
            stderr_reader: None,
            on_stderr: Arc::new(|_| {}),
        }
    }

    /// stderr を 1 行ごとに受け取る関数を渡す（[`HostOptions::on_stderr`] と同じ決まり）。
    #[must_use]
    pub fn on_stderr(mut self, on_stderr: StderrCallback) -> Self {
        self.on_stderr = on_stderr;
        self
    }
}

/// stderr の 1 行を呼び手に渡す。行末の改行を落とし、空行は渡さない。
fn emit_stderr_line(on_stderr: &StderrCallback, line: &[u8]) {
    let line = String::from_utf8_lossy(line);
    let line = line.trim_end_matches(['\r', '\n']);
    if !line.trim().is_empty() {
        on_stderr(line);
    }
}

impl Connector for ProcessConnector {
    type Transport = ByteStreams<Compat<ChildStdin>, Compat<ChildStdout>>;

    fn connect(&mut self) -> Result<Self::Transport, String> {
        let mut command = tokio::process::Command::new(&self.launch.program);
        command
            .args(&self.launch.args)
            .current_dir(&self.launch.cwd)
            .envs(self.launch.env.iter().map(|(k, v)| (k, v)))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        for name in &self.launch.env_remove {
            command.env_remove(name);
        }
        let mut child = command
            .spawn()
            .map_err(|e| format!("{}: {e}", self.launch.program.display()))?;
        let stdin = child.stdin.take().ok_or("stdin を取れません")?;
        let stdout = child.stdout.take().ok_or("stdout を取れません")?;
        if let Some(mut stderr) = child.stderr.take() {
            // 接続のたびに新しい buffer にし、前の読み手を止める。前の process（やその孫）が
            // 遅れて書いた分が、新しい process の末尾や `on_stderr` に混ざらないように。
            if let Some(previous) = self.stderr_reader.take() {
                previous.abort();
            }
            self.stderr = Arc::default();
            let tail = Arc::clone(&self.stderr);
            let on_stderr = Arc::clone(&self.on_stderr);
            self.stderr_reader = Some(tokio::spawn(async move {
                let mut buf = [0u8; 1024];
                // 改行が来るまでの読みかけの 1 行。
                let mut line = Vec::new();
                while let Ok(n) = stderr.read(&mut buf).await {
                    if n == 0 {
                        break;
                    }
                    {
                        let mut tail = tail.lock().expect("stderr lock");
                        tail.extend_from_slice(&buf[..n]);
                        let over = tail.len().saturating_sub(STDERR_TAIL_BYTES);
                        tail.drain(..over);
                    }
                    line.extend_from_slice(&buf[..n]);
                    while let Some(end) = line.iter().position(|b| *b == b'\n') {
                        let rest = line.split_off(end + 1);
                        emit_stderr_line(&on_stderr, &line);
                        line = rest;
                    }
                    // 改行の無い出力が続いても溜め込まない。
                    if line.len() > STDERR_LINE_BYTES {
                        emit_stderr_line(&on_stderr, &line);
                        line.clear();
                    }
                }
                // 改行で終わらなかった最後の行。
                emit_stderr_line(&on_stderr, &line);
            }));
        }
        self.pid = child.id();
        self.child = Some(child);
        Ok(ByteStreams::new(stdin.compat_write(), stdout.compat()))
    }

    fn shutdown(&mut self) {
        self.pid = None;
        if let Some(mut child) = self.child.take() {
            let _ = child.start_kill();
            // 終了を回収する。runtime の外（drop）なら kill_on_drop に任せる。
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                handle.spawn(async move {
                    let _ = child.wait().await;
                });
            }
        }
    }

    fn stderr_tail(&self) -> String {
        String::from_utf8_lossy(&self.stderr.lock().expect("stderr lock"))
            .trim()
            .to_string()
    }

    fn pid(&self) -> Option<u32> {
        self.pid
    }

    fn stderr_drained(&mut self) -> std::pin::Pin<Box<dyn Future<Output = ()> + Send>> {
        let reader = self.stderr_reader.take();
        Box::pin(async move {
            if let Some(reader) = reader {
                let _ = reader.await;
            }
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Phase {
    /// 起動から会話の確定まで。
    Starting,
    Ready,
    Failed(HostError),
}

/// 外から読める状態。
struct Shared {
    session_id: Option<String>,
    model: Option<String>,
    mode: Option<String>,
    commands: Vec<String>,
    command_docs: HashMap<String, String>,
    config: Option<Vec<AcpConfigOption>>,
    config_error: Option<String>,
    /// 今の設定の意図 `(config id, 値)`。初めは `HostOptions::config_intent`、会話中の切替が
    /// 成功したら上書きする。立て直しの後の当て直しはここから読む。
    intent: Vec<(String, String)>,
    /// `(使用中の token, window)`。
    usage: Option<(u64, u64)>,
    /// 今の（終わっていれば最後の）turn の内訳。次の turn の始まりで消す。
    turn_usage: Option<TurnUsage>,
    /// engine が付けた最新の題と、[`HostOptions::on_session_title`] に渡した題。
    title: Option<String>,
    title_notified: Option<String>,
    history: History,
    in_turn: bool,
    session_init: Option<ConversationEvent>,
    /// 今の接続の process の pid。
    pid: Option<u32>,
    /// engine が `initialize` で名乗った添付の種類。最初の会話の確定まで None。
    prompt_capabilities: Option<PromptCapabilities>,
    /// 受け取ってまだ engine に送っていない発話の本文（受け取った順）。`submit()` の時点で入れ、
    /// 送った時に控え（history）へ移す。中断で捨てた分はここから消す。
    ///
    /// 命令の loop の外に持つ理由は 2 つ。会話の確定や設定の当て直しを待っている間は loop が
    /// まだ命令を読んでいないが、その間に取った控えにも発話を入れたい。接続がどの経路で
    /// 終わっても、送られなかった数を知らせたい。
    pending: VecDeque<String>,
}

struct Ctx {
    cwd: PathBuf,
    options: HostOptions,
    events: broadcast::Sender<ConversationEvent>,
    phase: watch::Sender<Phase>,
    /// 止める合図。命令の queue とは別に持つ: 会話の確定や設定の当て直しを待っている最中でも
    /// すぐ届き、先に積まれた発話より先に効く。
    stop: watch::Sender<bool>,
    shared: Mutex<Shared>,
}

impl Ctx {
    /// 止める合図が出るまで待つ。
    async fn stopped(&self) {
        let mut stop = self.stop.subscribe();
        // Sender は Ctx が持っているので、待っている間に閉じることは無い。
        let _ = stop.wait_for(|stopped| *stopped).await;
    }

    fn emit(&self, event: ConversationEvent) {
        // 受け手がいない時の Err は捨てる（購読は任意）。
        let _ = self.events.send(event);
    }

    fn shared(&self) -> std::sync::MutexGuard<'_, Shared> {
        // 他の thread が panic して poison されても、状態は読める形で残っている。
        self.shared
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// 今の状態から `SessionInit` を組んで覚える。sessionId が無ければ None。
    fn build_session_init(&self) -> Option<ConversationEvent> {
        let mut shared = self.shared();
        let event = ConversationEvent::SessionInit {
            session_id: shared.session_id.clone()?,
            model: shared.model.clone(),
            permission_mode: shared.mode.clone(),
            cwd: Some(self.cwd.display().to_string()),
            tools: Vec::new(),
            mcp_servers: Vec::new(),
            slash_commands: shared.commands.clone(),
            command_docs: shared.command_docs.clone(),
        };
        shared.session_init = Some(event.clone());
        Some(event)
    }

    fn snapshot(&self) -> HistorySnapshot {
        self.shared().snapshot()
    }

    /// 使用量を覚え、`live` で値が変わっていれば出す。内訳の無い通知は、今の内訳を消さない。
    fn record_usage(&self, usage: (u64, u64), turn_usage: Option<TurnUsage>, live: bool) {
        let mut shared = self.shared();
        let before = shared.context_usage();
        shared.usage = Some(usage);
        if turn_usage.is_some() {
            shared.turn_usage = turn_usage;
        }
        let after = shared.context_usage();
        if live && before != after {
            self.emit_usage(&shared);
        }
    }

    /// 今の使用量を出す（[`HostOptions::live_usage`] の時だけ）。
    fn emit_usage(&self, shared: &Shared) {
        if self.options.live_usage
            && let Some(event) = shared.context_usage()
        {
            self.emit(event);
        }
    }

    /// 題が前に渡したものから変わっていれば、呼び手に渡す。
    fn notify_title(&self) {
        let title = {
            let mut shared = self.shared();
            if shared.title == shared.title_notified {
                return;
            }
            shared.title_notified = shared.title.clone();
            shared.title.clone()
        };
        if let Some(title) = title {
            (self.options.on_session_title)(&title);
        }
    }
}

impl Shared {
    fn context_usage(&self) -> Option<ConversationEvent> {
        let (context_tokens, context_window) = self.usage?;
        Some(ConversationEvent::ContextUsage {
            context_tokens,
            context_window,
            turn_usage: self.turn_usage.clone(),
        })
    }

    /// 呼び手に渡す履歴。控えの後ろに、受け取ってまだ送っていない発話を待ちの順で並べる。
    ///
    /// 呼び手はこれで画面を作り直すので、ここに無い発話は画面から消える。まだ送っていない
    /// 発話も、利用者から見れば「送った」発話。待ちがあれば、これから turn が走るので
    /// `in_flight` は true。
    fn snapshot(&self) -> HistorySnapshot {
        let mut snapshot = self
            .history
            .snapshot(self.in_turn || !self.pending.is_empty());
        snapshot.events.extend(
            self.pending
                .iter()
                .map(|text| ConversationEvent::UserMessage { text: text.clone() }),
        );
        snapshot
    }
}

type Reply<T> = oneshot::Sender<Result<T, HostError>>;

enum Command {
    Submit {
        text: String,
        /// 本文の後ろに並べる添付。
        attachments: Vec<ContentBlock>,
    },
    Interrupt,
    RespondElicitation {
        request_id: String,
        answers: Option<serde_json::Value>,
        cancel: bool,
        reply: Reply<()>,
    },
    SetConfig {
        id: String,
        value: String,
        reply: Reply<Vec<AcpConfigOption>>,
    },
    Fork {
        message_id: Option<String>,
        reply: Reply<String>,
    },
    Restart {
        reply: Reply<HistorySnapshot>,
    },
}

/// 接続 1 本の終わり方。
enum Exit {
    Stop,
    Restart(Reply<HistorySnapshot>),
    /// 会話が確定しなかった。
    Establish(String),
    /// 確定の後に engine が終了した / 接続が切れた。
    Dead(String),
    /// 中断に engine が待ち切りまで答えなかった。turn を閉じてから、`Dead` と同じく終了を知らせる。
    Abandoned(String),
}

/// ACP engine の host。
pub struct AcpClientHost {
    ctx: Arc<Ctx>,
    commands: mpsc::UnboundedSender<Command>,
}

impl AcpClientHost {
    /// 保留中の elicitation（form）に答える。`answers` は PromptCard の回答 map（質問文 → 回答）。
    /// `cancel = true` なら回答せず `cancel` で閉じる。未知・使用済みの `request_id` は Err。
    pub async fn respond_permission(
        &self,
        request_id: &str,
        answers: Option<serde_json::Value>,
        cancel: bool,
    ) -> Result<(), HostError> {
        let (reply, receive) = oneshot::channel();
        self.commands
            .send(Command::RespondElicitation {
                request_id: request_id.into(),
                answers,
                cancel,
                reply,
            })
            .map_err(|_| HostError::Dead("connection closed".into()))?;
        receive
            .await
            .map_err(|_| HostError::Dead("connection closed".into()))?
    }

    /// process を起動し、initialize → `session/load`（resume あり）か `session/new` を始める。
    pub fn spawn(launch: LaunchContext, options: HostOptions) -> Result<Self, HostError> {
        let cwd = launch.cwd.clone();
        let connector = ProcessConnector::new(launch).on_stderr(Arc::clone(&options.on_stderr));
        Self::spawn_with(connector, cwd, options)
    }

    /// 接続の作り方を差し替えて起動する。
    pub fn spawn_with<C: Connector>(
        mut connector: C,
        cwd: PathBuf,
        options: HostOptions,
    ) -> Result<Self, HostError> {
        let transport = connector.connect().map_err(HostError::Spawn)?;
        let (events, _) = broadcast::channel(EVENT_CAPACITY);
        let (phase, _) = watch::channel(Phase::Starting);
        let (stop, _) = watch::channel(false);
        let (commands, command_rx) = mpsc::unbounded_channel();
        let ctx = Arc::new(Ctx {
            cwd,
            events,
            phase,
            stop,
            shared: Mutex::new(Shared {
                session_id: None,
                model: None,
                mode: None,
                commands: Vec::new(),
                command_docs: HashMap::new(),
                config: None,
                config_error: None,
                intent: options.config_intent.clone(),
                usage: None,
                turn_usage: None,
                title: None,
                title_notified: None,
                history: History::new(options.history_limits),
                in_turn: false,
                session_init: None,
                pid: connector.pid(),
                prompt_capabilities: None,
                pending: VecDeque::new(),
            }),
            options,
        });
        tokio::spawn(supervise(
            connector,
            transport,
            Arc::clone(&ctx),
            command_rx,
        ));
        Ok(Self { ctx, commands })
    }

    pub fn subscribe(&self) -> broadcast::Receiver<ConversationEvent> {
        self.ctx.events.subscribe()
    }

    /// 発話を送る。turn の最中なら、終わってから順に送る。
    ///
    /// 受け取った発話は、まだ engine に送っていなくても、`history()` / `attach()` の末尾に入る。
    /// 画像は能力を見ずに送る。画像のほかも添えるなら [`Self::submit_with_attachments`]。
    pub fn submit(&self, text: &str, images: &[PromptImage]) -> Result<(), HostError> {
        let blocks = images.iter().map(|image| {
            ContentBlock::Image(ImageContent::new(
                image.data.clone(),
                image.media_type.clone(),
            ))
        });
        self.enqueue(text, blocks.collect())
    }

    /// 発話を添付つきで送る。順送りと控えの扱いは [`Self::submit`] と同じ（控えに入るのは text だけ）。
    ///
    /// 1 つでも engine が名乗っていない種類があれば、発話ごと断る。能力がまだ分からない時も断るので、
    /// 起動の直後は先に [`Self::prompt_capabilities`] を待つ。大きさは見ない（engine ごとの上限は呼び手が見る）。
    pub fn submit_with_attachments(
        &self,
        text: &str,
        attachments: Vec<PromptAttachment>,
    ) -> Result<(), HostError> {
        if attachments.is_empty() {
            return self.enqueue(text, Vec::new());
        }
        let Some(capabilities) = self.ctx.shared().prompt_capabilities else {
            return Err(if self.is_finished() {
                self.dead()
            } else {
                HostError::Engine("engine の起動が終わるまで添付は送れません".to_string())
            });
        };
        let blocks = attachments
            .into_iter()
            .map(|attachment| attachment.into_block(capabilities))
            .collect::<Result<_, _>>()
            .map_err(HostError::Engine)?;
        self.enqueue(text, blocks)
    }

    fn enqueue(&self, text: &str, attachments: Vec<ContentBlock>) -> Result<(), HostError> {
        // 待ちへの追加と命令の送信を同じ lock の中で行う（待ちの順と命令の順をずらさない）。
        let mut shared = self.ctx.shared();
        shared.pending.push_back(text.to_string());
        let sent = self.send(Command::Submit {
            text: text.to_string(),
            attachments,
        });
        if sent.is_err() {
            shared.pending.pop_back();
        }
        sent
    }

    /// 今の turn を中断し（`session/cancel`）、待たせていた発話を捨てる。
    /// turn の最中でなくても、待ちは捨てる。
    ///
    /// engine が [`HostOptions::cancel_grace`] の間に中断した turn を閉じなければ、host は process を
    /// 止めて終了し（呼び手が作り直す）、`TurnCompleted`（turn を閉じる）→（待ちの発話があれば
    /// `Error`）→ `EngineExited` を出す。`TurnCompleted` を受けた時点で host はもう終了していて、
    /// `submit` は Err を返す。期限の前に engine が終了した・接続が切れた時は、今までどおり
    /// `EngineExited` だけで、`TurnCompleted` は出ない（turn の終わりとして扱うのは呼び手）。
    pub fn interrupt(&self) -> Result<(), HostError> {
        self.send(Command::Interrupt)
    }

    /// 設定の 1 軸を切り替える。成功したら engine が返した設定面の全体。
    pub async fn set_config(
        &self,
        id: &str,
        value: &str,
    ) -> Result<Vec<AcpConfigOption>, HostError> {
        let (reply, rx) = oneshot::channel();
        self.send(Command::SetConfig {
            id: id.to_string(),
            value: value.to_string(),
            reply,
        })?;
        match tokio::time::timeout(self.ctx.options.config_timeout, rx).await {
            Ok(result) => result.map_err(|_| self.dead())?,
            Err(_) => Err(HostError::Engine(
                "設定の切替の応答がありません".to_string(),
            )),
        }
    }

    pub fn config_view(&self) -> Option<AcpConfigView> {
        let shared = self.ctx.shared();
        Some(AcpConfigView {
            options: shared.config.clone()?,
            error: shared.config_error.clone(),
        })
    }

    /// engine が受け付ける添付の種類。会話の確定まで待つ。
    pub async fn prompt_capabilities(&self) -> Result<PromptCapabilities, HostError> {
        let mut phase = self.ctx.phase.subscribe();
        let settled = phase
            .wait_for(|p| !matches!(p, Phase::Starting))
            .await
            .map_err(|_| self.dead())?
            .clone();
        match settled {
            Phase::Failed(error) => Err(error),
            _ => Ok(self.ctx.shared().prompt_capabilities.unwrap_or_default()),
        }
    }

    /// engine の process の pid。`restart()` で process が替わったら新しい pid。
    /// engine が終了した後と、process を持たない connector では None。
    pub fn pid(&self) -> Option<u32> {
        self.ctx.shared().pid
    }

    /// 最後に出した `SessionInit`（開き直しで配り直す用）。
    pub fn session_init(&self) -> Option<ConversationEvent> {
        self.ctx.shared().session_init.clone()
    }

    /// 最新の context の使用量（`ContextUsage`、開き直しで配り直す用）。まだ届いていなければ None。
    /// [`HostOptions::live_usage`] に関わらず読める。
    pub fn context_usage(&self) -> Option<ConversationEvent> {
        self.ctx.shared().context_usage()
    }

    /// 履歴の控え。会話の確定まで待つ。呼び手が `ReplayStart` 〜 `ReplayEnd` で包む。
    ///
    /// 続きの event も受けるなら [`Self::attach`] を使う（控えと購読の間で抜けや重なりが出ない）。
    pub async fn history(&self) -> Result<HistorySnapshot, HostError> {
        self.attach().await.map(|(history, _)| history)
    }

    /// 履歴の控えと、その続きの event の受け口を一緒に取る。
    ///
    /// 控えに入った event は受け口には出ず、控えに無い event は必ず受け口に出る。turn の最中に
    /// chat を開き直す時に使う。
    pub async fn attach(
        &self,
    ) -> Result<(HistorySnapshot, broadcast::Receiver<ConversationEvent>), HostError> {
        let mut phase = self.ctx.phase.subscribe();
        loop {
            let settled = phase
                .wait_for(|p| !matches!(p, Phase::Starting))
                .await
                .map_err(|_| self.dead())?
                .clone();
            if let Phase::Failed(error) = settled {
                return Err(error);
            }
            // 控えへの追加と event の送信は同じ lock の中で行われるので、ここで揃う。
            let shared = self.ctx.shared();
            let attached = (shared.snapshot(), self.ctx.events.subscribe());
            drop(shared);
            // 取っている間に立て直しが始まっていたら、新しい控えを待ち直す
            // （立て直しは、控えを空にする前に Starting にする）。
            if matches!(*self.ctx.phase.borrow(), Phase::Ready) {
                return Ok(attached);
            }
        }
    }

    /// process を立て直して load し直し、控えを置き換える。
    ///
    /// 他の書き手（console 等）が会話を進めた後、次の発話の前に呼ぶ。生きている engine は
    /// 他の書き手の分を知らず、そのまま発話を送ると保存からも消える（agy 1.5.11 の実測）。
    /// turn の最中は [`HostError::Busy`]。
    pub async fn restart(&self) -> Result<HistorySnapshot, HostError> {
        let (reply, rx) = oneshot::channel();
        self.send(Command::Restart { reply })?;
        rx.await.map_err(|_| self.dead())?
    }

    /// 会話を同じ作業 directory の新しい会話に分岐し、その id を返す。今の会話はそのまま続けられる。
    ///
    /// `message_id` は `MessageAnchor` の id で、その応答を含む turn の直後で分岐する。None なら最新の位置。
    /// 新しい会話はこの process から手放す（`session/close`）ので、呼び手は別の host の
    /// [`HostOptions::resume`] で開く。手放すのに失敗しても id を返す: この host は新しい会話の id を
    /// 持たず、発話を送ることが無いので、書き手は開いた側の 1 つだけになる。別の作業 directory へは [`crate::fork_session_at`] を使う。
    /// turn の最中と、待ちの発話がある間は [`HostError::Busy`]。
    pub async fn fork_session(&self, message_id: Option<&str>) -> Result<String, HostError> {
        let (reply, rx) = oneshot::channel();
        self.send(Command::Fork {
            message_id: message_id.map(str::to_string),
            reply,
        })?;
        match tokio::time::timeout(self.ctx.options.establish_timeout, rx).await {
            Ok(result) => result.map_err(|_| self.dead())?,
            Err(_) => Err(HostError::Engine("分岐の応答がありません".to_string())),
        }
    }

    /// turn の最中か、まだ送っていない発話があるか。待たずに読める。
    pub fn is_busy(&self) -> bool {
        let shared = self.ctx.shared();
        shared.in_turn || !shared.pending.is_empty()
    }

    /// host が終了したか（engine の終了、確定の失敗、`stop()`）。待たずに読める。
    /// true なら、この host はもう使えない。呼び手が作り直す。立て直しの途中は false。
    pub fn is_finished(&self) -> bool {
        matches!(*self.ctx.phase.borrow(), Phase::Failed(_))
    }

    /// engine を止める。会話の確定や設定の当て直しを待っている最中でも、すぐに process を止める。
    /// 先に `submit` していてまだ送っていない発話は、送らずに捨てる。
    pub fn stop(&self) {
        self.ctx.stop.send_replace(true);
    }

    fn send(&self, command: Command) -> Result<(), HostError> {
        self.commands.send(command).map_err(|_| self.dead())
    }

    fn dead(&self) -> HostError {
        match &*self.ctx.phase.borrow() {
            Phase::Failed(error) => error.clone(),
            _ => HostError::Dead("host の task が終了しました".to_string()),
        }
    }
}

impl Drop for AcpClientHost {
    fn drop(&mut self) {
        self.stop();
    }
}

/// 接続を回し、`restart` なら process を立て直して続ける。
async fn supervise<C: Connector>(
    mut connector: C,
    first: C::Transport,
    ctx: Arc<Ctx>,
    mut commands: mpsc::UnboundedReceiver<Command>,
) {
    // この task が panic で落ちても、待っている呼び手が永久に待たないようにする。
    struct Guard(Arc<Ctx>);
    impl Drop for Guard {
        fn drop(&mut self) {
            if matches!(*self.0.phase.borrow(), Phase::Failed(_)) {
                return;
            }
            let error = HostError::Dead("host の task が異常終了しました".to_string());
            self.0.shared().in_turn = false;
            self.0.emit(ConversationEvent::EngineExited {
                message: error.to_string(),
            });
            self.0.phase.send_replace(Phase::Failed(error));
        }
    }
    let _guard = Guard(Arc::clone(&ctx));

    let mut resume = ctx.options.resume.clone();
    let mut transport = Some(first);
    let mut restarting: Option<Reply<HistorySnapshot>> = None;
    loop {
        let exit = match transport.take().map_or_else(|| connector.connect(), Ok) {
            Ok(transport) => {
                ctx.shared().pid = connector.pid();
                run_connection(
                    transport,
                    &ctx,
                    resume.clone(),
                    &mut commands,
                    &mut restarting,
                )
                .await
            }
            Err(message) => Exit::Establish(message),
        };
        connector.shutdown();
        ctx.shared().pid = None;
        let abandoned = matches!(exit, Exit::Abandoned(_));
        let (early, reason, lost) = match exit {
            Exit::Restart(reply) if !*ctx.stop.borrow() => {
                // 先に Starting にする。控えを空にした後で Ready のまま読まれないように。
                ctx.phase.send_replace(Phase::Starting);
                let mut shared = ctx.shared();
                resume = shared.session_id.clone();
                shared.history = History::new(ctx.options.history_limits);
                shared.turn_usage = None;
                shared.in_turn = false;
                drop(shared);
                restarting = Some(reply);
                continue;
            }
            Exit::Restart(reply) => {
                restarting = Some(reply);
                (HostError::Dead(STOPPED.to_string()), None, 0)
            }
            Exit::Stop => (HostError::Dead(STOPPED.to_string()), None, 0),
            Exit::Establish(message) => (
                HostError::Establish(message.clone()),
                Some(format!("会話を確定できませんでした（{message}）")),
                ctx.shared().pending.len(),
            ),
            // 送られなかった発話の数は、待ち（Shared.pending）から読む。接続そのものが失敗で
            // 終わった時（書き込みの失敗など）は命令の loop が途中で捨てられるので、
            // loop の返り値では運べない。
            Exit::Dead(message) => (
                HostError::Dead(message),
                Some("engine が終了しました".to_string()),
                ctx.shared().pending.len(),
            ),
            Exit::Abandoned(message) => (
                HostError::Dead(message),
                Some("engine が中断に答えないため止めました".to_string()),
                ctx.shared().pending.len(),
            ),
        };
        // ここから先、この host はもう発話を受けない。すぐに `submit` が Err を返し、
        // `is_finished()` が true になるようにする（stderr の読み切りを待つ前に）。
        ctx.shared().in_turn = false;
        ctx.phase.send_replace(Phase::Failed(early.clone()));
        commands.close();
        while let Ok(command) = commands.try_recv() {
            match command {
                // 送られなかった発話は、待ち（Shared.pending）の数で数える。
                Command::Submit { .. } => {}
                Command::Restart { reply } => drop(reply.send(Err(early.clone()))),
                Command::Fork { reply, .. } => drop(reply.send(Err(early.clone()))),
                Command::SetConfig { reply, .. } => drop(reply.send(Err(early.clone()))),
                Command::RespondElicitation { reply, .. } => drop(reply.send(Err(early.clone()))),
                Command::Interrupt => {}
            }
        }
        if let Some(reply) = restarting.take() {
            let _ = reply.send(Err(early.clone()));
        }
        let Some(reason) = reason else {
            return; // stop() で止めた。終了の event は出さない
        };
        // 終了の文に stderr の末尾を付ける。最後に書かれた分を読み切ってから取る。
        let _ = tokio::time::timeout(STDERR_DRAIN_TIMEOUT, connector.stderr_drained()).await;
        let stderr = connector.stderr_tail();
        let error = match early {
            HostError::Establish(message) => HostError::Establish(with_stderr(message, &stderr)),
            HostError::Dead(message) => HostError::Dead(with_stderr(message, &stderr)),
            other => other,
        };
        // 中断に答えなかった engine の turn は、host が `TurnCompleted` で閉じる。ここで出すのは、
        // host が終了した後（`submit` が Err を返す状態）にするため: 受け手が turn の終わりを見て
        // 次の発話を送っても、固まった engine に積まれて黙って失われることが無く、Err を見て
        // host を作り直せる。⚠️ この順は同じ task の中の並びで守っている（`Phase::Failed` と
        // `commands.close()` が先）。テストは current_thread の runtime で、await を挟まない並びの
        // 崩れは観測できないので、ここを動かす時は並びを保つ。
        if abandoned {
            let shared = ctx.shared();
            let (session_id, usage) = (shared.session_id.clone(), shared.usage);
            drop(shared);
            if let Some(session_id) = session_id {
                ctx.emit(ConversationEvent::TurnCompleted {
                    session_id,
                    cost_usd: None,
                    context_tokens: usage.map(|(used, _)| used),
                    context_window: usage.map(|(_, size)| size),
                });
            }
        }
        // 送られなかった発話は、黙って捨てずに会話に出す。確定の失敗は、待ちが無くても
        // 理由を出す（`EngineExited` の文を画面に出さない UI でも、理由が見えるように）。
        if lost > 0 {
            ctx.emit(ConversationEvent::Error {
                message: format!("{reason}。待っていた発話 {lost} 件は送られていません"),
            });
        } else if matches!(error, HostError::Establish(_)) {
            ctx.emit(ConversationEvent::Error { message: reason });
        }
        ctx.emit(ConversationEvent::EngineExited {
            message: error.to_string(),
        });
        ctx.phase.send_replace(Phase::Failed(error));
        return;
    }
}

pub(crate) fn with_stderr(message: String, stderr: &str) -> String {
    if stderr.is_empty() {
        message
    } else {
        format!("{message}\n{stderr}")
    }
}

/// 接続 1 本: initialize → load / new → 設定の当て直し → 命令のループ。
async fn run_connection(
    transport: impl ConnectTo<Client> + 'static,
    ctx: &Arc<Ctx>,
    resume: Option<String>,
    commands: &mut mpsc::UnboundedReceiver<Command>,
    restarting: &mut Option<Reply<HistorySnapshot>>,
) -> Exit {
    let policy = Arc::clone(&ctx.options.permission);
    // 会話が確定したか。接続そのものの失敗（書き込みの失敗など）を、確定の前後で分けて返す。
    let established = std::sync::atomic::AtomicBool::new(false);
    let result = Client
        .v1()
        .on_receive_dispatch(
            async |message: agent_client_protocol::v1::Dispatch, _cx| {
                match message {
                    Dispatch::Response(mut result, router)
                        if matches!(
                            router.method(),
                            "initialize"
                                | "session/new"
                                | "session/load"
                                | "session/set_config_option"
                        ) =>
                    {
                        // v2 形の configId / groupId を v1 の型が読める形へ（直さないと
                        // VecSkipError で軸が黙って消える）。
                        if let Ok(value) = &mut result {
                            crate::config::normalize_v1_config_options(value);
                        }
                        // v1 の schema は応答直下の availableCommands（v2 の field）を持たない。
                        // SDK が typed に decode する前に `_meta` へ退避して残す。
                        if let Ok(value) = &mut result
                            && let Some(commands) = value
                                .get("availableCommands")
                                .filter(|v| v.is_array())
                                .cloned()
                        {
                            if !value["_meta"].is_object() {
                                value["_meta"] = serde_json::json!({});
                            }
                            value["_meta"]["availableCommands"] = commands;
                        }
                        router.route_with_result(result)?;
                        Ok(agent_client_protocol::Handled::Yes)
                    }
                    message => Ok(agent_client_protocol::Handled::No {
                        message,
                        retry: false,
                    }),
                }
            },
            agent_client_protocol::on_receive_dispatch!(),
        )
        .on_receive_request(
            async move |request: RequestPermissionRequest, responder, _cx| {
                let outcome = match policy(&request) {
                    PermissionDecision::Select(id) => {
                        RequestPermissionOutcome::Selected(SelectedPermissionOutcome::new(id))
                    }
                    PermissionDecision::Cancelled => RequestPermissionOutcome::Cancelled,
                };
                responder.respond(RequestPermissionResponse::new(outcome))
            },
            agent_client_protocol::on_receive_request!(),
        )
        .connect_with(transport, async |cx: ConnectionTo<Agent>| {
            // 確定を待っている最中でも、止める合図が来たらすぐ抜ける（process は呼び元が止める）。
            let establish = tokio::select! {
                biased;
                () = ctx.stopped() => return Ok(Exit::Stop),
                result = tokio::time::timeout(
                    ctx.options.establish_timeout,
                    establish(&cx, ctx, resume),
                ) => result,
            };
            let mut conn = match establish {
                Ok(Ok(conn)) => conn,
                Ok(Err(message)) => return Ok(Exit::Establish(message)),
                Err(_) => {
                    return Ok(Exit::Establish(format!(
                        "{} 秒以内に確定しませんでした",
                        ctx.options.establish_timeout.as_secs()
                    )));
                }
            };
            // 会話はここで確定。設定の当て直しは確定の上限に数えない（遅くても失敗しても
            // host は止めず、設定面に失敗の文を残して発話を流す）。発話は当て直しの後に送る。
            established.store(true, std::sync::atomic::Ordering::Relaxed);
            ctx.phase.send_replace(Phase::Ready);
            tokio::select! {
                biased;
                () = ctx.stopped() => {
                    conn.cancel_elicitations(Some(ctx));
                    return Ok(Exit::Stop);
                }
                () = reapply_config(&cx, ctx, &conn.session_id) => {}
            }
            if let Some(init) = ctx.build_session_init() {
                ctx.emit(init);
            }
            // load の間に溜めた使用量は、ここで最新の 1 件だけ出す。
            ctx.emit_usage(&ctx.shared());
            if let Some(reply) = restarting.take() {
                let _ = reply.send(Ok(ctx.snapshot()));
            }
            let exit = conn.run(&cx, ctx, commands).await;
            // どう終わっても（止める・立て直す・engine の終了）、答えていない質問を id ごとに
            // 知らせてから畳む。stop() / restart() は EngineExited を出さないので、これが UI に
            // とって唯一の合図になる。
            conn.cancel_elicitations(Some(ctx));
            // 追っていた子も閉じる（立て直しの後の接続は、この子を知らない）。
            conn.finish_subagents(ctx);
            Ok(exit)
        })
        .await;
    result.unwrap_or_else(|e| {
        if established.load(std::sync::atomic::Ordering::Relaxed) {
            Exit::Dead(e.to_string())
        } else {
            // 例: engine が initialize を読む前に終了し、書き込みが Broken pipe になった。
            Exit::Establish(e.to_string())
        }
    })
}

/// 確定した接続の状態（命令のループが持つ）。
struct Connection {
    session: ActiveSession<'static, Agent>,
    session_id: String,
    translator: AcpTranslator,
    fork: ForkSupport,
    queue: VecDeque<(String, Vec<ContentBlock>)>,
    /// engine へ送って、まだ応答（`PromptResponse`）が返っていない `session/prompt` の数。
    /// 1 以上の間が turn の最中。steer（[`HostOptions::steer`]）では 2 以上になりうる: 後の
    /// prompt が前の prompt を引き継ぐと、engine は前の応答を先に返し、turn は後の応答で終わる。
    open_prompts: usize,
    /// turn の最中に slash command が変わった。turn の終わりに `SessionInit` を出し直す。
    init_deferred: bool,
    /// 中断した turn を engine が閉じるのを待つ期限（[`HostOptions::cancel_grace`]）。
    /// 最初の中断で立て、turn の終わりで下ろす。
    cancel_deadline: Option<tokio::time::Instant>,
    initializing: bool,
    /// 追っている agy の子（`invoke_subagent`）の transcript と、解決待ちの起動。親の turn を跨いで追う
    /// （agy は子の完了を待たずに親の turn を閉じる）。閉じるのは子の完了・中断・接続の終了。
    subagents: SubagentFollower,
    pending_elicitations: HashMap<
        String,
        (
            agent_client_protocol::v1::Responder,
            Vec<crate::elicitation::ElicitationFieldKind>,
        ),
    >,
}

/// 設定の切替の応答（接続の task から命令のループへ戻す）。
struct ConfigSet {
    id: String,
    value: String,
    reply: Reply<Vec<AcpConfigOption>>,
    result: Result<Vec<AcpConfigOption>, String>,
}

async fn establish(
    cx: &ConnectionTo<Agent>,
    ctx: &Arc<Ctx>,
    resume: Option<String>,
) -> Result<Connection, String> {
    let capabilities = serde_json::from_value(serde_json::json!({
        "elicitation": { "form": {} }, "session": { "notices": {}, "compaction": {} }, "plan": {}
    }))
    .map_err(|e| format!("client capabilities: {e}"))?;
    let init = cx
        .send_request(
            InitializeRequest::new(ProtocolVersion::V1)
                .client_info(crate::fork::client_info())
                .client_capabilities(capabilities),
        )
        .block_task()
        .await
        .map_err(|e| format!("initialize: {e}"))?;
    tracing::debug!(agent = ?init.agent_info, "ACP initialize");

    let init_commands = extract_init_commands(&serde_json::to_value(&init).unwrap_or_default());
    let additional_directories = if init
        .agent_capabilities
        .session_capabilities
        .additional_directories
        .is_some()
    {
        ctx.options.additional_directories.clone()
    } else {
        if !ctx.options.additional_directories.is_empty() {
            tracing::warn!("engine が additionalDirectories に対応していないため、送らない");
        }
        Vec::new()
    };
    let mut loaded = None;
    if let Some(session_id) = resume {
        match cx
            .load_session_from(
                LoadSessionRequest::new(session_id.clone(), &ctx.cwd)
                    .additional_directories(additional_directories.clone())
                    .mcp_servers(ctx.options.mcp_servers.clone())
                    .meta(ctx.options.session_meta()),
            )
            .block_task()
            .start_session()
            .await
        {
            Ok(SessionSetup {
                session, response, ..
            }) => {
                let meta = serde_json::to_value(&response).unwrap_or_default();
                loaded = Some((session, session_id, meta, true));
            }
            Err(e) => match ctx.options.on_load_failed {
                LoadFallback::Fail => return Err(format!("session/load: {e}")),
                LoadFallback::NewSession => {
                    tracing::warn!("session/load 失敗 → 方針により新規の会話にする: {e}");
                    ctx.emit(ConversationEvent::Notice {
                        message: format!(
                            "前の会話を再開できなかったため、新しい会話を始めました: {e}"
                        ),
                    });
                }
            },
        }
    }
    let (session, session_id, meta, replay) = match loaded {
        Some(loaded) => loaded,
        None => {
            let SessionSetup {
                session, response, ..
            } = cx
                .build_session_from(
                    NewSessionRequest::new(&ctx.cwd)
                        .additional_directories(additional_directories)
                        .mcp_servers(ctx.options.mcp_servers.clone())
                        .meta(ctx.options.session_meta()),
                )
                .block_task()
                .start_session()
                .await
                .map_err(|e| format!("session/new: {e}"))?;
            let session_id = session.session_id().to_string();
            let meta = serde_json::to_value(&response).unwrap_or_default();
            (session, session_id, meta, false)
        }
    };

    let mut conn = Connection {
        session,
        session_id: session_id.clone(),
        translator: AcpTranslator::new().with_message_anchors(ctx.options.message_anchors),
        fork: ForkSupport::of(&init.agent_capabilities),
        queue: VecDeque::new(),
        open_prompts: 0,
        init_deferred: false,
        cancel_deadline: None,
        initializing: true,
        subagents: {
            let mut follower = SubagentFollower::new((ctx.options.parent_transcript)(&session_id));
            follower.resolve_timeout = ctx.options.subagent_resolve_timeout;
            follower
        },
        pending_elicitations: HashMap::new(),
    };
    {
        let (model, mode) = extract_session_meta(&meta);
        let mut shared = ctx.shared();
        shared.session_id = Some(session_id.clone());
        shared.prompt_capabilities = Some((&init.agent_capabilities.prompt_capabilities).into());
        shared.model = model;
        shared.mode = mode;
        shared.config = meta.get("configOptions").and_then(parse_config_options);
        shared.config_error = None;
        let (commands, docs) = extract_init_commands(&meta)
            .or(init_commands)
            .unwrap_or_default();
        shared.commands = commands;
        shared.command_docs = docs;
    }
    {
        // load が流した過去の会話。応答の前に届いた分は、もう stream に溜まっている。
        while let Some(message) = conn.session.read_update().now_or_never() {
            let message = message.map_err(|e| format!("session/load の流れ: {e}"))?;
            conn.on_message(ctx, message, replay);
        }
    }
    if !replay && ctx.shared().commands.is_empty() {
        let deadline = tokio::time::Instant::now() + Duration::from_millis(50);
        while ctx.shared().commands.is_empty() {
            match tokio::time::timeout_at(deadline, conn.session.read_update()).await {
                Ok(Ok(message)) => conn.on_message(ctx, message, false),
                Ok(Err(e)) => return Err(format!("initial session updates: {e}")),
                Err(_) => break,
            }
        }
    }
    conn.initializing = false;
    if let Err(e) = (ctx.options.on_session)(&session_id) {
        ctx.emit(ConversationEvent::Error {
            message: format!("会話 ID を保存できません: {e}"),
        });
    }
    if let Some(meta) = meta.get("_meta").filter(|m| m.is_object()) {
        (ctx.options.on_session_meta)(meta);
    }
    ctx.notify_title();
    Ok(conn)
}

/// 呼び手の意図を 1 軸ずつ当て直す。直前の応答で更新した設定面で要否を決める。
async fn reapply_config(cx: &ConnectionTo<Agent>, ctx: &Arc<Ctx>, session_id: &str) {
    let intent = ctx.shared().intent.clone();
    ctx.shared().config_error = None;
    // 全体で `config_timeout` まで。応答が無ければ残りの軸は送らずに打ち切る。
    let deadline = tokio::time::Instant::now() + ctx.options.config_timeout;
    for (id, value) in &intent {
        let needed = ctx
            .shared()
            .config
            .as_deref()
            .is_some_and(|options| needs_apply(options, id, value));
        if !needed {
            continue;
        }
        let request = SetSessionConfigOptionRequest::new(
            session_id.to_string(),
            SessionConfigId::new(id.as_str()),
            value.as_str(),
        );
        let result = tokio::time::timeout_at(deadline, cx.send_request(request).block_task()).await;
        let mut shared = ctx.shared();
        match result {
            Ok(Ok(response)) => {
                let value = serde_json::to_value(&response.config_options).unwrap_or_default();
                shared.config = parse_config_options(&value);
                if let Some(model) = current_model(shared.config.as_deref()) {
                    shared.model = Some(model);
                }
            }
            Ok(Err(e)) => shared.config_error = Some(format!("{id}={value}: {e}")),
            Err(_) => {
                shared.config_error = Some(format!("{id}={value}: 応答がありません"));
                break;
            }
        }
    }
}

fn current_model(options: Option<&[AcpConfigOption]>) -> Option<String> {
    options?
        .iter()
        .find(|o| o.id == "model")
        .map(|o| o.current_value.clone())
        .filter(|v| !v.is_empty())
}

impl Connection {
    async fn run(
        &mut self,
        cx: &ConnectionTo<Agent>,
        ctx: &Arc<Ctx>,
        commands: &mut mpsc::UnboundedReceiver<Command>,
    ) -> Exit {
        let (config_tx, mut config_rx) = mpsc::unbounded_channel::<ConfigSet>();
        // 応答を待っている設定の切替の数。待ちがある間は立て直さない（結果が分からなくなる）。
        let mut config_pending = 0usize;
        // 子の transcript を読む間隔。loop を回るたびに作り直す sleep だと、engine の流れが
        // 間隔より細かく届く間は一度も発火しないので、loop の外に持つ。
        let mut subagent_poll = tokio::time::interval(SUBAGENT_POLL);
        subagent_poll.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            let cancel_deadline = self.cancel_deadline;
            tokio::select! {
                // 止める合図が先。先に積まれた発話があっても、送らずに止める。
                // 次に engine からの流れを読み切る（EOF より前に届いた分を落とさない）。
                // 中断の期限はその後: 期限の間際に届いた turn の終わりを先に読む。
                biased;
                () = ctx.stopped() => return Exit::Stop,
                message = self.session.read_update() => match message {
                    Ok(message) => self.on_message(ctx, message, false),
                    Err(e) => return Exit::Dead(e.to_string()),
                },
                () = tokio::time::sleep_until(
                    cancel_deadline.unwrap_or_else(tokio::time::Instant::now),
                ), if cancel_deadline.is_some() => {
                    let grace = ctx.options.cancel_grace;
                    tracing::warn!(?grace, "engine が中断（session/cancel）に答えない。process を止める");
                    return Exit::Abandoned(format!(
                        "中断（session/cancel）に {grace:?} 答えがありませんでした"
                    ));
                }
                Some(done) = config_rx.recv() => {
                    config_pending = config_pending.saturating_sub(1);
                    let mut shared = ctx.shared();
                    match &done.result {
                        Ok(options) => {
                            // 利用者が選んだ値を今の意図にする。立て直しの後もこの値に当て直す。
                            match shared.intent.iter_mut().find(|(id, _)| *id == done.id) {
                                Some(entry) => entry.1 = done.value.clone(),
                                None => shared.intent.push((done.id.clone(), done.value.clone())),
                            }
                            shared.config = Some(options.clone());
                            shared.config_error = None;
                            if let Some(model) = current_model(Some(options)) {
                                shared.model = Some(model);
                            }
                        }
                        Err(message) => shared.config_error = Some(message.clone()),
                    }
                    drop(shared);
                    let _ = done.reply.send(done.result.map_err(HostError::Engine));
                }
                command = commands.recv() => match command {
                    // 送り手（host）が無くなった。drop は止める合図も出すので、普通は上の枝で抜ける。
                    None => return Exit::Stop,
                    Some(Command::Submit { text, attachments }) => {
                        self.queue.push_back((text, attachments));
                        if let Err(message) = self.send_next(ctx) {
                            return Exit::Dead(message);
                        }
                    }
                    Some(Command::RespondElicitation { request_id, answers, cancel, reply }) => {
                        let result = match self.pending_elicitations.remove(&request_id) {
                            Some((responder, fields)) => {
                                let response = if cancel { serde_json::json!({"action":"cancel"}) }
                                    else { serde_json::json!({"action":"accept", "content":crate::elicitation::build_elicitation_content(&fields, &answers.unwrap_or_default())}) };
                                responder.respond(response).map_err(|e| HostError::Engine(e.to_string()))
                            }
                            None => Err(HostError::Engine(format!("Unknown elicitation: {request_id}"))),
                        };
                        let _ = reply.send(result);
                    }
                    Some(Command::Interrupt) => {
                        self.cancel_elicitations(Some(ctx));
                        // 止めたら子の追従もやめる（Dock に走ったままの子を残さない）。
                        self.finish_subagents(ctx);
                        // 待たせていた発話も捨てる。止めたのに次の発話が走り出さないように
                        // （VP の codex / vpcode / 手書きの ACP の host と同じ）。捨てた発話は
                        // まだ送っていないので、控えにも入っていない。
                        // 待ちの先頭から、loop が受け取っていた分だけ消す（この中断より後に
                        // `submit` された分は、まだ命令の列にあるので残す）。
                        let dropped = self.queue.len();
                        self.queue.clear();
                        let mut shared = ctx.shared();
                        let dropped = dropped.min(shared.pending.len());
                        shared.pending.drain(..dropped);
                        drop(shared);
                        if self.in_turn() {
                            if let Err(e) = cx.send_notification(CancelNotification::new(
                                self.session_id.clone(),
                            )) {
                                return Exit::Dead(e.to_string());
                            }
                            // engine が turn を閉じるのを待つのは期限まで（固まった engine で
                            // 「応答中」のまま残さない）。中断を重ねても延ばさない。
                            self.cancel_deadline.get_or_insert_with(|| {
                                tokio::time::Instant::now() + ctx.options.cancel_grace
                            });
                        }
                    }
                    Some(Command::SetConfig { id, value, reply }) => {
                        let request = SetSessionConfigOptionRequest::new(
                            self.session_id.clone(),
                            SessionConfigId::new(id.as_str()),
                            value.as_str(),
                        );
                        let config_tx = config_tx.clone();
                        let sent = cx.send_request(request).on_receiving_result(
                            async move |result| {
                                let result = result
                                    .map(|response| {
                                        let value = serde_json::to_value(&response.config_options)
                                            .unwrap_or_default();
                                        parse_config_options(&value).unwrap_or_default()
                                    })
                                    .map_err(|e| format!("{id}={value}: {e}"));
                                let _ = config_tx.send(ConfigSet { id, value, reply, result });
                                Ok(())
                            },
                        );
                        if let Err(e) = sent {
                            return Exit::Dead(e.to_string());
                        }
                        config_pending += 1;
                    }
                    Some(Command::Fork { message_id, reply }) => {
                        if self.in_turn() || !self.queue.is_empty() {
                            let _ = reply.send(Err(HostError::Busy));
                            continue;
                        }
                        let request = match self.fork.request(
                            self.session_id.clone().into(),
                            &ctx.cwd,
                            message_id.as_deref(),
                        ) {
                            Ok(request) => request,
                            Err(e) => {
                                let _ = reply.send(Err(e));
                                continue;
                            }
                        };
                        let closer = cx.clone();
                        let sent = cx.send_request(request).on_receiving_result(
                            async move |result| {
                                let forked = match result {
                                    Ok(response) => response.session_id,
                                    Err(e) => {
                                        let _ = reply.send(Err(HostError::Engine(format!(
                                            "session/fork: {e}"
                                        ))));
                                        return Ok(());
                                    }
                                };
                                // 呼び手が別の process で開く前に、この process から手放す。
                                closer
                                    .send_request(CloseSessionRequest::new(forked.clone()))
                                    .on_receiving_result(async move |closed| {
                                        if let Err(e) = closed {
                                            tracing::warn!(
                                                "分岐した会話の session/close に失敗: {e}"
                                            );
                                        }
                                        let _ = reply.send(Ok(forked.to_string()));
                                        Ok(())
                                    })
                            },
                        );
                        if let Err(e) = sent {
                            return Exit::Dead(e.to_string());
                        }
                    }
                    Some(Command::Restart { reply }) => {
                        if self.in_turn() || !self.queue.is_empty() || config_pending > 0 {
                            let _ = reply.send(Err(HostError::Busy));
                        } else {
                            return Exit::Restart(reply);
                        }
                    }
                },
                _ = subagent_poll.tick(), if self.subagents.needs_poll() => {
                    self.poll_subagents(ctx);
                }
                () = cx.incoming_closed() => {
                    return Exit::Dead("engine の出力が閉じました".to_string());
                }
            }
        }
    }

    /// turn の最中か（engine の応答を待っている prompt がある）。
    fn in_turn(&self) -> bool {
        self.open_prompts > 0
    }

    /// 待っている発話を送る。steer なら turn の最中でも待ちを全部送る（engine が今の turn に
    /// 取り込む）。そうでなければ、turn の最中でない時に次の 1 件だけ送る。
    ///
    /// 中断の後、engine が turn を閉じるまで（`cancel_deadline` が立っている間）は steer でも送らず、
    /// turn の終わりまで待ちに残す。送ってしまうと、中断より後の普通の prompt にも中断の期限が
    /// かかり、期限より長い turn で engine を止めてしまう（moody-blues の指摘、2026-11-28）。
    /// 停止の後の発話は次の turn に回る、という意図にも合う。
    fn send_next(&mut self, ctx: &Arc<Ctx>) -> Result<(), String> {
        loop {
            if self.in_turn() && (!ctx.options.steer || self.cancel_deadline.is_some()) {
                return Ok(());
            }
            if !self.send_one(ctx)? {
                return Ok(());
            }
        }
    }

    /// 待ちの先頭を 1 件送る。待ちが空なら false。
    fn send_one(&mut self, ctx: &Arc<Ctx>) -> Result<bool, String> {
        let Some((text, attachments)) = self.queue.pop_front() else {
            return Ok(false);
        };
        let mut blocks = vec![ContentBlock::Text(TextContent::new(text.clone()))];
        blocks.extend(attachments);
        self.session
            .send_prompt_blocks(blocks)
            .map_err(|e| e.to_string())?;
        let starts_turn = !self.in_turn();
        self.open_prompts += 1;
        let mut shared = ctx.shared();
        // 次の通知を待たずに消す（この turn が使用量を報告するとは限らない）。
        if starts_turn && shared.turn_usage.take().is_some() {
            ctx.emit_usage(&shared);
        }
        shared.in_turn = true;
        // 送ったので、待ちから控えへ移す。控えには送信の時の text を入れる
        // （engine が返す写しには頼らない）。送信に失敗した時は、待ちに残したまま抜けている。
        shared.pending.pop_front();
        shared.history.push(ConversationEvent::UserMessage { text });
        Ok(true)
    }

    /// engine からの 1 件。`replay` は load が流した過去の会話（控えにだけ入れる）。
    fn on_message(&mut self, ctx: &Arc<Ctx>, message: SessionMessage, replay: bool) {
        match message {
            SessionMessage::PromptResponse(result) => self.on_turn_end(ctx, result),
            SessionMessage::Message(dispatch) => match dispatch {
                Dispatch::Notification(notification) => {
                    if notification.method() != "session/update" {
                        tracing::debug!(method = notification.method(), "知らない通知を読み飛ばす");
                        return;
                    }
                    if let Some(update) = notification.params().get("update") {
                        self.on_update(ctx, update, replay);
                    }
                }
                Dispatch::Request(request, responder) => {
                    if request.method() == "elicitation/create" {
                        match crate::elicitation::parse_elicitation_questions(request.params()) {
                            Ok((questions, fields)) => {
                                static NEXT_ID: std::sync::atomic::AtomicU64 =
                                    std::sync::atomic::AtomicU64::new(1);
                                let request_id = format!(
                                    "acp-elicit-{}",
                                    NEXT_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
                                );
                                if replay {
                                    let _ =
                                        responder.respond(serde_json::json!({"action":"cancel"}));
                                } else {
                                    self.pending_elicitations
                                        .insert(request_id.clone(), (responder, fields));
                                    ctx.emit(ConversationEvent::Question {
                                        request_id,
                                        questions,
                                    });
                                }
                            }
                            Err(message) => {
                                tracing::warn!(%message, "Invalid elicitation form");
                                let _ = responder.respond_with_error(
                                    agent_client_protocol::Error::invalid_params(),
                                );
                            }
                        }
                        return;
                    }
                    // permission は builder の handler が先に答える。ここに来るのは未対応の要求。
                    tracing::warn!(method = request.method(), "未対応の要求を断る");
                    let _ = responder
                        .respond_with_error(agent_client_protocol::Error::method_not_found());
                }
                Dispatch::Response(..) => {}
            },
            // 将来 SDK が種類を足しても読み続ける。
            _ => {}
        }
    }

    fn on_update(&mut self, ctx: &Arc<Ctx>, update: &serde_json::Value, replay: bool) {
        if let Some((commands, docs)) = extract_available_commands(update) {
            let mut shared = ctx.shared();
            shared.commands = commands;
            shared.command_docs = docs;
            drop(shared);
            self.refresh_session_init(ctx, replay);
            return;
        }
        if let Some(usage) = extract_usage_update(update) {
            let live = !replay && !self.initializing;
            ctx.record_usage(usage, extract_turn_usage(update), live);
            return;
        }
        if let Some(title) = extract_session_title(update) {
            ctx.shared().title = Some(title);
            if !replay && !self.initializing {
                ctx.notify_title();
            }
            return;
        }
        if let Some(mode) = extract_current_mode(update) {
            ctx.shared().mode = Some(mode);
            self.refresh_session_init(ctx, replay);
            return;
        }
        if let Some(options) = crate::config::parse_config_option_update(update) {
            let mut shared = ctx.shared();
            if let Some(model) = current_model(Some(&options)) {
                shared.model = Some(model);
            }
            shared.config = Some(options);
            return;
        }
        if let Some(chunk) = self.translator.ingest_user_chunk(update) {
            // host が出した発話の写し。UI は送信の時に表示済みで、控えにも入れてある。
            if !replay && self.in_turn() {
                return;
            }
            let mut shared = ctx.shared();
            if chunk.continues {
                // 同じ messageId の続き。控えでは 1 つの発話にする。
                shared.history.extend_user(&chunk.text);
            } else {
                shared.history.push(ConversationEvent::UserMessage {
                    text: chunk.text.clone(),
                });
            }
            if !replay {
                ctx.emit(ConversationEvent::UserMessage { text: chunk.text });
            }
            return;
        }
        let events = self.translator.ingest(update);
        let launches = self.translator.take_launches();
        let pending = self.translator.take_pending_launches();
        if replay {
            // 過去の会話の子の transcript は追わない（launches / pending は捨てる）。子の event は控えに
            // 入れても History が落とすので（Subagent は揮発の表示）、再生では tool 行だけが残る。
            let mut shared = ctx.shared();
            for event in events {
                shared.history.push(event);
            }
            return;
        }
        // 親に動きがあった: 子が tool_calls の無い応答のまま止まっていれば、その子は終わった
        // （agy は子の最後の応答を親に配送し、親が次を始める）。親の event より先に出す。
        if !events.is_empty() {
            self.note_parent_activity(ctx);
        }
        for launch in launches {
            tracing::debug!(
                conversation = %launch.conversation_id,
                transcript = %launch.transcript.display(),
                "agy の子の transcript を追い始める"
            );
            self.subagents.follow(&launch);
        }
        for launch in pending {
            tracing::debug!(
                tool_use_id = %launch.parent_tool_use_id,
                "agy の子の起動の結果に transcript が無い。親の transcript から解決する"
            );
            self.subagents.pend(launch);
        }
        for event in events {
            // host が出した発話の写し。UI は送信の時に表示済みで、控えにも入れてある。
            if self.in_turn() && matches!(event, ConversationEvent::UserMessage { .. }) {
                continue;
            }
            // 控えへの追加と送信を同じ lock の中で行う（`attach` が抜けも重なりも無く取れる）。
            let mut shared = ctx.shared();
            shared.history.push(event.clone());
            ctx.emit(event);
        }
    }

    /// 追っている子の transcript（と親の transcript）を読み、新しい step を出す。閉じた子は外す。
    fn poll_subagents(&mut self, ctx: &Arc<Ctx>) {
        for event in self.subagents.poll() {
            emit_recorded(ctx, event);
        }
    }

    /// 親に動きがあった。止まっている子を閉じる（[`crate::subagent::TranscriptTail::on_parent_activity`]）。
    fn note_parent_activity(&mut self, ctx: &Arc<Ctx>) {
        for event in self.subagents.on_parent_activity() {
            emit_recorded(ctx, event);
        }
    }

    /// 子の追従をやめる。読み残しを出してから、まだ閉じていない子と解決待ちを completed で閉じる。
    fn finish_subagents(&mut self, ctx: &Arc<Ctx>) {
        for event in self.subagents.finish() {
            emit_recorded(ctx, event);
        }
    }

    /// `SessionInit` を出し直す。turn の最中は終わりまで保留する（途中で出すと UI の状態が動く）。
    fn refresh_session_init(&mut self, ctx: &Arc<Ctx>, replay: bool) {
        if replay || self.initializing {
            return; // 確定の時にまとめて出す
        }
        if self.in_turn() {
            self.init_deferred = true;
        } else if let Some(init) = ctx.build_session_init() {
            ctx.emit(init);
        }
    }

    /// 答えていない質問を engine へ `cancel` で閉じる。`ctx` があれば id ごとに
    /// `PermissionCancelled` を出す — UI が答え先の無くなったカードだけを閉じられるように
    /// （claude の `control_cancel_request` と同じ event。turn の終わりで一律に閉じると、turn を
    /// またいで答えを待つ engine のカードまで閉じてしまう）。
    ///
    /// 呼ぶ場所: 中断、turn の終わり、接続を畳む時（`run` を抜けた直後 = 停止・立て直し・
    /// engine の終了のどれでも）。`Drop` は ctx が無いので出さない — そこに残っているのは、
    /// 上で知らせる前に接続ごと捨てられた分（確定の途中で止めた等）だけ。
    fn cancel_elicitations(&mut self, ctx: Option<&Arc<Ctx>>) {
        for (request_id, (responder, _)) in self.pending_elicitations.drain() {
            let _ = responder.respond(serde_json::json!({"action":"cancel"}));
            if let Some(ctx) = ctx {
                ctx.emit(ConversationEvent::PermissionCancelled { request_id });
            }
        }
    }

    fn on_turn_end(
        &mut self,
        ctx: &Arc<Ctx>,
        result: Result<PromptResponse, agent_client_protocol::Error>,
    ) {
        self.open_prompts = self.open_prompts.saturating_sub(1);
        // steer で引き継いだ後の prompt がまだ走っている（engine は前の prompt を先に返す）。
        // turn は続いているので、質問も中断の期限も保留した SessionInit もそのまま持ち越す。
        if self.in_turn() {
            // 途中の失敗は `Notice` で知らせる。`Error` は受け手が turn の終わりとして扱う
            // （VP の GUI は停止ボタンを畳む）ので、turn が続いている間は出さない。
            if let Err(e) = result {
                ctx.emit(ConversationEvent::Notice {
                    message: format!("前の発話への応答が失敗しました（{e}）。turn は続いています"),
                });
            }
            return;
        }
        self.cancel_elicitations(Some(ctx));
        // 親の turn の終わりも「親の動き」。子は閉じないが、tool_calls の無い応答で止まっている子は
        // 印を付け、quiet を過ぎた poll で閉じる（turn を跨いだ追従は続ける）。
        self.note_parent_activity(ctx);
        if let Err(e) = result {
            ctx.emit(ConversationEvent::Error {
                message: e.to_string(),
            });
        }
        // 中断の期限を次の turn へ持ち越さない。
        self.cancel_deadline = None;
        // 保留した SessionInit は TurnCompleted の前に出す（VP の手書きの host と同じ並び）。
        if std::mem::take(&mut self.init_deferred)
            && let Some(init) = ctx.build_session_init()
        {
            ctx.emit(init);
        }
        // in_turn を下ろすのと TurnCompleted の送信を同じ lock の中で行う
        // （`attach` の in_flight と、受け口に出る TurnCompleted が食い違わない）。
        let mut shared = ctx.shared();
        shared.in_turn = false;
        let usage = shared.usage;
        ctx.emit(ConversationEvent::TurnCompleted {
            session_id: self.session_id.clone(),
            cost_usd: None,
            context_tokens: usage.map(|(used, _)| used),
            context_window: usage.map(|(_, size)| size),
        });
        drop(shared);
        // 接続が切れた後は、待ちの発話を送らない（送っても届かない。待ちのまま残して、
        // 終了の時に「送られていない」と知らせる）。
        if self.session.connection().is_incoming_closed() {
            return;
        }
        if let Err(message) = self.send_next(ctx) {
            ctx.emit(ConversationEvent::Error { message });
        }
    }
}

/// 控えへの追加と送信を同じ lock の中で行う（他の event と同じ通り道）。
///
/// ⚠️ 今の [`History`] は `SubagentTask` / `SubagentMessage` を控えない（揮発の表示として落とす）。
/// なので子の追従の途中で `attach` した受け手には、それまでの子の発話も Dock の情報も届かず、
/// 次の step から見える。claude の子も控えに残らないのと同じ扱い。
fn emit_recorded(ctx: &Ctx, event: ConversationEvent) {
    let mut shared = ctx.shared();
    shared.history.push(event.clone());
    ctx.emit(event);
}

impl Drop for Connection {
    fn drop(&mut self) {
        self.cancel_elicitations(None);
    }
}
