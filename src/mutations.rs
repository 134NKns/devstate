//! Task state transitions. Every write validates binding inside an immediate
//! transaction; stale revisions fail without partial task/focus changes.

use std::path::{Component, Path};
use std::time::{SystemTime, UNIX_EPOCH};

use rusqlite::{OptionalExtension, Transaction, params};
use uuid::Uuid;

use crate::fingerprint::SCOPE;
use crate::store::{Result, Store};

#[derive(Debug, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NewTask {
    pub title: String,
    #[serde(default = "task_kind")]
    pub kind: String,
    pub spec_path: Option<String>,
}
fn task_kind() -> String { "task".into() }

#[derive(Debug, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Verification {
    pub status: String,
    /// Actual command/result or the explicit rationale for not_required.
    pub notes: String,
    /// Source fingerprint captured BEFORE an externally authorized check.
    pub before: Option<String>,
}

#[derive(Debug, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Checkpoint {
    pub id: String,
    pub expected_revision: i64,
    pub summary: String,
    pub next_action: String,
    /// Omitted keeps the current value; a todo task becomes active.
    pub status: Option<String>,
    /// Omitted keeps the current phase.
    pub phase: Option<String>,
    /// Omitted keeps current blockers, unless status is set to something other than blocked.
    pub blockers: Option<String>,
    pub notes: Option<String>,
    pub verification: Option<Verification>,
    /// Who is working on it. Once set, other writers are rejected until handoff or close.
    pub owner: Option<String>,
    /// Override another owner; only on the user's say-so.
    #[serde(default)]
    pub takeover: bool,
}

#[derive(Debug, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CloseTask {
    pub id: String,
    pub expected_revision: i64,
    pub expected_project_revision: i64,
    pub summary: String,
    pub status: String,
    /// Reaffirmed for this completion; never silently reuse an old exemption.
    pub not_required_reason: Option<String>,
    pub owner: Option<String>,
    #[serde(default)]
    pub takeover: bool,
}

/// Outcome of one task, recorded by the agent. May be recorded after close.
#[derive(Debug, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RecordMetrics {
    pub id: String,
    pub size: String,
    /// Corrections requested after the work was reported finished.
    pub rework: u32,
    pub cause: String,
    pub input_tokens: Option<i64>,
    pub output_tokens: Option<i64>,
    /// Empty keeps the models already stored.
    #[serde(default)]
    pub models: Vec<String>,
}

#[derive(Debug, serde::Serialize)]
pub struct Metrics {
    pub id: String,
    pub size: String,
    pub rework: u32,
    pub cause: String,
    pub input_tokens: Option<i64>,
    pub output_tokens: Option<i64>,
    pub usage_status: String,
    pub models_used: Vec<String>,
}

// Kept out of schema.sql and created on first write, so user_version stays 1
// and older binaries can still open the database.
const METRICS_TABLE: &str = "CREATE TABLE IF NOT EXISTS task_metrics (
    task_id     TEXT PRIMARY KEY REFERENCES tasks(id) ON DELETE CASCADE,
    size        TEXT NOT NULL CHECK (size IN ('S', 'M', 'L')),
    rework      INTEGER NOT NULL CHECK (rework >= 0),
    cause       TEXT NOT NULL CHECK (cause IN ('none', 'misread', 'regression', 'overbuild', 'other')),
    recorded_at INTEGER NOT NULL,
    CHECK ((rework = 0) = (cause = 'none'))
) STRICT";

// Created on first write like task_metrics, so user_version stays 1.
// ponytail: owner is self-declared and older binaries ignore it; not authentication.
const OWNER_TABLE: &str = "CREATE TABLE IF NOT EXISTS task_owner (
    task_id TEXT PRIMARY KEY REFERENCES tasks(id) ON DELETE CASCADE,
    owner   TEXT NOT NULL CHECK (length(trim(owner)) BETWEEN 1 AND 80)
) STRICT";

fn check_owner(tx: &Transaction<'_>, id: &str, owner: Option<&str>, takeover: bool) -> Result<()> {
    let owner = owner.map(str::trim);
    if owner == Some("") { return Err("owner cannot be blank".into()); }
    tx.execute_batch(OWNER_TABLE)?;
    let current: Option<String> = tx.query_row("SELECT owner FROM task_owner WHERE task_id = ?1",
        params![id], |row| row.get(0)).optional()?;
    match current {
        Some(current) if !takeover && owner != Some(current.as_str()) => Err(format!(
            "task is owned by '{current}'; only that owner may write it (takeover needs the user's approval)").into()),
        _ => Ok(()),
    }
}

#[derive(Debug, serde::Serialize)]
pub struct WriteResult {
    pub id: String,
    pub revision: i64,
    pub project_revision: i64,
}

impl Store {
    pub fn create_task(&mut self, task: NewTask) -> Result<WriteResult> {
        if let Some(path) = &task.spec_path {
            let root = self.project()?.root_path;
            let relative = Path::new(path);
            if path.trim().is_empty() || !relative.components().all(|part| matches!(part, Component::Normal(_))) {
                return Err("spec_path must be a nonempty repository-relative path without ..".into());
            }
            let mut full = std::path::PathBuf::from(root);
            for part in relative.components() {
                full.push(part);
                match std::fs::symlink_metadata(&full) {
                    Ok(meta) if meta.file_type().is_symlink() => return Err("spec_path cannot traverse symlinks".into()),
                    Ok(_) => {},
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => break,
                    Err(error) => return Err(error.into()),
                }
            }
        }
        self.write_project(|tx, project| {
            let id = Uuid::new_v4().to_string();
            tx.execute("INSERT INTO tasks (id, title, kind, spec_path) VALUES (?1, ?2, ?3, ?4)",
                params![id, task.title, task.kind, task.spec_path])?;
            Ok(WriteResult { id, revision: 1, project_revision: project.revision })
        })
    }

    /// Change selection only. Never reset another task or silently activate it.
    pub fn set_focus(&mut self, id: Option<&str>, expected_project_revision: i64) -> Result<crate::store::Project> {
        let now = now_ms()?;
        self.write_project(|tx, mut project| {
            if project.revision != expected_project_revision { return Err("project revision conflict; resume again".into()); }
            if let Some(id) = id {
                let status: String = tx.query_row("SELECT status FROM tasks WHERE id = ?1", params![id], |row| row.get(0))?;
                if matches!(status.as_str(), "done" | "cancelled") { return Err("cannot focus a closed task".into()); }
            }
            if tx.execute("UPDATE project SET focused_task_id = ?1, revision = revision + 1,
                updated_at = max(?2, updated_at) WHERE singleton = 1 AND revision = ?3",
                params![id, now, expected_project_revision])? != 1 {
                return Err("project revision conflict".into());
            }
            project.focused_task_id = id.map(str::to_owned);
            project.revision += 1;
            Ok(project)
        })
    }

    pub fn checkpoint(&mut self, checkpoint: Checkpoint) -> Result<WriteResult> {
        if !matches!(checkpoint.status.as_deref(), None | Some("todo" | "active" | "blocked")) {
            return Err("checkpoint status must be todo, active or blocked".into());
        }
        // Capture only when recording actual verification, outside the DB lock.
        let mut snapshot = None;
        if let Some(verification) = &checkpoint.verification {
            if verification.notes.trim().is_empty() { return Err("verification notes are required".into()); }
            match verification.status.as_str() {
                "passed" | "failed" => {
                    let current = self.capture_source()?;
                    if verification.before.as_deref() != Some(&current.fingerprint) {
                        return Err("source differs from before-check fingerprint; do not attach this result".into());
                    }
                    snapshot = Some(current);
                }
                "not_required" if verification.before.is_none() => {},
                _ => return Err("verification must be passed/failed with before, or not_required with rationale".into()),
            }
        }
        let now = now_ms()?;
        let (branch, head) = self.git_position();
        self.write_project(|tx, project| {
            check_owner(tx, &checkpoint.id, checkpoint.owner.as_deref(), checkpoint.takeover)?;
            let affected = tx.execute(
                "UPDATE tasks SET status = coalesce(?1, CASE status WHEN 'todo' THEN 'active' ELSE status END),
                 phase = coalesce(?2, phase), summary = ?3, next_action = ?4,
                 blockers = coalesce(?5, CASE WHEN coalesce(?1, 'blocked') = 'blocked' THEN blockers ELSE '' END),
                 notes = coalesce(?6, notes),
                 started_at = CASE WHEN coalesce(?1, 'active') IN ('active','blocked') THEN coalesce(started_at, max(?7, updated_at)) ELSE started_at END,
                 updated_at = max(?7, updated_at), revision = revision + 1
                 WHERE id = ?8 AND revision = ?9 AND status NOT IN ('done','cancelled')",
                params![checkpoint.status, checkpoint.phase, checkpoint.summary, checkpoint.next_action,
                    checkpoint.blockers, checkpoint.notes, now, checkpoint.id, checkpoint.expected_revision],
            )?;
            if affected != 1 { return Err("task revision conflict, missing or closed task; read task again".into()); }
            tx.execute("UPDATE tasks SET git_branch = ?1, git_head = ?2 WHERE id = ?3",
                params![branch, head, checkpoint.id])?;
            // Handing work off releases it for the receiver to claim.
            // Case-insensitive like the LIKE query that lists handoffs.
            let handoff = checkpoint.next_action.get(..11).is_some_and(|start| start.eq_ignore_ascii_case("HANDOFF to "));
            if handoff || (checkpoint.takeover && checkpoint.owner.is_none()) {
                tx.execute("DELETE FROM task_owner WHERE task_id = ?1", params![checkpoint.id])?;
            } else if let Some(owner) = &checkpoint.owner {
                tx.execute("INSERT INTO task_owner (task_id, owner) VALUES (?1, ?2)
                    ON CONFLICT (task_id) DO UPDATE SET owner = excluded.owner", params![checkpoint.id, owner.trim()])?;
            }
            if let Some(verification) = &checkpoint.verification {
                let scope = snapshot.as_ref().map(|snapshot| snapshot.scope);
                let fingerprint = snapshot.as_ref().map(|snapshot| snapshot.fingerprint.as_str());
                tx.execute("UPDATE tasks SET verification_status = ?1, verification_notes = ?2,
                    source_scope = ?3, source_fingerprint = ?4, verified_fingerprint = ?4,
                    verified_at = CASE WHEN ?1 = 'not_required' THEN NULL ELSE updated_at END WHERE id = ?5",
                    params![verification.status, verification.notes, scope, fingerprint, checkpoint.id])?;
            }
            Ok(WriteResult { id: checkpoint.id, revision: checkpoint.expected_revision + 1, project_revision: project.revision })
        })
    }

    pub fn close_task(&mut self, close: CloseTask) -> Result<WriteResult> {
        if !matches!(close.status.as_str(), "done" | "cancelled") {
            return Err("close status must be done or cancelled".into());
        }
        let reason = close.not_required_reason.as_deref();
        if reason.is_some_and(|reason| reason.trim().is_empty()) { return Err("not_required reason cannot be empty".into()); }
        let snapshot = if close.status == "done" && reason.is_none() {
            let task = self.get_task(&close.id)?.ok_or("task not found")?;
            if task.checkpoint.revision != close.expected_revision { return Err("task revision conflict".into()); }
            let current = self.capture_source()?;
            if task.checkpoint.verification_status != "passed" || task.source_scope.as_deref() != Some(SCOPE)
                || task.verified_fingerprint.as_deref() != Some(current.fingerprint.as_str()) {
                return Err("completion needs a current passed result or an explicit not_required reason".into());
            }
            Some(current)
        } else { None };
        let now = now_ms()?;
        self.write_project(|tx, project| {
            if project.revision != close.expected_project_revision { return Err("project revision conflict; resume again".into()); }
            check_owner(tx, &close.id, close.owner.as_deref(), close.takeover)?;
            let changed = tx.execute(
                "UPDATE tasks SET status = ?1, summary = ?2, next_action = '', blockers = '',
                 phase = CASE WHEN ?1 = 'done' THEN 'deliver' ELSE phase END,
                 started_at = CASE WHEN ?1 = 'done' THEN coalesce(started_at, max(?3, updated_at)) ELSE started_at END,
                 closed_at = max(?3, updated_at), updated_at = max(?3, updated_at), revision = revision + 1,
                 verification_status = CASE WHEN ?4 IS NOT NULL THEN 'not_required' ELSE verification_status END,
                 verification_notes = coalesce(?4, verification_notes),
                 verified_at = CASE WHEN ?4 IS NOT NULL THEN NULL ELSE verified_at END,
                 verified_fingerprint = CASE WHEN ?4 IS NOT NULL THEN NULL ELSE verified_fingerprint END,
                 source_scope = CASE WHEN ?5 IS NOT NULL THEN ?6 ELSE source_scope END,
                 source_fingerprint = coalesce(?5, source_fingerprint)
                 WHERE id = ?7 AND revision = ?8 AND status NOT IN ('done','cancelled')",
                params![close.status, close.summary, now, reason,
                    snapshot.as_ref().map(|snapshot| snapshot.fingerprint.as_str()),
                    snapshot.as_ref().map(|snapshot| snapshot.scope), close.id, close.expected_revision],
            )?;
            if changed != 1 { return Err("task revision conflict, missing or closed task".into()); }
            tx.execute("DELETE FROM task_owner WHERE task_id = ?1", params![close.id])?;
            let focused = project.focused_task_id.as_deref() == Some(&close.id);
            if focused {
                if tx.execute("UPDATE project SET focused_task_id = NULL, revision = revision + 1,
                    updated_at = max(?1, updated_at) WHERE singleton = 1 AND revision = ?2",
                    params![now, close.expected_project_revision])? != 1 { return Err("project revision conflict".into()); }
            }
            Ok(WriteResult { id: close.id, revision: close.expected_revision + 1,
                project_revision: project.revision + i64::from(focused) })
        })
    }

    /// Replace one task's metrics with absolute values, so a retry cannot count
    /// twice. Leaves the task's revision and timestamps alone.
    // ponytail: no revision check, last write wins; add one if writers ever race.
    pub fn record_metrics(&mut self, record: RecordMetrics) -> Result<Metrics> {
        if (record.rework == 0) != (record.cause == "none") {
            return Err("cause must be none exactly when rework is 0".into());
        }
        let mut models: Vec<&str> = record.models.iter().map(|model| model.trim()).collect();
        if models.iter().any(|model| model.is_empty()) { return Err("model name cannot be empty".into()); }
        models.sort_unstable();
        models.dedup();
        let models = if models.is_empty() { None } else { Some(serde_json::to_string(&models)?) };
        let now = now_ms()?;
        self.write_project(|tx, _project| {
            tx.execute_batch(METRICS_TABLE)?;
            let changed = tx.execute(
                "UPDATE tasks SET input_tokens = coalesce(?1, input_tokens),
                 output_tokens = coalesce(?2, output_tokens), models_used = coalesce(?3, models_used),
                 usage_status = CASE
                     WHEN coalesce(?1, input_tokens) IS NOT NULL AND coalesce(?2, output_tokens) IS NOT NULL THEN 'complete'
                     WHEN coalesce(?1, input_tokens) IS NOT NULL OR coalesce(?2, output_tokens) IS NOT NULL THEN 'partial'
                     ELSE 'unknown' END
                 WHERE id = ?4",
                params![record.input_tokens, record.output_tokens, models, record.id],
            )?;
            if changed != 1 { return Err("task not found in this project".into()); }
            tx.execute(
                "INSERT INTO task_metrics (task_id, size, rework, cause, recorded_at)
                 VALUES (?1, ?2, ?3, ?4, ?5)
                 ON CONFLICT (task_id) DO UPDATE SET size = excluded.size, rework = excluded.rework,
                 cause = excluded.cause, recorded_at = excluded.recorded_at",
                params![record.id, record.size, record.rework, record.cause, now],
            )?;
            let (input_tokens, output_tokens, usage_status, models_used): (Option<i64>, Option<i64>, String, String) =
                tx.query_row("SELECT input_tokens, output_tokens, usage_status, models_used FROM tasks WHERE id = ?1",
                    params![record.id], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)))?;
            Ok(Metrics {
                id: record.id, size: record.size, rework: record.rework, cause: record.cause,
                input_tokens, output_tokens, usage_status, models_used: serde_json::from_str(&models_used)?,
            })
        })
    }
}

fn now_ms() -> Result<i64> {
    Ok(i64::try_from(SystemTime::now().duration_since(UNIX_EPOCH)?.as_millis())?)
}
