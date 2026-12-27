//! The provider conversations a session ran on, each with the recovery data that names the home
//! holding it, read for the whole-session purge and the memory switch, and the plan files each of
//! the session's providers reported writing, read for the purge.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::LazyLock;

use rusqlite::Connection;
use sidekicks_contracts::event::registry::SessionEventType;
use sidekicks_contracts::place::Place;
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_provider::driver::session_control::SessionConversation;
use sidekicks_provider::left_conversations::{ConversationStore, read_left_conversations};

use crate::run::read::{NEAREST_LINEAGE_BINDING_ORDER_SQL, provider_lineage_sql};
use crate::run::stored_leg::read_session_bindings;

pub mod purge;

/// The statements [`read_session_conversations`] and the purge's read of the session's plan files
/// prepare on a read connection: the session's runs, their bindings, the conversations the session
/// left and its plan files.
pub const SESSION_CONVERSATIONS_STATEMENT_CAPACITY: usize = 4;

// Each plan file path the session's proposed plans name, with the provider the proposing run runs
// on, read as `read_run_provider` reads it: the run's own nearest binding, or a provider
// subagent's parent's whose process it runs in. Through the index of a session's events by type
// and the bindings' run index; a plan whose run has no binding up its lineage is left out.
static PLAN_FILE_PATHS_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "WITH RECURSIVE proposed AS (
    SELECT json_extract(payload, '$.runId') AS run_id,
      json_extract(payload, '$.planFilePath') AS plan_file_path
    FROM session_events
    WHERE session_id = ?1 AND type = '{plan_proposed}'
      AND json_type(payload, '$.planFilePath') = 'text'
  ),
  {lineage}
  SELECT DISTINCT provider_name, plan_file_path FROM (
    SELECT proposed.plan_file_path,
      (SELECT binding.provider_name FROM lineage
        JOIN runtime_bindings AS binding ON binding.run_id = lineage.run_id
        WHERE lineage.origin_run_id = proposed.run_id
        {NEAREST_LINEAGE_BINDING_ORDER_SQL}) AS provider_name
    FROM proposed
  )
  WHERE provider_name IS NOT NULL",
        plan_proposed = SessionEventType::PlanProposed.as_str(),
        lineage = provider_lineage_sql("SELECT DISTINCT proposed.run_id AS run_id FROM proposed"),
    )
});

/// Whether other sessions' claims must protect a copy against removal.
pub enum ConversationRead<'a> {
    /// Apply the memory choice to every distinct thread the session opened.
    Memory,
    /// Keep any thread claimed by a different session in the same place.
    Purge(Option<&'a Place>),
}

/// Each provider's conversations `session_id` ran on, newest first, in one read snapshot: the ones
/// its bindings name, latest write first, then the ones it left, latest left first. A conversation
/// is listed once, and the providers keep the order each was first met in. A bound conversation
/// carries its binding's recovery data, and a left one the data kept when the session left it.
/// Fails when the read fails.
pub fn read_session_conversations(
    reader: &Connection,
    session_id: SessionId,
    purpose: ConversationRead<'_>,
) -> rusqlite::Result<Vec<(ProviderId, Vec<SessionConversation>)>> {
    let snapshot = reader.unchecked_transaction()?;
    let mut bound: Vec<_> = read_session_bindings(&snapshot, session_id)?
        .into_iter()
        .filter_map(|binding| {
            let resume_handle = binding.resume_handle.filter(|handle| !handle.is_empty())?;
            Some((
                binding.updated_at,
                binding.provider_name,
                resume_handle,
                binding.spawn_config.provider_account_id,
                binding.runtime_metadata,
            ))
        })
        .collect();
    bound.sort_by(|first, second| second.0.cmp(&first.0));
    let mut left = read_left_conversations(&snapshot, &session_id)?;
    left.reverse();
    let left = left.into_iter().map(|record| {
        (
            record.provider_name,
            record.conversation.conversation_id,
            record.conversation.provider_account_id,
            record.conversation.runtime_metadata,
        )
    });

    let mut by_provider: Vec<(ProviderId, Vec<SessionConversation>)> = Vec::new();
    let mut listed = HashSet::new();
    let conversations = bound
        .into_iter()
        .map(|(_, provider, resume_handle, account, runtime_metadata)| {
            (provider, resume_handle, account, runtime_metadata)
        })
        .chain(left);
    for (provider, resume_handle, provider_account_id, runtime_metadata) in conversations {
        let store = ConversationStore::read(&provider_account_id, &runtime_metadata)?;
        if !listed.insert((provider.clone(), store.clone(), resume_handle.clone())) {
            continue;
        }
        // Keep the provider even if its only thread is shared. It may have private role
        // or plan files to remove for this session.
        let index = by_provider
            .iter()
            .position(|(id, _)| id == &provider)
            .unwrap_or_else(|| {
                by_provider.push((provider.clone(), Vec::new()));
                by_provider.len() - 1
            });
        if let ConversationRead::Purge(place) = purpose
            && store.retained(
                &snapshot,
                &provider,
                place,
                &resume_handle,
                Some(session_id),
            )?
        {
            continue;
        }
        by_provider[index].1.push(SessionConversation {
            resume_handle,
            provider_account_id,
            runtime_metadata,
        });
    }
    Ok(by_provider)
}

/// The plan files each provider of `session_id` reported writing, keyed by the provider the run
/// whose `plan.proposed` event recorded it runs on, a provider subagent's through its parent, each
/// once per provider.
/// Fails when the read fails.
pub(crate) fn read_session_plan_file_paths(
    reader: &Connection,
    session_id: SessionId,
) -> rusqlite::Result<HashMap<String, Vec<PathBuf>>> {
    let mut by_provider: HashMap<String, Vec<PathBuf>> = HashMap::new();
    let mut statement = reader.prepare_cached(&PLAN_FILE_PATHS_SQL)?;
    let rows = statement.query_map([session_id.text().as_str()], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
    })?;
    for row in rows {
        let (provider, plan_file_path) = row?;
        by_provider
            .entry(provider)
            .or_default()
            .push(PathBuf::from(plan_file_path));
    }
    Ok(by_provider)
}
