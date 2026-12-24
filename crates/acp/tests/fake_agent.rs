//! 偽の agent（メモリの中の JSON-RPC の相手）で host を確かめる。
//!
//! 実 CLI 無しで、load の流れ・turn・中断・設定の切替・知らない通知・EOF・立て直しを決まった形で再現する。
//! 相手は SDK の `Channel::duplex()` の片側で、生の JSON-RPC を台本どおりに返す。

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use agent_chat_acp::{
    AcpClientHost, Connector, HistoryLimits, HostError, HostOptions, LoadFallback,
    PermissionDecision, PromptAttachment, PromptCapabilities, PromptImage, fork_session_with,
};
use agent_chat_protocol::{ConversationEvent as E, TurnUsage};
use agent_client_protocol::{Channel, RawJsonRpcMessage, RawJsonRpcParams, TransportFrame};
use futures::StreamExt as _;
use serde_json::{Value, json};
use tokio::sync::broadcast;

const WAIT: Duration = Duration::from_secs(5);

/// 1 回の `session/prompt` への台本。
#[derive(Clone, Default)]
struct Turn {
    updates: Vec<Value>,
    /// `session/cancel` が来るまで応答しない。
    wait_cancel: bool,
    /// updates を送った後、応答までこの時間だけ待つ（turn の最中を作る）。
    delay: Duration,
    /// 応答の前に permission を求める（options）。
    permission: Option<Value>,
    elicitation: Option<Value>,
    finish_after_elicitation: bool,
    /// prompt の応答を error にする。
    error: bool,
    /// updates を送った後、応答せずに接続を閉じる。
    eof: bool,
    /// updates を送った後、応答しない。`session/cancel` にも答えない（固まった engine）。
    hang: bool,
    /// updates を送った後、次の `session/prompt` が届いた瞬間に `end_turn` で応答する
    /// （agy の steer: 後の prompt が前の prompt を引き継ぎ、前の応答だけ先に返る）。
    /// `error` と組むと、その応答を error にする。
    superseded_by_next: bool,
}

/// 接続 1 本ぶんの台本。
#[derive(Clone, Default)]
struct Script {
    /// initialize に答えない。
    hang: bool,
    /// 何も読まずに接続を閉じる（起動してすぐ終了した engine）。
    gone: bool,
    /// load の応答の前に流す update。
    replay: Vec<Value>,
    /// load の応答の後に流す update。
    after_load: Vec<Value>,
    after_new: Vec<Value>,
    init_meta: Value,
    /// initialize の応答の `agentCapabilities`（`loadSession` に足す分）。
    capabilities: Value,
    /// `session/fork` に答えない。
    fork_hang: bool,
    /// `session/close` を error にする。
    close_error: bool,
    /// new / load の応答に付ける `_meta`。
    session_meta: Value,
    new_commands: Option<Value>,
    load_error: bool,
    /// `session/set_config_option` に答えない。
    config_hang: bool,
    config: Vec<Value>,
    turns: VecDeque<Turn>,
}

type Log = Arc<Mutex<Vec<(String, Value)>>>;

fn params(params: Option<&RawJsonRpcParams>) -> Value {
    params
        .cloned()
        .map_or(Value::Null, RawJsonRpcParams::into_value)
}

async fn fake_agent(mut peer: Channel, mut script: Script, log: Log) {
    let send = |peer: &Channel, message: RawJsonRpcMessage| {
        let _ = peer.tx.unbounded_send(TransportFrame::Single(message));
    };
    let update = |peer: &Channel, session: &str, update: &Value| {
        let message = RawJsonRpcMessage::notification(
            "session/update".to_owned(),
            json!({"sessionId": session, "update": update}),
        )
        .expect("update");
        let _ = peer.tx.unbounded_send(TransportFrame::Single(message));
    };
    if script.gone {
        return;
    }
    let mut session = "new-1".to_string();
    // 中断を待っている prompt（steer では複数）。`session/cancel` で全部 cancelled で返す。
    let mut pending_prompts = Vec::new();
    let mut pending_permission = None;
    let mut superseded = None;
    while let Some(frame) = peer.rx.next().await {
        let TransportFrame::Single(message) = frame else {
            continue;
        };
        match message {
            RawJsonRpcMessage::Request(request) => {
                let p = params(request.params.as_ref());
                log.lock()
                    .unwrap()
                    .push((request.method.to_string(), p.clone()));
                let result = match &*request.method {
                    "initialize" => {
                        if script.hang {
                            continue;
                        }
                        let mut capabilities = json!({"loadSession": true});
                        if let Some(extra) = script.capabilities.as_object() {
                            capabilities.as_object_mut().unwrap().extend(extra.clone());
                        }
                        Ok(
                            json!({"protocolVersion": 1, "agentCapabilities": capabilities, "_meta": script.init_meta}),
                        )
                    }
                    "session/fork" if script.fork_hang => continue,
                    // 知らない messageId は -32602（agy 1.6.4 の実測）。
                    "session/fork"
                        if p.pointer("/_meta/jetbrains/air/fork/messageId")
                            == Some(&json!("unknown")) =>
                    {
                        Err(agent_client_protocol::Error::invalid_params())
                    }
                    "session/fork" => {
                        send(
                            &peer,
                            RawJsonRpcMessage::response(
                                request.id.clone(),
                                Ok(json!({"sessionId": "fork-1", "configOptions": script.config})),
                            ),
                        );
                        // agy は fork の直後に、新しい会話の id で状態を通知する。
                        update(&peer, "fork-1", &usage(1, 10));
                        continue;
                    }
                    "session/close" if script.close_error => {
                        Err(agent_client_protocol::Error::internal_error())
                    }
                    "session/close" => Ok(json!({})),
                    "session/new" => {
                        session = "new-1".to_string();
                        send(
                            &peer,
                            RawJsonRpcMessage::response(
                                request.id.clone(),
                                Ok(
                                    json!({"sessionId": session, "configOptions": script.config, "availableCommands":script.new_commands, "_meta": script.session_meta}),
                                ),
                            ),
                        );
                        tokio::time::sleep(Duration::from_millis(5)).await;
                        for u in &script.after_new {
                            update(&peer, &session, u);
                        }
                        continue;
                    }
                    "session/load" => {
                        session = p["sessionId"].as_str().unwrap_or_default().to_string();
                        if script.load_error {
                            Err(agent_client_protocol::Error::invalid_params())
                        } else {
                            for u in &script.replay {
                                update(&peer, &session, u);
                            }
                            send(
                                &peer,
                                RawJsonRpcMessage::response(
                                    request.id.clone(),
                                    Ok(
                                        json!({"configOptions": script.config, "_meta": script.session_meta}),
                                    ),
                                ),
                            );
                            for u in &script.after_load {
                                update(&peer, &session, u);
                            }
                            continue;
                        }
                    }
                    "session/set_config_option" if script.config_hang => continue,
                    "session/set_config_option" => {
                        let (id, value) = (p["configId"].clone(), p["value"].clone());
                        if value == "bad" {
                            Err(agent_client_protocol::Error::invalid_params())
                        } else {
                            for option in &mut script.config {
                                if option["id"] == id || option["configId"] == id {
                                    option["currentValue"] = value.clone();
                                }
                            }
                            Ok(json!({"configOptions": script.config}))
                        }
                    }
                    "session/prompt" => {
                        // 引き継がれた前の prompt は、後の prompt を受け取った瞬間に終わる（agy の実測）。
                        if let Some((id, error)) = superseded.take() {
                            let result = if error {
                                Err(agent_client_protocol::Error::internal_error())
                            } else {
                                Ok(json!({"stopReason": "end_turn"}))
                            };
                            send(&peer, RawJsonRpcMessage::response(id, result));
                        }
                        let turn = script.turns.pop_front().unwrap_or_default();
                        for u in &turn.updates {
                            update(&peer, &session, u);
                        }
                        if turn.superseded_by_next {
                            superseded = Some((request.id.clone(), turn.error));
                            continue;
                        }
                        if turn.eof {
                            return;
                        }
                        if turn.hang {
                            continue;
                        }
                        if let Some(mut form) = turn.elicitation {
                            form["sessionId"] = json!(session);
                            send(
                                &peer,
                                RawJsonRpcMessage::request(
                                    "elicitation/create".to_owned(),
                                    form,
                                    "elicit-1".to_string(),
                                )
                                .unwrap(),
                            );
                            if turn.finish_after_elicitation {
                                send(
                                    &peer,
                                    RawJsonRpcMessage::response(
                                        request.id.clone(),
                                        Ok(json!({"stopReason":"end_turn"})),
                                    ),
                                );
                            } else {
                                pending_permission = Some(request.id.clone());
                            }
                            continue;
                        }
                        if let Some(options) = turn.permission {
                            send(
                                &peer,
                                RawJsonRpcMessage::request(
                                    "session/request_permission".to_owned(),
                                    json!({"sessionId": session, "toolCall": {"toolCallId": "t1"}, "options": options}),
                                    "perm-1".to_string(),
                                )
                                .expect("permission"),
                            );
                            pending_permission = Some(request.id.clone());
                            continue;
                        }
                        if turn.wait_cancel {
                            pending_prompts.push(request.id.clone());
                            continue;
                        }
                        if !turn.delay.is_zero() {
                            tokio::time::sleep(turn.delay).await;
                        }
                        if turn.error {
                            Err(agent_client_protocol::Error::internal_error())
                        } else {
                            Ok(json!({"stopReason": "end_turn"}))
                        }
                    }
                    _ => Err(agent_client_protocol::Error::method_not_found()),
                };
                send(&peer, RawJsonRpcMessage::response(request.id, result));
            }
            RawJsonRpcMessage::Notification(notification) => {
                log.lock().unwrap().push((
                    notification.method.to_string(),
                    params(notification.params.as_ref()),
                ));
                if &*notification.method == "session/cancel" {
                    for id in pending_prompts.drain(..) {
                        send(
                            &peer,
                            RawJsonRpcMessage::response(id, Ok(json!({"stopReason": "cancelled"}))),
                        );
                    }
                }
            }
            RawJsonRpcMessage::Response(response) => {
                let value = serde_json::to_value(&response).unwrap_or_default();
                log.lock()
                    .unwrap()
                    .push(("permission_response".to_string(), value));
                if let Some(id) = pending_permission.take() {
                    send(
                        &peer,
                        RawJsonRpcMessage::response(id, Ok(json!({"stopReason": "end_turn"}))),
                    );
                }
            }
        }
    }
}

struct FakeConnector {
    scripts: VecDeque<Script>,
    log: Log,
    /// process を持つ connector のふりをする時の pid（接続のたびに 1 ずつ増やす）。
    pid: Option<u32>,
    /// `shutdown` が呼ばれた回数（process を止めたか）。
    shutdowns: Arc<AtomicUsize>,
    /// stderr の読み切りにかかる時間。
    drain: Duration,
}

impl Connector for FakeConnector {
    type Transport = Channel;
    fn connect(&mut self) -> Result<Channel, String> {
        let script = self.scripts.pop_front().ok_or("台本がもう無い")?;
        let (client, agent) = Channel::duplex();
        tokio::spawn(fake_agent(agent, script, Arc::clone(&self.log)));
        self.pid = self.pid.map(|pid| pid + 1);
        Ok(client)
    }
    fn pid(&self) -> Option<u32> {
        self.pid
    }
    fn shutdown(&mut self) {
        self.shutdowns.fetch_add(1, Ordering::SeqCst);
    }
    fn stderr_drained(&mut self) -> std::pin::Pin<Box<dyn Future<Output = ()> + Send>> {
        Box::pin(tokio::time::sleep(self.drain))
    }
}

struct Fixture {
    host: AcpClientHost,
    events: broadcast::Receiver<E>,
    log: Log,
    shutdowns: Arc<AtomicUsize>,
}

fn start(scripts: Vec<Script>, options: HostOptions) -> Fixture {
    start_with_pid(scripts, options, None)
}

fn start_with_pid(scripts: Vec<Script>, options: HostOptions, pid: Option<u32>) -> Fixture {
    start_full(scripts, options, pid, Duration::ZERO)
}

fn start_full(
    scripts: Vec<Script>,
    options: HostOptions,
    pid: Option<u32>,
    drain: Duration,
) -> Fixture {
    let log = Log::default();
    let shutdowns = Arc::new(AtomicUsize::new(0));
    let connector = FakeConnector {
        scripts: scripts.into(),
        log: Arc::clone(&log),
        pid,
        shutdowns: Arc::clone(&shutdowns),
        drain,
    };
    let host = AcpClientHost::spawn_with(connector, PathBuf::from("/work"), options).expect("起動");
    let events = host.subscribe();
    Fixture {
        host,
        events,
        log,
        shutdowns,
    }
}

impl Fixture {
    /// `stop` を満たす event が来るまで集める（その event を含む）。
    async fn until(&mut self, stop: impl Fn(&E) -> bool) -> Vec<E> {
        let mut out = Vec::new();
        loop {
            let event = tokio::time::timeout(WAIT, self.events.recv())
                .await
                .unwrap_or_else(|_| panic!("event を待ち切れない。ここまで: {out:?}"))
                .expect("broadcast");
            let done = stop(&event);
            out.push(event);
            if done {
                return out;
            }
        }
    }

    async fn until_turn_end(&mut self) -> Vec<E> {
        self.until(|e| matches!(e, E::TurnCompleted { .. })).await
    }

    fn methods(&self) -> Vec<String> {
        self.log
            .lock()
            .unwrap()
            .iter()
            .map(|(m, _)| m.clone())
            .collect()
    }

    fn params_of(&self, method: &str) -> Vec<Value> {
        self.log
            .lock()
            .unwrap()
            .iter()
            .filter(|(m, _)| m == method)
            .map(|(_, p)| p.clone())
            .collect()
    }
}

fn agent_text(text: &str) -> Value {
    json!({"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": text}})
}
fn user_text(text: &str) -> Value {
    json!({"sessionUpdate": "user_message_chunk", "content": {"type": "text", "text": text}})
}
fn thought_text(text: &str) -> Value {
    json!({"sessionUpdate": "agent_thought_chunk", "content": {"type": "text", "text": text}})
}
fn user(text: &str) -> E {
    E::UserMessage { text: text.into() }
}
fn msg(text: &str) -> E {
    E::MessageChunk { text: text.into() }
}
fn resume(session: &str) -> HostOptions {
    HostOptions {
        resume: Some(session.to_string()),
        ..HostOptions::default()
    }
}
fn config() -> Vec<Value> {
    vec![
        json!({"id": "model", "name": "Model", "type": "select", "currentValue": "a",
               "options": [{"value": "a", "name": "A"}, {"value": "b", "name": "B"}]}),
        json!({"id": "thought_level", "name": "Thinking", "type": "select", "currentValue": "low",
               "options": [{"value": "low", "name": "Low"}, {"value": "high", "name": "High"}]}),
    ]
}

#[tokio::test]
async fn new_session_turn_streams_events_and_records_history() {
    let turn = Turn {
        updates: vec![
            json!({"sessionUpdate": "tool_call", "toolCallId": "t1", "title": "ls", "status": "in_progress", "rawInput": {"cmd": "ls"}}),
            json!({"sessionUpdate": "tool_call_update", "toolCallId": "t1", "status": "completed",
                   "content": [{"type": "content", "content": {"type": "text", "text": "a.txt"}}]}),
            agent_text("do"),
            agent_text("ne"),
            json!({"sessionUpdate": "usage_update", "used": 120, "size": 1000}),
        ],
        ..Turn::default()
    };
    let mut f = start(
        vec![Script {
            turns: [turn].into(),
            ..Script::default()
        }],
        HostOptions::default(),
    );
    f.host.submit("hi", &[]).unwrap();
    let events = f.until_turn_end().await;
    let tool_call = E::ToolCall {
        id: "t1".into(),
        name: "ls".into(),
        input: json!({"cmd": "ls"}),
    };
    let tool_result = E::ToolCallUpdate {
        tool_use_id: "t1".into(),
        content: "a.txt".into(),
        is_error: false,
    };
    assert!(
        matches!(&events[0], E::SessionInit { session_id, cwd, .. } if session_id == "new-1" && cwd.as_deref() == Some("/work")),
        "{events:?}"
    );
    assert_eq!(
        events[1..],
        [
            tool_call.clone(),
            tool_result.clone(),
            msg("do"),
            msg("ne"),
            E::TurnCompleted {
                session_id: "new-1".into(),
                cost_usd: None,
                context_tokens: Some(120),
                context_window: Some(1000),
            },
        ]
    );
    let history = f.host.history().await.unwrap();
    assert_eq!(
        history.events,
        [user("hi"), tool_call, tool_result, msg("done")]
    );
    assert!(!history.in_flight && !history.truncated);
    assert_eq!(f.methods(), ["initialize", "session/new", "session/prompt"]);
    assert_eq!(f.params_of("session/new")[0]["cwd"], "/work");
    assert_eq!(
        f.params_of("session/prompt")[0]["prompt"],
        json!([{"type": "text", "text": "hi"}])
    );
}

/// load が流す過去の会話は、broadcast に流さず履歴として渡す。
#[tokio::test]
async fn load_stream_becomes_history_not_live_events() {
    let script = Script {
        replay: vec![
            user_text("最初の質問"),
            thought_text("考え"),
            json!({"sessionUpdate": "tool_call", "toolCallId": "c1", "title": "ls", "status": "completed", "rawInput": {},
                   "content": [{"type": "content", "content": {"type": "text", "text": "out"}}]}),
            agent_text("答え"),
            user_text("次の質問"),
            agent_text("次の答え"),
        ],
        after_load: vec![
            json!({"sessionUpdate": "usage_update", "used": 5, "size": 10}),
            json!({"sessionUpdate": "available_commands_update", "availableCommands": [{"name": "compact", "description": "縮める"}]}),
            json!({"sessionUpdate": "session_info_update", "title": "t"}),
        ],
        turns: [Turn {
            updates: vec![agent_text("続き")],
            ..Turn::default()
        }]
        .into(),
        ..Script::default()
    };
    let mut f = start(vec![script], resume("s-1"));
    let history = f.host.history().await.unwrap();
    assert_eq!(
        history.events,
        [
            user("最初の質問"),
            E::ThoughtChunk {
                text: "考え".into()
            },
            E::ToolCall {
                id: "c1".into(),
                name: "ls".into(),
                input: json!({})
            },
            E::ToolCallUpdate {
                tool_use_id: "c1".into(),
                content: "out".into(),
                is_error: false
            },
            msg("答え"),
            user("次の質問"),
            msg("次の答え"),
        ]
    );
    assert!(!history.in_flight);
    let load = &f.params_of("session/load")[0];
    assert_eq!(
        (load["sessionId"].as_str(), load["cwd"].as_str()),
        (Some("s-1"), Some("/work"))
    );

    // 会話中の event だけが broadcast に出る。過去の会話は出ない
    f.host.submit("続けて", &[]).unwrap();
    let events = f.until_turn_end().await;
    let live: Vec<_> = events
        .iter()
        .filter(|e| !matches!(e, E::SessionInit { .. }))
        .cloned()
        .collect();
    assert_eq!(live.len(), 2, "{events:?}");
    assert_eq!(live[0], msg("続き"));
    assert!(
        matches!(
            &live[1],
            E::TurnCompleted {
                context_tokens: Some(5),
                context_window: Some(10),
                ..
            }
        ),
        "load の後の usage を載せる: {live:?}"
    );
    assert!(
        events.iter().any(
            |e| matches!(e, E::SessionInit { slash_commands, .. } if slash_commands == &["compact"])
        ),
        "load の後の slash command を SessionInit に載せる: {events:?}"
    );
    let history = f.host.history().await.unwrap();
    assert_eq!(history.events[7..], [user("続けて"), msg("続き")]);
}

/// engine が生きたまま開き直す時は控えから出す。turn の最中でも出せる。
#[tokio::test]
async fn history_is_available_mid_turn_and_interrupt_ends_the_turn() {
    let turn = Turn {
        updates: vec![agent_text("途中")],
        wait_cancel: true,
        ..Turn::default()
    };
    let mut f = start(
        vec![Script {
            turns: [turn].into(),
            ..Script::default()
        }],
        HostOptions::default(),
    );
    f.host.submit("長い仕事", &[]).unwrap();
    f.until(|e| matches!(e, E::MessageChunk { .. })).await;
    let history = f.host.history().await.unwrap();
    assert_eq!(history.events, [user("長い仕事"), msg("途中")]);
    assert!(history.in_flight);
    assert_eq!(
        f.host.restart().await,
        Err(HostError::Busy),
        "turn の最中は立て直さない"
    );

    f.host.interrupt().unwrap();
    f.until_turn_end().await;
    assert_eq!(f.params_of("session/cancel")[0]["sessionId"], "new-1");
    assert!(!f.host.history().await.unwrap().in_flight);
}

/// engine が送った発話を返してきても（agy 1.5.9）、二重にしない。
#[tokio::test]
async fn own_prompt_echo_is_neither_broadcast_nor_duplicated() {
    let turn = Turn {
        updates: vec![user_text("hi"), agent_text("yo")],
        ..Turn::default()
    };
    let mut f = start(
        vec![Script {
            turns: [turn].into(),
            ..Script::default()
        }],
        HostOptions::default(),
    );
    f.host.submit("hi", &[]).unwrap();
    let events = f.until_turn_end().await;
    assert!(
        !events.iter().any(|e| matches!(e, E::UserMessage { .. })),
        "{events:?}"
    );
    assert_eq!(
        f.host.history().await.unwrap().events,
        [user("hi"), msg("yo")]
    );
}

/// 他の書き手が進めたら process を立て直す。控えは engine の保存から取り直す。
#[tokio::test]
async fn restart_reconnects_loads_and_replaces_history() {
    let first = Script {
        turns: [Turn {
            updates: vec![agent_text("一")],
            ..Turn::default()
        }]
        .into(),
        ..Script::default()
    };
    let second = Script {
        replay: vec![
            user_text("hi"),
            agent_text("一"),
            user_text("console から"),
            agent_text("二"),
        ],
        turns: [Turn {
            updates: vec![agent_text("三")],
            ..Turn::default()
        }]
        .into(),
        ..Script::default()
    };
    let mut f = start(vec![first, second], HostOptions::default());
    f.host.submit("hi", &[]).unwrap();
    f.until_turn_end().await;

    let history = f.host.restart().await.unwrap();
    assert_eq!(
        history.events,
        [user("hi"), msg("一"), user("console から"), msg("二")]
    );
    assert_eq!(f.host.history().await.unwrap(), history);
    assert_eq!(
        f.methods(),
        [
            "initialize",
            "session/new",
            "session/prompt",
            "initialize",
            "session/load"
        ]
    );
    assert_eq!(f.params_of("session/load")[0]["sessionId"], "new-1");

    // 同じ subscribe のまま続けられる
    f.host.submit("続き", &[]).unwrap();
    let events = f.until_turn_end().await;
    assert!(events.contains(&msg("三")), "{events:?}");
}

#[tokio::test]
async fn load_failure_fails_by_default() {
    let mut f = start(
        vec![Script {
            load_error: true,
            ..Script::default()
        }],
        resume("gone"),
    );
    let error = f.host.history().await.unwrap_err();
    assert!(
        matches!(&error, HostError::Establish(m) if m.contains("session/load")),
        "{error:?}"
    );
    let events = f.until(|e| matches!(e, E::EngineExited { .. })).await;
    assert!(!events.iter().any(|e| matches!(e, E::SessionInit { .. })));
    assert_eq!(
        f.methods(),
        ["initialize", "session/load"],
        "黙って新規に変えない"
    );
    assert_eq!(f.host.submit("x", &[]), Err(error));
}

#[tokio::test]
async fn load_failure_starts_new_session_when_policy_says_so() {
    let mut f = start(
        vec![Script {
            load_error: true,
            ..Script::default()
        }],
        HostOptions {
            on_load_failed: LoadFallback::NewSession,
            ..resume("gone")
        },
    );
    let events = f.until(|e| matches!(e, E::SessionInit { .. })).await;
    assert!(
        matches!(&events[0], E::Notice { .. }),
        "新規に変えた事実を出す: {events:?}"
    );
    assert!(matches!(&events[1], E::SessionInit { session_id, .. } if session_id == "new-1"));
    assert!(f.host.history().await.unwrap().events.is_empty());
}

#[tokio::test]
async fn establish_timeout_is_reported() {
    let f = start(
        vec![Script {
            hang: true,
            ..Script::default()
        }],
        HostOptions {
            establish_timeout: Duration::from_millis(50),
            ..HostOptions::default()
        },
    );
    let error = tokio::time::timeout(WAIT, f.host.history())
        .await
        .unwrap()
        .unwrap_err();
    assert!(matches!(error, HostError::Establish(_)), "{error:?}");
}

/// 設定: load の後に意図を当て直してから prompt を送る。切替の成功と失敗。
#[tokio::test]
async fn config_intent_is_reapplied_and_set_config_reports_results() {
    let script = Script {
        config: config(),
        turns: [Turn::default()].into(),
        ..Script::default()
    };
    let mut f = start(
        vec![script],
        HostOptions {
            config_intent: vec![
                ("model".into(), "b".into()),
                ("thought_level".into(), "low".into()),
                ("gone_axis".into(), "x".into()),
            ],
            ..resume("s-1")
        },
    );
    f.host.submit("hi", &[]).unwrap();
    let events = f.until_turn_end().await;
    assert_eq!(
        f.methods(),
        [
            "initialize",
            "session/load",
            "session/set_config_option",
            "session/prompt"
        ],
        "現在値と同じ軸・engine に無い軸は当てない"
    );
    assert!(
        matches!(&events[0], E::SessionInit { model: Some(m), .. } if m == "b"),
        "{events:?}"
    );
    let view = f.host.config_view().unwrap();
    assert_eq!(view.options[0].current_value, "b");

    let options = f.host.set_config("thought_level", "high").await.unwrap();
    assert_eq!(options[1].current_value, "high");
    let error = f.host.set_config("model", "bad").await.unwrap_err();
    assert!(matches!(error, HostError::Engine(_)), "{error:?}");
    let view = f.host.config_view().unwrap();
    assert!(view.error.is_some());
    assert_eq!(
        view.options[1].current_value, "high",
        "失敗しても設定面は残る"
    );
}

/// 知らない種類の update は読み飛ばして続ける。
#[tokio::test]
async fn unknown_updates_are_skipped() {
    let turn = Turn {
        updates: vec![
            json!({"sessionUpdate": "hook_execution", "event_name": "stop", "runs": []}),
            json!({"no_session_update_key": true}),
            agent_text("ok"),
        ],
        ..Turn::default()
    };
    let mut f = start(
        vec![Script {
            turns: [turn].into(),
            ..Script::default()
        }],
        HostOptions::default(),
    );
    f.host.submit("hi", &[]).unwrap();
    let events = f.until_turn_end().await;
    assert!(events.contains(&msg("ok")), "{events:?}");
}

#[tokio::test]
async fn engine_eof_is_reported_and_later_calls_fail() {
    let turn = Turn {
        updates: vec![agent_text("途中")],
        eof: true,
        ..Turn::default()
    };
    let mut f = start(
        vec![Script {
            turns: [turn].into(),
            ..Script::default()
        }],
        HostOptions::default(),
    );
    f.host.submit("hi", &[]).unwrap();
    let events = f.until(|e| matches!(e, E::EngineExited { .. })).await;
    assert!(
        events.contains(&msg("途中")),
        "EOF の前に届いた分は落とさない: {events:?}"
    );
    tokio::time::timeout(WAIT, async {
        while f.host.submit("again", &[]).is_ok() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("終了の後の submit は Err");
    assert!(matches!(f.host.history().await, Err(HostError::Dead(_))));
}

#[tokio::test]
async fn prompt_error_is_reported_and_turn_still_ends() {
    let mut f = start(
        vec![Script {
            turns: [
                Turn {
                    error: true,
                    ..Turn::default()
                },
                Turn {
                    updates: vec![agent_text("次")],
                    ..Turn::default()
                },
            ]
            .into(),
            ..Script::default()
        }],
        HostOptions::default(),
    );
    f.host.submit("a", &[]).unwrap();
    let events = f.until_turn_end().await;
    assert!(
        matches!(events[events.len() - 2], E::Error { .. }),
        "{events:?}"
    );
    f.host.submit("b", &[]).unwrap();
    assert!(
        f.until_turn_end().await.contains(&msg("次")),
        "エラーの後も続けられる"
    );
}

#[tokio::test]
async fn permission_request_is_answered_by_policy() {
    let options = json!([
        {"optionId": "no", "name": "No", "kind": "reject_once"},
        {"optionId": "once", "name": "Yes", "kind": "allow_once"},
    ]);
    let script = |permission: &Value| Script {
        turns: [Turn {
            permission: Some(permission.clone()),
            ..Turn::default()
        }]
        .into(),
        ..Script::default()
    };
    let mut f = start(vec![script(&options)], HostOptions::default());
    f.host.submit("hi", &[]).unwrap();
    f.until_turn_end().await;
    let answer = &f.params_of("permission_response")[0];
    assert_eq!(
        answer["result"]["outcome"],
        json!({"outcome": "selected", "optionId": "once"}),
        "{answer}"
    );

    let mut f = start(
        vec![script(&options)],
        HostOptions {
            permission: Arc::new(|_| PermissionDecision::Cancelled),
            ..HostOptions::default()
        },
    );
    f.host.submit("hi", &[]).unwrap();
    f.until_turn_end().await;
    let answer = &f.params_of("permission_response")[0];
    assert_eq!(
        answer["result"]["outcome"]["outcome"], "cancelled",
        "{answer}"
    );
}

/// turn の最中に送った発話は、終わってから順に送る。画像は image block で並べる。
#[tokio::test]
async fn queued_prompts_go_one_at_a_time_with_images() {
    let turns = [
        Turn {
            updates: vec![agent_text("1")],
            delay: Duration::from_millis(200),
            ..Turn::default()
        },
        Turn {
            updates: vec![agent_text("2")],
            ..Turn::default()
        },
    ];
    let mut f = start(
        vec![Script {
            turns: turns.into(),
            ..Script::default()
        }],
        HostOptions::default(),
    );
    f.host.submit("first", &[]).unwrap();
    let image = PromptImage {
        media_type: "image/png".into(),
        data: "AAAA".into(),
    };
    f.host.submit("second", &[image]).unwrap();
    f.until(|e| matches!(e, E::MessageChunk { .. })).await;
    assert_eq!(
        f.params_of("session/prompt").len(),
        1,
        "1 つ目の turn の最中は送らない"
    );
    f.until_turn_end().await;
    f.until_turn_end().await;
    let prompts = f.params_of("session/prompt");
    assert_eq!(
        prompts[1]["prompt"],
        json!([{"type": "text", "text": "second"}, {"type": "image", "data": "AAAA", "mimeType": "image/png"}])
    );
    assert_eq!(
        f.host.history().await.unwrap().events,
        [user("first"), msg("1"), user("second"), msg("2")]
    );
}

fn attachment(media_type: &str) -> PromptAttachment {
    PromptAttachment {
        uri: "file:///work/a%20b".into(),
        media_type: media_type.into(),
        data: "AAAA".into(),
    }
}

fn prompt_capabilities(value: Value) -> Script {
    Script {
        capabilities: json!({"promptCapabilities": value}),
        ..Script::default()
    }
}

/// 添付は MIME で block を選ぶ: 画像は image、音声は audio、ほかは resource（blob）。形は agy 1.6.4 で確かめた。
#[tokio::test]
async fn attachments_become_the_block_for_their_media_type() {
    let mut f = start(
        vec![prompt_capabilities(
            json!({"image": true, "audio": true, "embeddedContext": true}),
        )],
        HostOptions::default(),
    );
    assert_eq!(
        f.host.prompt_capabilities().await.unwrap(),
        PromptCapabilities {
            image: true,
            audio: true,
            embedded_context: true
        }
    );
    let attachments = ["image/png", "audio/wav", "application/pdf", "video/mp4"]
        .map(attachment)
        .to_vec();
    f.host.submit_with_attachments("look", attachments).unwrap();
    f.until_turn_end().await;
    let resource = |mime: &str| {
        json!({"type": "resource", "resource":
            {"uri": "file:///work/a%20b", "mimeType": mime, "blob": "AAAA"}})
    };
    assert_eq!(
        f.params_of("session/prompt")[0]["prompt"],
        json!([
            {"type": "text", "text": "look"},
            {"type": "image", "data": "AAAA", "mimeType": "image/png"},
            {"type": "audio", "data": "AAAA", "mimeType": "audio/wav"},
            resource("application/pdf"),
            resource("video/mp4"),
        ])
    );
    assert_eq!(f.host.history().await.unwrap().events, [user("look")]);
}

/// 名乗っていない種類の添付は、発話ごと断る。engine には何も送らず、控えにも残さない。
#[tokio::test]
async fn attachments_the_agent_does_not_advertise_are_refused_before_sending() {
    let all = json!({"image": true, "audio": true, "embeddedContext": true});
    for (missing, media_type) in [
        ("image", "image/png"),
        ("audio", "audio/wav"),
        ("embeddedContext", "application/pdf"),
    ] {
        let mut capabilities = all.clone();
        capabilities[missing] = json!(false);
        let f = start(
            vec![prompt_capabilities(capabilities)],
            HostOptions::default(),
        );
        f.host.prompt_capabilities().await.unwrap();
        // 送れる添付と混ざっていても、送れる分だけを送らない。
        let mixed = ["image/png", "audio/wav", "application/pdf"]
            .map(attachment)
            .to_vec();
        let error = f.host.submit_with_attachments("look", mixed).unwrap_err();
        assert!(error.to_string().contains(media_type), "{error}");
        assert!(!f.host.is_busy());
        assert!(f.host.history().await.unwrap().events.is_empty());
        assert!(f.params_of("session/prompt").is_empty());
    }
}

/// `promptCapabilities` を出さない agent は、どれも受け付けない扱い。画像だけの `submit` は今までどおり通す。
#[tokio::test]
async fn an_agent_without_prompt_capabilities_supports_no_attachment() {
    let mut f = start(vec![Script::default()], HostOptions::default());
    assert_eq!(
        f.host.prompt_capabilities().await.unwrap(),
        PromptCapabilities::default()
    );
    f.host
        .submit_with_attachments("text only", Vec::new())
        .unwrap();
    f.until_turn_end().await;
}

/// 能力が分かる前の添付は断る（送れるか分からないまま待ちに積まない）。
#[tokio::test]
async fn attachments_before_the_capabilities_are_known_are_refused() {
    let f = start(
        vec![Script {
            hang: true,
            ..Script::default()
        }],
        HostOptions::default(),
    );
    assert!(
        f.host
            .submit_with_attachments("look", vec![attachment("audio/wav")])
            .is_err()
    );
    assert!(!f.host.is_busy());
}

/// turn の最中に slash command が変わったら、`SessionInit` は turn の終わり（`TurnCompleted` の直前）に出し直す。
#[tokio::test]
async fn session_init_refresh_waits_for_turn_end() {
    let turn = Turn {
        updates: vec![
            json!({"sessionUpdate": "available_commands_update", "availableCommands": [{"name": "goal"}]}),
            agent_text("x"),
        ],
        ..Turn::default()
    };
    let mut f = start(
        vec![Script {
            turns: [turn].into(),
            ..Script::default()
        }],
        HostOptions::default(),
    );
    f.host.submit("hi", &[]).unwrap();
    let events = f.until_turn_end().await;
    let n = events.len();
    assert_eq!(
        events[n - 3],
        msg("x"),
        "turn の途中では出し直さない: {events:?}"
    );
    assert!(
        matches!(&events[n - 2], E::SessionInit { slash_commands, .. } if slash_commands == &["goal"]),
        "{events:?}"
    );
    assert_eq!(f.host.session_init().as_ref(), Some(&events[n - 2]));
}

#[tokio::test]
async fn session_callback_gets_id_and_its_failure_is_reported() {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&seen);
    let mut f = start(
        vec![Script::default()],
        HostOptions {
            on_session: Arc::new(move |id| {
                sink.lock().unwrap().push(id.to_string());
                Err("disk full".to_string())
            }),
            ..HostOptions::default()
        },
    );
    let events = f.until(|e| matches!(e, E::SessionInit { .. })).await;
    assert_eq!(*seen.lock().unwrap(), ["new-1"]);
    assert!(
        matches!(&events[0], E::Error { message } if message.contains("disk full")),
        "{events:?}"
    );
}

/// load の流れにも同じ上限を掛ける。
#[tokio::test]
async fn history_limits_apply_to_the_load_stream() {
    let script = Script {
        replay: vec![
            user_text("1"),
            agent_text("a"),
            user_text("2"),
            agent_text("b"),
            user_text("3"),
            agent_text("c"),
        ],
        ..Script::default()
    };
    let f = start(
        vec![script],
        HostOptions {
            history_limits: HistoryLimits {
                max_events: 4,
                ..HistoryLimits::default()
            },
            ..resume("s-1")
        },
    );
    let history = f.host.history().await.unwrap();
    assert_eq!(history.events, [user("2"), msg("b"), user("3"), msg("c")]);
    assert!(history.truncated);
}

/// 会話中に切り替えた設定は、立て直しの後も保つ（起動の時の意図に戻さない）。
#[tokio::test]
async fn config_chosen_mid_conversation_survives_restart() {
    let script = || Script {
        config: config(),
        ..Script::default()
    };
    let mut f = start(
        vec![script(), script()],
        HostOptions {
            config_intent: vec![("model".into(), "a".into())],
            ..HostOptions::default()
        },
    );
    f.until(|e| matches!(e, E::SessionInit { .. })).await;
    f.host.set_config("model", "b").await.unwrap();
    f.host.set_config("thought_level", "high").await.unwrap();

    // 立て直した engine は既定（model=a, thought_level=low）に戻っている
    f.host.restart().await.unwrap();
    let view = f.host.config_view().unwrap();
    assert_eq!(
        view.options
            .iter()
            .map(|o| o.current_value.as_str())
            .collect::<Vec<_>>(),
        ["b", "high"],
        "利用者が選んだ値に当て直す"
    );
    let sets = f.params_of("session/set_config_option");
    assert_eq!(sets.len(), 4, "{sets:?}");
    assert_eq!(
        (&sets[2]["configId"], &sets[2]["value"]),
        (&json!("model"), &json!("b"))
    );
    assert_eq!(
        (&sets[3]["configId"], &sets[3]["value"]),
        (&json!("thought_level"), &json!("high"))
    );
}

/// v2 形の `configId` / `groupId` で返す engine でも、typed (v1) decode で軸が落ちない。
/// v1 の `SessionConfigOption` は `id` 必須で、配列は `VecSkipError` なので、
/// 正規化しないと軸が黙って消える（Santa round 1 の指摘）。
#[tokio::test]
async fn v2_shaped_config_ids_survive_typed_responses() {
    let v2 = vec![
        json!({"configId": "model", "name": "Model", "type": "select", "currentValue": "a",
               "options": [{"groupId": "fast", "name": "Fast",
                            "options": [{"value": "a", "name": "A"}, {"value": "b", "name": "B"}]}]}),
        json!({"configId": "thought_level", "name": "Thinking", "type": "select",
               "currentValue": "low", "category": "thought_level",
               "options": [{"value": "low", "name": "Low"}, {"value": "high", "name": "High"}]}),
    ];
    let mut f = start(
        vec![Script {
            config: v2,
            ..Script::default()
        }],
        HostOptions::default(),
    );
    f.until(|e| matches!(e, E::SessionInit { .. })).await;
    let view = f.host.config_view().unwrap();
    assert_eq!(
        view.options
            .iter()
            .map(|o| o.id.as_str())
            .collect::<Vec<_>>(),
        ["model", "thought_level"],
        "session/new 応答の configId が id に写る"
    );
    assert_eq!(
        view.options[0].choices.len(),
        2,
        "groupId の group も平らに残る"
    );
    assert_eq!(view.options[1].category.as_deref(), Some("thought_level"));

    let options = f.host.set_config("model", "b").await.unwrap();
    assert_eq!(
        options
            .iter()
            .map(|o| (o.id.as_str(), o.current_value.as_str()))
            .collect::<Vec<_>>(),
        [("model", "b"), ("thought_level", "low")],
        "set_config_option 応答でも軸が落ちない"
    );
}

/// 立て直しが失敗したら、`restart()` も `history()` も Err。終了を event で出す。
#[tokio::test]
async fn failed_restart_is_reported_everywhere() {
    let mut f = start(
        vec![
            Script::default(),
            Script {
                load_error: true,
                ..Script::default()
            },
        ],
        HostOptions::default(),
    );
    f.until(|e| matches!(e, E::SessionInit { .. })).await;
    let error = f.host.restart().await.unwrap_err();
    assert!(matches!(error, HostError::Establish(_)), "{error:?}");
    assert_eq!(f.host.history().await, Err(error));
    f.until(|e| matches!(e, E::EngineExited { .. })).await;
}

/// アプリが渡した関数が panic しても、待っている呼び手は Err を受け取る（永久に待たない）。
#[tokio::test]
async fn panic_in_injected_callback_does_not_hang_callers() {
    let mut f = start(
        vec![Script::default()],
        HostOptions {
            on_session: Arc::new(|_| panic!("アプリの callback の不具合")),
            ..HostOptions::default()
        },
    );
    let result = tokio::time::timeout(WAIT, f.host.history())
        .await
        .expect("history() が返る");
    assert!(matches!(result, Err(HostError::Dead(_))), "{result:?}");
    f.until(|e| matches!(e, E::EngineExited { .. })).await;
    assert!(f.host.session_init().is_none(), "poison された後も読める");
}

/// `stop()` は終了の event を出さず、その後の呼び出しは Err。
#[tokio::test]
async fn stop_is_quiet_and_final() {
    let mut f = start(vec![Script::default()], HostOptions::default());
    f.until(|e| matches!(e, E::SessionInit { .. })).await;
    f.host.stop();
    assert!(matches!(
        f.host.history().await,
        Ok(_) | Err(HostError::Dead(_))
    ));
    tokio::time::timeout(WAIT, async {
        while f.host.submit("x", &[]).is_ok() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("停止の後の submit は Err");
    assert!(matches!(f.host.history().await, Err(HostError::Dead(_))));
    while let Ok(event) = f.events.try_recv() {
        assert!(
            !matches!(event, E::EngineExited { .. }),
            "止めただけで終了の event は出さない"
        );
    }
}

/// host が prompt を出していない時に来た user の発話は、他の書き手の分として出す。
#[tokio::test]
async fn user_message_outside_own_turn_is_broadcast() {
    let script = Script {
        after_load: vec![user_text("他の書き手から"), agent_text("答え")],
        ..Script::default()
    };
    let mut f = start(vec![script], resume("s-1"));
    let events = f.until(|e| matches!(e, E::MessageChunk { .. })).await;
    assert!(events.contains(&user("他の書き手から")), "{events:?}");
    assert_eq!(
        f.host.history().await.unwrap().events,
        [user("他の書き手から"), msg("答え")]
    );
}

/// turn の最中に開き直す: 控えと、その続きの受け口を一緒に取る。抜けも重なりも無い。
#[tokio::test]
async fn attach_returns_history_and_only_later_events() {
    let turn = Turn {
        updates: vec![agent_text("前")],
        wait_cancel: true,
        ..Turn::default()
    };
    let mut f = start(
        vec![Script {
            turns: [turn].into(),
            ..Script::default()
        }],
        HostOptions::default(),
    );
    f.host.submit("hi", &[]).unwrap();
    f.until(|e| matches!(e, E::MessageChunk { .. })).await;
    let (history, mut later) = f.host.attach().await.unwrap();
    assert_eq!(history.events, [user("hi"), msg("前")]);
    assert!(history.in_flight);
    f.host.interrupt().unwrap();
    let next = tokio::time::timeout(WAIT, later.recv())
        .await
        .unwrap()
        .unwrap();
    assert!(
        matches!(next, E::TurnCompleted { .. }),
        "控えに入った分は受け口に出ない: {next:?}"
    );
}

/// 送ったばかりで応答がまだ何も無い turn の最中も、立て直さない。
#[tokio::test]
async fn restart_is_busy_while_a_turn_is_queued() {
    let turns = [Turn {
        wait_cancel: true,
        ..Turn::default()
    }];
    let mut f = start(
        vec![Script {
            turns: turns.into(),
            ..Script::default()
        }],
        HostOptions::default(),
    );
    f.until(|e| matches!(e, E::SessionInit { .. })).await;
    f.host.submit("a", &[]).unwrap();
    assert_eq!(f.host.restart().await, Err(HostError::Busy));
    f.host.interrupt().unwrap();
    f.until_turn_end().await;
}

impl Fixture {
    /// process が止められる（`shutdown` が呼ばれる）まで待つ。
    async fn until_shutdown(&self, within: Duration) {
        tokio::time::timeout(within, async {
            while self.shutdowns.load(Ordering::SeqCst) == 0 {
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
        })
        .await
        .expect("process が止められない");
    }
}

/// `stop()` は、会話の確定を待っている最中でも、すぐに process を止める。
#[tokio::test]
async fn stop_before_establish_stops_the_process_at_once() {
    let f = start(
        vec![Script {
            hang: true,
            ..Script::default()
        }],
        HostOptions::default(), // 確定の上限は 30 秒
    );
    tokio::time::sleep(Duration::from_millis(20)).await;
    f.host.stop();
    f.until_shutdown(Duration::from_secs(1)).await;
    assert!(f.host.is_finished());
    assert!(matches!(f.host.history().await, Err(HostError::Dead(_))));
}

/// 設定の当て直しを待っている最中の `stop()` も、すぐに process を止める。
#[tokio::test]
async fn stop_during_config_reapply_stops_the_process_at_once() {
    let f = start(
        vec![Script {
            config: config(),
            config_hang: true,
            ..Script::default()
        }],
        HostOptions {
            config_intent: vec![("model".into(), "b".into())],
            ..HostOptions::default() // 当て直しの上限は 15 秒
        },
    );
    f.host.history().await.unwrap();
    assert!(!f.host.is_finished());
    f.host.stop();
    f.until_shutdown(Duration::from_secs(1)).await;
}

/// host を drop しても同じ。確定の前でも process を残さない。
#[tokio::test]
async fn dropping_the_host_before_establish_stops_the_process() {
    let Fixture {
        host, shutdowns, ..
    } = start(
        vec![Script {
            hang: true,
            ..Script::default()
        }],
        HostOptions::default(),
    );
    tokio::time::sleep(Duration::from_millis(20)).await;
    drop(host);
    tokio::time::timeout(Duration::from_secs(1), async {
        while shutdowns.load(Ordering::SeqCst) == 0 {
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    })
    .await
    .expect("drop で process が止められる");
}

/// 確定の前に発話を積んでから止めたら、その発話は送らない（止めたはずの engine に送らない）。
#[tokio::test]
async fn stop_wins_over_prompts_submitted_before_it() {
    let f = start(
        vec![Script {
            turns: [Turn::default()].into(),
            ..Script::default()
        }],
        HostOptions::default(),
    );
    f.host.submit("送られないはず", &[]).unwrap();
    f.host.stop();
    f.until_shutdown(Duration::from_secs(1)).await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(
        !f.methods().contains(&"session/prompt".to_string()),
        "{:?}",
        f.methods()
    );
}

/// engine が終了したら、stderr の読み切りを待つ間も `submit` は Err を返す
/// （Ok を返して黙って捨てない。呼び手は Err を見て host を作り直す）。
#[tokio::test]
async fn submit_fails_as_soon_as_the_engine_is_gone() {
    let turn = Turn {
        eof: true,
        ..Turn::default()
    };
    let mut f = start_full(
        vec![Script {
            turns: [turn].into(),
            ..Script::default()
        }],
        HostOptions::default(),
        None,
        Duration::from_millis(800), // stderr の読み切りに時間がかかる
    );
    f.until(|e| matches!(e, E::SessionInit { .. })).await;
    f.host.submit("hi", &[]).unwrap();
    let started = std::time::Instant::now();
    tokio::time::timeout(Duration::from_millis(400), async {
        while f.host.submit("again", &[]).is_ok() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("読み切りを待たずに Err になる");
    assert!(f.host.is_finished(), "終了したことも読める");
    f.until(|e| matches!(e, E::EngineExited { .. })).await;
    assert!(
        started.elapsed() >= Duration::from_millis(700),
        "終了の文は読み切りの後"
    );
}

/// 会話を確定できなかった時は、待っていた発話が無くても、理由を `Error` で会話に出す
/// （`EngineExited` の文は GUI に出ないことがある。chat を開いただけの人にも理由が見える）。
#[tokio::test]
async fn failed_establish_always_reports_an_error() {
    let mut f = start(
        vec![Script {
            load_error: true,
            ..Script::default()
        }],
        resume("gone"),
    );
    let events = f.until(|e| matches!(e, E::EngineExited { .. })).await;
    assert_eq!(events.len(), 2, "{events:?}");
    assert!(
        matches!(&events[0], E::Error { message }
            if message.contains("会話を確定できませんでした") && message.contains("session/load") && !message.contains("件")),
        "{events:?}"
    );
}

/// 途中から書き込みが失敗するようになる接続（確定の後に、接続そのものが失敗で終わる場面を作る）。
struct FlakyWriter {
    inner: tokio_util::compat::Compat<tokio::io::DuplexStream>,
    broken: Arc<std::sync::atomic::AtomicBool>,
}

impl futures::AsyncWrite for FlakyWriter {
    fn poll_write(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &[u8],
    ) -> std::task::Poll<std::io::Result<usize>> {
        if self.broken.load(Ordering::SeqCst) {
            return std::task::Poll::Ready(Err(std::io::ErrorKind::BrokenPipe.into()));
        }
        std::pin::Pin::new(&mut self.inner).poll_write(cx, buf)
    }
    fn poll_flush(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        if self.broken.load(Ordering::SeqCst) {
            return std::task::Poll::Ready(Err(std::io::ErrorKind::BrokenPipe.into()));
        }
        std::pin::Pin::new(&mut self.inner).poll_flush(cx)
    }
    fn poll_close(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.inner).poll_close(cx)
    }
}

struct FlakyConnector {
    broken: Arc<std::sync::atomic::AtomicBool>,
}

impl Connector for FlakyConnector {
    type Transport = agent_client_protocol::ByteStreams<
        FlakyWriter,
        tokio_util::compat::Compat<tokio::io::DuplexStream>,
    >;
    fn connect(&mut self) -> Result<Self::Transport, String> {
        use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _};
        use tokio_util::compat::{TokioAsyncReadCompatExt as _, TokioAsyncWriteCompatExt as _};
        let (client_out, agent_in) = tokio::io::duplex(64 * 1024);
        let (agent_out, client_in) = tokio::io::duplex(64 * 1024);
        // JSON の行で話す最小の agent。prompt には答えない（turn の最中のままにする）。
        tokio::spawn(async move {
            let mut lines = tokio::io::BufReader::new(agent_in).lines();
            let mut out = agent_out;
            while let Ok(Some(line)) = lines.next_line().await {
                let Ok(message) = serde_json::from_str::<Value>(&line) else {
                    continue;
                };
                let result = match message["method"].as_str() {
                    Some("initialize") => json!({"protocolVersion": 1, "agentCapabilities": {}}),
                    Some("session/new") => json!({"sessionId": "new-1"}),
                    _ => continue,
                };
                let reply = json!({"jsonrpc": "2.0", "id": message["id"], "result": result});
                if out
                    .write_all(format!("{reply}\n").as_bytes())
                    .await
                    .is_err()
                {
                    break;
                }
            }
        });
        Ok(agent_client_protocol::ByteStreams::new(
            FlakyWriter {
                inner: client_out.compat_write(),
                broken: Arc::clone(&self.broken),
            },
            client_in.compat(),
        ))
    }
}

/// 確定の後に接続そのものが失敗で終わっても（書き込みの失敗）、待たせていた発話を数えて知らせる。
#[tokio::test]
async fn prompts_lost_to_a_broken_connection_are_reported() {
    let broken = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let host = AcpClientHost::spawn_with(
        FlakyConnector {
            broken: Arc::clone(&broken),
        },
        PathBuf::from("/work"),
        HostOptions::default(),
    )
    .expect("起動");
    let mut events = host.subscribe();
    host.history().await.expect("確定");
    host.submit("turn の最中", &[]).unwrap();
    host.submit("待ち 1", &[]).unwrap();
    host.submit("待ち 2", &[]).unwrap();
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(host.history().await.unwrap().in_flight);

    // ここから書き込みが失敗する。次に何かを書いた時に接続が失敗で終わる
    broken.store(true, Ordering::SeqCst);
    let _ = tokio::time::timeout(Duration::from_millis(300), host.set_config("model", "x")).await;

    let mut seen = Vec::new();
    loop {
        let event = tokio::time::timeout(WAIT, events.recv())
            .await
            .unwrap_or_else(|_| panic!("終了を待ち切れない: {seen:?}"))
            .unwrap();
        let done = matches!(event, E::EngineExited { .. });
        seen.push(event);
        if done {
            break;
        }
    }
    assert!(
        seen.iter()
            .any(|e| matches!(e, E::Error { message } if message.contains("2 件"))),
        "{seen:?}"
    );
}

/// 会話を確定できなかった時、待っていた発話があれば、送られなかったことを `Error` で出す。
#[tokio::test]
async fn prompts_lost_to_a_failed_establish_are_reported() {
    let mut f = start(
        vec![Script {
            load_error: true,
            ..Script::default()
        }],
        resume("gone"),
    );
    f.host.submit("a", &[]).unwrap();
    f.host.submit("b", &[]).unwrap();
    let events = f.until(|e| matches!(e, E::EngineExited { .. })).await;
    let n = events.len();
    assert!(
        matches!(&events[n - 2], E::Error { message } if message.contains("session/load") && message.contains("2 件")),
        "{events:?}"
    );
}

/// 確定の後に engine が終了した時も、待たせていた発話があれば知らせる。
#[tokio::test]
async fn prompts_lost_to_an_engine_exit_are_reported() {
    let turn = Turn {
        updates: vec![agent_text("途中")],
        eof: true,
        ..Turn::default()
    };
    let mut f = start(
        vec![Script {
            turns: [turn].into(),
            ..Script::default()
        }],
        HostOptions::default(),
    );
    f.host.submit("first", &[]).unwrap();
    f.host.submit("待ち", &[]).unwrap();
    let events = f.until(|e| matches!(e, E::EngineExited { .. })).await;
    let n = events.len();
    assert!(
        matches!(&events[n - 2], E::Error { message } if message.contains("1 件")),
        "{events:?}"
    );
}

/// engine が標準に無い kind の permission を求めてきたら、型で読めない。黙って待たせず、
/// 未対応として断る（turn は engine の側で続く）。
#[tokio::test]
async fn permission_with_unknown_kind_is_refused_not_ignored() {
    let options = json!([{"optionId": "x", "name": "X", "kind": "allow_for_session"}]);
    let mut f = start(
        vec![Script {
            turns: [Turn {
                permission: Some(options),
                ..Turn::default()
            }]
            .into(),
            ..Script::default()
        }],
        HostOptions::default(),
    );
    f.host.submit("hi", &[]).unwrap();
    f.until_turn_end().await;
    let answer = &f.params_of("permission_response")[0];
    assert!(answer.get("error").is_some(), "{answer}");
}

/// 会話の確定の前に送った発話は、まだ engine に送っていなくても、控えの末尾に入っている。
/// 呼び手は控えを `ReplayStart` 〜 `ReplayEnd` で配って画面を作り直すので、控えに無い発話は画面から消える。
/// 設定の当て直しを待っている間（確定の後、発話を送る前）に控えを取る場面で確かめる。
#[tokio::test]
async fn prompts_submitted_before_they_are_sent_appear_in_history() {
    let script = Script {
        replay: vec![user_text("前の質問"), agent_text("前の答え")],
        config: config(),
        config_hang: true,
        turns: [Turn {
            updates: vec![agent_text("新しい答え")],
            ..Turn::default()
        }]
        .into(),
        ..Script::default()
    };
    let mut f = start(
        vec![script],
        HostOptions {
            config_intent: vec![("model".into(), "b".into())],
            config_timeout: Duration::from_millis(300),
            ..resume("s-1")
        },
    );
    f.host.submit("確定の前に送った", &[]).unwrap();
    let (history, _later) = f.host.attach().await.unwrap();
    assert_eq!(
        history.events,
        [user("前の質問"), msg("前の答え"), user("確定の前に送った")],
        "まだ送っていない発話も、待ちの順で末尾に入る"
    );
    assert!(history.in_flight, "これから turn が走る");
    assert_eq!(
        f.params_of("session/prompt").len(),
        0,
        "この時点ではまだ送っていない"
    );

    // 送った後は「待ち」から「控え」へ移る。二重にならない
    f.until_turn_end().await;
    let history = f.host.history().await.unwrap();
    assert_eq!(
        history.events,
        [
            user("前の質問"),
            msg("前の答え"),
            user("確定の前に送った"),
            msg("新しい答え")
        ]
    );
    assert!(!history.in_flight);
}

/// turn の最中に積まれた発話も同じ。今の turn の途中の本文の後ろに並ぶ。
/// 中断で捨てた分は、控えから消える。
#[tokio::test]
async fn prompts_queued_during_a_turn_appear_in_history_until_dropped() {
    let turn = Turn {
        updates: vec![agent_text("途中")],
        wait_cancel: true,
        ..Turn::default()
    };
    let mut f = start(
        vec![Script {
            turns: [turn].into(),
            ..Script::default()
        }],
        HostOptions::default(),
    );
    f.host.submit("first", &[]).unwrap();
    f.until(|e| matches!(e, E::MessageChunk { .. })).await;
    f.host.submit("待ち 1", &[]).unwrap();
    f.host.submit("待ち 2", &[]).unwrap();
    let history = f.host.history().await.unwrap();
    assert_eq!(
        history.events,
        [user("first"), msg("途中"), user("待ち 1"), user("待ち 2")]
    );
    assert!(history.in_flight);

    f.host.interrupt().unwrap();
    f.until_turn_end().await;
    let history = f.host.history().await.unwrap();
    assert_eq!(history.events, [user("first"), msg("途中")]);
    assert!(!history.in_flight);
}

/// 設定の当て直しが無くても同じ。確定の前に送った発話は、控えに 1 回だけ出る
/// （待ちとして末尾に入った後、送られて控えに移っても、2 回にならない）。
#[tokio::test]
async fn a_prompt_never_appears_twice_across_attach_calls() {
    let script = Script {
        replay: vec![user_text("前の質問"), agent_text("前の答え")],
        turns: [
            Turn {
                updates: vec![agent_text("答え 1")],
                delay: Duration::from_millis(100),
                ..Turn::default()
            },
            // 2 つ目の turn は、中断するまで終わらない（確認の間に全部終わってしまわないように）
            Turn {
                updates: vec![agent_text("答え 2")],
                wait_cancel: true,
                ..Turn::default()
            },
        ]
        .into(),
        ..Script::default()
    };
    let mut f = start(vec![script], resume("s-1"));
    f.host.submit("一", &[]).unwrap();
    f.host.submit("二", &[]).unwrap();
    let count = |events: &[E], text: &str| events.iter().filter(|e| **e == user(text)).count();
    // 確定の直後・1 つ目の turn の最中・全部終わった後のどこで取っても、各発話は 1 回ずつ
    for _ in 0..3 {
        let history = f.host.history().await.unwrap();
        assert_eq!(
            (count(&history.events, "一"), count(&history.events, "二")),
            (1, 1),
            "{:?}",
            history.events
        );
        assert!(history.in_flight);
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
    // 1 つ目の turn の終わりを待ち、2 つ目の turn の本文が出てから、2 つ目を終わらせる
    f.until_turn_end().await;
    f.until(|e| matches!(e, E::MessageChunk { .. })).await;
    let history = f.host.history().await.unwrap();
    assert_eq!(
        (count(&history.events, "一"), count(&history.events, "二")),
        (1, 1),
        "{:?}",
        history.events
    );
    f.host.interrupt().unwrap();
    f.until_turn_end().await;
    let history = f.host.history().await.unwrap();
    assert_eq!(
        history.events,
        [
            user("前の質問"),
            msg("前の答え"),
            user("一"),
            msg("答え 1"),
            user("二"),
            msg("答え 2")
        ]
    );
    assert!(!history.in_flight);
}

/// 中断より後に送った発話は、待ちに残る（中断で消すのは、それより前の待ちだけ）。
#[tokio::test]
async fn prompts_submitted_after_an_interrupt_stay_pending() {
    let turns = [
        Turn {
            updates: vec![agent_text("途中")],
            wait_cancel: true,
            ..Turn::default()
        },
        Turn {
            updates: vec![agent_text("次")],
            ..Turn::default()
        },
    ];
    let mut f = start(
        vec![Script {
            turns: turns.into(),
            ..Script::default()
        }],
        HostOptions::default(),
    );
    f.host.submit("first", &[]).unwrap();
    f.until(|e| matches!(e, E::MessageChunk { .. })).await;
    f.host.submit("捨てられる", &[]).unwrap();
    f.host.interrupt().unwrap();
    f.host.submit("中断の後", &[]).unwrap();
    f.until_turn_end().await;
    f.until_turn_end().await;
    assert_eq!(
        f.host.history().await.unwrap().events,
        [user("first"), msg("途中"), user("中断の後"), msg("次")]
    );
}

/// 中断したら、待たせていた発話も捨てる（止めたのに次の発話が走り出さない）。
/// 捨てた発話は送られず、控えにも入らない。その後の発話は普通に送れる。
#[tokio::test]
async fn interrupt_drops_queued_prompts() {
    let turns = [
        Turn {
            updates: vec![agent_text("1")],
            wait_cancel: true,
            ..Turn::default()
        },
        Turn {
            updates: vec![agent_text("次")],
            ..Turn::default()
        },
    ];
    let mut f = start(
        vec![Script {
            turns: turns.into(),
            ..Script::default()
        }],
        HostOptions::default(),
    );
    f.host.submit("first", &[]).unwrap();
    f.host.submit("捨てられる 1", &[]).unwrap();
    f.host.submit("捨てられる 2", &[]).unwrap();
    f.until(|e| matches!(e, E::MessageChunk { .. })).await;
    f.host.interrupt().unwrap();
    f.until_turn_end().await;

    // 待たせていた発話が走り出さないこと: 次に送った発話が 2 つ目の prompt になる
    f.host.submit("after", &[]).unwrap();
    let events = f.until_turn_end().await;
    assert!(events.contains(&msg("次")), "{events:?}");
    let prompts: Vec<_> = f
        .params_of("session/prompt")
        .iter()
        .map(|p| {
            p["prompt"][0]["text"]
                .as_str()
                .unwrap_or_default()
                .to_string()
        })
        .collect();
    assert_eq!(prompts, ["first", "after"]);
    assert_eq!(
        f.host.history().await.unwrap().events,
        [user("first"), msg("1"), user("after"), msg("次")],
        "捨てた発話は控えに入らない"
    );
}

/// 中断（`session/cancel`）に engine が答えない時（agy が thinking のまま 3000 秒固まった、
/// 2026-11-24 mako の報告）は、待ち切り（既定 3 秒）で engine を止め、`TurnCompleted` で turn を閉じる。
/// 止めたのに「応答中」のまま残り、次の発話も送れなくなる、を起こさない。
/// 閉じる順は `TurnCompleted` → `EngineExited`。`TurnCompleted` は host が終了した後に出す。
/// ⚠️ current_thread の runtime なので、`TurnCompleted` を host の終了より前（await を挟まない所）へ
/// 動かしても、ここの「その時点で終了している」は赤にならない（並びはコードで守っている）。
#[tokio::test(start_paused = true)]
async fn unanswered_interrupt_closes_the_turn_and_stops_the_engine() {
    let turn = Turn {
        updates: vec![agent_text("考え中")],
        hang: true,
        ..Turn::default()
    };
    let mut f = start(
        vec![Script {
            turns: [turn].into(),
            ..Script::default()
        }],
        HostOptions::default(),
    );
    f.host.submit("長い仕事", &[]).unwrap();
    f.until(|e| matches!(e, E::MessageChunk { .. })).await;
    let interrupted = tokio::time::Instant::now();
    f.host.interrupt().unwrap();
    // 最初に来る終わりの印が TurnCompleted（`EngineExited` の前に turn を閉じる）。
    let events = f
        .until(|e| matches!(e, E::TurnCompleted { .. } | E::EngineExited { .. }))
        .await;

    let waited = interrupted.elapsed();
    assert!(
        waited >= Duration::from_secs(3) && waited < Duration::from_secs(4),
        "既定の待ち切りは 3 秒: {waited:?}"
    );
    assert!(
        matches!(events.last(), Some(E::TurnCompleted { session_id, .. }) if session_id == "new-1"),
        "`EngineExited` の前に turn を閉じる: {events:?}"
    );
    // TurnCompleted を受けた時点で host はもう終了している。それを見て送った次の発話は Err になり、
    // 固まった engine に積まれて黙って失われない（呼び手は Err を見て作り直す）。
    assert!(
        f.host.is_finished(),
        "TurnCompleted の時点で host は終了している"
    );
    assert!(
        f.host.submit("次", &[]).is_err(),
        "turn の終わりを見て送った発話は Err"
    );
    let rest = f.until(|e| matches!(e, E::EngineExited { .. })).await;
    assert!(
        matches!(rest.as_slice(), [E::EngineExited { message }] if message.contains("session/cancel")),
        "待ちの発話が無ければ、続くのは理由つきの終了 1 件だけ: {rest:?}"
    );
    assert_eq!(f.params_of("session/cancel").len(), 1);
    assert_eq!(f.shutdowns.load(Ordering::SeqCst), 1, "process を止める");
    assert!(
        matches!(f.host.history().await, Err(HostError::Dead(_))),
        "終了した host の控えは Dead"
    );
}

/// 期限の待ちの間に受け取った発話（中断の後に送られた分）は送られずに終わる。黙って捨てずに、
/// turn を閉じた後、`EngineExited` の前に `Error` で件数を知らせる。
#[tokio::test(start_paused = true)]
async fn prompts_submitted_while_waiting_for_the_cancel_are_reported() {
    let turn = Turn {
        updates: vec![agent_text("考え中")],
        hang: true,
        ..Turn::default()
    };
    let mut f = start(
        vec![Script {
            turns: [turn].into(),
            ..Script::default()
        }],
        HostOptions::default(),
    );
    f.host.submit("長い仕事", &[]).unwrap();
    f.until(|e| matches!(e, E::MessageChunk { .. })).await;
    f.host.interrupt().unwrap();
    f.host.submit("中断の後の発話", &[]).unwrap();
    let events = f.until(|e| matches!(e, E::EngineExited { .. })).await;

    let n = events.len();
    assert!(n >= 3, "{events:?}");
    assert!(
        matches!(
            &events[n - 3..],
            [
                E::TurnCompleted { .. },
                E::Error { message },
                E::EngineExited { .. },
            ] if message.contains("1 件")
        ),
        "turn を閉じる → 送られなかった件数 → 終了: {events:?}"
    );
    assert_eq!(
        f.params_of("session/prompt").len(),
        1,
        "中断の後の発話は送らない"
    );
}

/// 待ち切りは呼び手が決められる。数え始めは最初の中断で、中断を重ねても延ばさない
/// （「止まらないので停止を連打する」で、いつまでも止まらない、を起こさない）。
#[tokio::test(start_paused = true)]
async fn pressing_interrupt_again_does_not_extend_the_deadline() {
    let turn = Turn {
        updates: vec![agent_text("考え中")],
        hang: true,
        ..Turn::default()
    };
    let mut f = start(
        vec![Script {
            turns: [turn].into(),
            ..Script::default()
        }],
        HostOptions {
            cancel_grace: Duration::from_secs(1),
            ..HostOptions::default()
        },
    );
    f.host.submit("長い仕事", &[]).unwrap();
    f.until(|e| matches!(e, E::MessageChunk { .. })).await;
    let interrupted = tokio::time::Instant::now();
    f.host.interrupt().unwrap();
    tokio::time::sleep(Duration::from_millis(600)).await;
    f.host.interrupt().unwrap();
    f.until(|e| matches!(e, E::EngineExited { .. })).await;

    let waited = interrupted.elapsed();
    assert!(
        waited >= Duration::from_secs(1) && waited < Duration::from_millis(1600),
        "最初の中断から 1 秒で止める: {waited:?}"
    );
}

/// 中断に答えた turn の後は、待ち切りを次の turn へ持ち越さない（待ち切りより長い turn を止めない）。
#[tokio::test(start_paused = true)]
async fn answered_interrupt_does_not_carry_the_deadline_into_the_next_turn() {
    let turns = [
        Turn {
            updates: vec![agent_text("1")],
            wait_cancel: true,
            ..Turn::default()
        },
        Turn {
            updates: vec![agent_text("2")],
            delay: Duration::from_secs(4),
            ..Turn::default()
        },
    ];
    let mut f = start(
        vec![Script {
            turns: turns.into(),
            ..Script::default()
        }],
        HostOptions::default(),
    );
    f.host.submit("first", &[]).unwrap();
    f.until(|e| matches!(e, E::MessageChunk { .. })).await;
    f.host.interrupt().unwrap();
    f.until_turn_end().await;

    f.host.submit("second", &[]).unwrap();
    let started = tokio::time::Instant::now();
    let events = f.until_turn_end().await;
    assert!(events.contains(&msg("2")), "{events:?}");
    // 持ち越した期限（3 秒）で切られていたら、turn の終わりは 3 秒で来る。
    assert!(
        started.elapsed() >= Duration::from_secs(4),
        "turn の終わりは engine が 4 秒後に出したもの: {:?}",
        started.elapsed()
    );
    assert!(!f.host.is_finished());
}

/// opencode は load で、tool を `tool_call`（pending）と `tool_call_update` の 2 段で流す
/// （agy / grok は結果まで入った 1 件）。控えでは 1 組の `ToolCall` + `ToolCallUpdate` になる。
#[tokio::test]
async fn load_stream_with_pending_tool_call_then_update_is_one_pair() {
    let script = Script {
        replay: vec![
            user_text("file を作って"),
            json!({"sessionUpdate": "tool_call", "toolCallId": "t1", "status": "pending", "kind": "edit",
                   "name": "write", "title": "write hello.txt", "locations": [{"path": "/w/hello.txt"}],
                   "rawInput": {"path": "hello.txt"}}),
            json!({"sessionUpdate": "tool_call_update", "toolCallId": "t1", "status": "completed",
                   "locations": [{"path": "/w/hello.txt"}], "rawOutput": {"ok": true},
                   "content": [{"type": "content", "content": {"type": "text", "text": "wrote"}}]}),
            agent_text("作りました"),
        ],
        ..Script::default()
    };
    let f = start(vec![script], resume("s-1"));
    assert_eq!(
        f.host.history().await.unwrap().events,
        [
            user("file を作って"),
            E::ToolCall {
                id: "t1".into(),
                name: "write hello.txt".into(),
                input: json!({"path": "hello.txt"}),
            },
            E::ToolCallUpdate {
                tool_use_id: "t1".into(),
                content: "wrote".into(),
                is_error: false,
            },
            msg("作りました"),
        ]
    );
}

/// 会話が確定する前に接続が切れたら、確定の失敗として返す（確定の後の終了とは分ける）。
/// 切れ方（EOF が先か、書き込みの失敗が先か）は OS と時機で変わる。
#[tokio::test]
async fn connection_lost_before_establish_is_an_establish_error() {
    for _ in 0..20 {
        let f = start(
            vec![Script {
                gone: true,
                ..Script::default()
            }],
            HostOptions::default(),
        );
        let error = tokio::time::timeout(WAIT, f.host.history())
            .await
            .unwrap()
            .unwrap_err();
        assert!(matches!(error, HostError::Establish(_)), "{error:?}");
    }
}

/// 書き込みが必ず `Broken pipe` になり、何も読めない接続（initialize を読む前に終了した engine を、
/// 時機に頼らずに再現する。Linux の CI では実 process でこの切れ方になった）。
struct BrokenPipe;

impl futures::AsyncWrite for BrokenPipe {
    fn poll_write(
        self: std::pin::Pin<&mut Self>,
        _: &mut std::task::Context<'_>,
        _: &[u8],
    ) -> std::task::Poll<std::io::Result<usize>> {
        std::task::Poll::Ready(Err(std::io::ErrorKind::BrokenPipe.into()))
    }
    fn poll_flush(
        self: std::pin::Pin<&mut Self>,
        _: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::task::Poll::Ready(Err(std::io::ErrorKind::BrokenPipe.into()))
    }
    fn poll_close(
        self: std::pin::Pin<&mut Self>,
        _: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::task::Poll::Ready(Ok(()))
    }
}

impl futures::AsyncRead for BrokenPipe {
    fn poll_read(
        self: std::pin::Pin<&mut Self>,
        _: &mut std::task::Context<'_>,
        _: &mut [u8],
    ) -> std::task::Poll<std::io::Result<usize>> {
        std::task::Poll::Pending
    }
}

struct BrokenPipeConnector;

impl Connector for BrokenPipeConnector {
    type Transport = agent_client_protocol::ByteStreams<BrokenPipe, BrokenPipe>;
    fn connect(&mut self) -> Result<Self::Transport, String> {
        Ok(agent_client_protocol::ByteStreams::new(
            BrokenPipe, BrokenPipe,
        ))
    }
    fn stderr_tail(&self) -> String {
        "engine の最後の言葉".to_string()
    }
}

/// 確定の前に書き込みが失敗して接続が切れても、確定の失敗として返す。stderr の末尾も付く。
#[tokio::test]
async fn write_failure_before_establish_is_an_establish_error() {
    let host = AcpClientHost::spawn_with(
        BrokenPipeConnector,
        PathBuf::from("/work"),
        HostOptions::default(),
    )
    .expect("起動");
    let error = tokio::time::timeout(WAIT, host.history())
        .await
        .unwrap()
        .unwrap_err();
    assert!(
        matches!(&error, HostError::Establish(m) if m.contains("engine の最後の言葉")),
        "{error:?}"
    );
}

/// process を持たない connector の pid は None。持つなら、立て直しで新しい pid に替わる。
#[tokio::test]
async fn pid_follows_the_current_connection() {
    let f = start(vec![Script::default()], HostOptions::default());
    f.host.history().await.unwrap();
    assert_eq!(f.host.pid(), None);

    let mut f = start_with_pid(
        vec![Script::default(), Script::default()],
        HostOptions::default(),
        Some(100),
    );
    assert_eq!(f.host.pid(), Some(101), "起動した時点で読める");
    f.until(|e| matches!(e, E::SessionInit { .. })).await;
    f.host.restart().await.unwrap();
    assert_eq!(f.host.pid(), Some(102));
    f.host.stop();
    tokio::time::timeout(WAIT, async {
        while f.host.pid().is_some() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("止めたら pid は None");
}

/// 同じ `messageId` の `user_message_chunk` が続いたら 1 つの発話にする（opencode）。
#[tokio::test]
async fn user_chunks_sharing_a_message_id_form_one_history_message() {
    let user_chunk = |id: &str, text: &str| {
        json!({"sessionUpdate": "user_message_chunk", "messageId": id,
               "content": {"type": "text", "text": text}})
    };
    let script = Script {
        replay: vec![
            user_chunk("m1", "he"),
            user_chunk("m1", "llo"),
            agent_text("答え"),
            user_chunk("m2", "x"),
            user_text("y"),
        ],
        ..Script::default()
    };
    let f = start(vec![script], resume("s-1"));
    assert_eq!(
        f.host.history().await.unwrap().events,
        [user("hello"), msg("答え"), user("x"), user("y")]
    );
}

#[cfg(unix)]
mod process {
    use super::*;
    use agent_chat_acp::LaunchContext;

    fn sh(script: &str) -> LaunchContext {
        LaunchContext {
            program: PathBuf::from("/bin/sh"),
            args: vec!["-c".into(), script.into()],
            cwd: std::env::temp_dir(),
            env: vec![("ACP_TEST_ADDED".into(), "yes".into())],
            env_remove: vec!["ACP_TEST_REMOVED".into()],
        }
    }

    #[tokio::test]
    async fn missing_program_is_a_spawn_error() {
        let launch = LaunchContext {
            program: PathBuf::from("/no/such/acp-engine"),
            ..sh("")
        };
        let error = AcpClientHost::spawn(launch, HostOptions::default())
            .err()
            .expect("起動の失敗");
        assert!(
            matches!(&error, HostError::Spawn(m) if m.contains("/no/such/acp-engine")),
            "{error:?}"
        );
    }

    /// engine がすぐ終了したら、stderr の末尾を添えて知らせる。cwd と env も渡っている。
    #[tokio::test]
    async fn early_exit_reports_stderr_tail_with_launch_context() {
        // SAFETY: この test だけが触る名前。子 process に継承されないことを確かめるために置く。
        unsafe { std::env::set_var("ACP_TEST_REMOVED", "leak") };
        let host = AcpClientHost::spawn(
            sh("echo \"cwd=$(pwd -P) added=$ACP_TEST_ADDED removed=${ACP_TEST_REMOVED:-none}\" >&2; exit 3"),
            HostOptions::default(),
        )
        .expect("起動");
        let mut events = host.subscribe();
        let error = tokio::time::timeout(WAIT, host.history())
            .await
            .unwrap()
            .unwrap_err();
        let HostError::Establish(message) = &error else {
            panic!("{error:?}")
        };
        let cwd = std::env::temp_dir().canonicalize().unwrap();
        assert!(
            message.contains(&format!("cwd={}", cwd.display())),
            "{message}"
        );
        assert!(message.contains("added=yes removed=none"), "{message}");
        // 確定の失敗は、理由を Error で出してから EngineExited
        let first = tokio::time::timeout(WAIT, events.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(first, E::Error { .. }), "{first:?}");
        let second = tokio::time::timeout(WAIT, events.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(second, E::EngineExited { .. }), "{second:?}");
    }

    /// pid は起動した child のもの。engine が終了したら None。
    #[tokio::test]
    async fn pid_is_the_child_process_and_clears_on_exit() {
        let lines = Arc::new(Mutex::new(Vec::<String>::new()));
        let sink = Arc::clone(&lines);
        let host = AcpClientHost::spawn(
            sh("echo \"pid=$$\" >&2; read line; exit 0"),
            HostOptions {
                on_stderr: Arc::new(move |line| sink.lock().unwrap().push(line.to_string())),
                ..HostOptions::default()
            },
        )
        .expect("起動");
        let pid = host.pid().expect("起動した時点で pid が読める");
        tokio::time::timeout(WAIT, async {
            while lines.lock().unwrap().is_empty() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("stderr の行");
        assert_eq!(*lines.lock().unwrap(), [format!("pid={pid}")]);
        // initialize の行を読んだ sh が終了する
        assert!(
            tokio::time::timeout(WAIT, host.history())
                .await
                .unwrap()
                .is_err()
        );
        assert_eq!(host.pid(), None);
    }

    /// stderr は 1 行ごとに呼び手に渡す。空行は渡さず、UTF-8 でない byte は置き換える。
    /// 改行で終わらない最後の行も渡す。終了の文に付ける末尾は今までどおり。
    #[tokio::test]
    async fn stderr_lines_reach_the_caller() {
        let lines = Arc::new(Mutex::new(Vec::<String>::new()));
        let sink = Arc::clone(&lines);
        let host = AcpClientHost::spawn(
            sh("printf 'one\\n\\n  two\\r\\n\\377x\\nlast' >&2; exit 3"),
            HostOptions {
                on_stderr: Arc::new(move |line| sink.lock().unwrap().push(line.to_string())),
                ..HostOptions::default()
            },
        )
        .expect("起動");
        let error = tokio::time::timeout(WAIT, host.history())
            .await
            .unwrap()
            .unwrap_err();
        tokio::time::timeout(WAIT, async {
            while lines.lock().unwrap().len() < 4 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("stderr の行: {:?}", lines.lock().unwrap()));
        assert_eq!(
            *lines.lock().unwrap(),
            ["one", "  two", "\u{FFFD}x", "last"]
        );
        assert!(
            matches!(&error, HostError::Establish(m) if m.contains("last")),
            "{error:?}"
        );
    }

    /// 立て直しの後、前の process が遅れて書いた stderr は、新しい process の分に混ざらない。
    /// 前の process の孫が stderr を握ったまま、親が止められた後に書く場面で確かめる。
    #[tokio::test]
    async fn stderr_of_the_previous_process_does_not_leak_into_the_next() {
        use agent_chat_acp::ProcessConnector;
        let marker = std::env::temp_dir().join(format!("acp-stderr-leak-{}", std::process::id()));
        let _ = std::fs::remove_file(&marker);
        let script = format!(
            "if [ -e '{m}' ]; then echo from-new >&2; exec sleep 30; \
             else : > '{m}'; (sleep 0.3; echo late-from-old >&2) & exec sleep 30; fi",
            m = marker.display()
        );
        let lines = Arc::new(Mutex::new(Vec::<String>::new()));
        let sink = Arc::clone(&lines);
        let mut connector = ProcessConnector::new(sh(&script)).on_stderr(Arc::new(move |line| {
            sink.lock().unwrap().push(line.to_string())
        }));

        let old = connector.connect().expect("1 つ目");
        // 1 つ目が動き出して孫を起こすまで待つ（すぐ止めると、script が走る前に終わる）
        tokio::time::timeout(WAIT, async {
            while !marker.exists() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("1 つ目の process が動き出す");
        tokio::time::sleep(Duration::from_millis(50)).await;
        connector.shutdown();
        drop(old);
        let new = connector.connect().expect("2 つ目");
        tokio::time::sleep(Duration::from_millis(800)).await;

        assert_eq!(connector.stderr_tail(), "from-new");
        assert_eq!(*lines.lock().unwrap(), ["from-new"]);
        connector.shutdown();
        drop(new);
        let _ = std::fs::remove_file(&marker);
    }

    fn alive(pid: u32) -> bool {
        std::process::Command::new("kill")
            .args(["-0", &pid.to_string()])
            .stderr(std::process::Stdio::null())
            .status()
            .is_ok_and(|status| status.success())
    }

    /// 実 process でも、会話の確定を待っている最中の `stop()` と drop は process をすぐ止める。
    #[tokio::test]
    async fn stop_and_drop_before_establish_kill_the_real_process() {
        for by_drop in [false, true] {
            // ACP を話さない process。確定の上限（30 秒）まで待たされる相手
            let host =
                AcpClientHost::spawn(sh("exec sleep 30"), HostOptions::default()).expect("起動");
            let pid = host.pid().expect("pid");
            tokio::time::sleep(Duration::from_millis(50)).await;
            assert!(alive(pid), "止める前は生きている");
            if by_drop {
                drop(host);
            } else {
                host.stop();
            }
            tokio::time::timeout(Duration::from_secs(2), async {
                while alive(pid) {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .unwrap_or_else(|_| panic!("process {pid} が残っている（drop={by_drop}）"));
        }
    }
}

/// 設定の当て直しに engine が答えなくても、会話は使える。確定の上限には数えない。
#[tokio::test]
async fn unanswered_config_reapply_does_not_stop_the_host() {
    let script = Script {
        config: config(),
        config_hang: true,
        turns: [Turn {
            updates: vec![agent_text("ok")],
            ..Turn::default()
        }]
        .into(),
        ..Script::default()
    };
    let mut f = start(
        vec![script],
        HostOptions {
            // 当て直しの打ち切りの方が、確定の上限より長い
            establish_timeout: Duration::from_millis(100),
            config_timeout: Duration::from_millis(300),
            config_intent: vec![
                ("model".into(), "b".into()),
                ("thought_level".into(), "high".into()),
            ],
            ..HostOptions::default()
        },
    );
    f.host.submit("hi", &[]).unwrap();
    let events = f.until_turn_end().await;
    assert!(
        events.contains(&msg("ok")),
        "打ち切った後に発話を送る: {events:?}"
    );
    assert!(
        !events.iter().any(|e| matches!(e, E::EngineExited { .. })),
        "{events:?}"
    );
    let view = f.host.config_view().unwrap();
    assert!(view.error.is_some(), "打ち切ったことを残す");
    assert_eq!(view.options[0].current_value, "a");
    assert_eq!(
        f.params_of("session/set_config_option").len(),
        1,
        "答えが無ければ、残りの軸は送らずに打ち切る"
    );
}

// Spec: mem_1ChUb85e8Zxt8vYkyUonFe
#[tokio::test]
async fn stabilized_capabilities_are_advertised() {
    let mut f = start(vec![Script::default()], HostOptions::default());
    f.until(|e| matches!(e, E::SessionInit { .. })).await;
    let log = f.log.lock().unwrap();
    let init = &log.iter().find(|(m, _)| m == "initialize").unwrap().1;
    assert_eq!(
        init["clientCapabilities"]["elicitation"],
        json!({"form": {}})
    );
    assert_eq!(
        init["clientCapabilities"]["session"],
        json!({"notices": {}, "compaction": {}})
    );
    assert_eq!(init["clientCapabilities"]["plan"], json!({}));
    assert_eq!(init["clientInfo"]["name"], "agent-chat-acp");
}

#[tokio::test]
async fn first_session_init_includes_delayed_new_commands() {
    let mut f = start(
        vec![Script {
            after_new: vec![
                json!({"sessionUpdate":"available_commands_update","availableCommands":[{"name":"plan","description":"Plan"}]}),
            ],
            ..Default::default()
        }],
        HostOptions::default(),
    );
    let events = f.until(|e| matches!(e, E::SessionInit { .. })).await;
    let E::SessionInit { slash_commands, .. } = events.last().unwrap() else {
        unreachable!()
    };
    assert_eq!(slash_commands, &["plan"]);
}

#[tokio::test]
async fn first_session_init_includes_initialize_meta_commands() {
    let mut f = start(
        vec![Script {
            init_meta: json!({"availableCommands":[{"name":"help","description":"Help"}]}),
            ..Default::default()
        }],
        HostOptions::default(),
    );
    let events = f.until(|e| matches!(e, E::SessionInit { .. })).await;
    let E::SessionInit { slash_commands, .. } = events.last().unwrap() else {
        unreachable!()
    };
    assert_eq!(slash_commands, &["help"]);
}

#[tokio::test]
async fn elicitation_emits_question_without_history() {
    let mut f = start(vec![Script { turns: vec![Turn { elicitation: Some(json!({"mode":"form","message":"Choose","requestedSchema":{"type":"object","properties":{"color":{"type":"string","enum":["red","blue"]}}}})), ..Default::default() }].into(), ..Default::default() }], HostOptions::default());
    f.until(|e| matches!(e, E::SessionInit { .. })).await;
    f.host.submit("question", &[]).unwrap();
    f.until(|e| matches!(e, E::Question { .. })).await;
    assert!(
        !f.host
            .history()
            .await
            .unwrap()
            .events
            .iter()
            .any(|e| matches!(e, E::Question { .. }))
    );
}

#[tokio::test]
async fn first_session_init_preserves_direct_response_commands() {
    let mut f = start(
        vec![Script {
            new_commands: Some(json!([{"name":"direct","description":"Direct"}])),
            ..Default::default()
        }],
        HostOptions::default(),
    );
    let events = f.until(|e| matches!(e, E::SessionInit { .. })).await;
    let E::SessionInit { slash_commands, .. } = events.last().unwrap() else {
        unreachable!()
    };
    assert_eq!(slash_commands, &["direct"]);
}

fn form_turn() -> Turn {
    Turn {
        elicitation: Some(
            json!({"mode":"form","message":"Choose", "requestedSchema":{"type":"object","properties":{"color":{"type":"string","enum":["red","blue"]}}}}),
        ),
        ..Default::default()
    }
}

#[tokio::test]
async fn elicitation_accept_cancel_and_unknown_id() {
    for cancel in [false, true] {
        let mut f = start(
            vec![Script {
                turns: vec![form_turn()].into(),
                ..Default::default()
            }],
            HostOptions::default(),
        );
        f.until(|e| matches!(e, E::SessionInit { .. })).await;
        f.host.submit("ask", &[]).unwrap();
        let events = f.until(|e| matches!(e, E::Question { .. })).await;
        let E::Question {
            request_id,
            questions,
        } = events.last().unwrap()
        else {
            unreachable!()
        };
        let answers = json!({questions[0].question.clone():"blue"});
        f.host
            .respond_permission(request_id, Some(answers), cancel)
            .await
            .unwrap();
        let rest = f.until_turn_end().await;
        assert!(
            !rest
                .iter()
                .any(|e| matches!(e, E::PermissionCancelled { .. })),
            "答えた質問は打ち切りとして知らせない: {rest:?}"
        );
        assert!(
            f.host
                .respond_permission(request_id, None, true)
                .await
                .is_err()
        );
        let log = f.log.lock().unwrap();
        let response = &log
            .iter()
            .find(|(m, _)| m == "permission_response")
            .unwrap()
            .1;
        assert_eq!(
            response["result"]["action"],
            if cancel { "cancel" } else { "accept" }
        );
        if !cancel {
            assert_eq!(response["result"]["content"], json!({"color":"blue"}));
        } else {
            assert!(response["result"].get("content").is_none());
        }
    }
}

#[tokio::test]
async fn interrupt_cancels_pending_elicitation() {
    let mut f = start(
        vec![Script {
            turns: vec![form_turn()].into(),
            ..Default::default()
        }],
        HostOptions::default(),
    );
    f.until(|e| matches!(e, E::SessionInit { .. })).await;
    f.host.submit("ask", &[]).unwrap();
    let asked = f.until(|e| matches!(e, E::Question { .. })).await;
    let Some(E::Question { request_id, .. }) = asked.last() else {
        unreachable!()
    };
    f.host.interrupt().unwrap();
    let events = f.until_turn_end().await;
    // 打ち切った質問は id ごとに知らせる（UI が答え先の無いカードを閉じるため）
    assert!(
        events.contains(&E::PermissionCancelled {
            request_id: request_id.clone()
        }),
        "{events:?}"
    );
    let log = f.log.lock().unwrap();
    let response = &log
        .iter()
        .find(|(m, _)| m == "permission_response")
        .unwrap()
        .1;
    assert_eq!(response["result"], json!({"action":"cancel"}));
}

/// 止めた時も、答えていない質問を id ごとに知らせる（`stop()` は `EngineExited` を出さないので、
/// これが無いと UI のカードが答え先の無いまま残る。santa round 3）。
#[tokio::test]
async fn stop_announces_cancelled_elicitation() {
    let mut f = start(
        vec![Script {
            turns: vec![form_turn()].into(),
            ..Default::default()
        }],
        HostOptions::default(),
    );
    f.until(|e| matches!(e, E::SessionInit { .. })).await;
    f.host.submit("ask", &[]).unwrap();
    let asked = f.until(|e| matches!(e, E::Question { .. })).await;
    let Some(E::Question { request_id, .. }) = asked.last() else {
        unreachable!()
    };
    let request_id = request_id.clone();
    f.host.stop();
    f.until(|e| {
        *e == E::PermissionCancelled {
            request_id: request_id.clone(),
        }
    })
    .await;
}

#[tokio::test]
async fn turn_end_cancels_unanswered_elicitation() {
    let mut f = start(
        vec![Script {
            turns: vec![Turn {
                finish_after_elicitation: true,
                ..form_turn()
            }]
            .into(),
            ..Default::default()
        }],
        HostOptions::default(),
    );
    f.until(|e| matches!(e, E::SessionInit { .. })).await;
    f.host.submit("ask", &[]).unwrap();
    let events = f.until_turn_end().await;
    let request_id = events
        .iter()
        .find_map(|e| {
            if let E::Question { request_id, .. } = e {
                Some(request_id.clone())
            } else {
                None
            }
        })
        .unwrap();
    // turn の終わりで打ち切った質問を、turn の終わりより前に知らせる
    let cancelled = events.iter().position(|e| {
        *e == E::PermissionCancelled {
            request_id: request_id.clone(),
        }
    });
    let ended = events
        .iter()
        .position(|e| matches!(e, E::TurnCompleted { .. }));
    assert!(
        matches!((cancelled, ended), (Some(c), Some(t)) if c < t),
        "{events:?}"
    );
    assert!(
        f.host
            .respond_permission(&request_id, None, true)
            .await
            .is_err()
    );
    tokio::time::timeout(WAIT, async {
        loop {
            if f.log
                .lock()
                .unwrap()
                .iter()
                .any(|(m, v)| m == "permission_response" && v["result"]["action"] == "cancel")
            {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn url_elicitation_returns_invalid_params() {
    let mut f = start(
        vec![Script {
            turns: vec![Turn {
                elicitation: Some(
                    json!({"mode":"url","message":"Login","url":"https://example.com"}),
                ),
                ..Default::default()
            }]
            .into(),
            ..Default::default()
        }],
        HostOptions::default(),
    );
    f.until(|e| matches!(e, E::SessionInit { .. })).await;
    f.host.submit("ask", &[]).unwrap();
    let events = f.until_turn_end().await;
    assert!(!events.iter().any(|e| matches!(e, E::Question { .. })));
    let log = f.log.lock().unwrap();
    assert_eq!(
        log.iter()
            .find(|(m, _)| m == "permission_response")
            .unwrap()
            .1["error"]["code"],
        -32602
    );
}

fn steer() -> HostOptions {
    HostOptions {
        steer: true,
        ..HostOptions::default()
    }
}

/// steer: turn の最中の発話は待たずに送る。engine が前の prompt を先に終えても（agy の
/// Superseded）turn は閉じず、最後の prompt の応答で `TurnCompleted` を 1 回だけ出す。
#[tokio::test]
async fn steer_sends_mid_turn_prompt_at_once_and_closes_the_turn_once() {
    let turns = [
        Turn {
            updates: vec![agent_text("1")],
            superseded_by_next: true,
            ..Turn::default()
        },
        Turn {
            updates: vec![agent_text("2")],
            delay: Duration::from_millis(100),
            ..Turn::default()
        },
    ];
    let mut f = start(
        vec![Script {
            turns: turns.into(),
            ..Script::default()
        }],
        steer(),
    );
    f.host.submit("first", &[]).unwrap();
    f.until(|e| matches!(e, E::MessageChunk { .. })).await;
    // 1 つ目の prompt は後の prompt が届くまで応答しない。ここで送られなければ待ち切れずに落ちる。
    f.host.submit("second", &[]).unwrap();
    let events = f.until_turn_end().await;
    assert!(
        events.contains(&msg("2")),
        "2 つ目の応答の後に閉じる: {events:?}"
    );
    assert_eq!(
        events
            .iter()
            .filter(|e| matches!(e, E::TurnCompleted { .. }))
            .count(),
        1
    );
    assert_eq!(f.params_of("session/prompt").len(), 2);
    // 1 つ目の応答で余計な TurnCompleted が後から出ていない。
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(f.events.try_recv().is_err(), "turn の終わりは 1 回だけ");
    assert_eq!(
        f.host.history().await.unwrap().events,
        [user("first"), msg("1"), user("second"), msg("2")]
    );
}

/// steer で 2 本の prompt がどちらも応答を待っている最中の中断は、`session/cancel` を 1 回だけ送り、
/// 2 本とも応答してから turn を 1 回閉じる。
#[tokio::test]
async fn steer_interrupt_closes_the_turn_after_every_prompt_answers() {
    let turns = [
        Turn {
            updates: vec![agent_text("1")],
            wait_cancel: true,
            ..Turn::default()
        },
        Turn {
            updates: vec![agent_text("2")],
            wait_cancel: true,
            ..Turn::default()
        },
    ];
    let mut f = start(
        vec![Script {
            turns: turns.into(),
            ..Script::default()
        }],
        steer(),
    );
    f.host.submit("first", &[]).unwrap();
    f.until(|e| *e == msg("1")).await;
    f.host.submit("second", &[]).unwrap();
    // どちらの prompt もまだ応答していない（中断を待っている）。
    let events = f.until(|e| *e == msg("2")).await;
    assert!(
        !events.iter().any(|e| matches!(e, E::TurnCompleted { .. })),
        "{events:?}"
    );
    assert_eq!(f.params_of("session/prompt").len(), 2);
    f.host.interrupt().unwrap();
    let events = f.until_turn_end().await;
    assert_eq!(
        events
            .iter()
            .filter(|e| matches!(e, E::TurnCompleted { .. }))
            .count(),
        1
    );
    assert_eq!(f.params_of("session/cancel").len(), 1);
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(f.events.try_recv().is_err(), "turn の終わりは 1 回だけ");
    // turn が閉じた後は、次の発話がふつうに 1 件の turn になる。
    f.host.submit("third", &[]).unwrap();
    f.until_turn_end().await;
    assert_eq!(f.params_of("session/prompt").len(), 3);
}

/// steer: 中断の後、engine が turn を閉じる前に送った発話は、待ちに戻して turn の終わりに送る。
/// 落ちるべき壊し方: 中断の待ち中も steer で送る — 後の prompt に中断の期限がかかったまま残り、
/// 期限（ここでは 300 ms）より長い普通の turn で engine が止められる（Abandoned）。
#[tokio::test]
async fn steer_waits_for_the_interrupted_turn_before_sending() {
    let turns = [
        Turn {
            updates: vec![agent_text("1")],
            wait_cancel: true,
            ..Turn::default()
        },
        Turn {
            updates: vec![agent_text("2")],
            delay: Duration::from_millis(600),
            ..Turn::default()
        },
    ];
    let mut f = start(
        vec![Script {
            turns: turns.into(),
            ..Script::default()
        }],
        HostOptions {
            steer: true,
            cancel_grace: Duration::from_millis(300),
            ..HostOptions::default()
        },
    );
    f.host.submit("first", &[]).unwrap();
    f.until(|e| *e == msg("1")).await;
    f.host.interrupt().unwrap();
    f.host.submit("second", &[]).unwrap();
    f.until_turn_end().await;
    let events = f.until_turn_end().await;
    assert!(events.contains(&msg("2")), "{events:?}");
    assert!(
        !events.iter().any(|e| matches!(e, E::EngineExited { .. })),
        "{events:?}"
    );
}

/// steer: 途中の応答（引き継がれた前の prompt）の失敗は `Notice` で知らせる。`Error` は受け手が
/// turn の終わりとして扱う（VP の GUI は停止ボタンを畳む）ので、turn の続いている間は出さない。
#[tokio::test]
async fn steer_reports_a_failed_superseded_prompt_without_ending_the_turn() {
    let turns = [
        Turn {
            updates: vec![agent_text("1")],
            superseded_by_next: true,
            error: true,
            ..Turn::default()
        },
        Turn {
            updates: vec![agent_text("2")],
            delay: Duration::from_millis(100),
            ..Turn::default()
        },
    ];
    let mut f = start(
        vec![Script {
            turns: turns.into(),
            ..Script::default()
        }],
        steer(),
    );
    f.host.submit("first", &[]).unwrap();
    f.until(|e| *e == msg("1")).await;
    f.host.submit("second", &[]).unwrap();
    let events = f.until_turn_end().await;
    assert!(
        !events.iter().any(|e| matches!(e, E::Error { .. })),
        "{events:?}"
    );
    assert!(
        events.iter().any(|e| matches!(e, E::Notice { .. })),
        "{events:?}"
    );
    assert!(events.contains(&msg("2")), "{events:?}");
}

// ---- agy の子（invoke_subagent）の追従 ----

/// test ごとの子の transcript の path（まだ作らない）。
fn subagent_transcript(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "agent-chat-acp-host-subagent-{}-{tag}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir.join("transcript.jsonl")
}

fn append_line(path: &std::path::Path, line: &Value) {
    use std::io::Write as _;
    let mut f = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .unwrap();
    writeln!(f, "{line}").unwrap();
}

/// 実測（agy 1.5.19）の形の `invoke_subagent` の呼び出しと、即座に返る起動の結果。
fn invoke_subagent_updates(id: &str, transcript: &std::path::Path) -> Vec<Value> {
    let text = format!(
        "Created the following subagent:\n{{\n  \"conversationId\": \"child-1\",\n  \"logAbsoluteUri\": \"file://{}\",\n  \"workspaceUris\": []\n}}\nThe subagent will send you a message when it has completed its task.",
        transcript.display()
    );
    vec![
        json!({"sessionUpdate": "tool_call", "toolCallId": id, "name": "invoke_subagent",
               "title": "Run invoke_subagent", "status": "in_progress",
               "rawInput": {"Prompt": "調べて", "Role": "Researcher", "TypeName": "purple-haze"}}),
        json!({"sessionUpdate": "tool_call_update", "toolCallId": id, "name": "invoke_subagent",
               "status": "completed",
               "content": [{"type": "content", "content": {"type": "text", "text": text}}]}),
    ]
}

fn child_plan_with_tool() -> Value {
    json!({"step_index": 4, "source": "MODEL", "type": "PLANNER_RESPONSE", "status": "DONE",
           "input_tokens": 100, "cache_read_tokens": 0, "output_tokens": 20, "thinking": "読む",
           "tool_calls": [{"name": "read_file", "args": {"Path": "\"/a\""}}]})
}

fn is_subagent_status(e: &E, want: &str) -> bool {
    matches!(e, E::SubagentTask { status, .. } if status == want)
}

/// 親の turn が子を待たずに閉じても、子は running のまま追い続ける。transcript の追記が
/// 子の発話として届き、send_message の結果で completed（summary 付き）になる。
#[tokio::test]
async fn invoke_subagent_is_followed_across_the_parent_turn() {
    let transcript = subagent_transcript("live");
    let mut updates = invoke_subagent_updates("s1", &transcript);
    updates.push(agent_text("起動しました"));
    let mut f = start(
        vec![Script {
            turns: [Turn {
                updates,
                ..Turn::default()
            }]
            .into(),
            ..Script::default()
        }],
        HostOptions::default(),
    );
    f.host.submit("調べさせて", &[]).unwrap();
    let events = f.until_turn_end().await;
    let i = events
        .iter()
        .position(|e| matches!(e, E::ToolCall { id, .. } if id == "s1"))
        .expect("ToolCall");
    assert!(
        matches!(&events[i + 1], E::SubagentTask { status, backgrounded: Some(true), description: Some(d), subagent_type: Some(t), .. }
            if status == "running" && d == "Researcher" && t == "purple-haze"),
        "{events:?}"
    );
    assert!(
        matches!(&events[i + 2], E::SubagentMessage { role: agent_chat_protocol::SubagentRole::Prompt, text, .. } if text == "調べて")
    );
    assert!(
        !events.iter().any(|e| is_subagent_status(e, "completed")),
        "親の turn の終わりでは閉じない: {events:?}"
    );

    // turn の後に子が進む
    append_line(&transcript, &child_plan_with_tool());
    let events = f.until(|e| is_subagent_status(e, "running")).await;
    assert!(
        events.iter().any(|e| matches!(e, E::SubagentMessage { parent_tool_use_id, role: agent_chat_protocol::SubagentRole::Thinking, text } if parent_tool_use_id == "s1" && text == "読む")),
        "{events:?}"
    );
    assert!(
        // 進捗の task も background・名前・種別を毎回運ぶ。途中で attach した受け手は起動の task を
        // 持たない（History は Subagent を控えない）ので、これが無いと Dock に出ない
        matches!(events.last(), Some(E::SubagentTask { tool_uses: Some(1), total_tokens: Some(120), last_tool_name: Some(n),
            backgrounded: Some(true), description: Some(d), subagent_type: Some(t), .. })
            if n == "read_file" && d == "Researcher" && t == "purple-haze"),
        "{events:?}"
    );

    append_line(
        &transcript,
        &json!({"step_index": 5, "source": "MODEL", "type": "PLANNER_RESPONSE", "status": "DONE",
                "tool_calls": [{"name": "send_message", "args": {"Message": "\"報告です\"", "Recipient": "\"p\""}}]}),
    );
    append_line(
        &transcript,
        &json!({"step_index": 6, "source": "MODEL", "type": "GENERIC", "status": "DONE",
                "content": "Created At: x\nCompleted At: y\nMessage sent to \"p\"."}),
    );
    let events = f.until(|e| is_subagent_status(e, "completed")).await;
    assert!(
        matches!(events.last(), Some(E::SubagentTask { summary: Some(s), tool_uses: Some(2), .. }) if s == "報告です"),
        "{events:?}"
    );
}

/// 中断で子の追従もやめ、completed で閉じる（Dock に走ったままの子を残さない）。
#[tokio::test]
async fn interrupt_closes_followed_subagent() {
    let transcript = subagent_transcript("interrupt");
    append_line(&transcript, &child_plan_with_tool());
    let mut f = start(
        vec![Script {
            turns: [Turn {
                updates: invoke_subagent_updates("s2", &transcript),
                wait_cancel: true,
                ..Turn::default()
            }]
            .into(),
            ..Script::default()
        }],
        HostOptions::default(),
    );
    f.host.submit("go", &[]).unwrap();
    f.until(|e| matches!(e, E::ToolCallUpdate { tool_use_id, .. } if tool_use_id == "s2"))
        .await;
    f.host.interrupt().unwrap();
    let events = f.until(|e| is_subagent_status(e, "completed")).await;
    assert!(
        matches!(events.last(), Some(E::SubagentTask { parent_tool_use_id, tool_uses: Some(1), .. }) if parent_tool_use_id == "s2"),
        "読み残しを読んでから閉じる: {events:?}"
    );
    f.until_turn_end().await;
}

/// send_message を使わずに終わる子: 最後の応答（tool_calls 無し）で止まった後、親が次の
/// 発話を流し始めたら completed（summary = 最後の応答）。親の event より先に出す。
#[tokio::test]
async fn parent_activity_closes_child_that_ended_without_send_message() {
    let transcript = subagent_transcript("idle");
    let mut f = start(
        vec![Script {
            turns: [
                Turn {
                    updates: invoke_subagent_updates("s3", &transcript),
                    ..Turn::default()
                },
                Turn {
                    updates: vec![agent_text("子から返事が来ました")],
                    ..Turn::default()
                },
            ]
            .into(),
            ..Script::default()
        }],
        HostOptions::default(),
    );
    f.host.submit("go", &[]).unwrap();
    f.until_turn_end().await;
    append_line(
        &transcript,
        &json!({"step_index": 4, "source": "MODEL", "type": "PLANNER_RESPONSE", "status": "DONE",
                "content": "終わりました"}),
    );
    f.until(|e| matches!(e, E::SubagentMessage { text, .. } if text == "終わりました"))
        .await;
    // 子が止まってから quiet（1.5 秒）を過ぎた後に、親が動く
    tokio::time::sleep(agent_chat_acp::subagent::DEFAULT_QUIET + Duration::from_millis(200)).await;
    f.host.submit("next", &[]).unwrap();
    let events = f.until_turn_end().await;
    let done = events
        .iter()
        .position(|e| is_subagent_status(e, "completed"))
        .unwrap_or_else(|| panic!("{events:?}"));
    let reply = events
        .iter()
        .position(|e| *e == msg("子から返事が来ました"))
        .unwrap();
    assert!(done < reply, "{events:?}");
    assert!(
        matches!(&events[done], E::SubagentTask { summary: Some(s), .. } if s == "終わりました")
    );
}

/// 過去の会話の再生（load）の子は transcript を追わない。控えには tool 行だけが残る
/// （History は Subagent の event を控えない — 揮発の表示）。
#[tokio::test]
async fn replayed_invoke_subagent_is_not_followed() {
    let transcript = subagent_transcript("replay");
    append_line(&transcript, &child_plan_with_tool());
    let mut f = start(
        vec![Script {
            replay: invoke_subagent_updates("s4", &transcript),
            ..Script::default()
        }],
        resume("old-1"),
    );
    let history = f.host.history().await.unwrap();
    // 再生は起きている（tool 行が控えに入った）
    assert!(
        history
            .events
            .iter()
            .any(|e| matches!(e, E::ToolCall { id, .. } if id == "s4")),
        "{:?}",
        history.events
    );
    assert!(
        history
            .events
            .iter()
            .any(|e| matches!(e, E::ToolCallUpdate { tool_use_id, .. } if tool_use_id == "s4")),
        "{:?}",
        history.events
    );
    // 追っていれば 150ms ごとに transcript の step が流れてくる
    tokio::time::sleep(Duration::from_millis(400)).await;
    while let Ok(e) = f.events.try_recv() {
        assert!(
            !matches!(e, E::SubagentMessage { .. } | E::SubagentTask { .. }),
            "再生の子を追っている: {e:?}"
        );
    }
}

/// agy 1.5.20 の実機の形（2026-11-29 に wire を採取）: 起動の `tool_call_update` に `content` が無い。
fn invoke_subagent_updates_without_content(id: &str) -> Vec<Value> {
    let input =
        json!({"Prompt": "Reply with OK.", "Role": "Payload Check", "TypeName": "research"});
    vec![
        json!({"sessionUpdate": "tool_call", "toolCallId": id, "name": "invoke_subagent",
               "title": "Run invoke_subagent", "status": "in_progress", "rawInput": input}),
        json!({"sessionUpdate": "tool_call_update", "toolCallId": id, "name": "invoke_subagent",
               "args": input, "status": "completed", "kind": "other",
               "title": "Run invoke_subagent", "rawInput": input}),
    ]
}

/// 親の transcript を test の path に向ける。
fn with_parent_transcript(path: PathBuf, resolve_timeout: Duration) -> HostOptions {
    HostOptions {
        parent_transcript: Arc::new(move |_| Some(path.clone())),
        subagent_resolve_timeout: resolve_timeout,
        ..HostOptions::default()
    }
}

/// 結果に子の transcript が無くても、親の transcript の起動の行（実測 agy 1.5.20、親 118479ab の
/// step 4 / 5）から子を解決して追う。子の報告の配送（step 7 の `sender=`）で completed に閉じる。
#[tokio::test]
async fn invoke_subagent_without_content_is_resolved_from_parent_transcript() {
    let parent = subagent_transcript("nocontent-parent");
    let child = subagent_transcript("nocontent-child");
    let mut f = start(
        vec![Script {
            turns: [Turn {
                updates: invoke_subagent_updates_without_content("call_160"),
                ..Turn::default()
            }]
            .into(),
            ..Script::default()
        }],
        with_parent_transcript(parent.clone(), Duration::from_secs(30)),
    );
    f.host.submit("調べさせて", &[]).unwrap();
    let events = f.until_turn_end().await;
    assert!(
        events.iter().any(
            |e| matches!(e, E::SubagentTask { parent_tool_use_id, status, .. }
            if parent_tool_use_id == "call_160" && status == "running")
        ),
        "{events:?}"
    );

    // agy が親の transcript に起動の結果を書き、子が動き始める
    append_line(
        &parent,
        &json!({"step_index": 4, "source": "MODEL", "type": "PLANNER_RESPONSE", "status": "DONE",
                "tool_calls": [{"name": "invoke_subagent", "args": {
                    "Prompt": "\"Reply with OK.\"", "Role": "\"Payload Check\"", "TypeName": "\"research\""}}]}),
    );
    append_line(
        &parent,
        &json!({"step_index": 5, "source": "MODEL", "type": "GENERIC", "status": "DONE",
                "content": format!("Created At: x\nCompleted At: y\nCreated the following subagent:\n{{\n  \"conversationId\":  \"d0f6\",\n  \"logAbsoluteUri\":  \"file://{}\",\n  \"workspaceUris\":  []\n}}\nThe subagent will send you a message when it has completed its task.", child.display())}),
    );
    append_line(&child, &child_plan_with_tool());
    let events = f
        .until(|e| matches!(e, E::SubagentTask { status, tool_uses: Some(1), .. } if status == "running"))
        .await;
    assert!(
        matches!(events.last(), Some(E::SubagentTask { parent_tool_use_id, description: Some(d), subagent_type: Some(t), backgrounded: Some(true), .. })
            if parent_tool_use_id == "call_160" && d == "Payload Check" && t == "research"),
        "{events:?}"
    );

    // 子は最後の応答で止まり、runtime がそれを親に配送した
    append_line(
        &child,
        &json!({"step_index": 6, "source": "MODEL", "type": "PLANNER_RESPONSE", "status": "DONE", "content": "OK."}),
    );
    append_line(
        &parent,
        &json!({"step_index": 7, "source": "SYSTEM", "type": "SYSTEM_MESSAGE", "status": "DONE",
                "content": "<SYSTEM_MESSAGE>\n[Message] timestamp=2026-11-29T07:49:48Z sender=d0f6 priority=MESSAGE_PRIORITY_HIGH content=OK.\n</SYSTEM_MESSAGE>"}),
    );
    let events = f.until(|e| is_subagent_status(e, "completed")).await;
    assert!(
        matches!(events.last(), Some(E::SubagentTask { parent_tool_use_id, summary: Some(s), .. }) if parent_tool_use_id == "call_160" && s == "OK."),
        "{events:?}"
    );
}

/// 親の transcript に起動が現れないまま期限を過ぎたら failed で閉じる（Dock に running のまま残さない）。
#[tokio::test]
async fn unresolved_invoke_subagent_is_closed_after_timeout() {
    let parent = subagent_transcript("nocontent-timeout");
    let mut f = start(
        vec![Script {
            turns: [Turn {
                updates: invoke_subagent_updates_without_content("call_t"),
                ..Turn::default()
            }]
            .into(),
            ..Script::default()
        }],
        with_parent_transcript(parent, Duration::from_millis(300)),
    );
    f.host.submit("go", &[]).unwrap();
    f.until_turn_end().await;
    let events = f.until(|e| is_subagent_status(e, "failed")).await;
    assert!(
        matches!(events.last(), Some(E::SubagentTask { parent_tool_use_id, description: Some(d), backgrounded: Some(true), .. })
            if parent_tool_use_id == "call_t" && d == "Payload Check"),
        "{events:?}"
    );
}

fn usage(used: u64, size: u64) -> Value {
    json!({"sessionUpdate": "usage_update", "used": used, "size": size})
}
fn title(title: &str) -> Value {
    json!({"sessionUpdate": "session_info_update", "title": title})
}
fn context(tokens: u64, window: u64, turn_usage: Option<TurnUsage>) -> E {
    E::ContextUsage {
        context_tokens: tokens,
        context_window: window,
        turn_usage,
    }
}
fn context_events(events: &[E]) -> Vec<E> {
    events
        .iter()
        .filter(|e| matches!(e, E::ContextUsage { .. }))
        .cloned()
        .collect()
}

/// 使用量は turn の終わりを待たずに出す。同じ値の繰り返しは出さない。
#[tokio::test]
async fn live_usage_streams_context_during_the_turn() {
    let with_breakdown = json!({"sessionUpdate": "usage_update", "used": 300, "size": 1000,
        "_meta": {"antigravity": {"turnUsage": {"inputTokens": 200, "outputTokens": 40,
            "thoughtTokens": 30, "cachedReadTokens": 150, "totalTokens": 270}}}});
    let turns = [
        Turn {
            updates: vec![
                usage(100, 1000),
                agent_text("a"),
                usage(100, 1000),
                with_breakdown,
                usage(320, 1000),
            ],
            ..Turn::default()
        },
        // 使用量を 1 度も報告しない turn。
        Turn {
            updates: vec![agent_text("b")],
            ..Turn::default()
        },
    ];
    let mut f = start(
        vec![Script {
            turns: turns.into(),
            ..Script::default()
        }],
        HostOptions {
            live_usage: true,
            ..HostOptions::default()
        },
    );
    let breakdown = Some(TurnUsage {
        input_tokens: Some(200),
        output_tokens: Some(40),
        thought_tokens: Some(30),
        cached_read_tokens: Some(150),
    });
    f.host.submit("1", &[]).unwrap();
    let events = f.until_turn_end().await;
    assert_eq!(
        context_events(&events),
        [
            context(100, 1000, None),
            context(300, 1000, breakdown.clone()),
            // 内訳の無い通知は、その turn の内訳を消さない。
            context(320, 1000, breakdown.clone()),
        ],
        "{events:?}"
    );
    assert_eq!(
        f.host.context_usage(),
        Some(context(320, 1000, breakdown)),
        "開き直しで配り直せる"
    );

    f.host.submit("2", &[]).unwrap();
    let events = f.until_turn_end().await;
    assert_eq!(
        context_events(&events),
        [context(320, 1000, None)],
        "前の turn の内訳を持ち越さない"
    );
    assert_eq!(f.host.context_usage(), Some(context(320, 1000, None)));
}

/// 過去の会話の再生の間は出さず、最新の 1 件だけを出す。応答の後に届く分（agy の実測）も届く。
#[tokio::test]
async fn load_reports_only_the_latest_usage_and_title() {
    let titles = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&titles);
    let mut replay: Vec<Value> = (1..=50).map(|n| usage(n, 1000)).collect();
    replay.extend([
        title("古い題"),
        title("題"),
        user_text("q"),
        agent_text("a"),
    ]);
    let script = Script {
        replay,
        turns: [Turn {
            updates: vec![usage(60, 1000), title("題"), title("  "), title("新しい題")],
            ..Turn::default()
        }]
        .into(),
        ..Script::default()
    };
    let mut f = start(
        vec![script],
        HostOptions {
            live_usage: true,
            on_session_title: Arc::new(move |t| seen.lock().unwrap().push(t.to_string())),
            ..resume("s-1")
        },
    );
    f.host.history().await.unwrap();
    assert_eq!(*titles.lock().unwrap(), ["題"], "確定の時に最新の 1 件だけ");
    f.host.submit("続き", &[]).unwrap();
    let events = f.until_turn_end().await;
    assert_eq!(
        context_events(&events),
        [context(50, 1000, None), context(60, 1000, None)],
        "{events:?}"
    );
    assert_eq!(
        *titles.lock().unwrap(),
        ["題", "新しい題"],
        "同じ題と空の題は知らせない"
    );

    let mut f = start(
        vec![Script {
            after_load: vec![usage(5, 10)],
            ..Script::default()
        }],
        HostOptions {
            live_usage: true,
            ..resume("s-1")
        },
    );
    let events = f.until(|e| matches!(e, E::ContextUsage { .. })).await;
    assert_eq!(context_events(&events), [context(5, 10, None)]);
}

/// 既定では今までの列のまま（新しい event を知らない consumer に流さない）。
#[tokio::test]
async fn live_usage_is_off_by_default() {
    let mut f = start(
        vec![Script {
            replay: vec![usage(5, 10)],
            turns: [Turn {
                updates: vec![usage(6, 10)],
                ..Turn::default()
            }]
            .into(),
            ..Script::default()
        }],
        resume("s-1"),
    );
    f.host.submit("q", &[]).unwrap();
    let events = f.until_turn_end().await;
    assert!(context_events(&events).is_empty(), "{events:?}");
}

/// new / load の応答の `_meta`（agy は契約の tier を載せる）をそのまま渡す。
#[tokio::test]
async fn session_meta_is_passed_from_new_and_load() {
    let meta = json!({"antigravity": {"tier": {"id": "g1-ultra-tier", "name": "Google AI Ultra"}}});
    for options in [HostOptions::default(), resume("s-1")] {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&seen);
        let f = start(
            vec![Script {
                session_meta: meta.clone(),
                ..Script::default()
            }],
            HostOptions {
                on_session_meta: Arc::new(move |m| sink.lock().unwrap().push(m.clone())),
                ..options
            },
        );
        f.host.history().await.unwrap();
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0]["antigravity"], meta["antigravity"]);
    }
}

/// agy 1.6.4 の `initialize` の能力（fork と additionalDirectories、`_meta.antigravity`）。
fn agy_capabilities() -> Value {
    json!({
        "sessionCapabilities": {"fork": {}, "close": {}, "additionalDirectories": {}},
        "_meta": {"antigravity": {"systemPrompt": {"append": true}}},
    })
}

fn agent_step(text: &str, id: &str) -> Value {
    json!({"sessionUpdate": "agent_message_chunk", "messageId": id, "content": {"type": "text", "text": text}})
}
fn anchor(id: &str) -> E {
    E::MessageAnchor {
        message_id: id.into(),
    }
}

/// new / load のどちらにも、追記・追加の作業 root・MCP を同じ形で載せる。
#[tokio::test]
async fn session_context_is_sent_on_new_and_load() {
    use agent_client_protocol::v1::schema::{EnvVariable, McpServer, McpServerStdio};
    for (method, options) in [
        ("session/new", HostOptions::default()),
        ("session/load", resume("s-1")),
    ] {
        let f = start(
            vec![Script {
                capabilities: agy_capabilities(),
                ..Script::default()
            }],
            HostOptions {
                system_prompt_append: Some("追記".into()),
                additional_directories: vec![PathBuf::from("/other")],
                mcp_servers: vec![McpServer::Stdio(
                    McpServerStdio::new("vp", "/bin/vp")
                        .args(vec!["mcp".into()])
                        .env(vec![EnvVariable::new("VP_LANE", "lead")]),
                )],
                ..options
            },
        );
        f.host.history().await.unwrap();
        let sent = &f.params_of(method)[0];
        assert_eq!(sent["cwd"], "/work");
        assert_eq!(
            sent["_meta"],
            json!({"antigravity": {"systemPrompt": {"append": "追記"}}})
        );
        assert_eq!(sent["additionalDirectories"], json!(["/other"]));
        assert_eq!(
            sent["mcpServers"],
            json!([{"name": "vp", "command": "/bin/vp", "args": ["mcp"],
                    "env": [{"name": "VP_LANE", "value": "lead"}]}])
        );
    }
}

/// 既定では何も足さない。能力を名乗らない agent には追加の作業 root を送らない。
#[tokio::test]
async fn session_context_is_absent_by_default_and_gated_by_capability() {
    for options in [
        HostOptions::default(),
        HostOptions {
            additional_directories: vec![PathBuf::from("/other")],
            ..HostOptions::default()
        },
    ] {
        let f = start(vec![Script::default()], options);
        f.host.history().await.unwrap();
        let sent = &f.params_of("session/new")[0];
        assert!(sent.get("_meta").is_none_or(Value::is_null), "{sent}");
        assert!(sent.get("additionalDirectories").is_none(), "{sent}");
        assert_eq!(sent["mcpServers"], json!([]));
    }
}

/// fork は同じ cwd で行い、新しい会話をこの process から手放してから id を返す。
#[tokio::test]
async fn fork_session_branches_and_releases_the_new_session() {
    let mut f = start(
        vec![Script {
            capabilities: agy_capabilities(),
            ..Script::default()
        }],
        resume("s-1"),
    );
    assert_eq!(f.host.fork_session(None).await.unwrap(), "fork-1");
    assert_eq!(f.host.fork_session(Some("step-3")).await.unwrap(), "fork-1");
    let forks = f.params_of("session/fork");
    assert_eq!(forks[0]["sessionId"], "s-1");
    assert_eq!(forks[0]["cwd"], "/work");
    assert!(forks[0].get("_meta").is_none_or(Value::is_null));
    // 入れ子でない形は agy が黙って無視し、最新の位置で分岐する。
    assert_eq!(
        forks[1]["_meta"],
        json!({"jetbrains": {"air": {"fork": {"messageId": "step-3"}}}})
    );
    assert_eq!(
        f.params_of("session/close"),
        [
            json!({"sessionId": "fork-1"}),
            json!({"sessionId": "fork-1"})
        ]
    );
    // 元の会話は続けられる。新しい会話への通知は混ざらない。
    f.host.submit("続き", &[]).unwrap();
    f.until_turn_end().await;
    assert_eq!(f.params_of("session/prompt")[0]["sessionId"], "s-1");
    assert_eq!(f.host.context_usage(), None);
}

#[tokio::test]
async fn fork_session_reports_unsupported_rejected_and_busy() {
    let f = start(vec![Script::default()], HostOptions::default());
    assert!(matches!(
        f.host.fork_session(None).await,
        Err(HostError::Engine(_))
    ));
    assert!(
        f.params_of("session/fork").is_empty(),
        "能力が無ければ送らない"
    );

    // ターン指定を読まない agent に送ると、黙って最新の位置で分岐してしまう。
    let f = start(
        vec![Script {
            capabilities: json!({"sessionCapabilities": {"fork": {}}}),
            ..Script::default()
        }],
        HostOptions::default(),
    );
    assert!(f.host.fork_session(Some("step-1")).await.is_err());
    assert!(f.params_of("session/fork").is_empty());
    assert!(f.host.fork_session(None).await.is_ok());

    let mut f = start(
        vec![Script {
            capabilities: agy_capabilities(),
            close_error: true,
            turns: [Turn {
                updates: vec![agent_text("途中")],
                wait_cancel: true,
                ..Turn::default()
            }]
            .into(),
            ..Script::default()
        }],
        HostOptions::default(),
    );
    assert!(matches!(
        f.host.fork_session(Some("unknown")).await,
        Err(HostError::Engine(_))
    ));
    // 手放すのに失敗しても、分岐はできている。
    assert_eq!(f.host.fork_session(None).await.unwrap(), "fork-1");
    assert!(!f.host.is_busy());
    f.host.submit("長い", &[]).unwrap();
    assert!(f.host.is_busy());
    f.until(|e| matches!(e, E::MessageChunk { .. })).await;
    assert_eq!(f.host.fork_session(None).await, Err(HostError::Busy));
}

#[tokio::test]
async fn fork_session_times_out_without_killing_the_host() {
    let f = start(
        vec![Script {
            capabilities: agy_capabilities(),
            fork_hang: true,
            ..Script::default()
        }],
        HostOptions {
            establish_timeout: Duration::from_millis(200),
            ..HostOptions::default()
        },
    );
    assert!(matches!(
        f.host.fork_session(None).await,
        Err(HostError::Engine(_))
    ));
    assert!(!f.host.is_finished());
}

/// 別の作業 directory への分岐は、使い捨ての接続 1 本で行い、終わったら畳む。
#[tokio::test]
async fn fork_session_with_uses_a_throwaway_connection() {
    let run = async |script: Script, message_id: Option<&str>| {
        let log = Log::default();
        let shutdowns = Arc::new(AtomicUsize::new(0));
        let connector = FakeConnector {
            scripts: [script].into(),
            log: Arc::clone(&log),
            pid: None,
            shutdowns: Arc::clone(&shutdowns),
            drain: Duration::ZERO,
        };
        let result = fork_session_with(
            connector,
            std::path::Path::new("/new-tree"),
            "s-1",
            message_id,
            Duration::from_millis(500),
        )
        .await;
        assert_eq!(shutdowns.load(Ordering::SeqCst), 1);
        let log = log.lock().unwrap().clone();
        (result, log)
    };
    let agy = Script {
        capabilities: agy_capabilities(),
        ..Script::default()
    };
    let (result, log) = run(agy.clone(), Some("step-3")).await;
    assert_eq!(result.unwrap(), "fork-1");
    let methods: Vec<_> = log.iter().map(|(m, _)| m.as_str()).collect();
    assert_eq!(methods, ["initialize", "session/fork", "session/close"]);
    assert_eq!(log[1].1["cwd"], "/new-tree");
    assert_eq!(
        log[1].1["_meta"]["jetbrains"]["air"]["fork"]["messageId"],
        "step-3"
    );

    let (result, _) = run(Script::default(), None).await;
    assert!(matches!(result, Err(HostError::Engine(_))), "{result:?}");
    let (result, _) = run(
        Script {
            fork_hang: true,
            ..agy.clone()
        },
        None,
    )
    .await;
    assert!(matches!(result, Err(HostError::Establish(_))), "{result:?}");
    let (result, _) = run(Script { gone: true, ..agy }, None).await;
    assert!(result.is_err(), "{result:?}");
}

/// 応答の `messageId` が変わるたびに、本文の前に 1 件。load の控えにも残る。
#[tokio::test]
async fn message_anchors_precede_each_message_when_enabled() {
    let script = || Script {
        replay: vec![
            user_text("q1"),
            agent_step("a", "step-1"),
            agent_step("b", "step-1"),
        ],
        turns: [Turn {
            updates: vec![
                agent_step("c", "step-3"),
                agent_step("d", "step-3"),
                agent_step("e", "step-5"),
                agent_text("id なし"),
            ],
            ..Turn::default()
        }]
        .into(),
        ..Script::default()
    };
    let mut f = start(
        vec![script()],
        HostOptions {
            message_anchors: true,
            ..resume("s-1")
        },
    );
    assert_eq!(
        f.host.history().await.unwrap().events,
        [user("q1"), anchor("step-1"), msg("ab")]
    );
    f.host.submit("q2", &[]).unwrap();
    let live: Vec<_> = f
        .until_turn_end()
        .await
        .into_iter()
        .filter(|e| matches!(e, E::MessageAnchor { .. } | E::MessageChunk { .. }))
        .collect();
    assert_eq!(
        live,
        [
            anchor("step-3"),
            msg("c"),
            msg("d"),
            anchor("step-5"),
            msg("e"),
            msg("id なし")
        ]
    );

    let f = start(vec![script()], resume("s-1"));
    assert_eq!(
        f.host.history().await.unwrap().events,
        [user("q1"), msg("ab")],
        "既定では出さない"
    );
}
