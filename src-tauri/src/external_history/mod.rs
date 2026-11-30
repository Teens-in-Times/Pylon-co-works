//! #364：外部 CLI 历史导入的宿主接线——`pylon-agent-history` 解析 IR，
//! 经 `EventService::ingest_external_history` 落 canonical journal。
//!
//! 零 runtime 路由（同 evt_* 家族：本地 SQLite 直查，无 ACP wire）；owner 是
//! 保留字三元组（`profile_id="external-import"`），幂等键 = (agent_id, 原生
//! external_id)，force 分叉按 `#N` 后缀找空 journal。首版 tracer 只挂
//! Claude Code 一家；第二家（Codex）接入时在本模块注册解析器即可（trait 同构）。

use std::path::PathBuf;

use pylon_agent_history::{ClaudeCodeParser, ExternalHistoryParser, ExternalSessionSummary};
use pylon_session::event_repo::EventService;
use pylon_session::owner::DurableSessionOwner;
use serde::Serialize;

use crate::error::PylonError;
use crate::AppState;

// #685：home 解析收敛到 `pylon-foundations::home` 单一实现（`USERPROFILE`
// 优先、`HOME` 兜底；与 pylon-core 检测证据共用，杜绝两份副本漂移）。
use pylon_foundations::home::home_dir;

/// 首版 tracer：Claude Code（第二家接入时换成 Vec<dyn ExternalHistoryParser>）。
fn parser() -> ClaudeCodeParser {
    ClaudeCodeParser
}

fn projects_root() -> Result<PathBuf, PylonError> {
    let home =
        home_dir().ok_or_else(|| PylonError::Protocol("home directory unavailable".into()))?;
    Ok(home.join(pylon_agent_history::CLAUDE_CODE_PROJECTS_DIR))
}

/// 单会话导入结果（前端按 status 分支：`imported` / `already-imported` /
/// `not-found` / 失败经 PylonError code）。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SessionImportOutcome {
    pub external_id: String,
    pub title: Option<String>,
    pub status: &'static str,
    pub imported_event_count: usize,
}

/// 扫描本机 Claude Code 历史，返回会话摘要（不写库）。
#[tauri::command]
pub(crate) async fn external_history_scan() -> Result<Vec<ExternalSessionSummary>, PylonError> {
    let root = projects_root()?;
    let summaries = tokio::task::spawn_blocking(move || parser().discover(&root))
        .await
        .map_err(|error| PylonError::Protocol(format!("scan task failed: {error}")))?;
    Ok(summaries)
}

/// 导入会话：`external_ids = None` 表示全部扫描结果。`force = true` 时对已导入
/// 会话生成分叉副本（`#N` 后缀找空 journal，原快照封存不动）。
#[tauri::command]
pub(crate) async fn external_history_import(
    state: tauri::State<'_, AppState>,
    external_ids: Option<Vec<String>>,
    force: bool,
) -> Result<Vec<SessionImportOutcome>, PylonError> {
    let service = crate::session::event_service_of(state.inner()).map_err(PylonError::from)?;
    let root = projects_root()?;
    let summaries = tokio::task::spawn_blocking(move || parser().discover_with_paths(&root))
        .await
        .map_err(|error| PylonError::Protocol(format!("scan task failed: {error}")))?;
    let wanted = external_ids.map(|ids| ids.into_iter().collect::<std::collections::HashSet<_>>());
    let mut outcomes = Vec::new();
    for (path, summary) in summaries {
        if wanted
            .as_ref()
            .is_some_and(|ids| !ids.contains(&summary.external_id))
        {
            continue;
        }
        outcomes.push(import_one(&service, &path, &summary, force).await?);
    }
    Ok(outcomes)
}

async fn import_one(
    service: &EventService,
    path: &std::path::Path,
    summary: &ExternalSessionSummary,
    force: bool,
) -> Result<SessionImportOutcome, PylonError> {
    let outcome = |status, imported_event_count| SessionImportOutcome {
        external_id: summary.external_id.clone(),
        title: summary.title.clone(),
        status,
        imported_event_count,
    };
    let mut entries = None;
    let base = format!("{}:{}", summary.agent_id, summary.external_id);
    for index in 1..=if force { 99 } else { 1 } {
        let local_id = if index == 1 {
            base.clone()
        } else {
            format!("{base}#{index}")
        };
        let owner = DurableSessionOwner::new(
            pylon_canonical_types::EXTERNAL_IMPORT_PROFILE_ID,
            &summary.agent_id,
            &local_id,
        );
        let key = owner
            .key()
            .map_err(|error| PylonError::Protocol(format!("owner key: {error}")))?;
        if service.revision(key).await? > 0 {
            if force {
                continue;
            }
            return Ok(outcome("already-imported", 0));
        }
        if entries.is_none() {
            let path = path.to_owned();
            let id = summary.external_id.clone();
            let events = tokio::task::spawn_blocking(move || parser().read_file(&path, &id))
                .await
                .map_err(|error| PylonError::Protocol(format!("read task failed: {error}")))?
                .map_err(|error| PylonError::Protocol(format!("external history read: {error}")))?;
            entries = Some(
                events
                    .events
                    .into_iter()
                    .map(|e| (e.occurred_at, std::sync::Arc::new(e.payload)))
                    .collect::<Vec<_>>(),
            );
        }
        let events = if force {
            entries.as_ref().unwrap().clone()
        } else {
            entries.take().unwrap()
        };
        let result = service
            .ingest_external_history(owner, summary.external_id.clone(), index > 1, events)
            .await?;
        // A concurrent import can claim an empty journal between revision and append.
        if force && result.status == "already-imported" {
            continue;
        }
        return Ok(outcome(result.status, result.events.len()));
    }
    Err(PylonError::Protocol(
        "no free journal slot for external import".into(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn repeated_import_skips_unreadable_source_and_concurrent_forks_keep_both_journals() {
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("pylon-agent-history/tests/fixtures/basic-conversation");
        let (path, summary) = parser().discover_with_paths(&root).pop().unwrap();
        let service = EventService::in_memory().unwrap();
        let initial = import_one(&service, &path, &summary, false).await.unwrap();
        assert_eq!(initial.status, "imported");
        assert!(initial.imported_event_count > 0);

        let repeat = import_one(&service, &root.join("missing.jsonl"), &summary, false)
            .await
            .unwrap();
        assert_eq!(
            (repeat.status, repeat.imported_event_count),
            ("already-imported", 0)
        );

        let (second, third) = tokio::join!(
            import_one(&service, &path, &summary, true),
            import_one(&service, &path, &summary, true)
        );
        for result in [second, third] {
            let result = result.unwrap();
            assert_eq!(
                (result.status, result.imported_event_count),
                ("imported", initial.imported_event_count)
            );
        }
        for suffix in ["", "#2", "#3"] {
            let key = DurableSessionOwner::new(
                pylon_canonical_types::EXTERNAL_IMPORT_PROFILE_ID,
                &summary.agent_id,
                format!("{}:{}{suffix}", summary.agent_id, summary.external_id),
            )
            .key()
            .unwrap();
            assert_eq!(
                service.revision(key).await.unwrap(),
                initial.imported_event_count as i64
            );
        }
    }
}
