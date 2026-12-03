//! A session's log for the transcript's tests: the store's session test log with its runs stored
//! beside its events, the run and turn events the transcript reads, and the rows it damages.

use rusqlite::params;
use serde::Serialize;
use serde_json::Value;
#[cfg(test)]
use serde_json::json;
use sidekicks_contracts::run::id::RunId;
#[cfg(test)]
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::attachment::write;
#[cfg(test)]
use sidekicks_contracts::wire::id::mint_uuid_v7;
use sidekicks_store::database::schema::SchemaParts;
use sidekicks_store::events::test_log::SessionTestLog;

use crate::transcript::block_cut::{ChildStartsParse, MARKDOWN_PARSE};
#[cfg(test)]
use crate::transcript::body::starts_cache::BlockCuts;
#[cfg(test)]
use crate::transcript::body::{BodyReadError, read_row_body};

/// A text [`stalling_parse`] stalls on.
pub const STALLING_TEXT: &str = "THE-BLOCK-CUT-STALLS-HERE";

/// The markdown parse, except on a window holding [`STALLING_TEXT`], where every child it answers
/// starts at the window's start, so the cut cannot advance.
pub fn stalling_parse() -> ChildStartsParse {
    let mut markdown = MARKDOWN_PARSE();
    Box::new(move |text| {
        if text.contains(STALLING_TEXT) {
            vec![0; 3]
        } else {
            markdown(text)
        }
    })
}

/// A session's log whose lead run is stored in the runs table, in a database holding the session's
/// tables.
pub struct TranscriptTestLog {
    /// The store's session log it writes through: its database, session, lead run and events.
    pub session_log: SessionTestLog,
}

impl TranscriptTestLog {
    /// A fresh session with its lead run, in a database of `parts`, which hold the runs table.
    pub fn new(parts: SchemaParts) -> Self {
        let log = Self {
            session_log: SessionTestLog::new(parts),
        };
        log.store_run(log.session_log.run_id, None, "running");
        log
    }

    /// Reads a body's wire part from the log, sharing the supplied cache across offsets.
    #[cfg(test)]
    pub(crate) fn read_body_part(
        &self,
        row_id: &str,
        offset: u64,
        block_cuts: &BlockCuts,
    ) -> Result<Value, BodyReadError> {
        let part = read_row_body(
            &self.session_log.reader(),
            &|_: &SessionId| None,
            &self.session_log.session_id,
            row_id,
            offset,
            MARKDOWN_PARSE,
            block_cuts,
        )?
        .expect("the test's row is present");
        Ok(wire_message(&part).0)
    }

    /// Stores `run_id` in the runs table in `state`, a child of `parent_run_id` where it names one.
    pub(crate) fn store_run(&self, run_id: RunId, parent_run_id: Option<RunId>, state: &str) {
        self.session_log
            .writer
            .execute(
                "INSERT INTO runs (run_id, session_id, parent_run_id, state, run_version)
                 VALUES (?1, ?2, ?3, ?4, 1)",
                params![
                    run_id.text().as_str(),
                    self.session_log.session_id.text().as_str(),
                    parent_run_id.map(|parent| parent.text().as_str().to_owned()),
                    state
                ],
            )
            .expect("the test writes the run");
    }

    /// A new child run of `parent_run_id` in `state`, stored with its `agent.run.queued` row.
    #[cfg(test)]
    pub(crate) fn child_run(&self, parent_run_id: RunId, state: &str) -> RunId {
        let run_id = RunId::try_from(mint_uuid_v7()).expect("a minted UUID is a run id");
        self.store_run(run_id, Some(parent_run_id), state);
        self.session_log.write(
            json!({
                "type": "agent.run.queued",
                "payload": {
                    "sessionId": self.session_log.session_id,
                    "runId": run_id,
                    "runVersion": 0,
                    "newState": "queued",
                    "agentId": mint_uuid_v7().to_string(),
                    "parentRunId": parent_run_id,
                    "reachedBy": "providerSubagent",
                    "admittedProviderAccountId": "account-1",
                },
            }),
            None,
        );
        run_id
    }

    /// Writes an intervention on `target_run_id` in `state`, one of its seven event types.
    #[cfg(test)]
    pub(crate) fn intervention(&self, target_run_id: RunId, state: &str) -> (i64, String) {
        let mut payload = json!({
            "sessionId": self.session_log.session_id,
            "interventionId": mint_uuid_v7().to_string(),
            "targetRunId": target_run_id,
            "type": "interrupt",
            "state": state,
            "actor": "daemon",
        });
        if state == "failed" {
            payload["failureReason"] = json!("dispatch threw");
        }
        self.session_log.write(
            json!({ "type": format!("agent.intervention.{state}"), "payload": payload }),
            None,
        )
    }

    /// Marks the events from `from` through `to` skipped, as a damaged session's repair does.
    #[cfg(test)]
    pub(crate) fn skip(&self, from: i64, to: i64) {
        self.session_log.write(
            json!({
                "type": "session.damagedEvents.skipped",
                "payload": {
                    "sessionId": self.session_log.session_id,
                    "fromSequence": from,
                    "toSequence": to,
                },
            }),
            None,
        );
    }

    /// Writes the end of turn `turn_number` of `run_id`.
    #[cfg(test)]
    pub(crate) fn turn_end(&self, run_id: RunId, turn_number: u64) -> (i64, String) {
        self.session_log.write(
            json!({
                "type": "agent.turn.completed",
                "payload": {
                    "sessionId": self.session_log.session_id,
                    "runId": run_id,
                    "runVersion": 1,
                    "turnNumber": turn_number,
                },
            }),
            None,
        )
    }
}

/// `value` as the wire writes it, its byte members as their placeholders, beside its attachments.
pub fn wire_message<T: Serialize>(value: &T) -> (Value, Vec<bytes::Bytes>) {
    let (json, attachments) = write(value).expect("the test's value serializes");
    (
        serde_json::from_slice(&json).expect("a written message reads as JSON"),
        attachments,
    )
}

/// The block starts `member` holds, as [`wire_message`] wrote it beside `attachments`: the UTF-16
/// offsets its attachment packs, none when it is absent.
pub fn wire_block_starts(member: &Value, attachments: &[bytes::Bytes]) -> Vec<u32> {
    member["$bytes"].as_u64().map_or_else(Vec::new, |index| {
        let index = usize::try_from(index).expect("an attachment index fits");
        attachments[index]
            .as_chunks::<4>()
            .0
            .iter()
            .map(|&start| u32::from_le_bytes(start))
            .collect()
    })
}
