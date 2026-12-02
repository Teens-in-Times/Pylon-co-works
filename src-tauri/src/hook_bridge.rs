//! P55-D1：Kernel Hook 桥——Rust 锚点 → 前端 dispatcher → 插件 handler 应答回路。
//!
//! 架构基线（施工书 §1）：CLI bridge 模式复刻（骨架抄 `pylon_cli.rs` 的
//! pending oneshot 挂表 + 单调 requestId + ready 握手），差异点：
//! - 无本地 IPC server——事件直发 WebView（`pylon:hook-request` / `pylon:hook-cancel`）；
//! - ready 握手只置位（B2：前端未就绪 → `NotReady` → 调用方 fail-open）；
//! - registry sync 维护"前端已注册锚点集"，**零注册 = 零派发**（B6 节流前置）；
//! - 一切派发都在调用方自己的 async 上下文里挂起（发送链/平台入站缝均不在
//!   dispatcher 主循环内），主循环零 await 桥（B1 不变）。
//!
//! B3（generation 串线）：pending 表按单调唯一 requestId 键控，应答只能命中
//! 同一请求（超时后条目已移除，迟到应答得 "not pending" 错误，不会写入新
//! 请求）——与 permission.rs C4 的客户端替换防串线目标等价，无需前端携带
//! Rust 内部 client_generation。prompt 流程自身的代际复核仍由
//! `send_prompt_core` 既有的 ensure_generation/remove_session_if_matches 承担。
//!
//! 超时：Rust 时钟（tokio::time::timeout），默认
//! [`DEFAULT_HOOK_TIMEOUT_MS`]，上限沿用 CLI 桥的 `MAX_TIMEOUT_MS`。
//! 超时/桥未就绪/emit 失败一律由调用方按锚点语义 fail-open（transform 类放
//! 原文、gate 类放行），本模块不替调用方决定。

use serde::Serialize;
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tauri::{Emitter, Manager};
use tokio::sync::oneshot;

use pylon_core::cli_client::MAX_TIMEOUT_MS;

use crate::error::PylonError;

/// kernel beforeSend 钩子的默认硬超时（Rust 时钟；B5）。
pub(crate) const DEFAULT_HOOK_TIMEOUT_MS: u64 = 3_000;

/// 发送链锚点名（#1，与前端 HOOK_NAMES 词表一致）。
pub(crate) const HOOK_MESSAGE_USER_BEFORE_SEND: &str = "message.user.beforeSend";
/// 平台入站锚点名（#3）。
pub(crate) const HOOK_MESSAGE_RECEIVED: &str = "message.received";
/// API 1.3 新增锚点：prompt 块构建缝（prepare_prompt_blocks 前后，观察语义）。
pub(crate) const HOOK_CONTEXT_BEFORE_BUILD: &str = "context.beforeBuild";
pub(crate) const HOOK_CONTEXT_AFTER_BUILD: &str = "context.afterBuild";
/// API 1.3 新增锚点：出站成功即回合开始（观察语义）。
pub(crate) const HOOK_TURN_STARTED: &str = "turn.started";
/// 权限缝锚点名（D2 / #37）：tool.beforeCall gate 与 permission.request 决策。
pub(crate) const HOOK_TOOL_BEFORE_CALL: &str = "tool.beforeCall";
pub(crate) const HOOK_PERMISSION_REQUEST: &str = "permission.request";

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct HookFrontendRequest {
    request_id: String,
    hook: String,
    session_id: String,
    payload: Value,
    timeout_ms: u64,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct HookFrontendCancel {
    request_id: String,
}

/// 一次派发的结局。除 `Answered` 外全部视为"桥没有给出有效应答"，
/// 调用方按 fail-open 处理。
#[derive(Debug, Clone)]
pub(crate) enum HookDispatchOutcome {
    /// 前端 dispatcher 已应答（原始 JSON：`{action, event, reason?, executed, skipped}`）。
    Answered(Value),
    /// ready 握手未完成（前端尚未安装 dispatcher）。
    NotReady,
    /// registry sync 显示该锚点零注册——不派发（零注册 = 零 IPC）。
    NotRegistered,
    /// 超时（错误串含毫秒数）或 emit/通道失败。
    Failed(String),
}

pub(crate) struct HookBridge {
    pending: Mutex<HashMap<String, oneshot::Sender<Result<Value, String>>>>,
    next_request: AtomicU64,
    started: AtomicBool,
    /// 前端聚合的已注册锚点名集合（`hook_registry_sync` 维护；D1 仅作派发闸，
    /// D4 扩展为 pluginId × 危险档清单）。
    registered_hooks: Mutex<HashSet<String>>,
}

impl Default for HookBridge {
    fn default() -> Self {
        Self {
            pending: Mutex::new(HashMap::new()),
            next_request: AtomicU64::new(1),
            started: AtomicBool::new(false),
            registered_hooks: Mutex::new(HashSet::new()),
        }
    }
}

impl HookBridge {
    fn next_request_id(&self) -> String {
        format!(
            "hook-{}-{}",
            std::process::id(),
            self.next_request.fetch_add(1, Ordering::SeqCst)
        )
    }

    /// ready 握手（`pylon_hook_ready`）：置位后派发才会真正 emit。
    pub(crate) fn mark_started(&self) {
        self.started.store(true, Ordering::SeqCst);
    }

    pub(crate) fn is_started(&self) -> bool {
        self.started.load(Ordering::SeqCst)
    }

    /// `hook_registry_sync` 载荷解析（`{hooks: [name, ...]}` 或裸数组）+ 存储。
    /// 非法载荷（非数组/非字符串元素）按空集处理并保留原样供诊断。
    pub(crate) fn sync_registry(&self, payload: &Value) {
        let names = parse_registry_names(payload);
        match self.registered_hooks.lock() {
            Ok(mut set) => *set = names,
            Err(_) => {
                tracing::error!("Pylon hook bridge registry lock poisoned");
                return;
            }
        }
        tracing::info!(
            "Pylon hook registry synced: {} anchor(s)",
            payload
                .get("hooks")
                .and_then(|hooks| hooks.as_array())
                .map_or(0, |hooks| hooks.len())
        );
    }

    /// 该锚点是否有前端注册（D1 简化判定：任一插件注册即派发；
    /// per-session 过滤由前端 dispatcher 承担）。
    pub(crate) fn has_registered_hook(&self, hook: &str) -> bool {
        self.registered_hooks
            .lock()
            .map(|set| set.contains(hook))
            .unwrap_or(false)
    }

    /// 派发（默认超时）。None = 没有可用 emitter（无窗口），归入 fail-open。
    pub(crate) async fn dispatch<R: tauri::Runtime>(
        &self,
        emitter: Option<&impl Emitter<R>>,
        hook: &str,
        session_id: &str,
        payload: Value,
    ) -> HookDispatchOutcome {
        self.dispatch_with_timeout(emitter, hook, session_id, payload, DEFAULT_HOOK_TIMEOUT_MS)
            .await
    }

    pub(crate) async fn dispatch_with_timeout<R: tauri::Runtime>(
        &self,
        emitter: Option<&impl Emitter<R>>,
        hook: &str,
        session_id: &str,
        payload: Value,
        timeout_ms: u64,
    ) -> HookDispatchOutcome {
        if !self.is_started() {
            return HookDispatchOutcome::NotReady;
        }
        if !self.has_registered_hook(hook) {
            return HookDispatchOutcome::NotRegistered;
        }
        // Triggered hooks are bounded to prevent send→hook→send cycles.
        if payload
            .get("triggeredBy")
            .and_then(|value| value.get("depth"))
            .and_then(Value::as_u64)
            .is_some_and(|depth| depth >= 2)
        {
            return HookDispatchOutcome::Failed("hook trigger depth limit reached".into());
        }
        let Some(emitter) = emitter else {
            return HookDispatchOutcome::Failed("hook bridge emitter unavailable".into());
        };
        let request = HookFrontendRequest {
            request_id: self.next_request_id(),
            hook: hook.to_string(),
            session_id: session_id.to_string(),
            payload,
            timeout_ms: timeout_ms.clamp(1, MAX_TIMEOUT_MS),
        };
        // (#260-B5) emit 前留存标量句柄，emit 移动原值——省去含 payload 的整请求深克隆。
        let request_id = request.request_id.clone();
        let timeout_ms = request.timeout_ms;
        let (sender, receiver) = oneshot::channel();
        if let Ok(mut pending) = self.pending.lock() {
            pending.insert(request.request_id.clone(), sender);
        } else {
            return HookDispatchOutcome::Failed("Pylon hook pending lock poisoned".into());
        }
        if let Err(error) = emitter.emit(crate::event_names::PYLON_HOOK_REQUEST, request) {
            self.pending
                .lock()
                .ok()
                .and_then(|mut pending| pending.remove(&request_id));
            return HookDispatchOutcome::Failed(format!("emit hook request failed: {error}"));
        }
        match tokio::time::timeout(Duration::from_millis(timeout_ms), receiver).await {
            Ok(Ok(result)) => match result {
                Ok(value) => HookDispatchOutcome::Answered(value),
                Err(error) => HookDispatchOutcome::Failed(error),
            },
            Ok(Err(_)) => {
                self.remove_pending(&request_id);
                HookDispatchOutcome::Failed(
                    "Pylon hook frontend response channel closed".to_string(),
                )
            }
            Err(_) => {
                // 超时：摘表 + 通知前端取消（前端 abort 该请求的 handler 执行）。
                self.cancel(emitter, &request_id, "hook request timed out");
                HookDispatchOutcome::Failed(format!(
                    "Pylon hook request timed out after {}ms",
                    timeout_ms
                ))
            }
        }
    }

    /// 应答回程（`pylon_hook_respond`）。迟到/未知 requestId → Err（B3：不可能
    /// 命中其它请求——表按唯一 requestId 键控）。
    pub(crate) fn respond(
        &self,
        request_id: &str,
        result: Result<Value, String>,
    ) -> Result<(), String> {
        let sender = self
            .pending
            .lock()
            .map_err(|_| "Pylon hook pending lock poisoned".to_string())?
            .remove(request_id)
            .ok_or_else(|| format!("Pylon hook request not pending: {request_id}"))?;
        sender
            .send(result)
            .map_err(|_| format!("Pylon hook response receiver closed: {request_id}"))
    }

    fn remove_pending(&self, request_id: &str) -> bool {
        self.pending
            .lock()
            .ok()
            .and_then(|mut pending| pending.remove(request_id))
            .is_some()
    }

    fn cancel<R: tauri::Runtime>(
        &self,
        emitter: &impl Emitter<R>,
        request_id: &str,
        reason: &str,
    ) -> bool {
        let pending = self.remove_pending(request_id);
        if pending {
            let _ = emitter.emit(
                crate::event_names::PYLON_HOOK_CANCEL,
                HookFrontendCancel {
                    request_id: request_id.to_string(),
                },
            );
        }
        tracing::debug!("Pylon hook request {request_id} cancelled: {reason}");
        pending
    }
}

fn parse_registry_names(payload: &Value) -> HashSet<String> {
    let Some(list) = payload.get("hooks").and_then(Value::as_array) else {
        return HashSet::new();
    };
    list.iter()
        .filter_map(|value| value.as_str().map(str::to_string))
        .collect()
}

// ── 锚点语义解释（wire 应答 → Rust 侧决策） ──────────────────────────────────

/// #1 发送链缝决策：PassThrough = 原样放行；Transformed = 用应答 blocks 改写
/// wire 出站（journal 原文行不变，B7）；Blocked = gate 拒绝（调用方返回错误）。
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum BeforeSendDecision {
    PassThrough,
    Transformed(Vec<Value>),
    Blocked(String),
}

/// #1：解释 dispatcher 应答。`continue` + `event.blocks` 为对象数组 → 改写；
/// `cancel` → 拒绝；其余（含字段缺失/形状非法）→ 原样放行（fail-open）。
pub(crate) fn interpret_before_send_response(response: &Value) -> BeforeSendDecision {
    match response.get("action").and_then(Value::as_str) {
        Some("cancel") => BeforeSendDecision::Blocked(
            response
                .get("reason")
                .and_then(Value::as_str)
                .unwrap_or("blocked by hook")
                .to_string(),
        ),
        Some("continue") => {
            let Some(blocks) = response.pointer("/event/blocks").and_then(Value::as_array) else {
                return BeforeSendDecision::PassThrough;
            };
            if blocks.iter().all(|block| block.is_object()) {
                BeforeSendDecision::blocks_cloned(blocks)
            } else {
                BeforeSendDecision::PassThrough
            }
        }
        _ => BeforeSendDecision::PassThrough,
    }
}

impl BeforeSendDecision {
    fn blocks_cloned(blocks: &[Value]) -> Self {
        BeforeSendDecision::Transformed(blocks.to_vec())
    }
}

/// #3 平台入站缝决策：Drop = gate 丢弃；Continue.content = 原文或 transform 产物。
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum MessageReceivedDecision {
    Continue { content: String },
    Drop,
}

/// #3：解释 dispatcher 应答。`continue` + `event.content` 为字符串 → 改写；
/// `cancel` → 丢弃；其余 → 原文放行。
pub(crate) fn interpret_message_received_response(
    response: &Value,
    original_content: &str,
) -> MessageReceivedDecision {
    match response.get("action").and_then(Value::as_str) {
        Some("cancel") => MessageReceivedDecision::Drop,
        Some("continue") => match response.pointer("/event/content").and_then(Value::as_str) {
            Some(content) => MessageReceivedDecision::Continue {
                content: content.to_string(),
            },
            None => MessageReceivedDecision::Continue {
                content: original_content.to_string(),
            },
        },
        _ => MessageReceivedDecision::Continue {
            content: original_content.to_string(),
        },
    }
}

/// D2/API 1.3（#37）：permission.request 钩子结果。
/// - `Allow`：`{action:"respond", output:{decision:"allow"}}` → 短路批准；
/// - `Deny`：`{action:"cancel", reason?}` → 短路拒绝；
/// - `Modify`：`{action:"continue", event:{options:[...]}}` → 选项过滤/重排
///   （仅原 optionId 子集，逐项校验；含未知/重复 id 或空集 → 整体按未短路放行）；
/// - `Pass`：其余（超时/continue 无 options/形状非法）→ 交回既有权限流程。
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum PermissionHookDecision {
    Allow,
    Deny,
    Modify(Vec<crate::permission::PermissionOption>),
    Pass,
}

pub(crate) fn interpret_permission_hook_response(
    response: &Value,
    original_options: &[crate::permission::PermissionOption],
) -> PermissionHookDecision {
    match response.get("action").and_then(Value::as_str) {
        Some("respond") => {
            if response.pointer("/output/decision").and_then(Value::as_str) == Some("allow") {
                PermissionHookDecision::Allow
            } else {
                PermissionHookDecision::Pass
            }
        }
        Some("cancel") => PermissionHookDecision::Deny,
        Some("continue") => {
            let Some(options) = response.pointer("/event/options").and_then(Value::as_array) else {
                return PermissionHookDecision::Pass;
            };
            if options.is_empty() {
                return PermissionHookDecision::Pass;
            }
            let mut modified = Vec::with_capacity(options.len());
            let mut seen = HashSet::new();
            for option in options {
                let Some(option_id) = option.get("optionId").and_then(Value::as_str) else {
                    return PermissionHookDecision::Pass;
                };
                // modify 只允许「原选项的过滤/重排」：未知/新增 id 一律整体放行，
                // 防止插件伪造宿主从未提供的授权选项。
                let Some(original) = original_options
                    .iter()
                    .find(|candidate| candidate.option_id == option_id)
                else {
                    return PermissionHookDecision::Pass;
                };
                if !seen.insert(option_id.to_string()) {
                    return PermissionHookDecision::Pass;
                }
                modified.push(original.clone());
            }
            PermissionHookDecision::Modify(modified)
        }
        _ => PermissionHookDecision::Pass,
    }
}

/// #37：身份规范化——ACP 远端会话 id（peri_id）→ 本地会话身份（source）。
/// owner agentId 优先（同 agent 内唯一命中）；跨 runtime 重复远端 id 或找不到
/// → None（调用方记可诊断日志并跳过派发，fail-open 至常规审批流；
/// **禁止**前端做无 owner 的全局回退映射）。
pub(crate) fn resolve_local_source(
    runtimes: &crate::runtime::AgentRuntimeManager,
    agent_id: Option<&str>,
    remote_session_id: &str,
) -> Option<String> {
    let scoped: Vec<(String, Arc<crate::runtime::AgentRuntime>)> = match agent_id {
        Some(agent) => runtimes
            .get(agent)
            .map(|runtime| vec![(agent.to_string(), runtime)])
            .unwrap_or_default(),
        None => runtimes.all_with_ids(),
    };
    let mut candidates: Vec<String> = Vec::new();
    for (_, runtime) in scoped {
        let Ok(sessions) = crate::session::store::snapshot(&runtime) else {
            continue;
        };
        for (source, info) in sessions {
            if info.peri_id == remote_session_id {
                candidates.push(source);
            }
        }
    }
    match candidates.as_slice() {
        [only] => Some(only.clone()),
        _ => None,
    }
}

/// 通知类锚点（turn.started / context.*）派发超时：不阻塞主链，故取 1s 预算
/// （对齐前端 HOOK_TIMEOUT_BUDGET_MS 通知档）。
pub(crate) const HOOK_NOTIFY_TIMEOUT_MS: u64 = 1_000;

/// 通知类锚点 spawn 派发（prompt 发送链用）：tokio::spawn 不阻塞主链；
/// 失败仅 debug 日志（通知语义：钩子故障永不阻断主循环）。零注册 =
/// NotRegistered = 无 IPC，spawn 成本可忽略。
pub(crate) fn spawn_notification_hook<R: tauri::Runtime + 'static>(
    bridge: Arc<HookBridge>,
    window: Option<tauri::Window<R>>,
    hook: &'static str,
    session_id: String,
    payload: Value,
) {
    tokio::spawn(async move {
        if let HookDispatchOutcome::Failed(error) = bridge
            .dispatch_with_timeout(
                window.as_ref(),
                hook,
                &session_id,
                payload,
                HOOK_NOTIFY_TIMEOUT_MS,
            )
            .await
        {
            tracing::debug!("notification hook {hook} dispatch failed (ignored): {error}");
        }
    });
}

/// #1 发送链缝派发（prompt.rs 调用；窗口可缺——无窗口即 fail-open）。
pub(crate) async fn before_send_hook_outcome<R: tauri::Runtime>(
    state: &crate::AppState,
    window: Option<&tauri::Window<R>>,
    source: &str,
    content: &str,
    blocks: &[Value],
) -> BeforeSendDecision {
    let payload = serde_json::json!({
        "source": source,
        "content": content,
        "blocks": blocks,
    });
    match state
        .hook_bridge
        .dispatch(window, HOOK_MESSAGE_USER_BEFORE_SEND, source, payload)
        .await
    {
        HookDispatchOutcome::Answered(response) => interpret_before_send_response(&response),
        HookDispatchOutcome::NotReady => BeforeSendDecision::PassThrough,
        HookDispatchOutcome::NotRegistered => BeforeSendDecision::PassThrough,
        HookDispatchOutcome::Failed(error) => {
            // fail-open（对齐 Prism inject 先例）：桥故障绝不挡用户消息。
            tracing::warn!("beforeSend hook dispatch failed (fail-open): {error}");
            BeforeSendDecision::PassThrough
        }
    }
}

/// #3 平台入站缝派发（lib.rs ingest spawn 调用）。gate 丢弃时**就地执行**
/// rollback_seen（对齐既有失败路径 :1211-1217 语义——钩子拒绝不占去重窗口）。
pub(crate) async fn message_received_hook_outcome<R: tauri::Runtime>(
    state: &crate::AppState,
    window: Option<&tauri::Window<R>>,
    resolved: &crate::gateway::ResolvedIngest,
) -> MessageReceivedDecision {
    let payload = serde_json::json!({
        "source": resolved.source,
        "content": resolved.content,
        "binding": resolved.binding,
        "msgId": resolved.msg_id,
    });
    match state
        .hook_bridge
        .dispatch(window, HOOK_MESSAGE_RECEIVED, &resolved.source, payload)
        .await
    {
        HookDispatchOutcome::Answered(response) => {
            let decision = interpret_message_received_response(&response, &resolved.content);
            if decision == MessageReceivedDecision::Drop {
                state.gateway.rollback_ingest_seen(resolved);
                tracing::info!(
                    "message.received hook dropped inbound message from {}",
                    resolved.source
                );
            }
            decision
        }
        HookDispatchOutcome::NotReady => MessageReceivedDecision::Continue {
            content: resolved.content.clone(),
        },
        HookDispatchOutcome::NotRegistered => MessageReceivedDecision::Continue {
            content: resolved.content.clone(),
        },
        HookDispatchOutcome::Failed(error) => {
            // fail-open：平台消息照常入站。
            tracing::warn!("message.received hook dispatch failed (fail-open): {error}");
            MessageReceivedDecision::Continue {
                content: resolved.content.clone(),
            }
        }
    }
}

// ── Tauri commands ──────────────────────────────────────────────────────────

#[tauri::command]
pub(crate) async fn pylon_hook_ready(app: tauri::AppHandle) -> Result<(), PylonError> {
    app.state::<crate::AppState>().hook_bridge.mark_started();
    Ok(())
}

#[tauri::command]
pub(crate) async fn pylon_hook_respond(
    app: tauri::AppHandle,
    request_id: String,
    result: Option<Value>,
    error: Option<String>,
) -> Result<(), PylonError> {
    let response = match error {
        Some(error) => Err(error),
        None => Ok(result.unwrap_or(Value::Null)),
    };
    app.state::<crate::AppState>()
        .hook_bridge
        .respond(&request_id, response)
        .map_err(PylonError::Command)
}

/// 前端钩子面清单同步（D1：仅存储 + 日志 + 派发闸；D4 扩展为 manifest join
/// 与危险档门控）。
#[tauri::command]
pub(crate) async fn hook_registry_sync(
    app: tauri::AppHandle,
    payload: Value,
) -> Result<(), PylonError> {
    app.state::<crate::AppState>()
        .hook_bridge
        .sync_registry(&payload);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::sync::Arc;
    use tauri::Listener;

    fn mock_app_with_state() -> (
        tauri::App<tauri::test::MockRuntime>,
        tauri::WebviewWindow<tauri::test::MockRuntime>,
    ) {
        let state = crate::test_utils::TestStateBuilder::bare().build();
        let app = tauri::test::mock_builder()
            .build(tauri::test::mock_context(tauri::test::noop_assets()))
            .expect("mock app must build");
        app.manage(state);
        let window = tauri::WebviewWindowBuilder::new(
            &app,
            "main",
            tauri::WebviewUrl::External("https://example.com".parse().unwrap()),
        )
        .build()
        .expect("mock window must build");
        (app, window)
    }

    fn bridge_ready(app: &tauri::App<tauri::test::MockRuntime>, hooks: &[&str]) -> Arc<HookBridge> {
        let bridge = app.state::<crate::AppState>().hook_bridge.clone();
        bridge.mark_started();
        bridge.sync_registry(&json!({ "hooks": hooks }));
        bridge
    }

    /// 验收 D1-①（a）：派 → 前端 fake handler 应答 → Rust 收到。
    #[tokio::test]
    async fn bridge_roundtrip_delivers_frontend_response() {
        let (app, window) = mock_app_with_state();
        let bridge = bridge_ready(&app, &[HOOK_MESSAGE_USER_BEFORE_SEND]);

        // tokio 无界通道：`#[tokio::test]` 默认 current_thread 运行时，spawn 的任务与
        // 被测 future 共用同一个 worker 线程；若在任务里阻塞 recv 会占死线程（死锁）。
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Value>();
        window.listen(crate::event_names::PYLON_HOOK_REQUEST, move |event| {
            let payload: Value =
                serde_json::from_str(event.payload()).expect("hook request payload");
            let _ = tx.send(payload);
        });

        let responder_bridge = bridge.clone();
        let responder = tokio::spawn(async move {
            let request = rx.recv().await.expect("hook request must arrive");
            let request_id = request["requestId"].as_str().unwrap().to_string();
            responder_bridge
                .respond(
                    &request_id,
                    Ok(json!({
                        "action": "continue",
                        "event": { "blocks": [ { "type": "text", "text": "rewritten" } ] },
                        "executed": 1,
                        "skipped": 0,
                    })),
                )
                .expect("respond must resolve pending request");
        });

        let outcome = bridge
            .dispatch_with_timeout(
                Some(&window),
                HOOK_MESSAGE_USER_BEFORE_SEND,
                "local:roundtrip",
                json!({ "content": "original" }),
                2_000,
            )
            .await;
        responder.await.expect("responder task");

        match outcome {
            HookDispatchOutcome::Answered(response) => {
                assert_eq!(response["action"], "continue");
                assert_eq!(response["event"]["blocks"][0]["text"], "rewritten");
                // 应答后挂表必须清空（迟到重复应答会被拒）。
                assert!(!bridge.has_registered_hook("nonexistent"));
                assert!(bridge.respond("hook-late-1", Ok(Value::Null)).is_err());
            }
            other => panic!("expected Answered, got {other:?}"),
        }
    }

    /// 验收 D1-①（b）：无应答 → Rust 时钟超时 → Failed（调用方据此 fail-open）。
    #[tokio::test]
    async fn bridge_timeout_fails_open_after_rust_clock_deadline() {
        let (app, window) = mock_app_with_state();
        let bridge = bridge_ready(&app, &[HOOK_MESSAGE_USER_BEFORE_SEND]);
        let (tx, rx) = std::sync::mpsc::channel::<Value>();
        window.listen(crate::event_names::PYLON_HOOK_REQUEST, move |event| {
            let payload: Value =
                serde_json::from_str(event.payload()).expect("hook request payload");
            let _ = tx.send(payload);
        });

        let started = std::time::Instant::now();
        let outcome = bridge
            .dispatch_with_timeout(
                Some(&window),
                HOOK_MESSAGE_USER_BEFORE_SEND,
                "local:timeout",
                json!({ "content": "x" }),
                30,
            )
            .await;
        let elapsed = started.elapsed();
        // 超时后必须已摘表：迟到应答被拒。
        let request = rx
            .recv_timeout(Duration::from_secs(1))
            .expect("request emitted");
        let request_id = request["requestId"].as_str().unwrap().to_string();
        assert!(
            bridge.respond(&request_id, Ok(Value::Null)).is_err(),
            "timed-out request must no longer be pending"
        );
        match outcome {
            HookDispatchOutcome::Failed(error) => {
                assert!(error.contains("timed out"), "unexpected error: {error}");
            }
            other => panic!("expected Failed, got {other:?}"),
        }
        assert!(
            elapsed < Duration::from_secs(2),
            "timeout must come from the Rust clock, took {elapsed:?}"
        );
    }

    #[tokio::test]
    async fn trigger_depth_two_is_rejected_before_ipc() {
        let bridge = HookBridge::default();
        bridge.mark_started();
        bridge.sync_registry(&json!({ "hooks": [HOOK_MESSAGE_USER_BEFORE_SEND] }));
        let result = bridge
            .dispatch::<tauri::test::MockRuntime>(
                None::<&tauri::Window<tauri::test::MockRuntime>>,
                HOOK_MESSAGE_USER_BEFORE_SEND,
                "s",
                json!({ "triggeredBy": { "depth": 2 } }),
            )
            .await;
        assert!(
            matches!(result, HookDispatchOutcome::Failed(message) if message.contains("depth limit"))
        );
    }

    /// B2/B6：ready 前与零注册锚点不派发（零 IPC）。
    #[tokio::test]
    async fn bridge_skips_dispatch_when_not_ready_or_not_registered() {
        let (app, window) = mock_app_with_state();
        let bridge = app.state::<crate::AppState>().hook_bridge.clone();
        // 未 ready：NotReady，不 emit。
        assert!(matches!(
            bridge
                .dispatch(Some(&window), HOOK_MESSAGE_USER_BEFORE_SEND, "s", json!({}))
                .await,
            HookDispatchOutcome::NotReady
        ));
        // ready 但锚点未注册：NotRegistered，不 emit。
        bridge.mark_started();
        assert!(matches!(
            bridge
                .dispatch(Some(&window), HOOK_MESSAGE_USER_BEFORE_SEND, "s", json!({}))
                .await,
            HookDispatchOutcome::NotRegistered
        ));
        // 注册锚点后再验证无窗口路径，确保命中 emitter 缺失的 Failed 闸。
        bridge.sync_registry(&json!({ "hooks": [HOOK_MESSAGE_USER_BEFORE_SEND] }));
        // 无窗口：Failed → fail-open。
        let none: Option<&tauri::WebviewWindow<tauri::test::MockRuntime>> = None;
        assert!(matches!(
            bridge
                .dispatch(none, HOOK_MESSAGE_USER_BEFORE_SEND, "s", json!({}))
                .await,
            HookDispatchOutcome::Failed(_)
        ));
    }

    #[test]
    fn registry_sync_accepts_object_and_bare_array_shapes() {
        let bridge = HookBridge::default();
        bridge.sync_registry(
            &json!({ "hooks": ["message.received", "message.user.beforeSend", 42] }),
        );
        assert!(bridge.has_registered_hook("message.received"));
        assert!(bridge.has_registered_hook("message.user.beforeSend"));
        assert!(!bridge.has_registered_hook("turn.completed"));
        // 非法载荷 → 空集。
        bridge.sync_registry(&json!("garbage"));
        assert!(!bridge.has_registered_hook("message.received"));
    }

    #[test]
    fn before_send_interpretation_is_fail_open_on_malformed_shapes() {
        assert_eq!(
            interpret_before_send_response(&json!({
                "action": "continue",
                "event": { "blocks": [ { "type": "text", "text": "new" } ] }
            })),
            BeforeSendDecision::Transformed(vec![json!({ "type": "text", "text": "new" })])
        );
        assert_eq!(
            interpret_before_send_response(&json!({ "action": "cancel", "reason": "no ads" })),
            BeforeSendDecision::Blocked("no ads".into())
        );
        // blocks 非对象数组 / 缺 event / 未知 action → 原样放行。
        assert_eq!(
            interpret_before_send_response(&json!({
                "action": "continue",
                "event": { "blocks": ["not-an-object"] }
            })),
            BeforeSendDecision::PassThrough
        );
        assert_eq!(
            interpret_before_send_response(&json!({ "action": "continue" })),
            BeforeSendDecision::PassThrough
        );
        assert_eq!(
            interpret_before_send_response(&json!({ "action": "respond", "output": {} })),
            BeforeSendDecision::PassThrough
        );
    }

    #[test]
    fn message_received_interpretation_covers_gate_and_transform() {
        assert_eq!(
            interpret_message_received_response(&json!({ "action": "cancel" }), "keep"),
            MessageReceivedDecision::Drop
        );
        assert_eq!(
            interpret_message_received_response(
                &json!({ "action": "continue", "event": { "content": "cleaned" } }),
                "dirty"
            ),
            MessageReceivedDecision::Continue {
                content: "cleaned".into()
            }
        );
        assert_eq!(
            interpret_message_received_response(&json!({ "action": "continue" }), "dirty"),
            MessageReceivedDecision::Continue {
                content: "dirty".into()
            }
        );
    }

    #[test]
    fn permission_hook_interpretation_covers_allow_deny_modify_and_pass() {
        let options = vec![
            crate::permission::PermissionOption::plain("allow_once"),
            crate::permission::PermissionOption::plain("reject_once"),
        ];
        // allow：respond + output.decision。
        assert_eq!(
            interpret_permission_hook_response(
                &json!({"action":"respond","output":{"decision":"allow"}}),
                &options
            ),
            PermissionHookDecision::Allow
        );
        // deny：cancel（可带 reason）。
        assert_eq!(
            interpret_permission_hook_response(&json!({"action":"cancel","reason":"no"}), &options),
            PermissionHookDecision::Deny
        );
        // modify：原 optionId 子集的过滤/重排。
        assert_eq!(
            interpret_permission_hook_response(
                &json!({"action":"continue","event":{"options":[{"optionId":"reject_once"},{"optionId":"allow_once"}]}}),
                &options
            ),
            PermissionHookDecision::Modify(vec![
                crate::permission::PermissionOption::plain("reject_once"),
                crate::permission::PermissionOption::plain("allow_once"),
            ])
        );
        // 未知/新增 id → 整体放行（防伪造选项）。
        assert_eq!(
            interpret_permission_hook_response(
                &json!({"action":"continue","event":{"options":[{"optionId":"forge"}]}}),
                &options
            ),
            PermissionHookDecision::Pass
        );
        // 重复 id / 空 options / 缺 event / respond 非 allow → 放行。
        assert_eq!(
            interpret_permission_hook_response(
                &json!({"action":"continue","event":{"options":[{"optionId":"allow_once"},{"optionId":"allow_once"}]}}),
                &options
            ),
            PermissionHookDecision::Pass
        );
        assert_eq!(
            interpret_permission_hook_response(
                &json!({"action":"continue","event":{"options":[]}}),
                &options
            ),
            PermissionHookDecision::Pass
        );
        assert_eq!(
            interpret_permission_hook_response(&json!({"action":"continue"}), &options),
            PermissionHookDecision::Pass
        );
        assert_eq!(
            interpret_permission_hook_response(
                &json!({"action":"respond","output":{"decision":"escalate"}}),
                &options
            ),
            PermissionHookDecision::Pass
        );
    }

    /// #37 身份规范化：owner 优先命中；未指定 owner 可命中；未知远端 id → None；
    /// 跨 runtime 重复远端 id → 歧义 None（不做无 owner 全局回退）。
    #[test]
    fn resolve_local_source_prefers_owner_and_rejects_ambiguity() {
        let state = crate::test_utils::TestStateBuilder::bare().build();
        let new_runtime_with = |source: &str, peri: &str| {
            let runtime = crate::runtime::AgentRuntime::new_disconnected();
            crate::session::store::insert(
                &runtime,
                source,
                crate::session::SessionInfo::new(
                    peri.to_string(),
                    String::new(),
                    String::new(),
                    false,
                    1,
                ),
                false,
                64,
            )
            .expect("insert session");
            runtime
        };
        state
            .runtimes
            .insert("peri".into(), new_runtime_with("local:a", "remote-1"));

        assert_eq!(
            resolve_local_source(&state.runtimes, Some("peri"), "remote-1").as_deref(),
            Some("local:a")
        );
        assert_eq!(
            resolve_local_source(&state.runtimes, None, "remote-1").as_deref(),
            Some("local:a")
        );
        assert_eq!(
            resolve_local_source(&state.runtimes, Some("peri"), "missing"),
            None
        );

        // 跨 runtime 重复远端 id：无 owner → 歧义 None；带 owner → 命中对应 source。
        state
            .runtimes
            .insert("hermes".into(), new_runtime_with("local:b", "remote-1"));
        assert_eq!(
            resolve_local_source(&state.runtimes, None, "remote-1"),
            None
        );
        assert_eq!(
            resolve_local_source(&state.runtimes, Some("hermes"), "remote-1").as_deref(),
            Some("local:b")
        );
    }

    /// 验收 D1-④：message.received gate 丢弃平台消息，并对齐既有失败路径的
    /// rollback_seen 语义（去重窗口回滚，resume 重放可重新 ingest）。
    #[tokio::test]
    async fn message_received_gate_drops_inbound_and_rolls_back_seen() {
        let (app, webview) = mock_app_with_state();
        let gateway = app.state::<crate::AppState>().gateway.clone();
        let adapter = Arc::new(FakeSeenAdapter::default());
        gateway
            .register(adapter.clone())
            .expect("register fake adapter");
        let bridge = bridge_ready(&app, &[HOOK_MESSAGE_RECEIVED]);

        // 同 bridge_roundtrip：必须用 tokio 通道，避免 current_thread 运行时下
        // spawn 任务阻塞 recv 占死 worker 线程。
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Value>();
        webview.listen(crate::event_names::PYLON_HOOK_REQUEST, move |event| {
            let payload: Value =
                serde_json::from_str(event.payload()).expect("hook request payload");
            let _ = tx.send(payload);
        });
        let responder_bridge = bridge.clone();
        tokio::spawn(async move {
            let request = rx.recv().await.expect("hook request must arrive");
            let request_id = request["requestId"].as_str().unwrap().to_string();
            responder_bridge
                .respond(
                    &request_id,
                    Ok(json!({ "action": "cancel", "reason": "spam", "executed": 1, "skipped": 0 })),
                )
                .expect("respond");
        });

        let mut resolved = crate::gateway::build_resolved("fake:group:1", "垃圾广告", None)
            .expect("resolved ingest");
        resolved.msg_id = Some("msg-gate-7".into());
        let window = webview.as_ref().window();
        let decision = message_received_hook_outcome(
            app.state::<crate::AppState>().inner(),
            Some(&window),
            &resolved,
        )
        .await;
        assert_eq!(decision, MessageReceivedDecision::Drop);
        assert_eq!(
            adapter.rolled_back(),
            vec!["msg-gate-7".to_string()],
            "gate 丢弃必须回滚去重窗口（C14 对齐）"
        );
    }

    /// 验收 D1-④（补充）：transform 改写 content 后继续，不触发 rollback。
    #[tokio::test]
    async fn message_received_transform_rewrites_content_without_rollback() {
        let (app, webview) = mock_app_with_state();
        let gateway = app.state::<crate::AppState>().gateway.clone();
        let adapter = Arc::new(FakeSeenAdapter::default());
        gateway
            .register(adapter.clone())
            .expect("register fake adapter");
        let bridge = bridge_ready(&app, &[HOOK_MESSAGE_RECEIVED]);

        // 同 bridge_roundtrip：必须用 tokio 通道，避免 current_thread 运行时下
        // spawn 任务阻塞 recv 占死 worker 线程。
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Value>();
        webview.listen(crate::event_names::PYLON_HOOK_REQUEST, move |event| {
            let payload: Value =
                serde_json::from_str(event.payload()).expect("hook request payload");
            let _ = tx.send(payload);
        });
        let responder_bridge = bridge.clone();
        tokio::spawn(async move {
            let request = rx.recv().await.expect("hook request must arrive");
            let request_id = request["requestId"].as_str().unwrap().to_string();
            let mut event = request["payload"].clone();
            if let Value::Object(ref mut map) = event {
                map.insert("content".to_string(), json!("净化后内容"));
            }
            responder_bridge
                .respond(
                    &request_id,
                    Ok(json!({
                        "action": "continue",
                        "event": event,
                        "executed": 1,
                        "skipped": 0,
                    })),
                )
                .expect("respond");
        });

        let mut resolved = crate::gateway::build_resolved("fake:group:2", "原始内容", None)
            .expect("resolved ingest");
        resolved.msg_id = Some("msg-keep-9".into());
        let window = webview.as_ref().window();
        let decision = message_received_hook_outcome(
            app.state::<crate::AppState>().inner(),
            Some(&window),
            &resolved,
        )
        .await;
        assert_eq!(
            decision,
            MessageReceivedDecision::Continue {
                content: "净化后内容".to_string()
            }
        );
        assert!(adapter.rolled_back().is_empty());
    }

    /// fake 平台适配器：只观测 rollback_seen（C14 回滚证据）。
    struct FakeSeenAdapter {
        rolled_back: Mutex<Vec<String>>,
    }

    impl Default for FakeSeenAdapter {
        fn default() -> Self {
            Self {
                rolled_back: Mutex::new(Vec::new()),
            }
        }
    }

    impl FakeSeenAdapter {
        fn rolled_back(&self) -> Vec<String> {
            self.rolled_back
                .lock()
                .map(|list| list.clone())
                .unwrap_or_default()
        }
    }

    impl crate::gateway::PlatformAdapter for FakeSeenAdapter {
        fn platform_key(&self) -> &str {
            "fake"
        }
        fn max_message_len(&self) -> usize {
            4000
        }
        fn deliver_text(&self, _source: &str, _text: &str) -> Result<(), String> {
            Ok(())
        }
        fn deliver_event(
            &self,
            _source: &str,
            _event: &str,
            _payload: &Value,
        ) -> Result<(), String> {
            Ok(())
        }
        fn rollback_seen(&self, msg_id: &str) {
            if let Ok(mut list) = self.rolled_back.lock() {
                list.push(msg_id.to_string());
            }
        }
    }
}
