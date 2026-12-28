//! An Undo preview names work done on another computer even when the sender had good
//! originals. Never install its paths, command comparisons or captures as local file authority.

use std::collections::HashMap;

use rusqlite::{Connection, Statement};
use serde::{Deserialize, Serialize};
use sidekicks_contracts::free_form_string::FilesystemPath;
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

/// Only facts needed by the preview, under the exact checkpoint they belong to.
#[derive(Default, Serialize, Deserialize)]
pub(crate) struct TransferredWork(Vec<Missing>);

/// Read the selected checkpoints only, reusing one set of statements across a long history.
pub(crate) struct WorkReader<'a> {
    inherited: Statement<'a>,
    commands: Statement<'a>,
    edits: Statement<'a>,
    turns: Statement<'a>,
}

impl<'a> WorkReader<'a> {
    /// Prepare the reads in the same snapshot as the readable history.
    pub(crate) fn new(reader: &'a Connection) -> rusqlite::Result<Self> {
        Ok(Self {
            inherited: reader.prepare("SELECT transferred_work FROM session_checkpoints
                WHERE checkpoint_id=? AND session_id=? AND run_id=? AND message_sequence=?")?,
            commands: reader.prepare("SELECT command,tool_call_id,executing_run_id
                FROM checkpoint_commands WHERE checkpoint_id=? ORDER BY started_at,rowid")?,
            edits: reader.prepare("SELECT path,tool_call_id,executing_run_id
                FROM checkpoint_versions WHERE checkpoint_id=? AND leg=? ORDER BY sequence")?,
            turns: reader.prepare("SELECT turn_number,left_in,cause
                FROM checkpoint_uncaptured_turns WHERE checkpoint_id=? AND run_id=? ORDER BY ended_at,rowid")?,
        })
    }

    /// A local fork inherits only earlier transfer gaps. Its own captures follow the fork.
    pub(crate) fn inherited(&mut self, point: &Checkpoint) -> rusqlite::Result<TransferredWork> {
        self.inherited.query_row(
            rusqlite::params![
                point.checkpoint_id.as_str(),
                point.session_id.text().as_str(),
                point.run_id.text().as_str(),
                i64::from(point.message_sequence)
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
    pub(crate) fn capture(&mut self, point: &Checkpoint) -> rusqlite::Result<TransferredWork> {
        let mut work = self.inherited(point)?;
        work.0.extend(self.local(point)?);
        Ok(work)
    }

    fn local(&mut self, point: &Checkpoint) -> rusqlite::Result<Vec<Missing>> {
        let id = point.checkpoint_id.as_str();
        let mut result = Vec::new();
        let mut commands = self.commands.query([id])?;
        while let Some(row) = commands.next()? {
            result.push(Missing::Command {
                command: row.get(0)?,
                tool: optional_text_column(row, 1, ToolCallId::new)?,
                caller: optional_text_column(row, 2, |text| RunId::new(&text))?,
            });
        }
        let mut turns = self.turns.query([id, point.run_id.text().as_str()])?;
        while let Some(row) = turns.next()? {
            result.push(Missing::Turn {
                number: safe_int_column(row, 0)?,
                left_in: optional_text_column(row, 1, FilesystemPath::new)?,
                unchecked: text_column(row, 2, closed_word::<UncapturedTurnCause>)?
                    == UncapturedTurnCause::CaptureUnchecked,
            });
        }
        let mut edits = self
            .edits
            .query([id, <&str>::from(CheckpointVersionLeg::Edit)])?;
        while let Some(row) = edits.next()? {
            result.push(Missing::Edit {
                path: text_column(row, 0, FilesystemPath::new)?,
                tool: optional_text_column(row, 1, ToolCallId::new)?,
                caller: optional_text_column(row, 2, |text| RunId::new(&text))?,
            });
        }
        Ok(result)
    }

    /// Returning to a retained prefix keeps its actual local coverage. Count repeated tool
    /// calls individually, so another identical edit remains visible if its original is absent.
    pub(crate) fn reconcile(
        &mut self,
        point: &Checkpoint,
        incoming: TransferredWork,
    ) -> rusqlite::Result<TransferredWork> {
        let mut kept = self.inherited(point)?;
        let local = self.local(point)?;
        let mut occurrences = HashMap::new();
        for fact in kept.0.iter().chain(&local) {
            *occurrences.entry(fact).or_insert(0_usize) += 1;
        }
        let mut additional = Vec::new();
        for fact in incoming.0 {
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
                    _ => continue,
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
