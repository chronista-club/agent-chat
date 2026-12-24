//! agy の `invoke_subagent`（子の会話）を [`ConversationEvent::SubagentTask`] /
//! [`ConversationEvent::SubagentMessage`] に写す。
//!
//! claude は子の発話も進捗も 1 本の stream に混ぜて流すが、agy（ACP）は流さない。親の stream に
//! 出るのは `invoke_subagent` の呼び出しと、子の完了を待たずに返る「起動した」という結果だけ（実測では 17 秒かかったこともある）。
//! 子の中身は、子の `transcript.jsonl` に 1 行 1 step で追記される。その場所（`logAbsoluteUri`）と
//! 子の会話 id は `Created the following subagent: {…}` の文に書かれるが、この文が ACP の結果の本文に
//! 載るとは限らない — agy 1.5.20 の実機（2026-11-29 に wire を採取）は `tool_call_update` に `content` を
//! 載せず、文は親自身の `transcript.jsonl` の結果の行にだけある。本 module はそれらを読む:
//!
//! - [`is_invoke_subagent`] / [`launch_events`]: 親の `tool_call` から、子の開始の event を作る
//! - [`parse_launch`]: 結果の本文（または親の transcript の結果の行）から子の会話 id と transcript の path を取り出す
//! - [`TranscriptTail`]: 子の transcript を末尾まで読み進め、新しい step を event にする
//! - [`ParentTranscript`] / [`PendingLaunch`]: 結果の本文に子が無い時、親自身の transcript から子を解決する。
//!   子から親への配送（`sender=`）も同じ所から読む
//! - [`SubagentFollower`]: 上をまとめて持つ（host の 1 接続に 1 個）。どの子も必ず閉じる
//!
//! ## 実測（`tool_call` の形は agy 1.5.19、transcript は 2026-11-28 の実物 — 親 `104941a7` / 子 `039c446e`。親の transcript は 2026-11-29、agy 1.5.20 の親 `118479ab`）
//!
//! - 親の turn は子の完了を待たない。`invoke_subagent` の直後に親は turn を閉じ、子の報告は
//!   数分後に親の次の turn として届く。だから子の追従は親の turn を跨いで続ける
//! - 子の完了は 2 通り: `send_message` を呼んで `Message sent to …` の結果が来る、または
//!   `tool_calls` の無い `PLANNER_RESPONSE` で子の turn が終わる（runtime が親に配送する）。
//!   ただし `tool_calls` の無い応答は「background の command を待っている」途中にも出る
//!   （子 `039c446e` の step 49）ので、それだけでは完了にしない。親に次の動きがあり、かつ
//!   子がその応答のまま [`TranscriptTail::quiet`] 以上止まっている時にだけ完了とみなす
//! - 閉じた子にも、親は `send_message`（`Recipient` = 子の会話 id）で続きを頼める（2026-12-24 に手元の
//!   transcript で 180 件）。並びは、親に `Message sent to "<id>"` の結果の行 → 子に親の指示の
//!   `SYSTEM_MESSAGE` → 子の作業と報告。親の結果の行で同じ task を running に戻し、続きから読む
//! - `run_workflow`（agy 1.6.4）の子は追わない。子の会話 id は、全部終わった後の結果の行（親の
//!   transcript）に人が読む log として出るだけで、走っている間は ACP にも transcript にも出ない。
//!   tool の開始〜終了を 1 つの task にする（[`is_run_workflow`] / [`workflow_event`]）
//! - transcript の `args` の値は JSON の文字列として二重に包まれている（`"\"purple-haze\""`）

use std::collections::{HashSet, VecDeque};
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

/// `tool_call` / `tool_call_update` の update が `run_workflow` か。
pub fn is_run_workflow(update: &serde_json::Value) -> bool {
    let name = update.get("name").and_then(|v| v.as_str());
    let title = update.get("title").and_then(|v| v.as_str());
    name == Some("run_workflow") || matches!(title, Some("Run run_workflow" | "run_workflow"))
}

/// `run_workflow` の表示名（`Description`）。
pub fn workflow_description(update: &serde_json::Value) -> Option<String> {
    launch_field(update, "Description")
}

/// `run_workflow` 1 回を表す task。tool の開始〜終了と一緒に動くので background にしない
/// （中断で tool の終わりが来なくても、受け手は turn の終わりで閉じられる）。
pub fn workflow_event(id: &str, description: Option<String>, status: &str) -> ConversationEvent {
    ConversationEvent::SubagentTask {
        parent_tool_use_id: id.to_string(),
        task_id: id.to_string(),
        status: status.to_string(),
        description,
        subagent_type: Some("workflow".to_string()),
        backgrounded: Some(false),
        last_tool_name: None,
        total_tokens: None,
        tool_uses: None,
        duration_ms: None,
        summary: None,
    }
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

/// `send_message` の結果（`Message sent to "<id>".`）の宛先。本文の途中にある同じ文は拾わない。
fn sent_recipient(content: &str) -> Option<String> {
    let body = strip_result_boilerplate(content);
    let rest = body.trim_start().strip_prefix("Message sent to \"")?;
    let (id, _) = rest.split_once('"')?;
    (!id.is_empty()).then(|| id.to_string())
}

/// `SYSTEM_MESSAGE` の本文から、配送（`[Message] timestamp=… sender=<id> priority=… content=…`）の
/// （送り手, 本文）を並び順に取り出す。
///
/// 送り手は見出し行の `content=` より前だけを見る（本文や hook の注入文に `sender=` があっても拾わない）。
fn deliveries(content: &str) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = Vec::new();
    let mut open = false;
    for line in content.lines() {
        if let Some(head) = line.trim_start().strip_prefix("[Message]") {
            let (head, text) = head.split_once(" content=").unwrap_or((head, ""));
            let sender = head
                .split_whitespace()
                .find_map(|field| field.strip_prefix("sender="))
                .filter(|s| !s.is_empty());
            open = sender.is_some();
            if let Some(sender) = sender {
                out.push((sender.to_string(), text.to_string()));
            }
        } else if line.trim() == "</SYSTEM_MESSAGE>" {
            open = false;
        } else if open && let Some((_, text)) = out.last_mut() {
            text.push('\n');
            text.push_str(line);
        }
    }
    out
}

fn truncate_chars(s: &str, max: usize) -> String {
    let total = s.chars().count();
    if total <= max {
        return s.to_string();
    }
    let head: String = s.chars().take(max).collect();
    format!("{head}…（{} 文字省略）", total - max)
}

/// jsonl を末尾まで読み進める（行の途中で読み終えた分は次に回す）。
#[derive(Debug)]
struct LineReader {
    path: PathBuf,
    /// 読み終えた byte 数。
    offset: u64,
    /// 改行がまだ来ていない行の頭。
    partial: Vec<u8>,
}

impl LineReader {
    fn new(path: PathBuf) -> Self {
        Self {
            path,
            offset: 0,
            partial: Vec::new(),
        }
    }

    /// 今ある分は読まず、これから追記される分だけを読む（まだ無い file は頭から）。
    fn at_end(path: PathBuf) -> Self {
        let offset = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
        Self {
            path,
            offset,
            partial: Vec::new(),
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
}

/// 子の `transcript.jsonl` を読み進める（1 子 = 1 個）。
///
/// 読むのは呼び手が決めた時（host は一定間隔で [`Self::poll`] を呼ぶ）。行の途中で読み終えた分は
/// 次に回す（書き手が 1 行を書き切る前に読むことがある）。
#[derive(Debug)]
pub struct TranscriptTail {
    parent_tool_use_id: String,
    /// 子の会話 id（親の transcript の `sender=` と突き合わせる）。
    conversation_id: String,
    lines: LineReader,
    /// 読んだがまだ event にしていない行。閉じた所より後ろの行は、再開した時に続きから出す。
    backlog: VecDeque<Vec<u8>>,
    description: Option<String>,
    subagent_type: Option<String>,
    /// 今の追従を始めた時刻（再開したら、その時刻）。
    started: Instant,
    /// 前回までに動いていた長さ（閉じていた間は数えない）。
    active_before: Duration,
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
    /// 子が最初の応答を書いた（それより前に届く指示は起動の prompt で、`received` に数えない）。
    responded: bool,
    /// 親が `send_message` した数と、子に届いた数。届いていない指示がある間は、子はこれから動くので、
    /// 止まって見えても閉じない（[`Self::awaiting_message`]）。
    sent: u64,
    received: u64,
    /// 最後に `send_message` された時刻。
    sent_at: Instant,
    /// 親に動きがあった時、子の「tool_calls の無い応答」をどれだけ待って完了とみなすか。
    pub quiet: Duration,
    /// transcript が現れるのを待つ上限。止まっている子に送った指示が届くのを待つ上限も同じ。
    pub appear_timeout: Duration,
}

impl TranscriptTail {
    pub fn new(launch: &SubagentLaunch) -> Self {
        let now = Instant::now();
        Self {
            parent_tool_use_id: launch.parent_tool_use_id.clone(),
            conversation_id: launch.conversation_id.clone(),
            lines: LineReader::new(launch.transcript.clone()),
            backlog: VecDeque::new(),
            description: launch.description.clone(),
            subagent_type: launch.subagent_type.clone(),
            started: now,
            active_before: Duration::ZERO,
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
            responded: false,
            sent: 0,
            received: 0,
            sent_at: now,
            quiet: DEFAULT_QUIET,
            appear_timeout: DEFAULT_APPEAR_TIMEOUT,
        }
    }

    pub fn parent_tool_use_id(&self) -> &str {
        &self.parent_tool_use_id
    }

    pub fn conversation_id(&self) -> &str {
        &self.conversation_id
    }

    pub fn path(&self) -> &Path {
        &self.lines.path
    }

    /// 親が送った指示が、まだ子に届いていない。
    fn awaiting_message(&self) -> bool {
        self.sent > self.received
    }

    /// 親がこの子に `send_message` した。閉じていれば同じ task を running に戻し、続きから読む。
    fn on_message_sent(&mut self) -> Vec<ConversationEvent> {
        let mut out = self.poll();
        let now = Instant::now();
        self.sent += 1;
        self.sent_at = now;
        if self.done {
            self.done = false;
            self.started = now;
            self.last_line_at = now;
            self.idle_final = true;
            self.parent_moved = false;
            self.awaiting_send_result = false;
            self.summary = None;
            self.summary_from_send = false;
            self.last_reported = Some(self.report());
            out.push(self.task_event("running"));
        }
        out
    }

    /// 完了を出し終えた（[`Self::on_message_sent`] で再開するまで読まない）。
    pub fn is_done(&self) -> bool {
        self.done
    }

    /// 新しく追記された行を読み、event にする。完了を見たら最後に completed の `SubagentTask`。
    pub fn poll(&mut self) -> Vec<ConversationEvent> {
        let mut out = Vec::new();
        if self.done {
            return out;
        }
        let lines = match self.lines.read_new_lines() {
            Ok(lines) => lines,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                if self.lines.offset == 0 && self.started.elapsed() >= self.appear_timeout {
                    tracing::warn!(path = %self.lines.path.display(), "subagent の transcript が現れない。追従を諦める");
                    out.push(self.task_event("failed"));
                    self.done = true;
                }
                return out;
            }
            Err(e) => {
                tracing::debug!(path = %self.lines.path.display(), error = %e, "subagent の transcript を読めない");
                return out;
            }
        };
        if !lines.is_empty() {
            self.last_line_at = Instant::now();
            self.parent_moved = false;
        }
        self.backlog.extend(lines);
        while !self.done
            && let Some(line) = self.backlog.pop_front()
        {
            let Ok(step) = serde_json::from_slice::<serde_json::Value>(&line) else {
                continue;
            };
            self.on_step(&step, &mut out);
        }
        if !self.done && self.idle_final {
            let ended = if self.awaiting_message() {
                // 送った指示が届かないまま止まっている（子がもう動かない）
                self.sent_at.max(self.last_line_at).elapsed() >= self.appear_timeout
            } else {
                self.parent_moved && self.quiet_passed()
            };
            if ended {
                out.push(self.complete());
            }
        }
        if !self.done {
            let report = self.report();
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
        if self.done || !self.idle_final || self.awaiting_message() {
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
        self.received = self.sent;
        let event = self.task_event("completed");
        self.active_before += self.started.elapsed();
        event
    }

    fn report(&self) -> (u64, Option<u64>, Option<String>) {
        (
            self.tool_uses,
            self.total_tokens,
            self.last_tool_name.clone(),
        )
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
            duration_ms: Some((self.active_before + self.started.elapsed()).as_millis() as u64),
            summary: if done { self.summary.clone() } else { None },
        }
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
                self.responded = true;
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
                        self.awaiting_send_result = false;
                        if self.awaiting_message() {
                            // 報告と行き違いに親の指示が来ている。子は続けて動くので閉じない
                            self.idle_final = true;
                        } else {
                            out.push(self.complete());
                        }
                    }
                }
            }
            // 動き始めた後に届いた親の指示（`send_message`）は Prompt として出す。最初の指示は親の
            // rawInput から出しているので運ばない。子自身の background task の通知（`sender=<子の id>/task-N`）
            // と hook の注入も運ばない。
            Some("SYSTEM_MESSAGE") => {
                self.idle_final = false;
                if !self.responded {
                    return;
                }
                let content = step.get("content").and_then(|v| v.as_str());
                for (sender, text) in deliveries(content.unwrap_or_default()) {
                    if sender.starts_with(&self.conversation_id) {
                        continue;
                    }
                    self.received += 1;
                    self.summary = None;
                    self.summary_from_send = false;
                    if !text.trim().is_empty() {
                        out.push(self.message(SubagentRole::Prompt, text));
                    }
                }
            }
            _ => {
                self.idle_final = false;
            }
        }
    }
}

/// 結果の本文に子の起動（`Created the following subagent`）が無かった `invoke_subagent`。
///
/// agy 1.5.20 の実機（2026-11-29 に wire を採取）は `tool_call_update` に `content` を載せない（結果の本文が `completed`
/// だけになる）。子の会話 id と transcript は、親自身の `transcript.jsonl` の結果の行にだけある
/// （[`ParentTranscript`]）。それを読めるまで、この形で待たせる（[`SubagentFollower`]）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingLaunch {
    /// 親の `invoke_subagent` の toolCallId。
    pub parent_tool_use_id: String,
    pub description: Option<String>,
    pub subagent_type: Option<String>,
}

impl PendingLaunch {
    fn task_event(&self, status: &str) -> ConversationEvent {
        ConversationEvent::SubagentTask {
            parent_tool_use_id: self.parent_tool_use_id.clone(),
            task_id: self.parent_tool_use_id.clone(),
            status: status.to_string(),
            description: self.description.clone(),
            subagent_type: self.subagent_type.clone(),
            backgrounded: Some(true),
            last_tool_name: None,
            total_tokens: None,
            tool_uses: None,
            duration_ms: None,
            summary: None,
        }
    }
}

/// agy の親の会話の transcript の置き場（`~/.gemini/antigravity-cli/brain/<id>/.system_generated/logs/transcript.jsonl`）。
///
/// 子の transcript の `logAbsoluteUri` と同じ並び（実測 2026-11-29、agy 1.5.20）。home が分からない、
/// または id が path の区切りを含むなら None。
pub fn agy_parent_transcript(session_id: &str) -> Option<PathBuf> {
    if session_id.is_empty()
        || session_id.contains(['/', '\\'])
        || session_id == "."
        || session_id == ".."
    {
        return None;
    }
    let home = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE"))?;
    Some(
        PathBuf::from(home)
            .join(".gemini/antigravity-cli/brain")
            .join(session_id)
            .join(".system_generated/logs/transcript.jsonl"),
    )
}

/// 親の transcript から読んだこと。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ParentNote {
    /// 子の起動の結果（`Created the following subagent: {…}`）。`identity` は直前の
    /// `PLANNER_RESPONSE` で同じ順に並んでいた `invoke_subagent` の（役名, 種別）。
    Launched {
        identity: Option<(Option<String>, Option<String>)>,
        conversation_id: String,
        transcript: PathBuf,
    },
    /// 子から親へのメッセージの配送（`SYSTEM_MESSAGE` の `sender=<子の会話 id>`）。
    Delivered { sender: String },
    /// 親から既存の会話への `send_message` が通った（`Message sent to "<会話 id>"`）。
    Sent { recipient: String },
}

/// 親の会話の `transcript.jsonl` を読み進める（1 接続 = 1 個）。
///
/// 実測（agy 1.5.20、親 `118479ab`）の並び: `PLANNER_RESPONSE`（`tool_calls` に `invoke_subagent`
/// の Role / Prompt / TypeName）→ 同じ順の `GENERIC`（tool の結果。起動なら `Created the following
/// subagent`）→ 子の完了の後に `SYSTEM_MESSAGE`（`[Message] … sender=<子の会話 id> …`）。
/// ACP の toolCallId は載らないので、起動と `invoke_subagent` の呼び出しは並びと役名で結ぶ。
#[derive(Debug)]
pub struct ParentTranscript {
    lines: LineReader,
    /// 直前の `PLANNER_RESPONSE` の tool 呼び出しのうち、結果をまだ読んでいないもの（並び順）。
    /// `invoke_subagent` なら（役名, 種別）、それ以外は None。
    planned: VecDeque<Option<(Option<String>, Option<String>)>>,
}

impl ParentTranscript {
    /// 今ある行は読まない（過去の会話の起動を、今の呼び出しと取り違えない）。
    pub fn at_end(path: PathBuf) -> Self {
        Self {
            lines: LineReader::at_end(path),
            planned: VecDeque::new(),
        }
    }

    pub fn path(&self) -> &Path {
        &self.lines.path
    }

    pub fn poll(&mut self) -> Vec<ParentNote> {
        let lines = match self.lines.read_new_lines() {
            Ok(lines) => lines,
            Err(e) => {
                if e.kind() != std::io::ErrorKind::NotFound {
                    tracing::debug!(path = %self.lines.path.display(), error = %e, "親の transcript を読めない");
                }
                return Vec::new();
            }
        };
        let mut out = Vec::new();
        for line in lines {
            let Ok(step) = serde_json::from_slice::<serde_json::Value>(&line) else {
                continue;
            };
            self.on_step(&step, &mut out);
        }
        out
    }

    fn on_step(&mut self, step: &serde_json::Value, out: &mut Vec<ParentNote>) {
        let kind = step.get("type").and_then(|v| v.as_str());
        let source = step.get("source").and_then(|v| v.as_str());
        match kind {
            Some("PLANNER_RESPONSE") => {
                self.planned = step
                    .get("tool_calls")
                    .and_then(|v| v.as_array())
                    .map(|calls| {
                        calls
                            .iter()
                            .map(|call| {
                                (call.get("name").and_then(|v| v.as_str())
                                    == Some("invoke_subagent"))
                                .then(|| {
                                    let args = call.get("args").cloned().unwrap_or_default();
                                    launch_identity(&serde_json::json!({ "args": args }))
                                })
                            })
                            .collect()
                    })
                    .unwrap_or_default();
            }
            Some("GENERIC") if source == Some("MODEL") => {
                let identity = self.planned.pop_front().flatten();
                let Some(content) = value_text(step.get("content")) else {
                    return;
                };
                if let Some(recipient) = sent_recipient(&content) {
                    out.push(ParentNote::Sent { recipient });
                } else if content.contains("Created the following subagent")
                    && let Some(launch) = parse_launch("", &content)
                {
                    out.push(ParentNote::Launched {
                        identity,
                        conversation_id: launch.conversation_id,
                        transcript: launch.transcript,
                    });
                }
            }
            Some("SYSTEM_MESSAGE") => {
                let Some(content) = step.get("content").and_then(|v| v.as_str()) else {
                    return;
                };
                out.extend(
                    deliveries(content)
                        .into_iter()
                        .map(|(sender, _)| ParentNote::Delivered { sender }),
                );
            }
            _ => {}
        }
    }
}

/// 解決待ちの起動を待つ上限の既定。超えたら追従を諦めて閉じる（Dock に幽霊を残さない）。
pub const DEFAULT_RESOLVE_TIMEOUT: Duration = Duration::from_secs(10);
/// 呼び出しと結べなかった起動の行・期限で閉じた呼び出し（墓標）を覚えておく長さ。
///
/// 起動の行と ACP の update はどちらが先に届くか決まっていない。行を先に読んだら呼び出しが来るまで
/// 控え、期限で閉じた呼び出しは墓標として残して、遅れて来た自分の行を受け止める（別の呼び出しに
/// 結ばない）。どちらもこの長さで忘れる（覚え続けない）。
const UNMATCHED_TTL: Duration = Duration::from_secs(60);

/// 役名・種別（[`launch_identity`]）。
type Identity = (Option<String>, Option<String>);

/// 解決待ちの起動（または期限で閉じた呼び出しの墓標）。
#[derive(Debug)]
struct Pending {
    launch: PendingLaunch,
    /// 解決待ちになった時刻（墓標なら閉じた時刻）。
    since: Instant,
    /// 期限で閉じた（failed を出した）。遅れて来た自分の起動の行を受け止めるだけ。
    expired: bool,
}

impl Pending {
    fn identity_is(&self, identity: &Identity) -> bool {
        self.launch.description == identity.0 && self.launch.subagent_type == identity.1
    }
}

/// 呼び出しより先に読んだ起動の行。
#[derive(Debug)]
struct Unclaimed {
    identity: Option<Identity>,
    conversation_id: String,
    transcript: PathBuf,
    read_at: Instant,
}

/// agy の子（`invoke_subagent`）の追従をまとめて持つ（1 接続 = 1 個）。
///
/// - 結果の本文から読めた起動（[`SubagentLaunch`]）は、すぐ子の transcript を追う
/// - 読めなかった起動（[`PendingLaunch`]）は、親の transcript の起動の行と結んで追い始める。
///   行と呼び出しはどちらが先に来てもよい（先に来た行は控える）。[`Self::resolve_timeout`] を
///   過ぎても結べなければ failed で閉じる
/// - 親の transcript に子からの配送（`sender=`）が現れたら、その子を読み切って閉じる
///
/// - 閉じた子に親が `send_message` したら（`Message sent to "<id>"`）、同じ task を running に戻して続きを追う
///
/// どの子も、完了・期限・[`Self::finish`] のどれかで必ず閉じる（running のまま残さない）。
#[derive(Debug)]
pub struct SubagentFollower {
    tails: Vec<TranscriptTail>,
    /// 閉じた子。親が `send_message` で続きを頼んだら [`Self::tails`] に戻す。
    closed: Vec<TranscriptTail>,
    /// 解決待ちと墓標（呼び出しの順）。
    pending: Vec<Pending>,
    /// 呼び出しより先に読んだ起動の行（読んだ順）。
    unclaimed: Vec<Unclaimed>,
    /// 親の transcript。無い（置き場が分からない）なら解決待ちはすぐ閉じる。
    parent: Option<ParentTranscript>,
    /// 追い始めた・捨てた子の会話 id（親の transcript の起動の行を二重に拾わない）。
    seen: HashSet<String>,
    pub resolve_timeout: Duration,
}

impl SubagentFollower {
    /// `parent_transcript` は親の会話の transcript（[`agy_parent_transcript`]）。今ある行は読まない。
    pub fn new(parent_transcript: Option<PathBuf>) -> Self {
        Self {
            tails: Vec::new(),
            closed: Vec::new(),
            pending: Vec::new(),
            unclaimed: Vec::new(),
            parent: parent_transcript.map(ParentTranscript::at_end),
            seen: HashSet::new(),
            resolve_timeout: DEFAULT_RESOLVE_TIMEOUT,
        }
    }

    /// 追っている子も、解決待ちの起動も無い（Dock に running の子を出していない）。
    pub fn is_idle(&self) -> bool {
        self.tails.is_empty() && self.pending.iter().all(|p| p.expired)
    }

    /// [`Self::poll`] を呼び続ける要がある（追っている子・解決待ち・墓標・控えた行・
    /// 再開されうる閉じた子のどれかがある）。
    pub fn needs_poll(&self) -> bool {
        !self.tails.is_empty()
            || (self.parent.is_some() && !self.closed.is_empty())
            || !self.pending.is_empty()
            || !self.unclaimed.is_empty()
    }

    /// 結果から読めた起動。子の transcript を追い始める。
    pub fn follow(&mut self, launch: &SubagentLaunch) {
        // 先に読んで控えた同じ子の行は、もう結ぶ先が要らない（別の解決待ちに結ばない）
        self.unclaimed
            .retain(|u| u.conversation_id != launch.conversation_id);
        if self.seen.insert(launch.conversation_id.clone()) {
            self.tails.push(TranscriptTail::new(launch));
        }
    }

    /// 結果から読めなかった起動。先に読んだ起動の行があれば結び、無ければ親の transcript で
    /// 解決するまで待つ。
    pub fn pend(&mut self, launch: PendingLaunch) {
        let identity = (launch.description.clone(), launch.subagent_type.clone());
        let at = self
            .unclaimed
            .iter()
            .position(|u| u.identity.as_ref() == Some(&identity))
            .or_else(|| self.unclaimed.iter().position(|u| u.identity.is_none()));
        match at {
            Some(at) => {
                let line = self.unclaimed.remove(at);
                self.start(launch, line.conversation_id, line.transcript);
            }
            None => self.pending.push(Pending {
                launch,
                since: Instant::now(),
                expired: false,
            }),
        }
    }

    /// 親の transcript と子の transcript を読み、新しい event を出す。期限を過ぎた解決待ちは閉じる。
    pub fn poll(&mut self) -> Vec<ConversationEvent> {
        let mut out = Vec::new();
        self.read_parent(&mut out);
        for tail in &mut self.tails {
            out.extend(tail.poll());
        }
        let limit = if self.parent.is_some() {
            self.resolve_timeout
        } else {
            Duration::ZERO
        };
        for p in &mut self.pending {
            if !p.expired && p.since.elapsed() >= limit {
                tracing::warn!(
                    tool_use_id = %p.launch.parent_tool_use_id,
                    "agy の子の transcript を親の transcript から解決できない。追従を諦める"
                );
                out.push(p.launch.task_event("failed"));
                p.expired = true;
                p.since = Instant::now();
            }
        }
        // 親の transcript が無ければ遅れて来る行も無い（墓標は要らない）
        let has_parent = self.parent.is_some();
        self.pending
            .retain(|p| !p.expired || (has_parent && p.since.elapsed() < UNMATCHED_TTL));
        self.unclaimed
            .retain(|u| u.read_at.elapsed() < UNMATCHED_TTL);
        self.retire_done();
        out
    }

    /// 親に次の動きがあった（[`TranscriptTail::on_parent_activity`]）。
    pub fn on_parent_activity(&mut self) -> Vec<ConversationEvent> {
        let mut out = Vec::new();
        self.read_parent(&mut out);
        for tail in &mut self.tails {
            out.extend(tail.on_parent_activity());
        }
        self.retire_done();
        out
    }

    /// 追従をやめる（中断・接続の終了）。読み残しを出してから、まだ閉じていない子と
    /// 解決待ちを completed で閉じる（解決待ちの子も、追えていた子と同じく中断で区切る）。
    pub fn finish(&mut self) -> Vec<ConversationEvent> {
        let mut out = Vec::new();
        self.read_parent(&mut out);
        for tail in &mut self.tails {
            out.extend(tail.finish());
        }
        self.retire_done();
        for p in self.pending.drain(..) {
            if !p.expired {
                out.push(p.launch.task_event("completed"));
            }
        }
        self.unclaimed.clear();
        out
    }

    /// 閉じた子を追従から外し、再開に備えて控える。
    fn retire_done(&mut self) {
        self.closed
            .extend(self.tails.extract_if(.., |tail| tail.is_done()));
    }

    /// 解決した起動の子を追い始める。
    fn start(&mut self, launch: PendingLaunch, conversation_id: String, transcript: PathBuf) {
        tracing::debug!(
            conversation = %conversation_id,
            transcript = %transcript.display(),
            tool_use_id = %launch.parent_tool_use_id,
            "親の transcript から agy の子を解決した"
        );
        self.seen.insert(conversation_id.clone());
        self.tails.push(TranscriptTail::new(&SubagentLaunch {
            parent_tool_use_id: launch.parent_tool_use_id,
            conversation_id,
            transcript,
            description: launch.description,
            subagent_type: launch.subagent_type,
        }));
    }

    fn read_parent(&mut self, out: &mut Vec<ConversationEvent>) {
        if !self.needs_poll() {
            return;
        }
        let Some(parent) = &mut self.parent else {
            return;
        };
        for note in parent.poll() {
            match note {
                ParentNote::Launched {
                    identity,
                    conversation_id,
                    transcript,
                } => {
                    if self.seen.contains(&conversation_id) {
                        continue;
                    }
                    // 呼び出しの役名・種別が読めていれば、それが一致する一番古い呼び出し（墓標を含む）に
                    // 結ぶ。読めていなければ一番古い解決待ち。結ぶ先が無ければ、呼び出しが来るまで控える
                    let at = match &identity {
                        Some(identity) => self.pending.iter().position(|p| p.identity_is(identity)),
                        None => self.pending.iter().position(|p| !p.expired),
                    };
                    let Some(at) = at else {
                        self.unclaimed.push(Unclaimed {
                            identity,
                            conversation_id,
                            transcript,
                            read_at: Instant::now(),
                        });
                        continue;
                    };
                    let pending = self.pending.remove(at);
                    if pending.expired {
                        // 期限で閉じた呼び出しの行。もう failed を出したので追わない（別の呼び出しに結ばない）
                        self.seen.insert(conversation_id);
                        continue;
                    }
                    self.start(pending.launch, conversation_id, transcript);
                }
                ParentNote::Delivered { sender } => {
                    // 子の報告が親に届いた = 子の turn は終わっている。読み切って閉じる
                    // （親の指示がまだ届いていないなら、それより前の報告なので閉じない）
                    for tail in &mut self.tails {
                        if tail.conversation_id() == sender && !tail.is_done() {
                            out.extend(tail.poll());
                            if !tail.is_done() && !tail.awaiting_message() {
                                out.extend(tail.finish());
                            }
                        }
                    }
                }
                ParentNote::Sent { recipient } => {
                    self.tails.extend(
                        self.closed
                            .extract_if(.., |tail| tail.conversation_id() == recipient),
                    );
                    for tail in &mut self.tails {
                        if tail.conversation_id() == recipient {
                            out.extend(tail.on_message_sent());
                        }
                    }
                }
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

    // ---- 親の transcript からの解決（agy 1.5.20 は結果に子の transcript を載せない） ----

    /// 実測（agy 1.5.20、親 118479ab の step 4 / 5 / 7）の親の行。子の transcript の path だけ差し替える。
    fn parent_plan(role: &str, type_name: &str) -> String {
        serde_json::json!({"step_index": 4, "source": "MODEL", "type": "PLANNER_RESPONSE", "status": "DONE",
            "tool_calls": [{"name": "invoke_subagent", "args": {
                "Prompt": "\"Reply with OK.\"", "Role": format!("\"{role}\""), "TypeName": format!("\"{type_name}\"")}}]})
        .to_string()
    }

    fn parent_launched(conversation_id: &str, child: &Path) -> String {
        serde_json::json!({"step_index": 5, "source": "MODEL", "type": "GENERIC", "status": "DONE",
            "content": format!("Created At: 2026-11-29T16:49:39+09:00\nCompleted At: 2026-11-29T16:49:41+09:00\nCreated the following subagent:\n{{\n  \"conversationId\":  \"{conversation_id}\",\n  \"logAbsoluteUri\":  \"file://{}\",\n  \"workspaceUris\":  [\n    \"file:///Users/me/repo\"\n  ]\n}}\nThe subagent will send you a message when it has completed its task or requires guidance.", child.display())})
        .to_string()
    }

    fn parent_delivered(sender: &str) -> String {
        serde_json::json!({"step_index": 7, "source": "SYSTEM", "type": "SYSTEM_MESSAGE", "status": "DONE",
            "content": format!("The following is a <SYSTEM_MESSAGE> not actually sent by the user.\n\n<SYSTEM_MESSAGE>\n[Message] timestamp=2026-11-29T07:49:48Z sender={sender} priority=MESSAGE_PRIORITY_HIGH content=OK.\n</SYSTEM_MESSAGE>")})
        .to_string()
    }

    fn pending(id: &str, role: &str, type_name: &str) -> PendingLaunch {
        PendingLaunch {
            parent_tool_use_id: id.into(),
            description: Some(role.into()),
            subagent_type: Some(type_name.into()),
        }
    }

    /// 親の transcript: 起動は直前の PLANNER_RESPONSE の並びと役名を連れて、配送は sender を読む。
    /// 作った時に既にある行（過去の会話）は読まない。
    #[test]
    fn parent_transcript_reads_launch_and_delivery() {
        let parent_path = temp_transcript("parent");
        let child = parent_path.with_file_name("child.jsonl");
        append(
            &parent_path,
            &format!("{}\n", parent_launched("old", &child)),
        );
        let mut parent = ParentTranscript::at_end(parent_path.clone());
        assert!(parent.poll().is_empty(), "過去の行は読まない");

        append(
            &parent_path,
            &format!(
                "{}\n{}\n{}\n",
                parent_plan("Payload Check", "research"),
                parent_launched("d0f6", &child),
                parent_delivered("d0f6")
            ),
        );
        assert_eq!(
            parent.poll(),
            vec![
                ParentNote::Launched {
                    identity: Some((Some("Payload Check".into()), Some("research".into()))),
                    conversation_id: "d0f6".into(),
                    transcript: child.clone(),
                },
                ParentNote::Delivered {
                    sender: "d0f6".into()
                },
            ]
        );

        // まだ無い file は頭から読む（新しい会話）
        let fresh = temp_transcript("parent-fresh");
        let mut parent = ParentTranscript::at_end(fresh.clone());
        assert!(parent.poll().is_empty());
        append(&fresh, &format!("{}\n", parent_launched("x1", &child)));
        assert!(
            matches!(&parent.poll()[..], [ParentNote::Launched { identity: None, conversation_id, .. }] if conversation_id == "x1")
        );
    }

    /// 結果に子の transcript が無かった起動を、親の transcript の起動の行で解決して追う。子の
    /// 報告が親に配送されたら（sender=）、読み切って completed で閉じる。
    #[test]
    fn follower_resolves_pending_launch_from_parent_and_closes_on_delivery() {
        let parent_path = temp_transcript("follow-parent");
        let child = parent_path.with_file_name("child.jsonl");
        let mut follower = SubagentFollower::new(Some(parent_path.clone()));
        follower.pend(pending("call_160", "Payload Check", "research"));
        assert!(!follower.is_idle());
        assert!(follower.poll().is_empty(), "親の行がまだ無い間は待つ");

        append(
            &parent_path,
            &format!(
                "{}\n{}\n",
                parent_plan("Payload Check", "research"),
                parent_launched("d0f6", &child)
            ),
        );
        append(&child, &format!("{PLAN_TOOLS}\n"));
        let ev = follower.poll();
        assert!(
            matches!(ev.last(), Some(ConversationEvent::SubagentTask { parent_tool_use_id, status, tool_uses: Some(2),
                description: Some(d), subagent_type: Some(t), backgrounded: Some(true), .. })
            if parent_tool_use_id == "call_160" && status == "running" && d == "Payload Check" && t == "research"),
            "{ev:?}"
        );

        // 子は send_message を使わずに終わり、runtime が最後の応答を親に配送した
        append(&child, &format!("{WAITING}\n"));
        append(&parent_path, &format!("{}\n", parent_delivered("d0f6")));
        let ev = follower.poll();
        assert!(
            matches!(ev.last(), Some(ConversationEvent::SubagentTask { parent_tool_use_id, status, summary: Some(s), .. })
            if parent_tool_use_id == "call_160" && status == "completed" && s == "バックグラウンドの完了を待機しています。"),
            "読み切ってから閉じる: {ev:?}"
        );
        assert!(follower.is_idle());
        assert!(follower.poll().is_empty());
    }

    /// 並んだ 2 つの起動は役名・種別で結ぶ（解決待ちの順と、親の行の順が違っても取り違えない）。
    /// 役名が一致しない起動の行（期限で閉じた呼び出しなど）は拾わない。
    #[test]
    fn follower_matches_launches_by_identity() {
        let parent_path = temp_transcript("match-parent");
        let child_a = parent_path.with_file_name("a.jsonl");
        let child_b = parent_path.with_file_name("b.jsonl");
        let mut follower = SubagentFollower::new(Some(parent_path.clone()));
        follower.pend(pending("call_a", "A", "research"));
        follower.pend(pending("call_b", "B", "research"));
        let plan = serde_json::json!({"step_index": 4, "source": "MODEL", "type": "PLANNER_RESPONSE", "status": "DONE",
            "tool_calls": [
                {"name": "invoke_subagent", "args": {"Role": "\"Ghost\"", "TypeName": "\"research\""}},
                {"name": "invoke_subagent", "args": {"Role": "\"B\"", "TypeName": "\"research\""}},
                {"name": "read_file", "args": {"Path": "\"/x\""}},
                {"name": "invoke_subagent", "args": {"Role": "\"A\"", "TypeName": "\"research\""}}]});
        let other_result = r#"{"step_index": 7, "source": "MODEL", "type": "GENERIC", "status": "DONE", "content": "Showing lines 1-3"}"#;
        append(
            &parent_path,
            &format!(
                "{plan}\n{}\n{}\n{other_result}\n{}\n",
                parent_launched("ghost", &child_a),
                parent_launched("bbbb", &child_b),
                parent_launched("aaaa", &child_a)
            ),
        );
        append(&child_a, &format!("{PLAN_TOOLS}\n"));
        append(&child_b, &format!("{RESULT}\n"));
        follower.poll();
        assert!(follower.pending.is_empty(), "{:?}", follower.pending);
        let mut followed: Vec<(&str, &str)> = follower
            .tails
            .iter()
            .map(|t| (t.parent_tool_use_id(), t.conversation_id()))
            .collect();
        followed.sort();
        assert_eq!(followed, vec![("call_a", "aaaa"), ("call_b", "bbbb")]);
    }

    /// 親の transcript に起動が現れないまま期限を過ぎたら failed で閉じる。置き場が分からない
    /// （親の transcript が無い）なら待たずに閉じる。どちらも running のまま残さない。
    #[test]
    fn follower_closes_unresolved_launch() {
        let parent_path = temp_transcript("timeout-parent");
        let mut follower = SubagentFollower::new(Some(parent_path));
        follower.resolve_timeout = Duration::from_millis(100);
        follower.pend(pending("call_x", "X", "research"));
        assert!(follower.poll().is_empty());
        std::thread::sleep(Duration::from_millis(150));
        let ev = follower.poll();
        assert!(
            matches!(&ev[..], [ConversationEvent::SubagentTask { parent_tool_use_id, status, description: Some(d), backgrounded: Some(true), .. }]
            if parent_tool_use_id == "call_x" && status == "failed" && d == "X"),
            "{ev:?}"
        );
        assert!(follower.is_idle());

        let mut follower = SubagentFollower::new(None);
        follower.pend(pending("call_y", "Y", "research"));
        assert!(
            matches!(&follower.poll()[..], [ConversationEvent::SubagentTask { status, .. }] if status == "failed")
        );
        assert!(follower.is_idle());
    }

    /// finish（中断・接続の終了）: 解決待ちも completed で閉じる。結果から読めた起動は従来どおり追う。
    #[test]
    fn follower_finish_closes_pending_and_tails() {
        let parent_path = temp_transcript("finish-parent");
        let child = parent_path.with_file_name("child.jsonl");
        append(&child, &format!("{PLAN_TOOLS}\n"));
        let mut follower = SubagentFollower::new(Some(parent_path));
        follower.follow(&SubagentLaunch {
            parent_tool_use_id: "call_k".into(),
            conversation_id: "kkkk".into(),
            transcript: child.clone(),
            description: None,
            subagent_type: None,
        });
        follower.follow(&SubagentLaunch {
            parent_tool_use_id: "call_k".into(),
            conversation_id: "kkkk".into(),
            transcript: child,
            description: None,
            subagent_type: None,
        });
        assert_eq!(follower.tails.len(), 1, "同じ子は二重に追わない");
        follower.pend(pending("call_p", "P", "research"));
        let ev = follower.finish();
        let closed: Vec<(&str, &str)> = ev
            .iter()
            .filter_map(|e| match e {
                ConversationEvent::SubagentTask {
                    parent_tool_use_id,
                    status,
                    ..
                } if status != "running" => Some((parent_tool_use_id.as_str(), status.as_str())),
                _ => None,
            })
            .collect();
        assert_eq!(
            closed,
            vec![("call_k", "completed"), ("call_p", "completed")]
        );
        assert!(follower.is_idle());
    }

    #[test]
    fn agy_parent_transcript_rejects_path_like_ids() {
        assert!(agy_parent_transcript("../x").is_none());
        assert!(agy_parent_transcript("").is_none());
        if std::env::var_os("HOME").is_some() {
            let p = agy_parent_transcript("118479ab").unwrap();
            assert!(p.ends_with(
                ".gemini/antigravity-cli/brain/118479ab/.system_generated/logs/transcript.jsonl"
            ));
        }
    }

    /// 起動の行が呼び出しより先に読まれても捨てない（1 つの PLANNER_RESPONSE に 2 つ並ぶ時、A の
    /// 解決のために親を読むと B の行も一緒に読む）。呼び出しが来た時に控えから結ぶ。
    #[test]
    fn follower_keeps_launch_line_read_before_its_call() {
        let parent_path = temp_transcript("early-parent");
        let child_a = parent_path.with_file_name("a.jsonl");
        let child_b = parent_path.with_file_name("b.jsonl");
        let mut follower = SubagentFollower::new(Some(parent_path.clone()));
        follower.pend(pending("call_a", "A", "research"));
        let plan = serde_json::json!({"step_index": 4, "source": "MODEL", "type": "PLANNER_RESPONSE", "status": "DONE",
            "tool_calls": [
                {"name": "invoke_subagent", "args": {"Role": "\"A\"", "TypeName": "\"research\""}},
                {"name": "invoke_subagent", "args": {"Role": "\"B\"", "TypeName": "\"research\""}}]});
        append(
            &parent_path,
            &format!(
                "{plan}\n{}\n{}\n",
                parent_launched("aaaa", &child_a),
                parent_launched("bbbb", &child_b)
            ),
        );
        follower.poll();
        assert!(follower.pending.is_empty());
        assert_eq!(follower.unclaimed.len(), 1, "B の行は控える");

        follower.pend(pending("call_b", "B", "research"));
        assert!(follower.pending.is_empty(), "控えから結ぶ（待たない）");
        let mut followed: Vec<(&str, &str)> = follower
            .tails
            .iter()
            .map(|t| (t.parent_tool_use_id(), t.conversation_id()))
            .collect();
        followed.sort();
        assert_eq!(followed, vec![("call_a", "aaaa"), ("call_b", "bbbb")]);
    }

    /// 期限で閉じた呼び出しの行が遅れて来たら、墓標が受け止める（同じ役名の次の呼び出しに結ばない）。
    #[test]
    fn follower_tombstone_absorbs_late_launch_line() {
        let parent_path = temp_transcript("late-parent");
        let child_x = parent_path.with_file_name("x.jsonl");
        let child_y = parent_path.with_file_name("y.jsonl");
        let mut follower = SubagentFollower::new(Some(parent_path.clone()));
        follower.resolve_timeout = Duration::from_millis(50);
        follower.pend(pending("call_x", "R", "research"));
        std::thread::sleep(Duration::from_millis(80));
        assert!(
            matches!(&follower.poll()[..], [ConversationEvent::SubagentTask { status, .. }] if status == "failed")
        );
        assert!(follower.is_idle(), "墓標だけなら Dock に出している子は無い");
        assert!(
            follower.needs_poll(),
            "遅れて来る行を受け止めるため読み続ける"
        );

        follower.pend(pending("call_y", "R", "research"));
        append(
            &parent_path,
            &format!(
                "{}\n{}\n{}\n{}\n",
                parent_plan("R", "research"),
                parent_launched("xxxx", &child_x),
                parent_plan("R", "research"),
                parent_launched("yyyy", &child_y)
            ),
        );
        follower.poll();
        let followed: Vec<(&str, &str)> = follower
            .tails
            .iter()
            .map(|t| (t.parent_tool_use_id(), t.conversation_id()))
            .collect();
        assert_eq!(followed, vec![("call_y", "yyyy")]);
    }

    /// 配送は `[Message]` の見出し行の sender だけを読む（本文の `sender=` は拾わない）。
    #[test]
    fn delivery_reads_sender_only_from_message_header() {
        let parent_path = temp_transcript("sender-parent");
        let mut parent = ParentTranscript::at_end(parent_path.clone());
        let line = serde_json::json!({"step_index": 9, "source": "SYSTEM", "type": "SYSTEM_MESSAGE", "status": "DONE",
            "content": "hook: sender=zzz を見よ\n[Message] timestamp=t sender=abcd priority=P content=本文の sender=yyyy は無視"});
        append(&parent_path, &format!("{line}\n"));
        assert_eq!(
            parent.poll(),
            vec![ParentNote::Delivered {
                sender: "abcd".into()
            }]
        );
    }

    /// 親が既存の子に `send_message` した結果の行（実測 2026-12-24、親 `1e3f4762` の step 7455）。
    fn parent_sent(child: &str) -> String {
        serde_json::json!({"step_index": 20, "source": "MODEL", "type": "GENERIC", "status": "DONE",
            "content": format!("Created At: x\nCompleted At: y\nMessage sent to \"{child}\".")})
        .to_string()
    }

    /// 子に届いた親の指示（実測: 子 `b9c0c2b3` の step 131）。
    fn child_received(text: &str) -> String {
        serde_json::json!({"step_index": 53, "source": "SYSTEM", "type": "SYSTEM_MESSAGE", "status": "DONE",
            "content": format!("The following is a <SYSTEM_MESSAGE> …\n\n<SYSTEM_MESSAGE>\n[Message] timestamp=t sender=1e3f priority=MESSAGE_PRIORITY_HIGH content={text}\n</SYSTEM_MESSAGE>")})
        .to_string()
    }

    /// 子の締めの 1 行（報告の `send_message` の後に書かれる。子 `b9c0c2b3` の step 130）。
    const WRAP_UP: &str = r#"{"step_index": 53, "source": "MODEL", "type": "PLANNER_RESPONSE", "status": "DONE", "content": "報告しました"}"#;

    fn statuses(events: &[ConversationEvent]) -> Vec<&str> {
        events.iter().filter_map(task_status).collect()
    }

    /// 1 回目の報告で閉じた子を持つ follower。
    fn follower_with_closed_child(tag: &str) -> (SubagentFollower, PathBuf, PathBuf) {
        let parent = temp_transcript(tag);
        let child = parent.with_file_name("child.jsonl");
        let mut follower = SubagentFollower::new(Some(parent.clone()));
        follower.follow(&SubagentLaunch {
            parent_tool_use_id: "call_1".into(),
            conversation_id: "b9c0".into(),
            transcript: child.clone(),
            description: Some("Reviewer".into()),
            subagent_type: Some("research".into()),
        });
        append(
            &child,
            &format!("{PLAN_TOOLS}\n{SEND}\n{SENT}\n{WRAP_UP}\n"),
        );
        assert_eq!(statuses(&follower.poll()).last(), Some(&"completed"));
        assert!(follower.is_idle());
        (follower, parent, child)
    }

    /// 閉じた子に親が `send_message` したら、同じ task を running に戻して続きから読み、次の報告で閉じる。
    #[test]
    fn follower_resumes_closed_child_on_parent_send_message() {
        let (mut follower, parent, child) = follower_with_closed_child("resume");
        assert!(follower.needs_poll(), "再開を拾うため親を読み続ける");
        assert!(follower.poll().is_empty(), "閉じた子は何も出さない");

        append(&parent, &format!("{}\n", parent_sent("b9c0")));
        let ev = follower.poll();
        assert!(
            matches!(&ev[0], ConversationEvent::SubagentTask { parent_tool_use_id, status, summary: None,
                description: Some(d), subagent_type: Some(t), backgrounded: Some(true), .. }
            if parent_tool_use_id == "call_1" && status == "running" && d == "Reviewer" && t == "research"),
            "{ev:?}"
        );
        assert!(
            ev.iter().any(|e| matches!(e, ConversationEvent::SubagentMessage { role: SubagentRole::Text, text, .. } if text == "報告しました")),
            "閉じた時に読み残した行も落とさない: {ev:?}"
        );
        assert!(!follower.is_idle());

        append(
            &child,
            &format!("{}\n{PLAN_TOOLS}\n", child_received("直した。もう一度見て")),
        );
        let ev = follower.poll();
        assert!(
            ev.iter().any(|e| matches!(e, ConversationEvent::SubagentMessage { role: SubagentRole::Prompt, text, .. } if text == "直した。もう一度見て")),
            "{ev:?}"
        );
        assert!(
            matches!(ev.last(), Some(ConversationEvent::SubagentTask { status, tool_uses: Some(5), .. }) if status == "running"),
            "tool の回数は 1 回目から続ける: {ev:?}"
        );

        append(
            &child,
            &format!("{}\n{SENT}\n", SEND.replace("本文", "2 回目")),
        );
        let ev = follower.poll();
        assert!(
            matches!(ev.last(), Some(ConversationEvent::SubagentTask { status, summary: Some(s), .. })
                if status == "completed" && s.contains("2 回目")),
            "{ev:?}"
        );
        assert!(follower.is_idle());

        // 何度でも再開できる
        append(&parent, &format!("{}\n", parent_sent("b9c0")));
        assert_eq!(statuses(&follower.poll()), vec!["running"]);
    }

    /// 再開してから指示が子に届くまでは、1 回目の締めの行・1 回目の報告の配送・親の動きで閉じない。
    #[test]
    fn resumed_child_is_not_closed_before_it_receives_the_message() {
        let (mut follower, parent, child) = follower_with_closed_child("resume-early");
        append(
            &parent,
            &format!("{}\n{}\n", parent_sent("b9c0"), parent_delivered("b9c0")),
        );
        assert_eq!(statuses(&follower.poll()), vec!["running"]);
        for tail in &mut follower.tails {
            tail.quiet = Duration::ZERO;
        }
        assert!(statuses(&follower.on_parent_activity()).is_empty());
        assert!(!follower.is_idle());

        // 届いた後は従来どおり閉じる
        append(&child, &format!("{}\n{WAITING}\n", child_received("続き")));
        assert_eq!(
            statuses(&follower.on_parent_activity()).last(),
            Some(&"completed")
        );
    }

    /// 送ったのに子が動かなければ、期限で閉じる（Dock に幽霊を残さない）。
    #[test]
    fn resumed_child_that_never_moves_is_closed() {
        let (mut follower, parent, _child) = follower_with_closed_child("resume-ghost");
        append(&parent, &format!("{}\n", parent_sent("b9c0")));
        follower.poll();
        for tail in &mut follower.tails {
            tail.appear_timeout = Duration::ZERO;
        }
        assert_eq!(statuses(&follower.poll()), vec!["completed"]);
        assert!(follower.is_idle());
    }

    /// 走っている子への `send_message` は起動し直さない。応答を終えて止まっている子なら、
    /// 指示が届くまで閉じる判定だけを止める。知らない相手・途中の文は無視する。
    #[test]
    fn send_message_to_open_or_unknown_child() {
        let parent = temp_transcript("resume-open");
        let child = parent.with_file_name("child.jsonl");
        let mut follower = SubagentFollower::new(Some(parent.clone()));
        follower.follow(&SubagentLaunch {
            parent_tool_use_id: "call_1".into(),
            conversation_id: "b9c0".into(),
            transcript: child.clone(),
            description: None,
            subagent_type: None,
        });
        append(&child, &format!("{WAITING}\n"));
        follower.poll();
        for tail in &mut follower.tails {
            tail.quiet = Duration::ZERO;
        }
        let quoted = serde_json::json!({"source": "MODEL", "type": "GENERIC", "status": "DONE",
            "content": "Command output:\nMessage sent to \"b9c0\"."});
        append(
            &parent,
            &format!(
                "{}\n{quoted}\n{}\n",
                parent_sent("other"),
                parent_sent("b9c0")
            ),
        );
        assert!(statuses(&follower.on_parent_activity()).is_empty());
        assert_eq!(follower.tails.len(), 1);
        append(&child, &format!("{}\n{WAITING}\n", child_received("続き")));
        assert_eq!(
            statuses(&follower.on_parent_activity()).last(),
            Some(&"completed")
        );
    }

    /// 子に指示が届いた行を、親の「送った」行より先に読んでも、届いた指示として数える（次の報告で閉じる）。
    #[test]
    fn message_received_before_the_parent_line_is_counted() {
        let parent = temp_transcript("resume-order");
        let child = parent.with_file_name("child.jsonl");
        let mut follower = SubagentFollower::new(Some(parent.clone()));
        follower.follow(&SubagentLaunch {
            parent_tool_use_id: "call_1".into(),
            conversation_id: "b9c0".into(),
            transcript: child.clone(),
            description: None,
            subagent_type: None,
        });
        append(
            &child,
            &format!("{PLAN_TOOLS}\n{}\n", child_received("追加")),
        );
        follower.poll();
        append(&parent, &format!("{}\n", parent_sent("b9c0")));
        follower.poll();
        append(&child, &format!("{SEND}\n{SENT}\n"));
        assert_eq!(statuses(&follower.poll()).last(), Some(&"completed"));
    }
}
