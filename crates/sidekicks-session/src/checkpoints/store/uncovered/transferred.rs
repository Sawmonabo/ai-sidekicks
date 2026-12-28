//! An Undo preview names work done on another computer even when the sender had good
//! originals. Never install its paths, command comparisons or captures as local file authority.

use std::collections::HashMap;

use rusqlite::{Connection, OptionalExtension as _, Statement};
use serde::{Deserialize, Serialize};
use sidekicks_contracts::free_form_string::FilesystemPath;
use sidekicks_contracts::jsonrpc::byte_length::json_utf8_byte_length;
use sidekicks_contracts::provider::tool_call::ToolCallId;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::session::restore::SessionRestoreUncoveredWork;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_store::database::statement::{StatementBindings, WriteStatement, json_list_value};
use sidekicks_store::database::stored_column::{
    closed_word, optional_text_column, safe_int_column, text_column,
};

use crate::checkpoints::schema::{CheckpointVersionLeg, UncapturedTurnCause};
use crate::checkpoints::store::{Checkpoint, CheckpointBoundary, ReachedBindings};

#[derive(Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
enum Missing {
    Command {
        command: String,
        tool: Option<ToolCallId>,
        caller: Option<RunId>,
    },
    Edit {
        path: FilesystemPath,
        tool: Option<ToolCallId>,
        caller: Option<RunId>,
    },
    Turn {
        number: SafeInt<1>,
        left_in: Option<FilesystemPath>,
        unchecked: bool,
    },
    UnrecordedCommand,
}

impl Missing {
    fn left_turn(&self, turn: SafeInt<1>) -> bool {
        matches!(self, Self::Turn { number, left_in: Some(_), .. } if *number == turn)
    }
}

/// Only facts needed by the preview, under the exact checkpoint they belong to.
#[derive(Default, Serialize, Deserialize)]
pub(crate) struct TransferredWork(Vec<Missing>);

/// Read the selected checkpoints only, reusing one set of statements across a long history.
pub(crate) struct WorkReader<'a> {
    inherited: Statement<'a>,
    commands: Statement<'a>,
    edits: Statement<'a>,
    turns: Statement<'a>,
    git_turn: Statement<'a>,
}

impl<'a> WorkReader<'a> {
    /// Prepare the reads in the same snapshot as the readable history.
    pub(crate) fn new(reader: &'a Connection) -> rusqlite::Result<Self> {
        Ok(Self {
            inherited: reader.prepare(
                "SELECT transferred_work FROM session_checkpoints
                WHERE checkpoint_id=? AND session_id=? AND run_id=? AND message_sequence=?
                  AND turn_number=? AND epoch=? AND position=?",
            )?,
            commands: reader.prepare(
                "SELECT command,tool_call_id,executing_run_id
                FROM checkpoint_commands WHERE checkpoint_id=? ORDER BY started_at,rowid",
            )?,
            edits: reader.prepare(
                "SELECT path,tool_call_id,executing_run_id
                FROM checkpoint_versions WHERE checkpoint_id=? AND leg=? ORDER BY sequence",
            )?,
            turns: reader.prepare(
                "SELECT turn_number,left_in,cause
                FROM checkpoint_uncaptured_turns WHERE checkpoint_id=? AND run_id=?
                ORDER BY ended_at,rowid",
            )?,
            git_turn: reader.prepare(
                "SELECT checkout_root FROM (
                   SELECT checkout_root FROM run_execution_contexts
                    WHERE run_id=?1 AND session_id=?2 AND git_common_dir IS NOT NULL
                   UNION ALL
                   SELECT fork_snapshot_root FROM session_checkpoints
                    WHERE run_id=?1 AND session_id=?2 AND turn_number=?3
                      AND fork_snapshot_root IS NOT NULL)
                 WHERE NOT EXISTS (SELECT 1 FROM checkpoint_uncaptured_turns
                                    WHERE run_id=?1 AND turn_number=?3)
                 LIMIT 1",
            )?,
        })
    }

    /// A local fork inherits only earlier transfer gaps. Fails on a missing or mismatched
    /// checkpoint or unreadable report.
    pub(crate) fn inherited(&mut self, point: &Checkpoint) -> rusqlite::Result<TransferredWork> {
        self.inherited.query_row(
            rusqlite::params![
                point.checkpoint_id.as_str(),
                point.session_id.text().as_str(),
                point.run_id.text().as_str(),
                i64::from(point.message_sequence),
                i64::from(point.turn_number),
                i64::from(point.turn.epoch.0),
                i64::from(point.turn.position.0)
            ],
            |row| {
                Ok(optional_text_column(row, 0, |text| {
                    serde_json::from_str::<TransferredWork>(&text)
                })?
                .unwrap_or_default())
            },
        )
    }

    /// A transfer leaves every local before-image behind, even for a covered command.
    /// Fails on an unreadable row, cancellation or exceeding the shared metadata budget.
    pub(crate) fn capture<E>(
        &mut self,
        point: &Checkpoint,
        last_in_turn: bool,
        charge: &mut impl FnMut(usize) -> Result<(), E>,
    ) -> Result<TransferredWork, E>
    where
        E: From<rusqlite::Error> + From<serde_json::Error>,
    {
        let work = self.inherited(point)?;
        charge(json_utf8_byte_length(&work)?)?;
        self.local(point, last_in_turn, work, charge)
    }

    fn local<E>(
        &mut self,
        point: &Checkpoint,
        last_in_turn: bool,
        mut work: TransferredWork,
        charge: &mut impl FnMut(usize) -> Result<(), E>,
    ) -> Result<TransferredWork, E>
    where
        E: From<rusqlite::Error> + From<serde_json::Error>,
    {
        let id = point.checkpoint_id.as_str();
        let mut push = |fact: Missing| {
            charge(json_utf8_byte_length(&fact)? + 1)?;
            work.0.push(fact);
            Ok::<_, E>(())
        };
        let mut commands = self.commands.query([id])?;
        while let Some(row) = commands.next()? {
            push(Missing::Command {
                command: row.get(0)?,
                tool: optional_text_column(row, 1, ToolCallId::new)?,
                caller: optional_text_column(row, 2, |text| RunId::new(&text))?,
            })?;
        }
        let mut turns = self.turns.query([id, point.run_id.text().as_str()])?;
        while let Some(row) = turns.next()? {
            push(Missing::Turn {
                number: safe_int_column(row, 0)?,
                left_in: optional_text_column(row, 1, FilesystemPath::new)?,
                unchecked: text_column(row, 2, closed_word::<UncapturedTurnCause>)?
                    == UncapturedTurnCause::CaptureUnchecked,
            })?;
        }
        let mut edits = self
            .edits
            .query([id, <&str>::from(CheckpointVersionLeg::Edit)])?;
        while let Some(row) = edits.next()? {
            push(Missing::Edit {
                path: text_column(row, 0, FilesystemPath::new)?,
                tool: optional_text_column(row, 1, ToolCallId::new)?,
                caller: optional_text_column(row, 2, |text| RunId::new(&text))?,
            })?;
        }
        // A successful Git turn has a private ref and no failure row. Only its
        // last kept steer reports that the ref stayed in the original checkout.
        if last_in_turn
            && !work.has_turn(point.turn_number)
            && let Some(root) = self
                .git_turn
                .query_row(
                    rusqlite::params![
                        point.run_id.to_string(),
                        point.session_id.to_string(),
                        i64::from(point.turn_number)
                    ],
                    |row| text_column(row, 0, FilesystemPath::new),
                )
                .optional()?
        {
            let fact = Missing::Turn {
                number: point.turn_number,
                left_in: Some(root),
                unchecked: false,
            };
            charge(json_utf8_byte_length(&fact)? + 1)?;
            work.0.push(fact);
        }
        Ok(work)
    }

    /// Returning to a retained prefix keeps its actual local coverage. Count repeated tool
    /// calls individually. Fails on the same reads and budget checks as capture.
    pub(crate) fn reconcile<E>(
        &mut self,
        point: &Checkpoint,
        incoming: TransferredWork,
        charge: &mut impl FnMut(usize) -> Result<(), E>,
    ) -> Result<TransferredWork, E>
    where
        E: From<rusqlite::Error> + From<serde_json::Error>,
    {
        let mut kept = self.inherited(point)?;
        charge(json_utf8_byte_length(&kept)?)?;
        let has_left_turn = incoming
            .0
            .iter()
            .any(|fact| fact.left_turn(point.turn_number));
        let local = self.local(point, has_left_turn, TransferredWork::default(), charge)?;
        let local_turn = local.has_turn(point.turn_number);
        let mut occurrences = HashMap::new();
        for fact in kept.0.iter().chain(&local.0) {
            *occurrences.entry(fact).or_insert(0_usize) += 1;
        }
        let mut additional = Vec::new();
        for fact in incoming.0 {
            charge(0)?;
            // A moved checkout may have changed its absolute path. A surviving
            // local capture or its recorded failure remains authoritative.
            if local_turn && fact.left_turn(point.turn_number) {
                continue;
            }
            if let Some(count) = occurrences.get_mut(&fact)
                && *count > 0
            {
                *count -= 1;
            } else {
                additional.push(fact);
            }
        }
        kept.0.extend(additional);
        Ok(kept)
    }
}

impl TransferredWork {
    fn has_turn(&self, turn: SafeInt<1>) -> bool {
        self.0
            .iter()
            .any(|fact| matches!(fact, Missing::Turn { number, .. } if *number == turn))
    }

    /// Preserve a missing command window even when the original database write failed.
    pub(crate) fn unrecorded_command(&mut self) {
        if !self.0.contains(&Missing::UnrecordedCommand) {
            self.0.push(Missing::UnrecordedCommand);
        }
    }

    /// Keep helper attribution only for a caller present in this copy of the history.
    pub(crate) fn remap(&mut self, mut mapped: impl FnMut(RunId) -> Option<RunId>) {
        for fact in &mut self.0 {
            if let Missing::Command { caller, .. } | Missing::Edit { caller, .. } = fact {
                *caller = caller.and_then(&mut mapped);
            }
        }
    }

    /// Store the report only on the checkpoint belonging to this session and run.
    pub(crate) fn statement(&self, point: &Checkpoint) -> Option<WriteStatement> {
        (!self.0.is_empty()).then(|| WriteStatement {
            sql: "UPDATE session_checkpoints SET transferred_work=?
                  WHERE checkpoint_id=? AND session_id=? AND run_id=? AND message_sequence=?"
                .into(),
            bindings: StatementBindings::Positional(vec![
                json_list_value(self),
                point.checkpoint_id.as_str().to_owned().into(),
                point.session_id.to_string().into(),
                point.run_id.to_string().into(),
                i64::from(point.message_sequence).into(),
            ]),
            expected_row_count: Some(1),
        })
    }
}

/// Read the same reach as local Undo. A helper sees only its selected calls, never a
/// different run's tool with the same provider identifier.
fn visit(
    reader: &Connection,
    bindings: &ReachedBindings,
    point: &Checkpoint,
    mut stop: impl FnMut(RunId, Missing) -> rusqlite::Result<bool>,
) -> rusqlite::Result<bool> {
    let mut statement = reader.prepare(concat!(
        "SELECT run_id, transferred_work FROM session_checkpoints AS checkpoints
         WHERE transferred_work IS NOT NULL AND ",
        reached_checkpoints!(),
        " ORDER BY ",
        reached_order!()
    ))?;
    let mut rows = statement.query(bindings.params().as_slice())?;
    while let Some(row) = rows.next()? {
        let run_id = text_column(row, 0, |text| RunId::new(&text))?;
        let work: TransferredWork = text_column(row, 1, |text| serde_json::from_str(&text))?;
        for fact in work.0 {
            if let CheckpointBoundary::Helper { calls } = &point.boundary {
                match &fact {
                    Missing::Command {
                        tool: Some(tool),
                        caller: Some(run),
                        ..
                    }
                    | Missing::Edit {
                        tool: Some(tool),
                        caller: Some(run),
                        ..
                    } if *run == point.run_id && calls.contains(tool) => {}
                    Missing::Command { .. }
                    | Missing::Edit { .. }
                    | Missing::Turn { .. }
                    | Missing::UnrecordedCommand => continue,
                }
            }
            if stop(run_id, fact)? {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

/// Neither the actual restore nor a fork may report a complete capture for these calls.
pub(in crate::checkpoints::store) fn has_missing(
    reader: &Connection,
    bindings: &ReachedBindings,
    point: &Checkpoint,
) -> rusqlite::Result<bool> {
    visit(reader, bindings, point, |_, _| Ok(true))
}

/// The preview only uses local session events for the words opening each turn.
pub(in crate::checkpoints::store) fn preview(
    reader: &Connection,
    bindings: &ReachedBindings,
    point: &Checkpoint,
    bound: i64,
) -> rusqlite::Result<Vec<SessionRestoreUncoveredWork>> {
    let mut result = Vec::new();
    let mut unrecorded = false;
    visit(reader, bindings, point, |run_id, fact| {
        result.push(match fact {
            Missing::Command { command, tool, .. } => SessionRestoreUncoveredWork::Command {
                command,
                tool_call_id: tool,
            },
            Missing::Edit { path, tool, .. } => SessionRestoreUncoveredWork::Edit {
                path,
                tool_call_id: tool,
            },
            Missing::Turn {
                number,
                left_in,
                unchecked,
            } => SessionRestoreUncoveredWork::Turn {
                run_id,
                turn_number: number,
                opening_words: super::opening_words(reader, run_id, number, bound)?,
                left_in,
                unchecked,
            },
            Missing::UnrecordedCommand if unrecorded => return Ok(false),
            Missing::UnrecordedCommand => {
                unrecorded = true;
                SessionRestoreUncoveredWork::UnrecordedCommand {}
            }
        });
        Ok(false)
    })?;
    Ok(result)
}
