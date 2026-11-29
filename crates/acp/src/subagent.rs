//! agy の `invoke_subagent`（子の会話）を [`ConversationEvent::SubagentTask`] /
//! [`ConversationEvent::SubagentMessage`] に写す。
//!
//! claude は子の発話も進捗も 1 本の stream に混ぜて流すが、agy（ACP）は流さない。親の stream に
//! 出るのは `invoke_subagent` の呼び出しと、子の完了を待たずに返る「起動した」という結果だけ（実測では 17 秒かかったこともある）。子の中身は、
//! 結果に書かれた `logAbsoluteUri`（子の `transcript.jsonl`）に 1 行 1 step で追記される。
//! 本 module はその両方を読む:
//!
//! - [`is_invoke_subagent`] / [`launch_events`]: 親の `tool_call` から、子の開始の event を作る
//! - [`parse_launch`]: 結果の本文から子の会話 id と transcript の path を取り出す
//! - [`TranscriptTail`]: transcript を末尾まで読み進め、新しい step を event にする
//!
//! ## 実測（ACP の update の形は agy 1.5.19、transcript は 2026-11-28 の実物 — 親 `104941a7` / 子 `039c446e`）
//!
//! - 親の turn は子の完了を待たない。`invoke_subagent` の直後に親は turn を閉じ、子の報告は
//!   数分後に親の次の turn として届く。だから子の追従は親の turn を跨いで続ける
//! - 子の完了は 2 通り: `send_message` を呼んで `Message sent to …` の結果が来る、または
//!   `tool_calls` の無い `PLANNER_RESPONSE` で子の turn が終わる（runtime が親に配送する）。
//!   ただし `tool_calls` の無い応答は「background の command を待っている」途中にも出る
//!   （子 `039c446e` の step 49）ので、それだけでは完了にしない。親に次の動きがあり、かつ
//!   子がその応答のまま [`TranscriptTail::quiet`] 以上止まっている時にだけ完了とみなす
//! - transcript の `args` の値は JSON の文字列として二重に包まれている（`"\"purple-haze\""`）

use std::io::{Read as _, Seek as _, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use agent_chat_protocol::{ConversationEvent, SubagentRole};

/// 子の tool 結果を親に運ぶ時の上限（claude の翻訳層と同じ大きさ）。
const TOOL_RESULT_MAX_CHARS: usize = 2000;
/// 子が「tool_calls の無い応答」のまま止まっていれば完了とみなす長さ（親に次の動きがあった時）。
pub const DEFAULT_QUIET: Duration = Duration::from_millis(1500);
/// transcript が現れるのを待つ上限。超えたら追従を諦めて failed で閉じる（Dock に幽霊を残さない）。
pub const DEFAULT_APPEAR_TIMEOUT: Duration = Duration::from_secs(60);

/// `tool_call` / `tool_call_update` の update が `invoke_subagent` か。
pub fn is_invoke_subagent(update: &serde_json::Value) -> bool {
    let name = update.get("name").and_then(|v| v.as_str());
    let title = update.get("title").and_then(|v| v.as_str());
    name == Some("invoke_subagent")
        || matches!(title, Some("Run invoke_subagent" | "invoke_subagent"))
}

/// transcript の `args` の値は JSON の文字列で包まれていることがある（`"\"x\""`）。包みを剥がす。
///
/// 長い値は agy が切り詰めて書く（実測: 子 `039c446e` の step 51）: 閉じの `"` が無いまま
/// 改行 + `<truncated N bytes>` が付く。その時は読める所まで剥がし、省略を添える。
pub fn unwrap_json_string(s: &str) -> String {
    let trimmed = s.trim();
    if !trimmed.starts_with('"') {
        return s.to_string();
    }
    if let Ok(inner) = serde_json::from_str::<String>(trimmed) {
        return inner;
    }
    if let Some((head, omitted)) = split_truncation(trimmed)
        && let Some(inner) = decode_unterminated(head)
    {
        return format!("{inner}…（{omitted} 省略）");
    }
    s.to_string()
}

/// `…\n<truncated N bytes>` を本体と「N bytes」に分ける。
fn split_truncation(s: &str) -> Option<(&str, &str)> {
    let at = s.rfind("\n<truncated ")?;
    let marker = s[at + 1..].strip_prefix("<truncated ")?.strip_suffix('>')?;
    Some((&s[..at], marker))
}

/// 閉じの無い JSON の文字列（`"abc\n de`）を decode する。切れ目が escape の途中なら、
/// 読める所まで末尾を削る（`\` や `\u30` は最大 5 文字）。
fn decode_unterminated(head: &str) -> Option<String> {
    let mut end = head.len();
    for _ in 0..6 {
        if let Ok(inner) = serde_json::from_str::<String>(&format!("{}\"", &head[..end])) {
            return Some(inner);
        }
        end = head[..end].char_indices().last()?.0;
    }
    None
}

/// 値を文字列として読む（包みを剥がす）。文字列でなければ JSON にする。空なら None。
fn value_text(value: Option<&serde_json::Value>) -> Option<String> {
    let text = match value? {
        serde_json::Value::String(s) => unwrap_json_string(s),
        serde_json::Value::Null => return None,
        other => other.to_string(),
    };
    (!text.trim().is_empty()).then_some(text)
}

fn first_line(s: &str) -> String {
    s.lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or_default()
        .to_string()
}

/// 親の `invoke_subagent` の呼び出しから、子の開始を表す event を作る。
///
/// - `SubagentTask`（status = running、background）: Dock に載せる。`invoke_subagent` の tool
///   自体は子の完了を待たずに completed になるので、background にしないと tool の完了と同時に Dock から消える
/// - `SubagentMessage`（Prompt）: 親が子に渡した指示
///
/// `status` は update の status。failed / cancelled なら task も failed で出す。
pub fn launch_events(id: &str, update: &serde_json::Value, status: &str) -> Vec<ConversationEvent> {
    let (description, subagent_type) = launch_identity(update);
    let prompt = launch_field(update, "Prompt");
    let task_status = if matches!(status, "failed" | "cancelled") {
        "failed"
    } else {
        "running"
    };
    let mut out = vec![ConversationEvent::SubagentTask {
        parent_tool_use_id: id.to_string(),
        task_id: id.to_string(),
        status: task_status.to_string(),
        description,
        subagent_type,
        backgrounded: Some(true),
        last_tool_name: None,
        total_tokens: None,
        tool_uses: None,
        duration_ms: None,
        summary: None,
    }];
    if let Some(text) = prompt {
        out.push(ConversationEvent::SubagentMessage {
            parent_tool_use_id: id.to_string(),
            role: SubagentRole::Prompt,
            text,
        });
    }
    out
}

/// `invoke_subagent` の input（`rawInput`、無ければ `args`）の field。
fn launch_field(update: &serde_json::Value, key: &str) -> Option<String> {
    let input = update
        .get("rawInput")
        .filter(|v| v.is_object())
        .or_else(|| update.get("args"));
    value_text(input.and_then(|i| i.get(key)))
}

/// 子の名前（`Role`、無ければ `Prompt` の先頭行）と種別（`TypeName`）。
pub fn launch_identity(update: &serde_json::Value) -> (Option<String>, Option<String>) {
    let description = launch_field(update, "Role")
        .or_else(|| launch_field(update, "Prompt").as_deref().map(first_line));
    (description, launch_field(update, "TypeName"))
}

/// 子の起動の結果（`Created the following subagent: {…}`）から読んだもの。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubagentLaunch {
    /// 親の `invoke_subagent` の toolCallId。
    pub parent_tool_use_id: String,
    pub conversation_id: String,
    /// 子の `transcript.jsonl`。
    pub transcript: PathBuf,
    /// 親が付けた役名（`Role`）。進捗の `SubagentTask` にも毎回載せる。
    pub description: Option<String>,
    /// 子の種別（`TypeName`）。
    pub subagent_type: Option<String>,
}

/// 結果の本文から子の会話 id と transcript の path を取り出す。JSON の前後に文があってよい。
pub fn parse_launch(parent_tool_use_id: &str, text: &str) -> Option<SubagentLaunch> {
    let start = text.find("Created the following subagent").unwrap_or(0);
    let rest = &text[start..];
    let json = &rest[rest.find('{')?..];
    let value = serde_json::Deserializer::from_str(json)
        .into_iter::<serde_json::Value>()
        .next()?
        .ok()?;
    let conversation_id = value.get("conversationId")?.as_str()?.to_string();
    let transcript = file_uri_to_path(value.get("logAbsoluteUri")?.as_str()?)?;
    Some(SubagentLaunch {
        parent_tool_use_id: parent_tool_use_id.to_string(),
        conversation_id,
        transcript,
        description: None,
        subagent_type: None,
    })
}

/// `file:///a/b%20c` → `/a/b c`。`file://` でなければ None。
pub fn file_uri_to_path(uri: &str) -> Option<PathBuf> {
    let rest = uri.strip_prefix("file://")?;
    // `file://localhost/...` も受ける
    let rest = rest.strip_prefix("localhost").unwrap_or(rest);
    if !rest.starts_with('/') {
        return None;
    }
    let bytes = rest.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(h), Some(l)) = (hex(bytes[i + 1]), hex(bytes[i + 2]))
        {
            out.push(h << 4 | l);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    Some(PathBuf::from(String::from_utf8(out).ok()?))
}

fn hex(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// tool の結果の先頭に付く `Created At: …` / `Completed At: …` の行を剥がす。
fn strip_result_boilerplate(s: &str) -> String {
    let mut rest = s;
    loop {
        let line_end = rest.find('\n').unwrap_or(rest.len());
        let line = &rest[..line_end];
        if line.starts_with("Created At:") || line.starts_with("Completed At:") {
            rest = rest.get(line_end + 1..).unwrap_or("");
        } else {
            return rest.to_string();
        }
    }
}

fn truncate_chars(s: &str, max: usize) -> String {
    let total = s.chars().count();
    if total <= max {
        return s.to_string();
    }
    let head: String = s.chars().take(max).collect();
    format!("{head}…（{} 文字省略）", total - max)
}

/// 子の `transcript.jsonl` を読み進める（1 子 = 1 個）。
///
/// 読むのは呼び手が決めた時（host は一定間隔で [`Self::poll`] を呼ぶ）。行の途中で読み終えた分は
/// 次に回す（書き手が 1 行を書き切る前に読むことがある）。
#[derive(Debug)]
pub struct TranscriptTail {
    parent_tool_use_id: String,
    path: PathBuf,
    description: Option<String>,
    subagent_type: Option<String>,
    /// 読み終えた byte 数。
    offset: u64,
    /// 改行がまだ来ていない行の頭。
    partial: Vec<u8>,
    started: Instant,
    /// 最後に新しい行を読んだ時刻（無ければ開始の時刻）。
    last_line_at: Instant,
    /// 最後に読んだ step が「tool_calls の無い PLANNER_RESPONSE」か。
    idle_final: bool,
    /// その応答の後に親が動いた（[`Self::on_parent_activity`]）。quiet を過ぎた poll で閉じる。
    /// 子が新しい行を書いたら消す。
    parent_moved: bool,
    /// 直前の step が `send_message` を呼んだ（次の結果で完了）。
    awaiting_send_result: bool,
    tool_uses: u64,
    total_tokens: Option<u64>,
    last_tool_name: Option<String>,
    summary: Option<String>,
    /// `summary` は send_message の本文（後の応答で上書きしない）。
    summary_from_send: bool,
    /// 最後に出した `SubagentTask` の中身（変化が無ければ出さない）。
    last_reported: Option<(u64, Option<u64>, Option<String>)>,
    done: bool,
    /// 親に動きがあった時、子の「tool_calls の無い応答」をどれだけ待って完了とみなすか。
    pub quiet: Duration,
    /// transcript が現れるのを待つ上限。
    pub appear_timeout: Duration,
}

impl TranscriptTail {
    pub fn new(launch: &SubagentLaunch) -> Self {
        let now = Instant::now();
        Self {
            parent_tool_use_id: launch.parent_tool_use_id.clone(),
            path: launch.transcript.clone(),
            description: launch.description.clone(),
            subagent_type: launch.subagent_type.clone(),
            offset: 0,
            partial: Vec::new(),
            started: now,
            last_line_at: now,
            idle_final: false,
            parent_moved: false,
            awaiting_send_result: false,
            tool_uses: 0,
            total_tokens: None,
            last_tool_name: None,
            summary: None,
            summary_from_send: false,
            last_reported: None,
            done: false,
            quiet: DEFAULT_QUIET,
            appear_timeout: DEFAULT_APPEAR_TIMEOUT,
        }
    }

    pub fn parent_tool_use_id(&self) -> &str {
        &self.parent_tool_use_id
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// 完了を出し終えた（以降は読まない）。
    pub fn is_done(&self) -> bool {
        self.done
    }

    /// 新しく追記された行を読み、event にする。完了を見たら最後に completed の `SubagentTask`。
    pub fn poll(&mut self) -> Vec<ConversationEvent> {
        let mut out = Vec::new();
        if self.done {
            return out;
        }
        let lines = match self.read_new_lines() {
            Ok(lines) => lines,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                if self.offset == 0 && self.started.elapsed() >= self.appear_timeout {
                    tracing::warn!(path = %self.path.display(), "subagent の transcript が現れない。追従を諦める");
                    out.push(self.task_event("failed"));
                    self.done = true;
                }
                return out;
            }
            Err(e) => {
                tracing::debug!(path = %self.path.display(), error = %e, "subagent の transcript を読めない");
                return out;
            }
        };
        if !lines.is_empty() {
            self.last_line_at = Instant::now();
            self.parent_moved = false;
        }
        for line in lines {
            if self.done {
                break;
            }
            let Ok(step) = serde_json::from_slice::<serde_json::Value>(&line) else {
                continue;
            };
            self.on_step(&step, &mut out);
        }
        if !self.done && self.parent_moved && self.idle_final && self.quiet_passed() {
            out.push(self.complete());
        }
        if !self.done {
            let report = (
                self.tool_uses,
                self.total_tokens,
                self.last_tool_name.clone(),
            );
            if self.last_reported.as_ref() != Some(&report) {
                self.last_reported = Some(report);
                out.push(self.task_event("running"));
            }
        }
        out
    }

    /// 親に次の動きがあった。読み切った上で、子が「tool_calls の無い応答」のまま
    /// [`Self::quiet`] 以上止まっていれば、子の turn は終わったとみなして閉じる。
    ///
    /// まだ quiet に届いていなければ「親が動いた」を覚えておき、quiet を過ぎた後の [`Self::poll`]
    /// で閉じる（親の応答が quiet 以内に出し終わると、次の判定の機会が来ないため）。
    pub fn on_parent_activity(&mut self) -> Vec<ConversationEvent> {
        let mut out = self.poll();
        if self.done || !self.idle_final {
            return out;
        }
        if self.quiet_passed() {
            out.push(self.complete());
        } else {
            self.parent_moved = true;
        }
        out
    }

    fn quiet_passed(&self) -> bool {
        self.last_line_at.elapsed() >= self.quiet
    }

    /// 追従をやめる（親の中断・接続の終了）。読み切ってから、まだ閉じていなければ completed で閉じる。
    pub fn finish(&mut self) -> Vec<ConversationEvent> {
        let mut out = self.poll();
        if !self.done {
            out.push(self.complete());
        }
        out
    }

    fn complete(&mut self) -> ConversationEvent {
        self.done = true;
        self.task_event("completed")
    }

    fn task_event(&self, status: &str) -> ConversationEvent {
        let done = status != "running";
        ConversationEvent::SubagentTask {
            parent_tool_use_id: self.parent_tool_use_id.clone(),
            task_id: self.parent_tool_use_id.clone(),
            status: status.to_string(),
            // 起動の task と同じ名前・種別・background を毎回運ぶ。途中で attach した受け手は
            // 起動の task を持たない（History は Subagent を控えない）ので、無いと Dock に出ない
            description: self.description.clone(),
            subagent_type: self.subagent_type.clone(),
            backgrounded: Some(true),
            last_tool_name: self.last_tool_name.clone(),
            total_tokens: self.total_tokens,
            tool_uses: Some(self.tool_uses),
            duration_ms: Some(self.started.elapsed().as_millis() as u64),
            summary: if done { self.summary.clone() } else { None },
        }
    }

    fn read_new_lines(&mut self) -> std::io::Result<Vec<Vec<u8>>> {
        let mut file = std::fs::File::open(&self.path)?;
        let len = file.metadata()?.len();
        if len < self.offset {
            // 書き直された（短くなった）。頭から読み直さない — 既に出した step を重ねて出さない。
            self.offset = len;
            self.partial.clear();
            return Ok(Vec::new());
        }
        if len == self.offset {
            return Ok(Vec::new());
        }
        file.seek(SeekFrom::Start(self.offset))?;
        let mut buf = Vec::with_capacity((len - self.offset) as usize);
        file.take(len - self.offset).read_to_end(&mut buf)?;
        self.offset += buf.len() as u64;
        self.partial.extend_from_slice(&buf);
        let mut lines = Vec::new();
        while let Some(pos) = self.partial.iter().position(|&b| b == b'\n') {
            let line: Vec<u8> = self.partial.drain(..=pos).collect();
            let line = &line[..line.len() - 1];
            if !line.iter().all(u8::is_ascii_whitespace) {
                lines.push(line.to_vec());
            }
        }
        Ok(lines)
    }

    fn message(&self, role: SubagentRole, text: String) -> ConversationEvent {
        ConversationEvent::SubagentMessage {
            parent_tool_use_id: self.parent_tool_use_id.clone(),
            role,
            text,
        }
    }

    fn on_step(&mut self, step: &serde_json::Value, out: &mut Vec<ConversationEvent>) {
        let kind = step.get("type").and_then(|v| v.as_str());
        let source = step.get("source").and_then(|v| v.as_str());
        match kind {
            Some("PLANNER_RESPONSE") => {
                let tokens = ["input_tokens", "cache_read_tokens", "output_tokens"]
                    .iter()
                    .filter_map(|k| step.get(*k).and_then(|v| v.as_u64()))
                    .sum::<u64>();
                if tokens > 0 {
                    self.total_tokens = Some(tokens);
                }
                if let Some(thinking) = value_text(step.get("thinking")) {
                    out.push(self.message(SubagentRole::Thinking, thinking));
                }
                let calls = step
                    .get("tool_calls")
                    .and_then(|v| v.as_array())
                    .cloned()
                    .unwrap_or_default();
                for call in &calls {
                    let name = call
                        .get("name")
                        .and_then(|v| v.as_str())
                        .unwrap_or("tool")
                        .to_string();
                    let args = call.get("args").map(unwrap_args).unwrap_or_default();
                    if name == "send_message" {
                        if let Some(message) = value_text(args.get("Message")) {
                            self.summary = Some(message);
                            self.summary_from_send = true;
                        }
                        self.awaiting_send_result = true;
                    }
                    self.tool_uses += 1;
                    self.last_tool_name = Some(name.clone());
                    // claude の SubagentRole::ToolUse と同じ形（name + 改行 + input の JSON）
                    out.push(self.message(SubagentRole::ToolUse, format!("{name}\n{args}")));
                }
                if let Some(content) = value_text(step.get("content")) {
                    out.push(self.message(SubagentRole::Text, content.clone()));
                    // send_message を使わずに終わる子は、最後の「tool_calls の無い応答」が報告に
                    // なる（runtime が親に配送する）。send_message の本文があればそちらが優先
                    if calls.is_empty() && !self.summary_from_send {
                        self.summary = Some(content);
                    }
                }
                self.idle_final =
                    calls.is_empty() && step.get("status").and_then(|v| v.as_str()) == Some("DONE");
            }
            Some("GENERIC") if source == Some("MODEL") => {
                self.idle_final = false;
                if let Some(content) = value_text(step.get("content")) {
                    let body = strip_result_boilerplate(&content);
                    let finished_send = self.awaiting_send_result
                        && body.trim_start().starts_with("Message sent to");
                    if !body.trim().is_empty() {
                        out.push(self.message(
                            SubagentRole::ToolResult,
                            truncate_chars(&body, TOOL_RESULT_MAX_CHARS),
                        ));
                    }
                    if finished_send {
                        out.push(self.complete());
                    }
                }
            }
            // 子の会話の system message（hook の注入、親からの指示の配送など）は運ばない。
            // 指示は親の rawInput から Prompt として出している。
            _ => {
                self.idle_final = false;
            }
        }
    }
}

/// tool_calls の `args` を、値の包みを剥がした JSON object にする。
fn unwrap_args(args: &serde_json::Value) -> serde_json::Value {
    match args {
        serde_json::Value::Object(map) => serde_json::Value::Object(
            map.iter()
                .map(|(k, v)| {
                    let v = match v {
                        serde_json::Value::String(s) => {
                            let trimmed = s.trim();
                            if trimmed.starts_with('"') {
                                serde_json::Value::String(unwrap_json_string(s))
                            } else if trimmed.starts_with('{') || trimmed.starts_with('[') {
                                serde_json::from_str(trimmed).unwrap_or_else(|_| v.clone())
                            } else {
                                v.clone()
                            }
                        }
                        other => other.clone(),
                    };
                    (k.clone(), v)
                })
                .collect(),
        ),
        other => other.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write as _;

    /// test ごとの一時 dir（dev 依存を増やさない）。
    fn temp_transcript(tag: &str) -> PathBuf {
        static N: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "agent-chat-acp-subagent-{}-{}-{tag}",
            std::process::id(),
            N.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir.join("transcript.jsonl")
    }

    fn append(path: &Path, text: &str) {
        let mut f = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .unwrap();
        f.write_all(text.as_bytes()).unwrap();
    }

    fn tail_for(path: &Path) -> TranscriptTail {
        TranscriptTail::new(&SubagentLaunch {
            parent_tool_use_id: "call_1".into(),
            conversation_id: "c1".into(),
            transcript: path.to_path_buf(),
            description: None,
            subagent_type: None,
        })
    }

    fn task_status(ev: &ConversationEvent) -> Option<&str> {
        match ev {
            ConversationEvent::SubagentTask { status, .. } => Some(status),
            _ => None,
        }
    }

    // 実測の行の形（子 039c446e。thinking は子 039c446e には無く、005db474 などの PLANNER_RESPONSE にある）
    const SYSTEM: &str = r#"{"step_index": 3, "source": "SYSTEM", "type": "SYSTEM_MESSAGE", "status": "DONE", "content": "[Message] sender=parent content=調べて"}"#;
    const PLAN_TOOLS: &str = r#"{"step_index": 4, "source": "MODEL", "type": "PLANNER_RESPONSE", "status": "DONE", "input_tokens": 13395, "cache_read_tokens": 0, "output_tokens": 457, "thinking": "まず読む", "tool_calls": [{"name": "read_file", "args": {"Path": "\"/a/SKILL.md\""}}, {"name": "run_command", "args": {"CommandLine": "\"ls\"", "WaitMsBeforeAsync": "10000"}}]}"#;
    const RESULT: &str = r#"{"step_index": 5, "source": "MODEL", "type": "GENERIC", "status": "DONE", "content": "Created At: 2026-11-28T11:53:25+09:00\nCompleted At: 2026-11-28T11:53:28+09:00\nCreated At: 2026-11-28T11:53:25+09:00\nCompleted At: 2026-11-28T11:53:28+09:00\nShowing lines 1-13 of 13"}"#;
    const WAITING: &str = r#"{"step_index": 49, "source": "MODEL", "type": "PLANNER_RESPONSE", "status": "DONE", "input_tokens": 3485, "cache_read_tokens": 246310, "output_tokens": 54, "content": "バックグラウンドの完了を待機しています。"}"#;
    const SEND: &str = r###"{"step_index": 51, "source": "MODEL", "type": "PLANNER_RESPONSE", "status": "DONE", "input_tokens": 2181, "cache_read_tokens": 248363, "output_tokens": 11561, "tool_calls": [{"name": "send_message", "args": {"Message": "\"## Report\\n本文\"", "Recipient": "\"104941a7\""}}]}"###;
    const SENT: &str = r#"{"step_index": 52, "source": "MODEL", "type": "GENERIC", "status": "DONE", "content": "Created At: 2026-11-28T11:58:29+09:00\nCompleted At: 2026-11-28T11:58:30+09:00\nCreated At: 2026-11-28T11:58:29+09:00\nCompleted At: 2026-11-28T11:58:30+09:00\nMessage sent to \"104941a7\"."}"#;

    #[test]
    fn detects_invoke_subagent_by_name_or_title() {
        assert!(is_invoke_subagent(
            &serde_json::json!({"name": "invoke_subagent"})
        ));
        assert!(is_invoke_subagent(
            &serde_json::json!({"title": "Run invoke_subagent"})
        ));
        assert!(!is_invoke_subagent(
            &serde_json::json!({"name": "run_command", "title": "ls"})
        ));
    }

    /// 開始の event: Role が説明、TypeName が種別、Prompt は指示として 1 件。値の包みは剥がす。
    #[test]
    fn launch_events_from_raw_input_and_wrapped_args() {
        let update = serde_json::json!({
            "name": "invoke_subagent", "title": "Run invoke_subagent", "status": "in_progress",
            "rawInput": {"Prompt": "調べて\n詳しく", "Role": "TeamB Purple Haze Researcher", "TypeName": "purple-haze"}
        });
        let ev = launch_events("call_1", &update, "in_progress");
        assert_eq!(
            ev,
            vec![
                ConversationEvent::SubagentTask {
                    parent_tool_use_id: "call_1".into(),
                    task_id: "call_1".into(),
                    status: "running".into(),
                    description: Some("TeamB Purple Haze Researcher".into()),
                    subagent_type: Some("purple-haze".into()),
                    backgrounded: Some(true),
                    last_tool_name: None,
                    total_tokens: None,
                    tool_uses: None,
                    duration_ms: None,
                    summary: None,
                },
                ConversationEvent::SubagentMessage {
                    parent_tool_use_id: "call_1".into(),
                    role: SubagentRole::Prompt,
                    text: "調べて\n詳しく".into(),
                },
            ]
        );
        // rawInput が無く args（transcript と同じ二重の包み）、Role が無ければ Prompt の先頭行
        let update = serde_json::json!({"name": "invoke_subagent",
            "args": {"Prompt": "\"\\n調べて\\n詳しく\"", "TypeName": "\"purple-haze\""}});
        let ev = launch_events("c", &update, "failed");
        assert!(
            matches!(&ev[0], ConversationEvent::SubagentTask { status, description, subagent_type, .. }
            if status == "failed" && description.as_deref() == Some("調べて") && subagent_type.as_deref() == Some("purple-haze"))
        );
    }

    /// 実測の結果本文（前に Created At の行、後ろに案内の文）から id と path を取り出す。
    #[test]
    fn parse_launch_from_result_text() {
        let text = "Created At: 2026-11-28T11:53:02+09:00\nCreated the following subagent:\n{\n  \"conversationId\": \"039c446e\",\n  \"logAbsoluteUri\": \"file:///Users/me/My%20Dir/brain/039c446e/.system_generated/logs/transcript.jsonl\",\n  \"workspaceUris\": [\"file:///Users/me/repo\"]\n}\nThe subagent will send you a message when it has completed its task.";
        assert_eq!(
            parse_launch("call_1", text),
            Some(SubagentLaunch {
                parent_tool_use_id: "call_1".into(),
                conversation_id: "039c446e".into(),
                transcript: PathBuf::from(
                    "/Users/me/My Dir/brain/039c446e/.system_generated/logs/transcript.jsonl"
                ),
                description: None,
                subagent_type: None,
            })
        );
        assert_eq!(parse_launch("x", "completed"), None);
        assert_eq!(file_uri_to_path("https://x/y"), None);
    }

    /// 追記を追う: thinking / tool_use / tool_result を順に、進捗の task を 1 回ぶん。
    /// send_message の結果で completed（summary = send_message の本文）。以降は読まない。
    #[test]
    fn tail_follows_steps_and_completes_on_send_message_result() {
        let path = temp_transcript("send");
        let mut tail = tail_for(&path);
        assert!(tail.poll().is_empty(), "まだ無い file は待つ");

        append(&path, &format!("{SYSTEM}\n{PLAN_TOOLS}\n"));
        let ev = tail.poll();
        assert_eq!(
            ev[..3],
            [
                ConversationEvent::SubagentMessage {
                    parent_tool_use_id: "call_1".into(),
                    role: SubagentRole::Thinking,
                    text: "まず読む".into()
                },
                ConversationEvent::SubagentMessage {
                    parent_tool_use_id: "call_1".into(),
                    role: SubagentRole::ToolUse,
                    text: "read_file\n{\"Path\":\"/a/SKILL.md\"}".into()
                },
                ConversationEvent::SubagentMessage {
                    parent_tool_use_id: "call_1".into(),
                    role: SubagentRole::ToolUse,
                    text: "run_command\n{\"CommandLine\":\"ls\",\"WaitMsBeforeAsync\":\"10000\"}"
                        .into()
                },
            ]
        );
        assert!(
            matches!(&ev[3], ConversationEvent::SubagentTask { status, tool_uses: Some(2), total_tokens: Some(13852), last_tool_name: Some(n), summary: None, .. }
            if status == "running" && n == "run_command"),
            "{:?}",
            ev[3]
        );
        assert_eq!(ev.len(), 4);
        assert!(tail.poll().is_empty(), "変化が無ければ何も出さない");

        // 行の途中で読んでも、改行が来るまで持ち越す
        let (head, rest) = RESULT.split_at(40);
        append(&path, head);
        assert!(tail.poll().is_empty());
        append(&path, &format!("{rest}\n"));
        let ev = tail.poll();
        assert_eq!(
            ev[0],
            ConversationEvent::SubagentMessage {
                parent_tool_use_id: "call_1".into(),
                role: SubagentRole::ToolResult,
                text: "Showing lines 1-13 of 13".into()
            }
        );

        // tool_calls の無い応答（background 待ち）は完了ではない
        append(&path, &format!("{WAITING}\n"));
        let ev = tail.poll();
        assert!(
            ev.iter().all(|e| task_status(e) != Some("completed")),
            "{ev:?}"
        );

        append(&path, &format!("{SEND}\n{SENT}\n{WAITING}\n"));
        let ev = tail.poll();
        let last = ev.last().unwrap();
        assert!(
            matches!(last, ConversationEvent::SubagentTask { status, tool_uses: Some(3), summary: Some(s), last_tool_name: Some(n), .. }
            if status == "completed" && s == "## Report\n本文" && n == "send_message"),
            "{last:?}"
        );
        assert!(tail.is_done());
        assert!(!ev.iter().any(|e| matches!(e, ConversationEvent::SubagentMessage { role: SubagentRole::Text, text, .. } if text.contains("待機"))),
            "完了の後の行は読まない");
        assert!(tail.poll().is_empty());
        assert!(tail.finish().is_empty(), "閉じた後は finish でも出さない");
    }

    /// send_message を呼ばずに終わる子: 親に次の動きがあり、子が tool_calls の無い応答のまま
    /// quiet 以上止まっていれば completed（summary = 最後の応答）。止まって間もない間は閉じない。
    #[test]
    fn parent_activity_closes_idle_final_response_after_quiet() {
        let path = temp_transcript("idle");
        let mut tail = tail_for(&path);
        tail.quiet = Duration::from_secs(3600);
        append(&path, &format!("{PLAN_TOOLS}\n{RESULT}\n{WAITING}\n"));
        let ev = tail.on_parent_activity();
        assert!(
            ev.iter().all(|e| task_status(e) != Some("completed")),
            "quiet の前は閉じない"
        );

        tail.quiet = Duration::ZERO;
        let ev = tail.on_parent_activity();
        assert!(
            matches!(&ev[..], [ConversationEvent::SubagentTask { status, summary: Some(s), .. }]
            if status == "completed" && s == "バックグラウンドの完了を待機しています。"),
            "{ev:?}"
        );
    }

    /// tool を回している最中の子は、親に動きがあっても閉じない。
    #[test]
    fn parent_activity_keeps_busy_child_open() {
        let path = temp_transcript("busy");
        let mut tail = tail_for(&path);
        tail.quiet = Duration::ZERO;
        append(&path, &format!("{PLAN_TOOLS}\n"));
        let ev = tail.on_parent_activity();
        assert!(
            ev.iter().all(|e| task_status(e) != Some("completed")),
            "{ev:?}"
        );
        assert!(!tail.is_done());
    }

    /// finish（中断・接続の終了）: 読み残しを読み切ってから completed で閉じる。
    #[test]
    fn finish_drains_then_completes() {
        let path = temp_transcript("finish");
        let mut tail = tail_for(&path);
        append(&path, &format!("{PLAN_TOOLS}\n"));
        let ev = tail.finish();
        assert!(ev.iter().any(|e| matches!(
            e,
            ConversationEvent::SubagentMessage {
                role: SubagentRole::Thinking,
                ..
            }
        )));
        assert!(
            matches!(ev.last(), Some(ConversationEvent::SubagentTask { status, tool_uses: Some(2), .. }) if status == "completed")
        );
        assert!(tail.is_done());
    }

    /// transcript が現れないまま上限を過ぎたら failed で閉じる（Dock に幽霊を残さない）。
    #[test]
    fn missing_transcript_gives_up_after_timeout() {
        let path = temp_transcript("missing");
        let mut tail = tail_for(&path);
        tail.appear_timeout = Duration::ZERO;
        let ev = tail.poll();
        assert!(
            matches!(&ev[..], [ConversationEvent::SubagentTask { status, .. }] if status == "failed"),
            "{ev:?}"
        );
        assert!(tail.is_done());
    }

    /// agy は長い値を transcript で切り詰める（実測: 子 039c446e の step 51、`truncated_fields`）。
    /// 包みの閉じ `"` が無いまま `\n<truncated N bytes>` が付くので、そのままでは JSON の文字列として
    /// 読めない。読める所まで剥がし、省略を添える（summary に生の `"` や `\n` を出さない）。
    #[test]
    fn truncated_wrapped_values_are_unwrapped() {
        assert_eq!(
            unwrap_json_string("\"## Report\\n\\n本文の途中\n<truncated 40239 bytes>"),
            "## Report\n\n本文の途中…（40239 bytes 省略）"
        );
        // 切れ目が escape の途中（`\` だけ残る / `\u30` で切れる）
        assert_eq!(
            unwrap_json_string("\"a\\nb\\\n<truncated 5 bytes>"),
            "a\nb…（5 bytes 省略）"
        );
        assert_eq!(
            unwrap_json_string("\"x\\u30\n<truncated 9 bytes>"),
            "x…（9 bytes 省略）"
        );
        // 包まれていない値・包みの無い切り詰めはそのまま
        assert_eq!(unwrap_json_string("10000"), "10000");

        let path = temp_transcript("truncated");
        let mut tail = tail_for(&path);
        let send = serde_json::json!({"step_index": 51, "source": "MODEL", "type": "PLANNER_RESPONSE",
            "status": "DONE", "truncated_fields": ["tool_calls"],
            "tool_calls": [{"name": "send_message", "args": {
                "Message": "\"## Purple Haze Research Report\\n\\n### Target\n<truncated 40239 bytes>",
                "Recipient": "\"104941a7\""}}]});
        append(&path, &format!("{send}\n{SENT}\n"));
        let ev = tail.poll();
        assert!(
            matches!(ev.last(), Some(ConversationEvent::SubagentTask { status, summary: Some(s), .. })
            if status == "completed" && s == "## Purple Haze Research Report\n\n### Target…（40239 bytes 省略）"),
            "{ev:?}"
        );
        assert!(ev.iter().any(|e| matches!(e, ConversationEvent::SubagentMessage { role: SubagentRole::ToolUse, text, .. }
            if text.starts_with("send_message\n{\"Message\":\"## Purple Haze"))), "{ev:?}");
    }

    /// 親が動いた時点ではまだ quiet に届かなくても、その後の poll で quiet を過ぎたら閉じる
    /// （親の応答が子の最後の行から quiet 以内に出し終わると、判定の機会が二度と来ない）。
    /// 親が動いた後に子が新しい行を書いたら、印は消える（子はまだ生きている）。
    #[test]
    fn parent_activity_is_latched_until_quiet_passes() {
        let path = temp_transcript("latch");
        let mut tail = tail_for(&path);
        tail.quiet = Duration::from_millis(150);
        append(&path, &format!("{WAITING}\n"));
        let ev = tail.on_parent_activity();
        assert!(
            ev.iter().all(|e| task_status(e) != Some("completed")),
            "{ev:?}"
        );
        std::thread::sleep(Duration::from_millis(200));
        let ev = tail.poll();
        assert!(
            matches!(ev.last(), Some(e) if task_status(e) == Some("completed")),
            "{ev:?}"
        );

        // 印の後に子が動いたら、次の親の動きまで閉じない
        let path = temp_transcript("latch-reset");
        let mut tail = tail_for(&path);
        tail.quiet = Duration::from_millis(150);
        append(&path, &format!("{WAITING}\n"));
        tail.on_parent_activity();
        append(&path, &format!("{PLAN_TOOLS}\n{RESULT}\n{WAITING}\n"));
        tail.poll();
        std::thread::sleep(Duration::from_millis(200));
        let ev = tail.poll();
        assert!(
            ev.iter().all(|e| task_status(e) != Some("completed")),
            "{ev:?}"
        );
        assert!(!tail.is_done());
    }
}
