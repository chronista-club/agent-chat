//! ACP `session/update` → [`ConversationEvent`] 翻訳。
//!
//! VP の `conversation/acp_translate.rs`（nightly `504859ba`）から移した。grok / opencode / agy で
//! 共有する（ACP は engine 非依存）。lifecycle（SessionInit / TurnCompleted / Error / permission）は
//! host 側が扱い、本 module は **`session/update` notification の update object だけ**を純翻訳する。
//!
//! 入力は SDK の型ではなく生の JSON。engine が標準に無い key（agy の `name` / `args` 等）や
//! 知らない種類（x.ai 拡張等）を出しても読み続けるため。
//!
//! ## 方針（VP design 42 §1 / 88 §1 の実測 wire + ACP 標準形で固定）
//!
//! | update.sessionUpdate | ConversationEvent |
//! |----------------------|-------------|
//! | `agent_message_chunk`（content.type=text） | `MessageChunk`（実測）。`messageId` が変わったら、前に `MessageAnchor`（opt-in） |
//! | `agent_thought_chunk` | `ThoughtChunk`（実測） |
//! | `user_message_chunk` | `UserMessage`。会話中に host が出した prompt の写しを落とすのは host の仕事 |
//! | `tool_call` | `ToolCall`（ACP 標準形 {toolCallId, title, kind, rawInput}）。status が completed / failed なら `ToolCallUpdate` も続ける（`session/load` の流れはこの形、agy 1.5.11 実測） |
//! | `tool_call_update` | `ToolCallUpdate`（status=failed → is_error。started 未観測なら ToolCall 補完。`content` は text / diff 両対応） |
//! | `plan` | `Plan`（{entries: [{content, status}]}） |
//! | `tool_call` / `tool_call_update` の `invoke_subagent`（agy） | `ToolCall` の直後に `SubagentTask`（running・background）+ `SubagentMessage`（Prompt）。completed の結果から読んだ子の transcript は [`AcpTranslator::take_launches`]、読めなかった起動は [`AcpTranslator::take_pending_launches`]（追うのは host、[`crate::subagent`]） |
//! | `tool_call` / `tool_call_update` の `run_workflow`（agy） | 開始の `ToolCall` の直後に `SubagentTask`（running、`subagent_type` = `workflow`）、終わりの `ToolCallUpdate` の直後に completed / failed。子ごとの追従はしない（[`crate::subagent`]） |
//! | その他（usage_update / session_info_update / available_commands_update / x.ai 拡張等） | 無視（メタ情報は host 側で処理、知らない通知は読み飛ばす） |

use std::collections::{HashMap, HashSet};

use agent_chat_protocol::{ConversationEvent, PlanEntry};

use crate::subagent::{self, PendingLaunch, SubagentLaunch};

/// content block（{type:"text", text}）から text を取り出す（それ以外の type は無視）。
fn content_text(content: &serde_json::Value) -> Option<String> {
    if let Some(blocks) = content.as_array() {
        let text = blocks
            .iter()
            .filter_map(content_text)
            .collect::<Vec<_>>()
            .join("");
        return (!text.is_empty()).then_some(text);
    }
    match content.get("type").and_then(|v| v.as_str()) {
        Some("text") => content
            .get("text")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .map(str::to_string),
        _ => None,
    }
}

/// `tool_call_update` の content 配列 1 要素をテキスト化する。
///
/// - `{type: "content", content: {type: "text", text}}`: 標準 ACP テキスト出力
/// - `{type: "diff", path, oldText?, newText?}`: agy 等の編集系 tool 結果（VP design 88 §1 実測）
fn tool_result_block_text(block: &serde_json::Value) -> Option<String> {
    match block.get("type").and_then(|v| v.as_str()) {
        Some("content") => block.get("content").and_then(content_text),
        Some("diff") => {
            if let Some(changes) = block.get("changes").and_then(|v| v.as_array()) {
                let mut lines = changes
                    .iter()
                    .filter_map(|change| {
                        let path = change.get("path").and_then(|v| v.as_str());
                        let old = change.get("oldPath").and_then(|v| v.as_str());
                        let new = change.get("newPath").and_then(|v| v.as_str());
                        match (path, old, new) {
                            (Some(path), _, _) => Some(path.to_string()),
                            (_, Some(old), Some(new)) => Some(format!("{old} → {new}")),
                            (_, _, Some(new)) => Some(new.to_string()),
                            (_, Some(old), _) => Some(old.to_string()),
                            _ => None,
                        }
                    })
                    .collect::<Vec<_>>();
                if let Some(patch) = block.pointer("/patch/text").and_then(|v| v.as_str()) {
                    lines.push(patch.to_string());
                }
                return (!lines.is_empty()).then(|| lines.join("\n"));
            }
            let path = block.get("path").and_then(|v| v.as_str()).unwrap_or("");
            let old_text = block
                .get("oldText")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty());
            let new_text = block
                .get("newText")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty());
            match (path.is_empty(), old_text, new_text) {
                (true, None, None) => None,
                (false, None, None) => Some(path.to_string()),
                (true, None, Some(new_s)) => Some(new_s.to_string()),
                (false, None, Some(new_s)) => Some(format!("{path}\n{new_s}")),
                (true, Some(old_s), None) => Some(format!("--- old\n{old_s}")),
                (false, Some(old_s), None) => Some(format!("{path}\n--- old\n{old_s}")),
                (true, Some(old_s), Some(new_s)) => {
                    Some(format!("--- old\n{old_s}\n+++ new\n{new_s}"))
                }
                (false, Some(old_s), Some(new_s)) => {
                    Some(format!("{path}\n--- old\n{old_s}\n+++ new\n{new_s}"))
                }
            }
        }
        _ => block.get("content").and_then(content_text),
    }
}

/// tool の結果（content 配列）を本文にする。text と diff の block を改行でつなぐ。
/// 本文にできる block が無ければ status をそのまま出す。
fn tool_result(update: &serde_json::Value, id: &str, status: &str) -> ConversationEvent {
    let content = update
        .get("content")
        .and_then(|c| c.as_array())
        .map(|blocks| {
            blocks
                .iter()
                .filter_map(tool_result_block_text)
                .collect::<Vec<_>>()
                .join("\n")
        })
        .unwrap_or_default();
    ConversationEvent::ToolCallUpdate {
        tool_use_id: id.to_string(),
        content: if content.is_empty() {
            status.to_string()
        } else {
            content
        },
        is_error: status == "failed",
    }
}

fn is_terminal(status: &str) -> bool {
    matches!(status, "completed" | "failed" | "cancelled")
}

/// ACP `session/update` の update 層翻訳器（1 host = 1 個、turn を跨いで生存）。
#[derive(Debug, Default)]
pub struct AcpTranslator {
    /// `tool_call` で ToolCall を emit 済みの toolCallId（update 側の補完判定）。
    started_tools: HashSet<String>,
    /// 直前の `user_message_chunk` の `messageId`。会話の中身の update が挟まったら消す。
    last_user_message_id: Option<String>,
    /// 応答の `messageId` が変わるたびに [`ConversationEvent::MessageAnchor`] を出すか。
    message_anchors: bool,
    /// 直前に出した目印の id。
    last_anchor: Option<String>,
    /// `invoke_subagent`（agy の子の起動）と分かった toolCallId と、その子の名前・種別。終わりの
    /// update が name / title / input を運ばなくても、結果から子の transcript を読めるように控える。
    subagent_tools: HashMap<String, (Option<String>, Option<String>)>,
    /// 走っている `run_workflow`（agy）の toolCallId と表示名。終わりの update で task を閉じる。
    workflow_tools: HashMap<String, Option<String>>,
    /// 結果から読めた子の起動（[`Self::take_launches`] で host が受け取る）。
    launches: Vec<SubagentLaunch>,
    /// 結果から読めなかった子の起動（[`Self::take_pending_launches`]）。agy 1.5.20 の実機は
    /// `tool_call_update` に `content` を載せないので、こちらになる。
    pending_launches: Vec<PendingLaunch>,
}

/// `user_message_chunk` 1 件。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UserChunk {
    pub text: String,
    /// 直前の chunk と同じ `messageId` = 同じ発話の続き。
    ///
    /// `messageId` を付ける engine（opencode 2.3.0）でだけ true になる。付けない engine
    /// （agy 1.5.11）では、続きか別の発話かを見分けられないので、いつも false（別の発話）。
    pub continues: bool,
}

impl AcpTranslator {
    pub fn new() -> Self {
        Self::default()
    }

    /// 応答の `messageId` を [`ConversationEvent::MessageAnchor`] で出す（既定は出さない）。
    #[must_use]
    pub fn with_message_anchors(mut self, enabled: bool) -> Self {
        self.message_anchors = enabled;
        self
    }

    /// 本文の前に置く目印。前と同じ id と、id の無い本文では出さない。
    fn anchor(&mut self, update: &serde_json::Value) -> Option<ConversationEvent> {
        if !self.message_anchors {
            return None;
        }
        let id = update
            .get("messageId")
            .and_then(|v| v.as_str())
            .filter(|id| !id.is_empty() && self.last_anchor.as_deref() != Some(*id))?;
        self.last_anchor = Some(id.to_string());
        Some(ConversationEvent::MessageAnchor {
            message_id: id.to_string(),
        })
    }

    /// これまでの [`Self::ingest`] で結果まで来た `invoke_subagent` の起動を取り出す（取り出した分は消える）。
    /// 子の transcript を追うかは呼び手が決める（過去の会話の再生なら追わない）。
    pub fn take_launches(&mut self) -> Vec<SubagentLaunch> {
        std::mem::take(&mut self.launches)
    }

    /// 結果まで来たが、結果の本文から子の transcript を読めなかった `invoke_subagent`（取り出した分は消える）。
    /// 子は親の transcript から解決する（[`subagent::SubagentFollower`]）。
    pub fn take_pending_launches(&mut self) -> Vec<PendingLaunch> {
        std::mem::take(&mut self.pending_launches)
    }

    /// `invoke_subagent` の開始なら、子の開始の event を足して id を控える。
    fn note_subagent_start(
        &mut self,
        id: &str,
        update: &serde_json::Value,
        status: &str,
        out: &mut Vec<ConversationEvent>,
    ) {
        if subagent::is_invoke_subagent(update) {
            out.extend(subagent::launch_events(id, update, status));
            self.subagent_tools
                .insert(id.to_string(), subagent::launch_identity(update));
        } else if subagent::is_run_workflow(update) {
            let description = subagent::workflow_description(update);
            if !is_terminal(status) {
                out.push(subagent::workflow_event(id, description.clone(), "running"));
            }
            self.workflow_tools.insert(id.to_string(), description);
        }
    }

    /// 終わった tool が `run_workflow` なら、その task を閉じる event。
    fn note_workflow_end(&mut self, id: &str, status: &str) -> Option<ConversationEvent> {
        let description = self.workflow_tools.remove(id)?;
        let status = if status == "completed" {
            "completed"
        } else {
            "failed"
        };
        Some(subagent::workflow_event(id, description, status))
    }

    /// 終わった tool が `invoke_subagent` なら、結果の本文から子の起動を読んで控える。読めなければ
    /// 解決待ちとして控える（completed の時だけ。failed / cancelled の子は開始の event で閉じている）。
    fn note_subagent_result(&mut self, id: &str, status: &str, result: &ConversationEvent) {
        let Some((description, subagent_type)) = self.subagent_tools.remove(id) else {
            return;
        };
        if status != "completed" {
            return;
        }
        let launch = match result {
            ConversationEvent::ToolCallUpdate { content, .. } => {
                subagent::parse_launch(id, content)
            }
            _ => None,
        };
        match launch {
            Some(launch) => self.launches.push(subagent::SubagentLaunch {
                description,
                subagent_type,
                ..launch
            }),
            None => self.pending_launches.push(PendingLaunch {
                parent_tool_use_id: id.to_string(),
                description,
                subagent_type,
            }),
        }
    }

    /// `user_message_chunk`（text）なら、その本文と「直前の chunk の続きか」を返す。
    /// 履歴で 1 つの発話にまとめたい呼び手は、[`Self::ingest`] の前にこちらを呼ぶ。
    pub fn ingest_user_chunk(&mut self, update: &serde_json::Value) -> Option<UserChunk> {
        let kind = update.get("sessionUpdate").and_then(|v| v.as_str());
        if !matches!(kind, Some("user_message_chunk" | "user_message")) {
            return None;
        }
        let id = update
            .get("messageId")
            .and_then(|v| v.as_str())
            .filter(|id| !id.is_empty())
            .map(str::to_string);
        let continues =
            kind == Some("user_message_chunk") && id.is_some() && id == self.last_user_message_id;
        self.last_user_message_id = id;
        let text = update.get("content").and_then(content_text)?;
        Some(UserChunk { text, continues })
    }

    /// `session/update` の params.update 1 件を食わせ、0 個以上の [`ConversationEvent`] を得る。
    /// 未知 variant は無条件に空（寛容）。
    pub fn ingest(&mut self, update: &serde_json::Value) -> Vec<ConversationEvent> {
        let kind = update
            .get("sessionUpdate")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        // 会話の中身が挟まったら、次の user の chunk は続きにしない。
        // usage / session_info などの状態の通知は挟まっても続きのまま。
        if matches!(
            kind,
            "agent_message_chunk"
                | "agent_thought_chunk"
                | "tool_call"
                | "tool_call_update"
                | "plan"
                | "agent_message"
                | "agent_thought"
                | "plan_update"
                | "plan_removed"
        ) {
            self.last_user_message_id = None;
        }
        match kind {
            "agent_message_chunk" | "agent_message" => update
                .get("content")
                .and_then(content_text)
                .map(|text| {
                    self.anchor(update)
                        .into_iter()
                        .chain([ConversationEvent::MessageChunk { text }])
                        .collect()
                })
                .unwrap_or_default(),
            "agent_thought_chunk" | "agent_thought" => update
                .get("content")
                .and_then(content_text)
                .map(|text| vec![ConversationEvent::ThoughtChunk { text }])
                .unwrap_or_default(),
            "user_message_chunk" | "user_message" => self
                .ingest_user_chunk(update)
                .map(|chunk| vec![ConversationEvent::UserMessage { text: chunk.text }])
                .unwrap_or_default(),
            "notice" => {
                let message = [
                    update.get("title").and_then(|v| v.as_str()),
                    update
                        .get("description")
                        .or_else(|| update.get("message"))
                        .and_then(|v| v.as_str()),
                ]
                .into_iter()
                .flatten()
                .filter(|v| !v.is_empty())
                .collect::<Vec<_>>()
                .join("\n");
                if message.is_empty() {
                    vec![]
                } else {
                    vec![ConversationEvent::Notice { message }]
                }
            }
            "compaction_update" => match update.get("status").and_then(|v| v.as_str()) {
                Some("in_progress") => vec![ConversationEvent::Notice {
                    message: "コンテキストを圧縮しています…".into(),
                }],
                Some("completed") => vec![ConversationEvent::Notice {
                    message: "コンテキストの圧縮が完了しました".into(),
                }],
                _ => vec![],
            },
            "plan_removed" => vec![ConversationEvent::Plan { entries: vec![] }],
            "tool_call" => {
                let id = update
                    .get("toolCallId")
                    .and_then(|v| v.as_str())
                    .unwrap_or_default()
                    .to_string();
                let status = update.get("status").and_then(|v| v.as_str()).unwrap_or("");
                let mut out = vec![ConversationEvent::ToolCall {
                    id: id.clone(),
                    name: update
                        // 表示名は呼び出しごとの title が先。name（programmatic な tool 名）は
                        // title が無い engine の時だけ使う（agy: title = `ls`、name = `run_command`）。
                        .get("title")
                        .or_else(|| update.get("name"))
                        .and_then(|v| v.as_str())
                        .or_else(|| update.get("kind").and_then(|v| v.as_str()))
                        .unwrap_or("tool")
                        .to_string(),
                    input: update.get("rawInput").cloned().unwrap_or_default(),
                }];
                self.note_subagent_start(&id, update, status, &mut out);
                if is_terminal(status) {
                    // 結果まで入った 1 件（load の流れ）。終わりの update は来ない
                    let result = tool_result(update, &id, status);
                    self.note_subagent_result(&id, status, &result);
                    out.push(result);
                    out.extend(self.note_workflow_end(&id, status));
                } else {
                    self.started_tools.insert(id);
                }
                out
            }
            "tool_call_update" => {
                let id = update
                    .get("toolCallId")
                    .and_then(|v| v.as_str())
                    .unwrap_or_default();
                let status = update.get("status").and_then(|v| v.as_str()).unwrap_or("");
                let mut out = Vec::new();
                if !self.started_tools.contains(id)
                    && (status == "in_progress" || status == "pending" || is_terminal(status))
                {
                    out.push(ConversationEvent::ToolCall {
                        id: id.to_string(),
                        name: update
                            .get("title")
                            .or_else(|| update.get("name"))
                            .and_then(|v| v.as_str())
                            .unwrap_or("tool")
                            .to_string(),
                        input: update.get("rawInput").cloned().unwrap_or_default(),
                    });
                    self.note_subagent_start(id, update, status, &mut out);
                    self.started_tools.insert(id.to_string());
                }
                if is_terminal(status) {
                    self.started_tools.remove(id);
                    let result = tool_result(update, id, status);
                    self.note_subagent_result(id, status, &result);
                    out.push(result);
                    out.extend(self.note_workflow_end(id, status));
                }
                out
            }
            "plan" | "plan_update" => {
                let plan = update.get("plan").unwrap_or(update);
                if plan.get("type").and_then(|v| v.as_str()) == Some("markdown") {
                    return plan
                        .get("content")
                        .and_then(|v| v.as_str())
                        .map(|text| {
                            vec![ConversationEvent::Plan {
                                entries: vec![PlanEntry {
                                    content: text.into(),
                                    status: "in_progress".into(),
                                    active_form: None,
                                }],
                            }]
                        })
                        .unwrap_or_default();
                }
                let entries = plan
                    .get("entries")
                    .or_else(|| plan.get("items"))
                    .and_then(|v| v.as_array())
                    .map(|a| {
                        a.iter()
                            .filter_map(|e| {
                                let content = e.get("content").and_then(|v| v.as_str())?;
                                Some(PlanEntry {
                                    content: content.to_string(),
                                    status: e
                                        .get("status")
                                        .and_then(|v| v.as_str())
                                        .unwrap_or("pending")
                                        .to_string(),
                                    active_form: None,
                                })
                            })
                            .collect::<Vec<_>>()
                    })
                    .unwrap_or_default();
                if entries.is_empty() && kind == "plan" {
                    Vec::new()
                } else {
                    vec![ConversationEvent::Plan { entries }]
                }
            }
            _ => Vec::new(),
        }
    }
}

#[cfg(test)]
mod tests {
    /// 表示名は呼び出しごとの `title` が先（agy 1.5.9 の実測: `title` = `ls` / `File hello.txt`、
    /// `name` = `run_command` / `write_file`）。`title` が無い engine だけ `name` を使う。
    #[test]
    fn tool_call_name_falls_back_to_programmatic_name_only_without_title() {
        let mut tr = AcpTranslator::new();
        let events = tr.ingest(&serde_json::json!({
            "sessionUpdate": "tool_call", "toolCallId": "n1", "name": "write_file",
            "status": "in_progress", "kind": "edit"
        }));
        assert!(
            matches!(&events[..], [ConversationEvent::ToolCall { name, .. }] if name == "write_file"),
            "{events:?}"
        );
        let events = tr.ingest(&serde_json::json!({
            "sessionUpdate": "tool_call_update", "toolCallId": "n2", "name": "run_command",
            "title": "ls", "status": "in_progress"
        }));
        assert!(
            matches!(&events[..], [ConversationEvent::ToolCall { name, .. }] if name == "ls"),
            "{events:?}"
        );
    }

    use super::*;

    /// VP design 42 §1 の実測 wire（grok 0.2.64）そのままの update で主経路を固定。
    #[test]
    fn real_wire_message_and_thought_chunks() {
        let mut tr = AcpTranslator::new();
        let msg: serde_json::Value = serde_json::from_str(
            r#"{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"gro"}}"#,
        )
        .unwrap();
        assert_eq!(
            tr.ingest(&msg),
            vec![ConversationEvent::MessageChunk { text: "gro".into() }]
        );
        let thought: serde_json::Value = serde_json::from_str(
            r#"{"sessionUpdate":"agent_thought_chunk","content":{"type":"text","text":"考え中"}}"#,
        )
        .unwrap();
        assert_eq!(
            tr.ingest(&thought),
            vec![ConversationEvent::ThoughtChunk {
                text: "考え中".into()
            }]
        );
    }

    /// tool_call → tool_call_update（completed / failed / 中間 in_progress の抑止 / 補完）。
    #[test]
    fn tool_call_lifecycle_maps_and_backfills() {
        let mut tr = AcpTranslator::new();
        let call: serde_json::Value = serde_json::from_str(
            r#"{"sessionUpdate":"tool_call","toolCallId":"t1","title":"shell","kind":"execute","rawInput":{"command":"ls"}}"#,
        )
        .unwrap();
        let ev = tr.ingest(&call);
        assert!(
            matches!(&ev[0], ConversationEvent::ToolCall { id, name, .. } if id == "t1" && name == "shell")
        );

        // 中間 update は無視
        let progress: serde_json::Value = serde_json::from_str(
            r#"{"sessionUpdate":"tool_call_update","toolCallId":"t1","status":"in_progress"}"#,
        )
        .unwrap();
        assert_eq!(tr.ingest(&progress), Vec::new());

        let done: serde_json::Value = serde_json::from_str(
            r#"{"sessionUpdate":"tool_call_update","toolCallId":"t1","status":"completed","content":[{"type":"content","content":{"type":"text","text":"file1"}}]}"#,
        )
        .unwrap();
        assert_eq!(
            tr.ingest(&done),
            vec![ConversationEvent::ToolCallUpdate {
                tool_use_id: "t1".into(),
                content: "file1".into(),
                is_error: false,
            }]
        );

        // started 未観測の failed → ToolCall 補完 + is_error
        let failed: serde_json::Value = serde_json::from_str(
            r#"{"sessionUpdate":"tool_call_update","toolCallId":"t2","status":"failed","title":"shell"}"#,
        )
        .unwrap();
        let ev = tr.ingest(&failed);
        assert_eq!(ev.len(), 2);
        assert!(matches!(
            &ev[1],
            ConversationEvent::ToolCallUpdate { is_error: true, .. }
        ));
    }

    /// plan 変換 + 未知 variant の寛容性（実測の available_commands_update / x.ai 拡張形）。
    #[test]
    fn plan_maps_and_unknown_variants_ignored() {
        let mut tr = AcpTranslator::new();
        let plan: serde_json::Value = serde_json::from_str(
            r#"{"sessionUpdate":"plan","entries":[{"content":"調査する","status":"in_progress"},{"content":"実装する","status":"pending"}]}"#,
        )
        .unwrap();
        let ev = tr.ingest(&plan);
        assert!(matches!(&ev[0], ConversationEvent::Plan { entries } if entries.len() == 2));

        let cmds: serde_json::Value = serde_json::from_str(
            r#"{"sessionUpdate":"available_commands_update","availableCommands":[{"name":"compact"}]}"#,
        )
        .unwrap();
        assert_eq!(tr.ingest(&cmds), Vec::new());
        let hook: serde_json::Value = serde_json::from_str(
            r#"{"sessionUpdate":"hook_execution","event_name":"stop","runs":[]}"#,
        )
        .unwrap();
        assert_eq!(tr.ingest(&hook), Vec::new());
    }

    /// VP design 88 §1 の実測 wire（agy 1.5.9）: write_file の diff 結果、user の発話、
    /// 無視する update（usage_update / session_info_update）。
    #[test]
    fn agy_real_wire_diff_tool_result_and_ignored_updates() {
        let mut tr = AcpTranslator::new();
        // user_message_chunk は user の発話。会話中の写しを落とすかは host が決める
        let user_echo: serde_json::Value = serde_json::from_str(
            r#"{"sessionUpdate":"user_message_chunk","content":{"type":"text","text":"Create hello.txt"}}"#,
        )
        .unwrap();
        assert_eq!(
            tr.ingest(&user_echo),
            vec![ConversationEvent::UserMessage {
                text: "Create hello.txt".into()
            }]
        );

        let usage: serde_json::Value =
            serde_json::from_str(r#"{"sessionUpdate":"usage_update","used":9461,"size":1048576}"#)
                .unwrap();
        assert_eq!(tr.ingest(&usage), Vec::new());

        let info: serde_json::Value = serde_json::from_str(
            r#"{"sessionUpdate":"session_info_update","title":"Create Hello Txt File"}"#,
        )
        .unwrap();
        assert_eq!(tr.ingest(&info), Vec::new());

        // write_file tool_call → tool_call_update (content type="diff")
        let call: serde_json::Value = serde_json::from_str(
            r#"{"sessionUpdate":"tool_call","toolCallId":"call_7800946240387568052","name":"write_file","status":"in_progress","kind":"edit","title":"File hello.txt","locations":[{"path":"/tmp/hello.txt"}],"rawInput":{"Content":"hi","Overwrite":true,"Path":"/tmp/hello.txt"}}"#,
        )
        .unwrap();
        assert_eq!(
            tr.ingest(&call),
            vec![ConversationEvent::ToolCall {
                id: "call_7800946240387568052".into(),
                name: "File hello.txt".into(),
                input: serde_json::json!({"Content":"hi","Overwrite":true,"Path":"/tmp/hello.txt"}),
            }]
        );

        let update: serde_json::Value = serde_json::from_str(
            r#"{"sessionUpdate":"tool_call_update","toolCallId":"call_7800946240387568052","name":"write_file","status":"completed","kind":"edit","title":"File hello.txt","content":[{"type":"diff","path":"/tmp/hello.txt","newText":"hi"}]}"#,
        )
        .unwrap();
        assert_eq!(
            tr.ingest(&update),
            vec![ConversationEvent::ToolCallUpdate {
                tool_use_id: "call_7800946240387568052".into(),
                content: "/tmp/hello.txt\nhi".into(),
                is_error: false,
            }]
        );
    }

    /// `session/load` の流れ（agy 1.5.11 実測の形）: `tool_call` 1 件に status と結果まで入り、
    /// `tool_call_update` は来ない。`ToolCall` と `ToolCallUpdate` の 2 つにする。
    #[test]
    fn terminal_tool_call_carries_its_result() {
        let mut tr = AcpTranslator::new();
        let done: serde_json::Value = serde_json::from_str(
            r#"{"sessionUpdate":"tool_call","toolCallId":"c1","name":"run_command","status":"completed","kind":"execute","title":"ls","args":{"x":1},"rawInput":{"CommandLine":"ls"},"rawOutput":{"out":"a"},"content":[{"type":"content","content":{"type":"text","text":"a.txt"}}]}"#,
        )
        .unwrap();
        assert_eq!(
            tr.ingest(&done),
            vec![
                ConversationEvent::ToolCall {
                    id: "c1".into(),
                    name: "ls".into(),
                    input: serde_json::json!({"CommandLine":"ls"}),
                },
                ConversationEvent::ToolCallUpdate {
                    tool_use_id: "c1".into(),
                    content: "a.txt".into(),
                    is_error: false,
                },
            ]
        );

        // content が無い（locations だけ）: 本文は status、failed は is_error
        let failed: serde_json::Value = serde_json::from_str(
            r#"{"sessionUpdate":"tool_call","toolCallId":"c2","status":"failed","kind":"read","title":"View x","locations":[{"path":"/x"}],"rawInput":{}}"#,
        )
        .unwrap();
        let ev = tr.ingest(&failed);
        assert_eq!(ev.len(), 2);
        assert_eq!(
            ev[1],
            ConversationEvent::ToolCallUpdate {
                tool_use_id: "c2".into(),
                content: "failed".into(),
                is_error: true,
            }
        );

        // resource_link の block は本文にしない（text と diff だけ）
        let link: serde_json::Value = serde_json::from_str(
            r#"{"sessionUpdate":"tool_call","toolCallId":"c3","status":"completed","title":"gen","rawInput":{},"content":[{"type":"content","content":{"type":"resource_link","uri":"file:///a.png","name":"a.png"}}]}"#,
        )
        .unwrap();
        assert_eq!(
            tr.ingest(&link)[1],
            ConversationEvent::ToolCallUpdate {
                tool_use_id: "c3".into(),
                content: "completed".into(),
                is_error: false,
            }
        );
    }

    /// 会話中の `tool_call`（in_progress）は今までどおり `ToolCall` だけ。終わりは update で来る。
    #[test]
    fn in_progress_tool_call_waits_for_its_update() {
        let mut tr = AcpTranslator::new();
        let call: serde_json::Value = serde_json::from_str(
            r#"{"sessionUpdate":"tool_call","toolCallId":"t9","status":"in_progress","title":"shell","rawInput":{}}"#,
        )
        .unwrap();
        assert_eq!(tr.ingest(&call).len(), 1);
        let done: serde_json::Value = serde_json::from_str(
            r#"{"sessionUpdate":"tool_call_update","toolCallId":"t9","status":"completed"}"#,
        )
        .unwrap();
        assert_eq!(
            tr.ingest(&done).len(),
            1,
            "開始済みなので ToolCall は補わない"
        );
    }

    /// 画像など text でない user の発話は、今は出さない（`UserMessage` は text だけ）。
    #[test]
    fn non_text_user_chunk_is_dropped() {
        let mut tr = AcpTranslator::new();
        let img: serde_json::Value = serde_json::from_str(
            r#"{"sessionUpdate":"user_message_chunk","content":{"type":"image","mimeType":"image/png","data":"AAAA"}}"#,
        )
        .unwrap();
        assert_eq!(tr.ingest(&img), Vec::new());
    }

    /// opencode 2.3.0 は `user_message_chunk` に `messageId` を付ける（2026-11-20 実測）。
    /// 同じ id が続いたら、同じ発話の続き。id が無い（agy）・違う・間に他の update が挟まるなら別の発話。
    #[test]
    fn user_chunks_with_same_message_id_continue_one_message() {
        let chunk = |id: Option<&str>, text: &str| {
            let mut u = serde_json::json!({
                "sessionUpdate": "user_message_chunk",
                "content": {"type": "text", "text": text},
            });
            if let Some(id) = id {
                u["messageId"] = id.into();
            }
            u
        };
        let mut tr = AcpTranslator::new();
        let ingest = |tr: &mut AcpTranslator, u: &serde_json::Value| {
            let c = tr.ingest_user_chunk(u).expect("user の発話");
            (c.text, c.continues)
        };
        assert_eq!(
            ingest(&mut tr, &chunk(Some("m1"), "he")),
            ("he".into(), false)
        );
        assert_eq!(
            ingest(&mut tr, &chunk(Some("m1"), "llo")),
            ("llo".into(), true)
        );
        assert_eq!(
            ingest(&mut tr, &chunk(Some("m2"), "x")),
            ("x".into(), false)
        );
        assert_eq!(ingest(&mut tr, &chunk(None, "y")), ("y".into(), false));
        assert_eq!(
            ingest(&mut tr, &chunk(None, "z")),
            ("z".into(), false),
            "id が無ければ別の発話"
        );

        // 間に他の update が挟まったら、同じ id でも続きにしない
        assert_eq!(
            ingest(&mut tr, &chunk(Some("m3"), "a")),
            ("a".into(), false)
        );
        let answer: serde_json::Value = serde_json::from_str(
            r#"{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"ok"}}"#,
        )
        .unwrap();
        tr.ingest(&answer);
        assert_eq!(
            ingest(&mut tr, &chunk(Some("m3"), "b")),
            ("b".into(), false)
        );

        // user の発話でない update は None。text でない発話も None
        assert!(tr.ingest_user_chunk(&answer).is_none());
        let image = serde_json::json!({"sessionUpdate": "user_message_chunk", "messageId": "m4",
            "content": {"type": "image", "mimeType": "image/png", "data": "AAAA"}});
        assert!(tr.ingest_user_chunk(&image).is_none());
    }

    /// agy の `invoke_subagent`（agy 1.5.19 で実測した update の形）: ToolCall の直後に子の開始、完了の結果から
    /// 子の transcript を取り出す。終わりの update が name / title を運ばなくても読む。
    #[test]
    fn invoke_subagent_emits_launch_and_collects_transcript() {
        let mut tr = AcpTranslator::new();
        let call = serde_json::json!({
            "sessionUpdate": "tool_call", "toolCallId": "s1", "name": "invoke_subagent",
            "title": "Run invoke_subagent", "status": "in_progress",
            "rawInput": {"Prompt": "調べて", "Role": "Researcher", "TypeName": "purple-haze"}
        });
        let ev = tr.ingest(&call);
        assert!(
            matches!(&ev[0], ConversationEvent::ToolCall { name, .. } if name == "Run invoke_subagent")
        );
        assert!(
            matches!(&ev[1], ConversationEvent::SubagentTask { status, backgrounded: Some(true), description: Some(d), .. }
            if status == "running" && d == "Researcher")
        );
        assert!(matches!(
            &ev[2],
            ConversationEvent::SubagentMessage {
                role: agent_chat_protocol::SubagentRole::Prompt,
                ..
            }
        ));
        assert_eq!(ev.len(), 3);
        assert!(tr.take_launches().is_empty());

        let text = "Created the following subagent:\n{\n  \"conversationId\": \"d69a\",\n  \"logAbsoluteUri\": \"file:///tmp/d69a/transcript.jsonl\"\n}\nThe subagent will send you a message.";
        let done = serde_json::json!({
            "sessionUpdate": "tool_call_update", "toolCallId": "s1", "status": "completed",
            "content": [{"type": "content", "content": {"type": "text", "text": text}}]
        });
        let ev = tr.ingest(&done);
        assert!(
            matches!(&ev[..], [ConversationEvent::ToolCallUpdate { .. }]),
            "{ev:?}"
        );
        let launches = tr.take_launches();
        assert_eq!(launches.len(), 1);
        assert_eq!(launches[0].parent_tool_use_id, "s1");
        assert_eq!(launches[0].conversation_id, "d69a");
        assert_eq!(
            launches[0].transcript,
            std::path::PathBuf::from("/tmp/d69a/transcript.jsonl")
        );
        assert!(tr.take_launches().is_empty(), "取り出した分は消える");

        assert!(
            tr.take_pending_launches().is_empty(),
            "読めた起動は解決待ちにしない"
        );

        // 普通の tool の結果に同じ文があっても読まない
        tr.ingest(&serde_json::json!({"sessionUpdate": "tool_call", "toolCallId": "o1", "title": "cat", "status": "in_progress"}));
        tr.ingest(&serde_json::json!({"sessionUpdate": "tool_call_update", "toolCallId": "o1", "status": "completed",
            "content": [{"type": "content", "content": {"type": "text", "text": text}}]}));
        assert!(tr.take_launches().is_empty());
        assert!(tr.take_pending_launches().is_empty());
    }

    /// agy 1.5.20 の実機の形（2026-11-29 に wire を採取）: `tool_call_update` に `content` が無い。
    /// 結果の本文は `completed` だけになり子を読めないので、解決待ちとして名前・種別ごと控える。
    /// failed の起動は解決待ちにしない（開始の event が failed で閉じている）。
    #[test]
    fn invoke_subagent_without_content_is_pended() {
        let mut tr = AcpTranslator::new();
        let input =
            serde_json::json!({"Prompt": "...", "Role": "Payload Check", "TypeName": "research"});
        tr.ingest(&serde_json::json!({"sessionUpdate": "tool_call", "toolCallId": "call_160", "name": "invoke_subagent",
            "title": "Run invoke_subagent", "status": "in_progress", "rawInput": input}));
        let ev = tr.ingest(
            &serde_json::json!({"sessionUpdate": "tool_call_update", "toolCallId": "call_160",
            "name": "invoke_subagent", "args": input, "status": "completed", "kind": "other",
            "title": "Run invoke_subagent", "rawInput": input}),
        );
        assert!(
            matches!(&ev[..], [ConversationEvent::ToolCallUpdate { content, is_error: false, .. }] if content == "completed"),
            "{ev:?}"
        );
        assert!(tr.take_launches().is_empty());
        assert_eq!(
            tr.take_pending_launches(),
            vec![PendingLaunch {
                parent_tool_use_id: "call_160".into(),
                description: Some("Payload Check".into()),
                subagent_type: Some("research".into()),
            }]
        );
        assert!(
            tr.take_pending_launches().is_empty(),
            "取り出した分は消える"
        );

        tr.ingest(&serde_json::json!({"sessionUpdate": "tool_call", "toolCallId": "f1", "name": "invoke_subagent",
            "status": "in_progress", "rawInput": input}));
        tr.ingest(&serde_json::json!({"sessionUpdate": "tool_call_update", "toolCallId": "f1", "status": "failed"}));
        assert!(tr.take_pending_launches().is_empty());
    }

    /// `run_workflow`（agy 1.6.4 の実測 wire、2026-12-24）: tool の開始〜終了を 1 つの task にする。
    /// 子の会話は ACP に出ないので、子ごとの追従（launches / pending）は作らない。
    #[test]
    fn run_workflow_is_one_task_from_start_to_end() {
        let mut tr = AcpTranslator::new();
        let update = |kind: &str, status: &str| {
            serde_json::json!({"sessionUpdate": kind, "toolCallId": "call_w", "name": "run_workflow",
                "title": "Run run_workflow", "kind": "other", "status": status,
                "rawInput": {"Description": "probe", "Script": "phase(\"probe\")", "WaitMsBeforeAsync": 10000}})
        };
        let task = |ev: &ConversationEvent| match ev {
            ConversationEvent::SubagentTask {
                parent_tool_use_id,
                status,
                description,
                subagent_type,
                backgrounded,
                ..
            } => Some((
                parent_tool_use_id.clone(),
                status.clone(),
                description.clone().unwrap_or_default(),
                subagent_type.clone().unwrap_or_default(),
                *backgrounded,
            )),
            _ => None,
        };
        let expected = |status: &str| {
            Some((
                "call_w".to_string(),
                status.to_string(),
                "probe".to_string(),
                "workflow".to_string(),
                Some(false),
            ))
        };
        let ev = tr.ingest(&update("tool_call", "in_progress"));
        assert!(matches!(&ev[0], ConversationEvent::ToolCall { .. }));
        assert_eq!(task(&ev[1]), expected("running"));
        let ev = tr.ingest(&update("tool_call_update", "completed"));
        assert!(matches!(&ev[0], ConversationEvent::ToolCallUpdate { .. }));
        assert_eq!(task(&ev[1]), expected("completed"));
        assert!(tr.take_launches().is_empty() && tr.take_pending_launches().is_empty());

        // 結果まで入った 1 件（load の流れ）と失敗
        let ev = tr.ingest(&update("tool_call", "failed"));
        assert_eq!(ev.last().and_then(task), expected("failed"));
    }
}
