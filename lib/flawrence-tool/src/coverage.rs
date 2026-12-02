//! Attack-surface coverage ledger.
//!
//! The `attack_surface` artifact is a Markdown table written by a model, so nothing in it
//! guarantees that every row is ever examined. This module freezes the table into a ledger the
//! harness owns, tracks one state per row, and gives the root agent's exit guard something
//! deterministic to check.
//!
//! A row is `Pending`, `InProgress`, `Done` or `Failed`. `Done` and `Failed` are final. A review
//! that errors costs one attempt and returns the row to `Pending`; after
//! `FLAWRENCE_MAX_ROW_ATTEMPTS` attempts the row becomes `Failed`. The row set is finite and every row reaches a final state after a bounded
//! number of attempts, so waiting for full coverage always terminates.
//!
//! - [`Coverage`]: the shared ledger held by the runtime.
//! - [`CoverageGuard`]: the pure block/drain/release decision for the root exit guard.
//! - [`review_row`] and [`drain`]: run research agents against rows.

use std::sync::{Mutex, MutexGuard};

use anyhow::{Context, Result, bail};
use flawrence_chat::UsageByModel;

use crate::ToolContext;

/// The agent that reviews one attack-surface row.
pub const ROW_AGENT: &str = "vulnerability-research";

/// The agent whose completion freezes the ledger.
pub const ATTACK_SURFACE_AGENT: &str = "attack-surface";

/// Artifact key holding the human-readable ledger.
pub const LEDGER_ARTIFACT: &str = "coverage_ledger";

const ID_HEX_LEN: usize = 10;
const NOTE_MAX_CHARS: usize = 400;
const LISTED_ROWS_MAX: usize = 20;

/// One row of the attack surface table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Row {
    /// Hash of the whitespace-normalized row content.
    pub id: String,
    /// Symbol name.
    pub name: String,
    /// Repo-relative `path:line`.
    pub location: String,
    /// What the code path does.
    pub description: String,
    /// Who can reach it.
    pub access: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum RowState {
    Pending,
    InProgress,
    Done { note: String },
    Failed { reason: String },
}

impl RowState {
    fn label(&self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::InProgress => "in_progress",
            Self::Done { .. } => "done",
            Self::Failed { .. } => "failed",
        }
    }

    fn is_final(&self) -> bool {
        matches!(self, Self::Done { .. } | Self::Failed { .. })
    }
}

#[derive(Debug, Clone)]
struct Entry {
    row: Row,
    state: RowState,
    attempts: u32,
}

/// What [`Coverage::freeze`] found in the table.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FreezeReport {
    /// Rows added to the ledger by this call.
    pub added: usize,
    /// Rows in the ledger afterwards.
    pub total: usize,
    /// Table lines that could not be read as a row.
    pub malformed: usize,
}

/// The shared coverage ledger. Empty until the attack surface is frozen.
#[derive(Debug)]
pub struct Coverage {
    entries: Mutex<Vec<Entry>>,
    max_attempts: u32,
}

impl Coverage {
    /// An empty ledger where a row fails after `max_attempts` failed reviews.
    #[must_use]
    pub fn new(max_attempts: u32) -> Self {
        Self {
            entries: Mutex::new(Vec::new()),
            max_attempts,
        }
    }

    fn lock(&self) -> MutexGuard<'_, Vec<Entry>> {
        self.entries
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Add the rows of an attack surface table. Rows already in the ledger keep their state.
    pub fn freeze(&self, markdown: &str) -> FreezeReport {
        let (rows, malformed) = parse_attack_surface(markdown);
        let mut entries = self.lock();
        let before = entries.len();
        for row in rows {
            if entries.iter().all(|entry| entry.row.id != row.id) {
                entries.push(Entry {
                    row,
                    state: RowState::Pending,
                    attempts: 0,
                });
            }
        }
        FreezeReport {
            added: entries.len() - before,
            total: entries.len(),
            malformed,
        }
    }

    /// Rebuild the ledger of an interrupted run from the artifacts it saved.
    ///
    /// Rows come from `attack_surface`, so their ids match the earlier run. Rows the saved
    /// ledger lists as `done` stay done. Everything else, including rows that had failed, starts
    /// over as `Pending` with fresh attempts: a process that died or a provider outage is the
    /// usual reason a row failed, so resuming should try it again.
    pub fn restore(&self, attack_surface: &str, saved_ledger: &str) -> FreezeReport {
        let report = self.freeze(attack_surface);
        let done: Vec<&str> = saved_ledger
            .lines()
            .filter_map(|line| {
                let (id, rest) = line.strip_prefix("| `")?.split_once('`')?;
                let (_, state) = rest.trim_end().trim_end_matches('|').rsplit_once(" | ")?;
                (state.trim() == "done").then_some(id)
            })
            .collect();
        for entry in self.lock().iter_mut() {
            if done.contains(&entry.row.id.as_str()) {
                entry.state = RowState::Done {
                    note: "reviewed before the run was resumed".to_string(),
                };
            }
        }
        report
    }

    /// Whether any row ended `Failed`.
    #[must_use]
    pub fn has_failed(&self) -> bool {
        self.lock()
            .iter()
            .any(|entry| matches!(entry.state, RowState::Failed { .. }))
    }

    /// Whether any row is in the ledger.
    #[must_use]
    pub fn is_active(&self) -> bool {
        !self.lock().is_empty()
    }

    /// Rows that are not yet `Done` or `Failed`.
    #[must_use]
    pub fn unfinished(&self) -> usize {
        self.lock()
            .iter()
            .filter(|entry| !entry.state.is_final())
            .count()
    }

    /// Ids of rows waiting for a review, in table order.
    #[must_use]
    pub fn pending_ids(&self) -> Vec<String> {
        self.lock()
            .iter()
            .filter(|entry| entry.state == RowState::Pending)
            .map(|entry| entry.row.id.clone())
            .collect()
    }

    /// `id (name)` for the first rows still waiting, for messages to the model.
    #[must_use]
    pub fn describe_pending(&self, limit: usize) -> String {
        self.lock()
            .iter()
            .filter(|entry| !entry.state.is_final())
            .take(limit)
            .map(|entry| format!("{} ({})", entry.row.id, entry.row.name))
            .collect::<Vec<_>>()
            .join(", ")
    }

    /// Take a `Pending` row for review.
    ///
    /// # Errors
    ///
    /// Returns an error if the id is unknown or the row is not `Pending`.
    pub fn claim(&self, id: &str) -> Result<Row> {
        let mut entries = self.lock();
        let entry = entries
            .iter_mut()
            .find(|entry| entry.row.id == id)
            .with_context(|| {
                format!("unknown row_id '{id}'; ids are listed in '{LEDGER_ARTIFACT}'")
            })?;
        if entry.state != RowState::Pending {
            bail!("row '{id}' is already {}", entry.state.label());
        }
        entry.state = RowState::InProgress;
        Ok(entry.row.clone())
    }

    fn finish(&self, id: &str, outcome: Outcome) {
        let mut entries = self.lock();
        let Some(entry) = entries.iter_mut().find(|entry| entry.row.id == id) else {
            return;
        };
        if entry.state.is_final() {
            return;
        }
        entry.state = match outcome {
            Outcome::Done(response) => RowState::Done {
                note: response.chars().take(NOTE_MAX_CHARS).collect(),
            },
            Outcome::Released => RowState::Pending,
            Outcome::Failed(reason) => {
                entry.attempts = entry.attempts.saturating_add(1);
                if entry.attempts >= self.max_attempts {
                    RowState::Failed { reason }
                } else {
                    RowState::Pending
                }
            }
        };
    }

    /// Count an attempt against every row left `InProgress`.
    ///
    /// Only call this when no review can still be running, such as at the root's exit guard.
    pub fn reclaim_stale(&self) {
        let stale: Vec<String> = self
            .lock()
            .iter()
            .filter(|entry| entry.state == RowState::InProgress)
            .map(|entry| entry.row.id.clone())
            .collect();
        for id in stale {
            self.finish(&id, Outcome::Failed("review did not return".to_string()));
        }
    }

    /// The ledger as a Markdown table.
    #[must_use]
    pub fn render(&self) -> String {
        let mut out = String::from("| Id | Name | Location | State |\n| --- | --- | --- | --- |\n");
        for entry in self.lock().iter() {
            out.push_str(&format!(
                "| `{}` | {} | {} | {} |\n",
                entry.row.id,
                entry.row.name,
                entry.row.location,
                entry.state.label()
            ));
        }
        out
    }

    /// Counts per state and every failed row, or `None` when the ledger is empty.
    #[must_use]
    pub fn summary(&self) -> Option<String> {
        let entries = self.lock();
        if entries.is_empty() {
            return None;
        }
        let count = |label: &str| entries.iter().filter(|e| e.state.label() == label).count();
        let mut out = format!(
            "## Coverage\n\nAttack surface rows: {}. Done: {}. Failed: {}. Not finished: {}.\n",
            entries.len(),
            count("done"),
            count("failed"),
            count("pending") + count("in_progress"),
        );
        if count("pending") + count("in_progress") > 0 {
            out.push_str(&format!(
                "\nRows not finished are listed as pending in the '{LEDGER_ARTIFACT}' artifact.\n"
            ));
        }
        for entry in entries.iter() {
            if let RowState::Failed { reason } = &entry.state {
                out.push_str(&format!(
                    "\n- Failed: `{}` {} at {}: {}",
                    entry.row.id, entry.row.name, entry.row.location, reason
                ));
            }
        }
        Some(out)
    }
}

enum Outcome {
    Done(String),
    Released,
    Failed(String),
}

/// What the root's exit guard should do on this exit attempt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GuardAction {
    /// Every row is final.
    Release,
    /// Rows remain: tell the model and keep the loop running.
    Block,
    /// The model is not making progress: review the remaining rows from the harness.
    Drain,
}

/// Decides how the root's exit guard responds, counting attempts that made no progress.
#[derive(Debug)]
pub struct CoverageGuard {
    block_limit: u32,
    blocks: u32,
    last_unfinished: Option<usize>,
}

impl CoverageGuard {
    /// A guard that drains after more than `block_limit` exit attempts without progress.
    #[must_use]
    pub fn new(block_limit: u32) -> Self {
        Self {
            block_limit,
            blocks: 0,
            last_unfinished: None,
        }
    }

    fn reset(&mut self) {
        self.blocks = 0;
        self.last_unfinished = None;
    }

    /// Record an exit attempt with `unfinished` rows left.
    pub fn step(&mut self, unfinished: usize) -> GuardAction {
        if unfinished == 0 {
            self.reset();
            return GuardAction::Release;
        }
        if self.last_unfinished.is_some_and(|last| unfinished < last) {
            self.blocks = 0;
        }
        self.last_unfinished = Some(unfinished);
        self.blocks = self.blocks.saturating_add(1);
        if self.blocks > self.block_limit {
            self.reset();
            GuardAction::Drain
        } else {
            GuardAction::Block
        }
    }
}

/// Read a table into rows. Returns the rows and the number of lines that were not usable.
///
/// A line with more than four cells keeps its first two and last cell, and the rest become the
/// description, so a `|` inside a description does not drop the row.
#[must_use]
pub fn parse_attack_surface(markdown: &str) -> (Vec<Row>, usize) {
    let mut rows = Vec::new();
    let mut malformed = 0;
    for line in markdown.lines().map(str::trim) {
        let Some(inner) = line.strip_prefix('|') else {
            continue;
        };
        let inner = inner.strip_suffix('|').unwrap_or(inner);
        let cells: Vec<&str> = inner.split('|').map(str::trim).collect();
        let is_separator = cells
            .iter()
            .all(|cell| cell.chars().all(|c| matches!(c, '-' | ':' | ' ')));
        if is_separator || cells[0].eq_ignore_ascii_case("name") {
            continue;
        }
        let [name, location, middle @ .., access] = cells.as_slice() else {
            malformed += 1;
            continue;
        };
        if middle.is_empty() {
            malformed += 1;
            continue;
        }
        rows.push(make_row(name, location, &middle.join(" | "), access));
    }
    (rows, malformed)
}

fn make_row(name: &str, location: &str, description: &str, access: &str) -> Row {
    let normalize = |text: &str| text.split_whitespace().collect::<Vec<_>>().join(" ");
    let fields = [name, location, description, access].map(normalize);
    let id = row_id(&fields.join("\u{1f}"));
    let [name, location, description, access] = fields;
    Row {
        id,
        name,
        location,
        description,
        access,
    }
}

/// FNV-1a, so ids stay the same across Rust versions and runs.
fn row_id(normalized: &str) -> String {
    let hash = normalized
        .bytes()
        .fold(0xcbf2_9ce4_8422_2325_u64, |hash, byte| {
            (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3)
        });
    format!("{hash:016x}")[..ID_HEX_LEN].to_string()
}

fn row_query(row: &Row) -> String {
    format!(
        "Code path to review (one attack-surface row):\n\n- Name: {}\n- Location: {}\n- Description: {}\n- Attacker access: {}",
        row.name, row.location, row.description, row.access
    )
}

fn row_title(row: &Row) -> String {
    format!("row: {}", row.name.chars().take(50).collect::<String>())
}

/// Write the ledger table to the artifact store, replacing the previous copy.
pub async fn persist(ctx: &ToolContext) {
    let table = ctx.runtime.coverage.render();
    let mut store = ctx.artifact_store.write().await;
    let _ = store.delete(LEDGER_ARTIFACT);
    if let Err(error) = store.write_with_extension(LEDGER_ARTIFACT.to_string(), table, "md") {
        tracing::warn!("could not persist the coverage ledger: {error}");
    }
}

/// Freeze the `attack_surface` artifact into the ledger and describe the result.
///
/// Returns `None` when the artifact does not exist.
pub async fn freeze_from_store(ctx: &ToolContext) -> Option<String> {
    let markdown = ctx
        .artifact_store
        .read()
        .await
        .read("attack_surface")
        .ok()?
        .to_string();
    let report = ctx.runtime.coverage.freeze(&markdown);
    persist(ctx).await;
    Some(format!(
        "\n\n[coverage] The ledger holds {} rows ({} new, {} unreadable table lines skipped). \
         Review each row with spawn_task: agent_name '{ROW_AGENT}' and its row_id. \
         Row ids are listed in the '{LEDGER_ARTIFACT}' artifact.",
        report.total, report.added, report.malformed
    ))
}

/// Run a research agent on one row and record the outcome.
///
/// # Errors
///
/// Returns an error if the row cannot be claimed or the review fails. A failed review is already
/// recorded against the row by then.
pub async fn review_row(ctx: &ToolContext, row_id: &str) -> Result<(String, Option<UsageByModel>)> {
    let row = ctx.runtime.coverage.claim(row_id)?;
    persist(ctx).await;
    let result = ctx
        .spawn_child(ROW_AGENT, row_title(&row), row_query(&row))
        .await;
    let outcome = match &result {
        _ if ctx.runtime.shutdown.at_least(crate::shutdown::CONSOLIDATE) => Outcome::Released,
        Ok(output) => Outcome::Done(output.response.clone()),
        Err(error) => Outcome::Failed(error.to_string()),
    };
    ctx.runtime.coverage.finish(row_id, outcome);
    persist(ctx).await;
    let output = result?;
    Ok((output.response, Some(output.usage)))
}

/// Review every remaining row from the harness, without the model.
///
/// Each round gives every `Pending` row one attempt, so after `max_row_attempts` rounds every
/// row is final unless the run is shutting down. Returns the usage of the reviews.
pub async fn drain(ctx: &ToolContext) -> UsageByModel {
    let mut total = UsageByModel::default();
    ctx.runtime.coverage.reclaim_stale();
    for _ in 0..ctx.runtime.config.max_row_attempts {
        let ids = ctx.runtime.coverage.pending_ids();
        if ids.is_empty() || ctx.runtime.shutdown.at_least(crate::shutdown::CONSOLIDATE) {
            break;
        }
        let results = futures::future::join_all(ids.iter().map(|id| review_row(ctx, id))).await;
        for (_, usage) in results.into_iter().flatten() {
            if let Some(usage) = usage {
                total.merge(&usage);
            }
        }
    }
    total
}

/// The message that tells the model which rows are still open.
#[must_use]
pub fn blocked_message(coverage: &Coverage) -> String {
    format!(
        "You cannot finish yet: {} attack-surface rows have not been reviewed. Next rows: {}. \
         Call spawn_task with agent_name '{ROW_AGENT}' and the row_id of each row, up to 25 calls \
         per response. Do not stop until every row is done.",
        coverage.unfinished(),
        coverage.describe_pending(LISTED_ROWS_MAX)
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    const TABLE: &str = r#"
| Name | Location | Description | Attacker Access |
| --- | --- | --- | --- |
| `a.parse` | src/a.kt:10 | Parses input | Remote byte supplier |
| `b.verify` | src/b.kt:20 | Verifies | Integrator misuse |
"#;

    const ATTEMPTS: u32 = 2;
    const BLOCK_LIMIT: u32 = 3;

    fn ledger() -> Coverage {
        let coverage = Coverage::new(ATTEMPTS);
        coverage.freeze(TABLE);
        coverage
    }

    #[test]
    fn parser_skips_header_and_separator() {
        let (rows, malformed) = parse_attack_surface(TABLE);
        assert_eq!(rows.len(), 2);
        assert_eq!(malformed, 0);
        assert_eq!(rows[0].name, "`a.parse`");
        assert_eq!(rows[0].access, "Remote byte supplier");
    }

    #[test]
    fn parser_counts_short_lines_as_malformed() {
        let (rows, malformed) = parse_attack_surface("| a | b | c |\n| x | y | z | w |");
        assert_eq!(rows.len(), 1);
        assert_eq!(malformed, 1);
    }

    #[test]
    fn parser_keeps_rows_whose_description_contains_a_pipe() {
        let (rows, malformed) = parse_attack_surface("| n | l:1 | uses a | b | access |");
        assert_eq!(malformed, 0);
        assert_eq!(rows[0].description, "uses a | b");
        assert_eq!(rows[0].access, "access");
    }

    #[test]
    fn identical_rows_share_an_id_and_whitespace_does_not_matter() {
        let coverage = Coverage::new(ATTEMPTS);
        let report = coverage.freeze("| n | l:1 | d | a |\n|  n |  l:1 | d  |  a |");
        assert_eq!(report.total, 1);
    }

    #[test]
    fn similar_rows_at_one_location_stay_separate() {
        let coverage = Coverage::new(ATTEMPTS);
        let report = coverage.freeze("| n | l:1 | d | a |\n| n | l:1 | other | a |");
        assert_eq!(report.total, 2);
    }

    #[test]
    fn freezing_again_keeps_state_and_adds_only_new_rows() {
        let coverage = ledger();
        let id = coverage.pending_ids().remove(0);
        coverage.claim(&id).unwrap();
        let report = coverage.freeze(&format!("{TABLE}| c | src/c.kt:1 | d | a |"));
        assert_eq!((report.added, report.total), (1, 3));
        assert_eq!(coverage.pending_ids().len(), 2);
    }

    #[test]
    fn claim_rejects_unknown_and_taken_rows() {
        let coverage = ledger();
        let id = coverage.pending_ids().remove(0);
        assert!(coverage.claim("nope").is_err());
        coverage.claim(&id).unwrap();
        assert!(coverage.claim(&id).is_err());
    }

    #[test]
    fn done_rows_ignore_later_updates() {
        let coverage = ledger();
        let id = coverage.pending_ids().remove(0);
        coverage.claim(&id).unwrap();
        coverage.finish(&id, Outcome::Done("ok".to_string()));
        coverage.finish(&id, Outcome::Failed("late".to_string()));
        assert_eq!(coverage.unfinished(), 1);
        assert!(coverage.render().contains("done"));
    }

    #[test]
    fn a_row_that_always_fails_becomes_failed_after_the_attempt_limit() {
        let coverage = ledger();
        let mut attempts = 0;
        while coverage.unfinished() > 0 {
            for id in coverage.pending_ids() {
                coverage.claim(&id).unwrap();
                coverage.finish(&id, Outcome::Failed("boom".to_string()));
                attempts += 1;
            }
            assert!(attempts <= 2 * ATTEMPTS, "ledger did not terminate");
        }
        assert_eq!(attempts, 2 * ATTEMPTS);
        assert!(coverage.summary().unwrap().contains("Failed: 2"));
    }

    #[test]
    fn released_rows_return_to_pending_without_using_an_attempt() {
        let coverage = ledger();
        let id = coverage.pending_ids().remove(0);
        for _ in 0..5 {
            coverage.claim(&id).unwrap();
            coverage.finish(&id, Outcome::Released);
        }
        assert_eq!(coverage.pending_ids().len(), 2);
    }

    #[test]
    fn stale_rows_count_an_attempt_and_eventually_fail() {
        let coverage = ledger();
        let id = coverage.pending_ids().remove(0);
        for _ in 0..ATTEMPTS {
            coverage.claim(&id).unwrap();
            coverage.reclaim_stale();
        }
        assert_eq!(coverage.unfinished(), 1);
    }

    #[test]
    fn guard_blocks_then_drains_without_progress() {
        let mut guard = CoverageGuard::new(BLOCK_LIMIT);
        for _ in 0..BLOCK_LIMIT {
            assert_eq!(guard.step(3), GuardAction::Block);
        }
        assert_eq!(guard.step(3), GuardAction::Drain);
    }

    #[test]
    fn guard_resets_its_count_when_rows_get_done() {
        let mut guard = CoverageGuard::new(BLOCK_LIMIT);
        for rows in (1..=10).rev() {
            assert_eq!(guard.step(rows), GuardAction::Block);
        }
        assert_eq!(guard.step(0), GuardAction::Release);
    }

    #[test]
    fn restore_keeps_done_rows_and_retries_everything_else() {
        let before = ledger();
        let ids = before.pending_ids();
        before.claim(&ids[0]).unwrap();
        before.finish(&ids[0], Outcome::Done("ok".to_string()));
        for _ in 0..ATTEMPTS {
            before.claim(&ids[1]).unwrap();
            before.finish(&ids[1], Outcome::Failed("outage".to_string()));
        }
        assert!(before.has_failed());

        let after = Coverage::new(ATTEMPTS);
        let report = after.restore(TABLE, &before.render());
        assert_eq!(report.total, 2);
        assert_eq!(after.pending_ids(), vec![ids[1].clone()]);
        assert!(!after.has_failed());
    }

    #[test]
    fn summary_is_absent_for_an_empty_ledger() {
        assert!(Coverage::new(ATTEMPTS).summary().is_none());
    }
}
