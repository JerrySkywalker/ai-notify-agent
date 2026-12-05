use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Source {
    Hook,
    AppServer,
    Rollout,
    OpencodeStream,
    AgyStream,
    Plugin,
    Acp,
}

#[derive(Clone, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
pub struct Key {
    pub client: String,
    pub source: Source,
    pub action: String,
}

#[derive(Serialize)]
pub struct Client {
    pub id: &'static str,
    pub name: &'static str,
}

pub const CLIENTS: &[Client] = &[
    Client {
        id: "codex-desktop",
        name: "Codex Desktop",
    },
    Client {
        id: "codex-cli",
        name: "Codex CLI",
    },
    Client {
        id: "codex",
        name: "Codex",
    },
    Client {
        id: "opencode-desktop",
        name: "OpenCode Desktop",
    },
    Client {
        id: "opencode-cli",
        name: "OpenCode CLI",
    },
    Client {
        id: "opencode",
        name: "OpenCode",
    },
    Client {
        id: "grok-desktop",
        name: "Grok Build Desktop",
    },
    Client {
        id: "cursor-cli",
        name: "Cursor-compatible CLI",
    },
    Client {
        id: crate::grok::CLIENT_ID,
        name: "Grok Build Terminal",
    },
    Client {
        id: "agy-cli",
        name: "Antigravity CLI",
    },
    Client {
        id: "copilot-cli",
        name: "GitHub Copilot CLI",
    },
];

#[derive(Clone, Copy)]
pub(crate) struct Hook {
    pub native: &'static str,
    pub title: &'static str,
    pub action: &'static str,
    pub zh: &'static str,
}

pub(crate) const CODEX_HOOKS: &[Hook] = &[
    Hook {
        native: "SessionStart",
        title: "Session start",
        action: "session.started",
        zh: "会话开始",
    },
    Hook {
        native: "UserPromptSubmit",
        title: "Prompt submitted",
        action: "turn.input",
        zh: "提交输入",
    },
    Hook {
        native: "PreModelRequest",
        title: "Model request",
        action: "model.requested",
        zh: "模型请求开始",
    },
    Hook {
        native: "PostModelRequest",
        title: "Model result",
        action: "model.responded",
        zh: "收到模型结果",
    },
    Hook {
        native: "PreToolUse",
        title: "Tool start",
        action: "tool.started",
        zh: "工具开始",
    },
    Hook {
        native: "PostToolUse",
        title: "Tool result",
        action: "tool.result_observed",
        zh: "观察到工具结果",
    },
    Hook {
        native: "PermissionRequest",
        title: "Permission requested",
        action: "permission.requested",
        zh: "请求审批",
    },
    Hook {
        native: "PreCompact",
        title: "Context compaction start",
        action: "context.compacting",
        zh: "开始压缩上下文",
    },
    Hook {
        native: "PostCompact",
        title: "Context compaction result",
        action: "context.compacted",
        zh: "结束压缩上下文",
    },
    Hook {
        native: "SubagentStart",
        title: "Subagent start",
        action: "subagent.started",
        zh: "子代理开始",
    },
    Hook {
        native: "SubagentStop",
        title: "Subagent stop",
        action: "subagent.completed",
        zh: "子代理结束",
    },
    Hook {
        native: "Interrupt",
        title: "Interrupt observed",
        action: "turn.interrupt_observed",
        zh: "观察到中断",
    },
    Hook {
        native: "Stop",
        title: "Stop observed",
        action: "turn.stop_observed",
        zh: "观察到停止",
    },
];

pub(crate) fn hook_action(native: &str, context: Option<&str>) -> Option<&'static str> {
    if native == "SessionStart" && context == Some("resume") {
        return Some("session.resumed");
    }
    CODEX_HOOKS
        .iter()
        .find(|item| item.native == native)
        .map(|item| item.action)
}

#[derive(Clone, Copy, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Evidence {
    RuntimeInventory,
    LocalReplay,
    NativeLocal,
    AdapterImplemented,
    ProtocolReference,
    RequiresSynchronousHook,
}

#[derive(Serialize)]
pub struct Capability {
    pub key: Key,
    pub native: &'static str,
    pub zh: &'static str,
    pub en: &'static str,
    pub condition_zh: &'static str,
    pub condition_en: &'static str,
    pub evidence: Evidence,
    pub editable: bool,
    pub notify: bool,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub details: bool,
}

type Labels = (&'static str, &'static str);
type Terminal = (&'static str, &'static str, Labels, Labels, Labels);
const TERMINALS: &[Terminal] = &[
    (
        "turn.completed",
        "task_complete",
        ("轮次完成", "Turn completed"),
        ("status = completed", "status = completed"),
        ("对应轮次的完成记录", "Completion record for the same turn"),
    ),
    (
        "turn.failed",
        "task_complete / turn_aborted",
        ("轮次失败", "Turn failed"),
        (
            "status = failed 或带 error",
            "status = failed or an error is present",
        ),
        ("对应轮次且带 error", "An error linked to the same turn"),
    ),
    (
        "turn.cancelled",
        "turn_aborted",
        ("轮次取消", "Turn interrupted"),
        ("status = interrupted", "status = interrupted"),
        (
            "对应轮次的中断记录",
            "Interruption record for the same turn",
        ),
    ),
];

pub(crate) fn notification_available(client: &str, source: Source, action: &str) -> bool {
    action == "turn.completed"
        && match source {
            Source::AppServer | Source::Rollout | Source::OpencodeStream => true,
            Source::Plugin => matches!(client, "opencode" | "opencode-cli" | "opencode-desktop"),
            Source::Hook => matches!(
                client,
                crate::grok::CLIENT_ID | "grok-desktop" | "cursor-cli" | "agy-cli" | "copilot-cli"
            ),
            Source::Acp => matches!(client, "opencode-cli" | "opencode-desktop"),
            _ => false,
        }
}

pub(crate) fn details_available(client: &str, source: Source, action: &str) -> bool {
    match source {
        Source::Hook if matches!(client, "codex" | "codex-desktop" | "codex-cli") => {
            matches!(
                action,
                "turn.input" | "tool.started" | "tool.result_observed"
            )
        }
        Source::Rollout if matches!(client, "codex" | "codex-desktop" | "codex-cli") => {
            matches!(
                action,
                "turn.input_observed" | "tool.call_observed" | "tool.output_observed"
            )
        }
        Source::Acp
            if matches!(
                client,
                "opencode-cli" | "opencode-desktop" | "agy-cli" | "copilot-cli"
            ) =>
        {
            matches!(
                action,
                "turn.input"
                    | "model.output_observed"
                    | "tool.call_observed"
                    | "tool.started"
                    | "tool.completed"
                    | "tool.failed"
            )
        }
        Source::OpencodeStream => match client {
            "opencode-cli" => matches!(
                action,
                "turn.input_observed" | "tool.started" | "tool.completed" | "tool.failed"
            ),
            "opencode-desktop" => matches!(
                action,
                "turn.input_observed"
                    | "model.output_observed"
                    | "tool.started"
                    | "tool.completed"
                    | "tool.failed"
            ),
            _ => false,
        },
        _ => false,
    }
}

pub(crate) fn event_details_available(client: &str, source: &str, action: &str) -> bool {
    let source = match source {
        "codex-hook" => Source::Hook,
        "codex-rollout" => Source::Rollout,
        "acp-v1" => Source::Acp,
        "opencode-sse-v1" | "opencode-sse-v2" => Source::OpencodeStream,
        _ => return false,
    };
    details_available(client, source, action)
}

fn row(
    client: &str,
    source: Source,
    action: &str,
    native: &'static str,
    name: Labels,
    when: Labels,
    evidence: Evidence,
) -> Capability {
    let editable = matches!(
        evidence,
        Evidence::RuntimeInventory | Evidence::LocalReplay | Evidence::NativeLocal
    );
    Capability {
        key: Key {
            client: client.into(),
            source,
            action: action.into(),
        },
        native,
        zh: name.0,
        en: name.1,
        condition_zh: when.0,
        condition_en: when.1,
        evidence,
        editable,
        notify: editable && notification_available(client, source, action),
        details: editable && details_available(client, source, action),
    }
}

pub fn catalog() -> Vec<Capability> {
    use Evidence::*;
    use Source::*;
    let mut result = Vec::new();
    for client in ["codex-desktop", "codex-cli", "codex"] {
        for hook in CODEX_HOOKS {
            let condition = match hook.native {
                "SessionStart" => ("source 不是 resume", "source is not resume"),
                "Stop" => (
                    "待确认终态，宿主可能继续运行",
                    "Pending terminal confirmation; the host may continue",
                ),
                "Interrupt" => ("只记录中断信号", "Records observation of an interrupt"),
                _ => ("由 Codex 原生事件触发", "Triggered by Codex lifecycle"),
            };
            result.push(row(
                client,
                Hook,
                hook.action,
                hook.native,
                (hook.zh, hook.title),
                condition,
                RuntimeInventory,
            ));
        }
        result.push(row(
            client,
            Hook,
            "session.resumed",
            "SessionStart",
            ("恢复会话", "Session resumed"),
            ("source = resume", "source = resume"),
            RuntimeInventory,
        ));
        result.push(row(
            client,
            Hook,
            "session.ended",
            "SessionEnd",
            ("会话结束", "Session ended"),
            ("严格后台模式下跳过", "Skipped in background-only mode"),
            RequiresSynchronousHook,
        ));
        for &(action, native, name, status, log) in TERMINALS {
            if client != "codex" {
                result.push(row(
                    client,
                    AppServer,
                    action,
                    "turn/completed",
                    name,
                    status,
                    LocalReplay,
                ));
            }
            result.push(row(client, Rollout, action, native, name, log, LocalReplay));
        }
        for (action, native, name, condition) in [
            (
                "session.discovered",
                "session_meta",
                ("发现会话", "Session discovered"),
                (
                    "启用后新写入的会话头",
                    "Session header written after enrollment",
                ),
            ),
            (
                "turn.started",
                "task_started / turn_started",
                ("轮次开始", "Turn started"),
                ("原生开始记录带轮次 ID", "Native start has a turn ID"),
            ),
            (
                "turn.input_observed",
                "user_message / item_completed",
                ("观察到输入", "Input observed"),
                (
                    "只记录输入出现的时间和关联 ID",
                    "Records the input time and IDs",
                ),
            ),
            (
                "model.configured",
                "turn_context",
                ("轮次模型配置", "Turn model configured"),
                ("会话记录提供模型名", "Session event provides a model name"),
            ),
            (
                "model.usage_reported",
                "token_count · last_token_usage",
                ("报告 Token 用量", "Token usage reported"),
                (
                    "最近一次模型用量报告，关联当前轮次",
                    "Latest model usage report linked to the active turn",
                ),
            ),
            (
                "model.first_token_observed",
                "task_complete / turn_complete · time_to_first_token_ms",
                ("报告首 Token 耗时", "First-token time reported"),
                (
                    "使用轮次终态明确提供的耗时",
                    "Uses the elapsed time reported on the turn result",
                ),
            ),
            (
                "tool.call_observed",
                "function_call / custom_tool_call",
                ("观察到工具调用", "Tool call observed"),
                ("会话记录提供调用 ID", "Session event provides a call ID"),
            ),
            (
                "tool.output_observed",
                "function_call_output / custom_tool_call_output",
                ("观察到工具返回", "Tool output observed"),
                (
                    "只记录返回信号与调用 ID",
                    "Records the return signal and call ID",
                ),
            ),
        ] {
            result.push(row(
                client,
                Rollout,
                action,
                native,
                name,
                condition,
                LocalReplay,
            ));
        }
    }
    for client in ["opencode-desktop", "opencode-cli"] {
        let desktop = client == "opencode-desktop";
        for (action, v1, v2, name, cli_condition, desktop_condition) in [
            (
                "session.started",
                "session.created",
                "session.created",
                ("会话开始", "Session started"),
                ("监听期间创建会话", "Session created while connected"),
                ("监听期间创建会话", "Session created while connected"),
            ),
            (
                "turn.input_observed",
                "message.updated",
                "session.inbox.enqueued",
                ("观察到输入", "Input observed"),
                ("info.role = user", "info.role = user"),
                ("item.type = user", "item.type = user"),
            ),
            (
                "model.configured",
                "message.updated",
                "session.step.started",
                ("轮次模型配置", "Turn model configured"),
                ("助手消息带 modelID", "Assistant message supplies modelID"),
                ("步骤提供模型 ID", "Step supplies a model ID"),
            ),
            (
                "turn.completed",
                "message.updated",
                "session.step.ended + session.execution.succeeded / GET /api/session/{sessionID}/message · idle",
                ("轮次完成", "Turn completed"),
                (
                    "助手消息已完成，finish = stop，且无 error",
                    "Completed assistant message, finish = stop, no error",
                ),
                (
                    "本轮最后一步 finish = stop，随后收到执行成功。断线补收由 idle 终态与同轮助手消息确认",
                    "Final step ends with finish = stop, then the execution reports success. Recovery requires an idle outcome and the matching assistant message",
                ),
            ),
            (
                "turn.failed",
                "message.updated",
                "session.execution.failed / GET /api/session/{sessionID}/message · idle",
                ("轮次失败", "Turn failed"),
                (
                    "助手消息终态带 error",
                    "Completed assistant message has an error",
                ),
                (
                    "服务报告执行失败，或会话消息确认失败终态",
                    "Server reports execution failure or session messages confirm a failed outcome",
                ),
            ),
        ] {
            result.push(row(
                client,
                OpencodeStream,
                action,
                if desktop { v2 } else { v1 },
                name,
                if desktop {
                    desktop_condition
                } else {
                    cli_condition
                },
                NativeLocal,
            ));
        }
        result.push(row(
            client,
            OpencodeStream,
            "turn.cancelled",
            if desktop {
                "session.execution.interrupted / GET /api/session/{sessionID}/message · idle"
            } else {
                "message.updated"
            },
            ("轮次取消", "Turn interrupted"),
            if desktop {
                (
                    "服务报告执行中断，或会话消息确认取消终态",
                    "Server reports an interruption or session messages confirm a cancelled outcome",
                )
            } else {
                ("MessageAbortedError", "MessageAbortedError")
            },
            if desktop { NativeLocal } else { LocalReplay },
        ));
        result.push(row(
            client,
            OpencodeStream,
            "model.usage_reported",
            if desktop {
                "session.step.ended · tokens"
            } else {
                "message.part.updated · step-finish.tokens"
            },
            ("报告 Token 用量", "Token usage reported"),
            (
                "保留模型步骤原始计数",
                "Preserves the reported counts for one model step",
            ),
            NativeLocal,
        ));
        if desktop {
            result.push(row(
                client,
                OpencodeStream,
                "model.first_token_observed",
                "session.step.started + session.step.first-token",
                ("报告首 Token 耗时", "First-token time reported"),
                (
                    "按同一助手消息匹配步骤开始和首 Token",
                    "Matches step start and first token to the same assistant message",
                ),
                NativeLocal,
            ));
            result.push(row(
                client,
                OpencodeStream,
                "model.output_observed",
                "session.text.ended",
                ("观察到回复输出", "Reply output observed"),
                (
                    "服务完成一个可见文本块",
                    "Server completes a visible text block",
                ),
                NativeLocal,
            ));
            result.push(row(
                client,
                OpencodeStream,
                "turn.started",
                "session.execution.started",
                ("轮次开始", "Turn started"),
                ("服务报告执行开始", "Server reports execution start"),
                NativeLocal,
            ));
            for (action, native, name, evidence) in [
                (
                    "tool.call_observed",
                    "session.tool.input.started",
                    ("观察到工具调用", "Tool call observed"),
                    NativeLocal,
                ),
                (
                    "tool.started",
                    "session.tool.called",
                    ("工具开始", "Tool started"),
                    NativeLocal,
                ),
                (
                    "tool.completed",
                    "session.tool.success",
                    ("工具完成", "Tool completed"),
                    LocalReplay,
                ),
                (
                    "tool.failed",
                    "session.tool.failed",
                    ("工具失败", "Tool failed"),
                    NativeLocal,
                ),
            ] {
                result.push(row(
                    client,
                    OpencodeStream,
                    action,
                    native,
                    name,
                    (
                        "使用服务提供的工具及关联 ID",
                        "Uses tool and correlation IDs from the server",
                    ),
                    evidence,
                ));
            }
        } else {
            result.push(row(
                client,
                OpencodeStream,
                "session.error_observed",
                "session.error",
                ("观察到会话错误", "Session error observed"),
                (
                    "只记录会话级错误信号",
                    "Records a session-level error signal",
                ),
                NativeLocal,
            ));
            for (action, status, name, evidence) in [
                (
                    "tool.started",
                    "state.status = running",
                    ("工具开始", "Tool started"),
                    NativeLocal,
                ),
                (
                    "tool.completed",
                    "state.status = completed",
                    ("工具完成", "Tool completed"),
                    NativeLocal,
                ),
                (
                    "tool.failed",
                    "state.status = error",
                    ("工具失败", "Tool failed"),
                    LocalReplay,
                ),
            ] {
                result.push(row(
                    client,
                    OpencodeStream,
                    action,
                    "message.part.updated",
                    name,
                    (status, status),
                    evidence,
                ));
            }
        }
    }
    for client in ["opencode", "opencode-desktop", "opencode-cli"] {
        result.push(row(
            client,
            Plugin,
            "turn.completed",
            "session.execution.succeeded",
            ("轮次完成", "Turn completed"),
            (
                "OpenCode v2 插件确认最后一步正常结束，通过同一助手消息 ID 与事件流合并",
                "OpenCode v2 plugin confirms a successful final step and joins the stream by assistant message ID",
            ),
            NativeLocal,
        ));
    }
    for hook in crate::grok::HOOKS {
        let condition = match hook.action {
            "turn.completed" => (
                "主轮次 reason = end_turn 且带 promptId；关闭回调不投递",
                "Main turn has reason = end_turn and a prompt ID; shutdown triggers no delivery",
            ),
            "turn.failed" => (
                "原生 StopFailure；仅留失败轨迹",
                "Native StopFailure; records the failed turn locally",
            ),
            "tool.started" | "tool.completed" => (
                "使用原生 toolUseId；不保留参数和输出",
                "Uses the native tool-use ID; omits input and output",
            ),
            _ => ("Grok 终端原生回调", "Grok Terminal native callback"),
        };
        result.push(row(
            crate::grok::CLIENT_ID,
            Hook,
            hook.action,
            hook.native,
            (hook.zh, hook.en),
            condition,
            NativeLocal,
        ));
    }
    for client in ["grok-desktop", "cursor-cli"] {
        for (action, native, name, condition) in [
            (
                "turn.input",
                "beforeSubmitPrompt",
                ("提交输入", "Prompt submitted"),
                (
                    "仅本机元数据。回调需提供会话与轮次 ID",
                    "Local metadata only. Callback supplies conversation and generation IDs",
                ),
            ),
            (
                "model.output_observed",
                "afterAgentResponse",
                ("观察到回复", "Reply observed"),
                (
                    "回调提供会话与轮次 ID",
                    "Callback supplies conversation and generation IDs",
                ),
            ),
            (
                "turn.completed",
                "stop",
                ("轮次完成", "Turn completed"),
                ("status = completed", "status = completed"),
            ),
            (
                "turn.failed",
                "stop",
                ("轮次失败", "Turn failed"),
                ("status = error", "status = error"),
            ),
            (
                "turn.cancelled",
                "stop",
                ("轮次取消", "Turn interrupted"),
                ("status = aborted", "status = aborted"),
            ),
            (
                "turn.stop_observed",
                "stop",
                ("观察到停止", "Stop observed"),
                (
                    "状态缺失或未知，等待确认",
                    "Status is absent or unknown; awaits confirmation",
                ),
            ),
        ] {
            result.push(row(
                client,
                Hook,
                action,
                native,
                name,
                condition,
                LocalReplay,
            ));
        }
    }
    for (client, native) in [("agy-cli", "Stop"), ("copilot-cli", "agentStop")] {
        result.push(row(
            client,
            Hook,
            "turn.completed",
            native,
            ("轮次完成", "Turn completed"),
            (
                "原生完成回调控制投递，ACP 保留独立轨迹",
                "Native completion hook controls delivery; ACP keeps its own trace",
            ),
            NativeLocal,
        ));
    }
    for (action, native, name, condition) in [
        (
            "session.discovered",
            "init",
            ("发现会话", "Session discovered"),
            (
                "显式包装的 headless 运行返回会话 ID",
                "An explicitly wrapped headless run supplies a session ID",
            ),
        ),
        (
            "model.configured",
            "init",
            ("会话模型配置", "Session model configured"),
            (
                "init 提供明确的模型名称",
                "The init event supplies an explicit model name",
            ),
        ),
        (
            "turn.input",
            "step_update · user_input",
            ("提交输入", "Prompt submitted"),
            (
                "同一会话的新输入步骤",
                "New input step in the enrolled session",
            ),
        ),
        (
            "model.output_observed",
            "step_update · agent_response",
            ("观察到回复输出", "Reply output observed"),
            (
                "每个步骤仅记录一次输出信号",
                "One output observation per step",
            ),
        ),
        (
            "tool.started",
            "step_update · tool",
            ("工具开始", "Tool started"),
            ("state = ACTIVE", "state = ACTIVE"),
        ),
        (
            "tool.completed",
            "step_update · tool",
            ("工具完成", "Tool completed"),
            (
                "state = DONE 且没有工具错误",
                "state = DONE without a tool error",
            ),
        ),
        (
            "tool.failed",
            "step_update · tool",
            ("工具失败", "Tool failed"),
            (
                "state = DONE 且带工具错误",
                "state = DONE with a tool error",
            ),
        ),
        (
            "turn.completed",
            "result",
            ("轮次完成", "Turn completed"),
            (
                "匹配当前输入且 status = SUCCESS",
                "Matches the current input and status = SUCCESS",
            ),
        ),
        (
            "turn.failed",
            "result",
            ("轮次失败", "Turn failed"),
            (
                "匹配当前输入且 status = ERROR 或 INVALID",
                "Matches the current input and status = ERROR or INVALID",
            ),
        ),
        (
            "turn.cancelled",
            "result",
            ("轮次取消", "Turn interrupted"),
            (
                "status = CANCELED 或 INTERRUPTED",
                "status = CANCELED or INTERRUPTED",
            ),
        ),
        (
            "turn.waiting",
            "result",
            ("轮次等待输入", "Turn waiting for input"),
            (
                "status = WAITING，轮次仍可继续",
                "status = WAITING, the turn can continue",
            ),
        ),
    ] {
        result.push(row(
            "agy-cli",
            AgyStream,
            action,
            native,
            name,
            condition,
            LocalReplay,
        ));
    }
    for client in ["opencode-cli", "opencode-desktop", "agy-cli", "copilot-cli"] {
        let open_code = matches!(client, "opencode-cli" | "opencode-desktop");
        let (tool_failure, permission) = if client == "opencode-cli" {
            (LocalReplay, NativeLocal)
        } else {
            (NativeLocal, LocalReplay)
        };
        for (action, native, name, condition, evidence) in [
            (
                "session.started",
                "session/new / session/fork",
                ("创建会话", "Session created"),
                (
                    "成功响应提供会话 ID",
                    "Successful response supplies a session ID",
                ),
                NativeLocal,
            ),
            (
                "session.resumed",
                "session/load / session/resume",
                ("恢复会话", "Session resumed"),
                (
                    "宿主完成已协商的恢复请求",
                    "Host completes a negotiated session resume",
                ),
                LocalReplay,
            ),
            (
                "turn.input",
                "session/prompt",
                ("提交输入", "Prompt submitted"),
                ("观察到宿主提交请求", "Observed a request from the host"),
                NativeLocal,
            ),
            (
                "turn.completed",
                "session/prompt",
                ("轮次完成", "Turn completed"),
                (
                    "stopReason = end_turn。有可关联的原生消息 ID 才投递",
                    "stopReason = end_turn. Delivery requires a matching native message ID",
                ),
                NativeLocal,
            ),
            (
                "turn.failed",
                "session/prompt",
                ("轮次失败", "Turn failed"),
                (
                    "该轮请求收到 JSON-RPC 错误",
                    "Prompt request returns a JSON-RPC error",
                ),
                NativeLocal,
            ),
            (
                "turn.cancel_requested",
                "session/cancel",
                ("请求取消轮次", "Turn cancellation requested"),
                (
                    "由宿主发出取消通知",
                    "Cancellation notification from the host",
                ),
                NativeLocal,
            ),
            (
                "turn.cancelled",
                "session/prompt",
                ("轮次取消", "Turn interrupted"),
                ("stopReason = cancelled", "stopReason = cancelled"),
                NativeLocal,
            ),
            (
                "turn.refused",
                "session/prompt",
                ("轮次拒绝", "Turn refused"),
                ("stopReason = refusal", "stopReason = refusal"),
                LocalReplay,
            ),
            (
                "turn.limited",
                "session/prompt",
                ("轮次达到上限", "Turn reached a limit"),
                (
                    "stopReason = max_tokens 或 max_turn_requests",
                    "stopReason = max_tokens or max_turn_requests",
                ),
                LocalReplay,
            ),
            (
                "model.configured",
                "session/new / session/update · config_option_update",
                ("会话模型配置", "Session model configured"),
                (
                    "Agent 提供当前模型选项",
                    "Agent supplies the selected model option",
                ),
                NativeLocal,
            ),
            (
                "model.output_observed",
                "session/update · agent_message_chunk",
                ("观察到回复输出", "Reply output observed"),
                (
                    "记录首个输出信号。启用正文时，轮次结束后可查看文本预览",
                    "Records the first output signal. With content enabled, a text preview becomes available when the turn ends",
                ),
                NativeLocal,
            ),
            (
                "model.context_reported",
                "session/update · usage_update",
                ("报告上下文窗口", "Context window reported"),
                (
                    "使用宿主报告的已用和容量值",
                    "Uses reported context-window occupancy and capacity",
                ),
                NativeLocal,
            ),
            (
                "tool.call_observed",
                "session/update · tool_call / tool_call_update",
                ("观察到工具调用", "Tool call observed"),
                ("status = pending", "status = pending"),
                NativeLocal,
            ),
            (
                "tool.started",
                "session/update · tool_call / tool_call_update",
                ("工具开始", "Tool started"),
                ("status = in_progress", "status = in_progress"),
                NativeLocal,
            ),
            (
                "tool.completed",
                "session/update · tool_call / tool_call_update",
                ("工具完成", "Tool completed"),
                ("status = completed", "status = completed"),
                NativeLocal,
            ),
            (
                "tool.failed",
                "session/update · tool_call / tool_call_update",
                ("工具失败", "Tool failed"),
                ("status = failed", "status = failed"),
                tool_failure,
            ),
            (
                "permission.requested",
                "session/request_permission",
                ("请求审批", "Permission requested"),
                ("由原 ACP 宿主处理", "Handled by the ACP host"),
                permission,
            ),
            (
                "permission.responded",
                "session/request_permission",
                ("收到审批结果", "Permission response observed"),
                (
                    "只记录宿主返回的结果类型",
                    "Captures only the host's outcome type",
                ),
                permission,
            ),
        ] {
            let evidence = if open_code { evidence } else { LocalReplay };
            let condition = if !open_code && action == "turn.completed" {
                (
                    "stopReason = end_turn，只记录本机",
                    "stopReason = end_turn, local trace only",
                )
            } else {
                condition
            };
            result.push(row(client, Acp, action, native, name, condition, evidence));
        }
    }
    result
}
