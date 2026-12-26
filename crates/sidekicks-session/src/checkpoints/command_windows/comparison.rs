//! A command's words alone cannot establish that the checkout was left unchanged.

use std::collections::HashSet;
use std::error::Error;
use std::sync::Arc;

use rusqlite::Connection;
use sidekicks_contracts::provider::tool_call::ToolCallId;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_store::database::connection::read_pool::ReadLength;
use sidekicks_store::database::stored_column::{
    StoredJsonFault, optional_text_column, text_column,
};

use super::{CommandWindows, WindowFailure};
use crate::checkpoints::store::{CommandComparison, CommandWindowId};
use crate::run::checkout::{RunCheckout, read_command_checkout, read_run_checkout};
use crate::run::read::read_helper_lead;

// Count all uses of a call id in this session, including uncovered, unowned and
// shared-process calls. An approval can edit the command without changing its call id.
const COMPARISON_SQL: &str = "SELECT window_id,
       CASE WHEN commands.executing_run_id = ?2 AND commands.command = ?4
            THEN commands.comparison END,
       COALESCE(commands.apart_run_id, points.run_id)
  FROM checkpoint_commands AS commands
  JOIN session_checkpoints AS points USING (checkpoint_id)
 WHERE points.session_id = ?1 AND commands.tool_call_id = ?3
 LIMIT 2";

// Consecutive calls can share one live comparison only when both captures of
// every call agree on the same checkout, permissions, bytes and HEAD.
struct CommandPrefix {
    checkout_run: RunId,
    proof: CommandComparison,
    windows: Vec<CommandWindowId>,
}

impl CommandPrefix {
    fn matches(&self, checkout_run: RunId, other: &CommandComparison) -> bool {
        self.checkout_run == checkout_run
            && self.proof.digest == other.digest
            && accepts(&self.proof.checkout, &other.checkout, false)
    }
}

impl CommandWindows {
    /// How many leading calls have a unique, fully captured window in this run and still
    /// match their original checkout. Recovery stops at the first uncertain step.
    pub async fn unchanged_since_capture(
        &self,
        session_id: SessionId,
        run_id: RunId,
        calls: Vec<(ToolCallId, Arc<str>)>,
    ) -> usize {
        if calls.is_empty() || self.has_failed_capture(session_id) {
            return 0;
        }
        match self.compare_calls(session_id, run_id, calls).await {
            Ok(count) if !self.has_failed_capture(session_id) => count,
            Ok(_) => 0,
            Err(error) => {
                tracing::warn!(%session_id, %run_id, error = &error as &(dyn Error + 'static),
                    "the command captures could not be compared");
                0
            }
        }
    }

    async fn compare_calls(
        &self,
        session_id: SessionId,
        run_id: RunId,
        calls: Vec<(ToolCallId, Arc<str>)>,
    ) -> Result<usize, WindowFailure> {
        let calls: Arc<[(ToolCallId, Arc<str>)]> = calls.into();
        let Some(before) = self
            .read_prefix(session_id, run_id, Arc::clone(&calls))
            .await?
        else {
            return Ok(0);
        };
        // Use the original binding even for a managed chat. One fresh, checked capture
        // serves the entire prefix without holding a database reader across filesystem I/O.
        let checkout = &before.proof.checkout;
        let input = self.recorder.capture_input(session_id, checkout);
        let Ok(now) = self
            .recorder
            .captures
            .capture_before(checkout.place.as_ref(), &input)
            .await
        else {
            return Ok(0);
        };
        if now.comparison_digest().as_ref() != Some(&before.proof.digest) {
            return Ok(0);
        }
        // A command that closed during the scan or whose evidence became ambiguous
        // cannot use that scan. Retain only windows present unchanged on both reads.
        let Some(after) = self.read_prefix(session_id, run_id, calls).await? else {
            return Ok(0);
        };
        if !before.matches(after.checkout_run, &after.proof) {
            return Ok(0);
        }
        Ok(before
            .windows
            .into_iter()
            .zip(after.windows)
            .take_while(|(a, b)| a == b)
            .count())
    }

    async fn read_prefix(
        &self,
        session_id: SessionId,
        run_id: RunId,
        calls: Arc<[(ToolCallId, Arc<str>)]>,
    ) -> Result<Option<CommandPrefix>, WindowFailure> {
        self.recorder
            .pool
            .read(ReadLength::Long, move |reader| {
                let Some((first, rest)) = calls.split_first() else {
                    return Ok(None);
                };
                let snapshot = reader.unchecked_transaction()?;
                let Some((id, checkout_run, proof)) =
                    read_comparison(reader, session_id, run_id, first)?
                else {
                    return Ok(None);
                };
                let Some(current) = read_command_checkout(reader, session_id, checkout_run.into())?
                else {
                    return Ok(None);
                };
                if !accepts(&current, &proof.checkout, true)
                    || !uses_checkout(reader, run_id, checkout_run, &current)?
                {
                    return Ok(None);
                }
                let mut prefix = CommandPrefix {
                    checkout_run,
                    proof,
                    windows: vec![id],
                };
                for call in rest {
                    let Some((window, owner, saved)) =
                        read_comparison(reader, session_id, run_id, call)?
                    else {
                        break;
                    };
                    if !prefix.matches(owner, &saved) {
                        break;
                    }
                    prefix.windows.push(window);
                }
                snapshot.commit()?;
                Ok(Some(prefix))
            })
            .await
    }
}

// A native helper can share the process of its parent, including a separate agent.
// An independent run must supply its own checkout even in the same session.
pub(super) fn uses_checkout(
    reader: &Connection,
    mut caller: RunId,
    owner: RunId,
    selected: &RunCheckout,
) -> rusqlite::Result<bool> {
    let mut seen = HashSet::new();
    while caller != owner {
        if !seen.insert(caller) {
            return Ok(false);
        }
        if let Some(own) = read_run_checkout(reader, caller.into())? {
            return Ok(accepts(&own, selected, false));
        }
        let Some(parent) = read_helper_lead(reader, &caller)? else {
            return Ok(false);
        };
        caller = parent;
    }
    Ok(true)
}

fn accepts(selected: &RunCheckout, original: &RunCheckout, opening: bool) -> bool {
    selected.place == original.place
        && selected.repo_mount_id == original.repo_mount_id
        && selected.lineage_id == original.lineage_id
        && selected.source.accepts(&original.source, opening)
}

fn read_comparison(
    reader: &Connection,
    session_id: SessionId,
    run_id: RunId,
    (call, command): &(ToolCallId, Arc<str>),
) -> rusqlite::Result<Option<(CommandWindowId, RunId, CommandComparison)>> {
    let mut statement = reader.prepare_cached(COMPARISON_SQL)?;
    let mut rows = statement.query([
        session_id.text().as_str(),
        run_id.text().as_str(),
        call.as_str(),
        command.as_ref(),
    ])?;
    let Some(row) = rows.next()? else {
        return Ok(None);
    };
    let id = text_column(row, 0, |text| CommandWindowId::parse(&text))?;
    let proof = optional_text_column(row, 1, |text| {
        serde_json::from_str(&text).map_err(StoredJsonFault::from)
    })?;
    let checkout_run = text_column(row, 2, |text| RunId::new(&text))?;
    if rows.next()?.is_some() {
        return Ok(None);
    }
    Ok(proof.map(|proof| (id, checkout_run, proof)))
}
