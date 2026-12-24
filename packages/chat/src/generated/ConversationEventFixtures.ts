// 生成物 — 編集しない。SSOT は agent-chat/crates/protocol/src/event.rs、
// 再生成は `cargo test -p agent-chat-protocol --test fixtures`。
// Rust が実際に serialize した ConversationEvent（送信形）。`satisfies` で ts-rs 生成型と
// 突き合わせる（tsc --noEmit）= field 名 / kind / 型 / 「TS が Rust より厳しい」向きの必須性を型検査で止める。
// 「TS が緩い」向き（Rust が常に出す field を TS が ? にする）は型では通るので vitest 側で固定する。
import type { ConversationEvent as EngineConversationEvent } from './ConversationEvent'

export const CONVERSATION_EVENT_FIXTURES = {
  codex_message: {
    "kind": "codex_message",
    "item_id": "turn/message",
    "text": "本文",
    "questions": [],
    "append": false
  },
  codex_interactions: {
    "kind": "codex_interactions",
    "requests": [
      {
        "request_id": "codex:fixture:1",
        "kind": "question",
        "title": "質問",
        "details": "",
        "questions": [
          {
            "id": "question-id",
            "header": "対象",
            "question": "どちら？",
            "options": [
              {
                "label": "A",
                "description": "候補"
              }
            ],
            "is_secret": false,
            "is_other": true
          }
        ],
        "blocking": true,
        "can_accept": true
      }
    ]
  },
  codex_interaction_result: {
    "kind": "codex_interaction_result",
    "request_id": "codex:fixture:1",
    "error": null
  },
  codex_config: {
    "kind": "codex_config",
    "config": {
      "models": [],
      "model": null,
      "effort": null,
      "selection": null,
      "error": null
    },
    "request_id": null,
    "error": null
  },
  codex_queue: {
    "kind": "codex_queue",
    "queue": {
      "thread_id": "",
      "turn_id": null,
      "ready": false,
      "items": [],
      "error": null
    },
    "request_id": null,
    "error": null
  },
  codex_history: {
    "kind": "codex_history",
    "thread_id": "codex-thread",
    "events": [
      {
        "kind": "user_message",
        "text": "Console の会話"
      }
    ],
    "user_message_ids": [
      "request-1"
    ],
    "in_flight": false,
    "truncated": true
  },
  session_init_minimal: {
    "kind": "session_init",
    "session_id": "sid-1"
  },
  session_init_full: {
    "kind": "session_init",
    "session_id": "sid-2",
    "model": "claude-fable-5-1",
    "permission_mode": "bypassPermissions",
    "cwd": "/Users/x/repo",
    "tools": [
      "Bash",
      "Read"
    ],
    "mcp_servers": [
      {
        "name": "vantage-point",
        "status": ""
      }
    ],
    "slash_commands": [
      "compact"
    ],
    "command_docs": {
      "compact": "会話を圧縮"
    }
  },
  replay_start: {
    "kind": "replay_start"
  },
  replay_end_in_flight: {
    "kind": "replay_end",
    "in_flight": true
  },
  replay_end_idle: {
    "kind": "replay_end",
    "in_flight": false
  },
  user_message: {
    "kind": "user_message",
    "text": "こんにちは"
  },
  message_chunk: {
    "kind": "message_chunk",
    "text": "chunk"
  },
  thought_chunk: {
    "kind": "thought_chunk",
    "text": "thinking…"
  },
  tool_call: {
    "kind": "tool_call",
    "id": "toolu_01",
    "name": "Bash",
    "input": {
      "command": "ls",
      "nested": {
        "a": [
          1,
          2
        ]
      },
      "timeout": 1000
    }
  },
  tool_call_update_ok: {
    "kind": "tool_call_update",
    "tool_use_id": "toolu_01",
    "content": "ok",
    "is_error": false
  },
  tool_call_update_error: {
    "kind": "tool_call_update",
    "tool_use_id": "toolu_02",
    "content": "boom",
    "is_error": true
  },
  subagent_message_text: {
    "kind": "subagent_message",
    "parent_tool_use_id": "toolu_03",
    "role": "text",
    "text": "sub"
  },
  subagent_message_prompt: {
    "kind": "subagent_message",
    "parent_tool_use_id": "toolu_03",
    "role": "prompt",
    "text": "子への指示"
  },
  subagent_message_thinking: {
    "kind": "subagent_message",
    "parent_tool_use_id": "toolu_03",
    "role": "thinking",
    "text": "子の思考"
  },
  subagent_message_tool_use: {
    "kind": "subagent_message",
    "parent_tool_use_id": "toolu_03",
    "role": "tool_use",
    "text": "Read\n{}"
  },
  subagent_message_tool_result: {
    "kind": "subagent_message",
    "parent_tool_use_id": "toolu_03",
    "role": "tool_result",
    "text": "ok"
  },
  subagent_task_minimal: {
    "kind": "subagent_task",
    "parent_tool_use_id": "toolu_03",
    "task_id": "t1",
    "status": "completed"
  },
  subagent_task_full: {
    "kind": "subagent_task",
    "parent_tool_use_id": "toolu_03",
    "task_id": "t1",
    "status": "running",
    "description": "Reading /etc/hosts",
    "subagent_type": "general-purpose",
    "backgrounded": false,
    "last_tool_name": "Read",
    "total_tokens": 39234,
    "tool_uses": 1,
    "duration_ms": 1122,
    "summary": "要約"
  },
  shell_task_minimal: {
    "kind": "shell_task",
    "task_id": "b1",
    "status": "killed"
  },
  shell_task_full: {
    "kind": "shell_task",
    "task_id": "b1",
    "tool_use_id": "toolu_04",
    "status": "failed",
    "description": "fail job",
    "backgrounded": true,
    "duration_ms": 9015,
    "summary": "Background command \"fail job\" failed with exit code 3"
  },
  engine_status: {
    "kind": "engine_status",
    "status": "requesting"
  },
  engine_status_cleared: {
    "kind": "engine_status"
  },
  thinking_tokens: {
    "kind": "thinking_tokens",
    "estimated_tokens": 219
  },
  turn_outcome_minimal: {
    "kind": "turn_outcome",
    "duration_ms": 5
  },
  turn_outcome_full: {
    "kind": "turn_outcome",
    "terminal_reason": "completed",
    "stop_reason": "end_turn",
    "duration_ms": 2354,
    "permission_denials": [
      {
        "tool_name": "Bash",
        "tool_use_id": "toolu_05"
      }
    ]
  },
  plan: {
    "kind": "plan",
    "entries": [
      {
        "content": "調べる",
        "status": "completed"
      },
      {
        "content": "直す",
        "status": "in_progress",
        "active_form": "直している"
      }
    ]
  },
  turn_completed_minimal: {
    "kind": "turn_completed",
    "session_id": "sid-1"
  },
  turn_completed_full: {
    "kind": "turn_completed",
    "session_id": "sid-2",
    "cost_usd": 0.0123,
    "context_tokens": 12345,
    "context_window": 200000
  },
  message_anchor: {
    "kind": "message_anchor",
    "message_id": "step-3"
  },
  context_usage_minimal: {
    "kind": "context_usage",
    "context_tokens": 9786,
    "context_window": 1048576
  },
  context_usage_full: {
    "kind": "context_usage",
    "context_tokens": 12345,
    "context_window": 1048576,
    "turn_usage": {
      "input_tokens": 11000,
      "output_tokens": 900,
      "thought_tokens": 445,
      "cached_read_tokens": 8000
    }
  },
  now_line: {
    "kind": "now_line",
    "text": "panic 箇所を特定中"
  },
  error: {
    "kind": "error",
    "message": "engine error"
  },
  engine_exited: {
    "kind": "engine_exited",
    "message": "exit 0"
  },
  question: {
    "kind": "question",
    "request_id": "req-1",
    "questions": [
      {
        "question": "どちら？",
        "header": "選択",
        "options": [
          {
            "label": "A",
            "description": "説明あり"
          },
          {
            "label": "B",
            "description": ""
          }
        ],
        "multi_select": false
      }
    ]
  },
  permission_request: {
    "kind": "permission_request",
    "request_id": "req-2",
    "tool_name": "Bash",
    "input": {
      "command": "rm -rf /tmp/x"
    }
  },
  codex_permission_state: {
    "kind": "codex_permission_state",
    "conversation_key": "a",
    "selected": "standard",
    "effective": null,
    "error": null
  },
  codex_permission_applied: {
    "kind": "codex_permission_applied",
    "mode": "standard"
  },
  codex_requests: {
    "kind": "codex_requests",
    "requests": [
      {
        "request_id": "a:1",
        "kind": "mcp_approval",
        "title": "確認",
        "detail": {},
        "questions": [],
        "can_accept": true,
        "can_remember": true
      }
    ]
  },
  codex_response: {
    "kind": "codex_response",
    "request_id": "a:1",
    "error": null
  },
  notice: {
    "kind": "notice",
    "message": "通知"
  },
  mcp_status: {
    "kind": "mcp_status",
    "server": "gfp-estimate",
    "status": "connected"
  },
  permission_cancelled: {
    "kind": "permission_cancelled",
    "request_id": "a:1"
  },
  permission_mode: {
    "kind": "permission_mode",
    "mode": "default"
  },
} satisfies Record<string, EngineConversationEvent>
