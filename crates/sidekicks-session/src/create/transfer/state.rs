//! State outside the event log. Drafts have their own revision and may belong to a child.
//! Review publication receipts and queue retries are deliberately local to their origin.

use std::borrow::Cow;
use std::collections::HashSet;

use rusqlite::Connection;
use serde::{Deserialize, Serialize};
use sidekicks_contracts::agent::definition::AgentId;
use sidekicks_contracts::agent::tree::ChildHandle;
use sidekicks_contracts::artifacts::id::ArtifactId;
use sidekicks_contracts::jsonrpc::byte_length::json_utf8_byte_length;
use sidekicks_contracts::review_note::ReviewNote;
use sidekicks_contracts::session::directory::SessionRequestHead;
use sidekicks_contracts::session::draft::SessionDraft;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::session::links::SessionLinkKind;
use sidekicks_contracts::session::transfer::{SessionTransferMode, SessionTransferPlan};
use sidekicks_contracts::wire::id::ClientUuid;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_store::database::statement::{StatementBindings, WriteStatement, text_binding};
use sidekicks_store::database::stored_column::{closed_word, safe_int_column, text_column};
use sidekicks_store::database::writer::history::METADATA_BYTES;
use sidekicks_store::events::session::read::DamagedFromSequenceReader;
use sidekicks_workspace::git::links::{self, PortableLink};
use sidekicks_workspace::run_setup_gates::execution_root::pending_request_head;
use tokio_util::sync::CancellationToken;

use super::{TransferError, TransferIds, changed, check_cancel, files};
use crate::agent_tree::{agent_queue_handle, child_queue_agent};
use crate::draft_store::read_held_draft;
use crate::links::recorded::discard_purged_peers_statement;
use crate::messaging::reminders::{self, SessionReminder};
use crate::related::ranking::link_ends_of;
use crate::review_note::store::{insert_note, portable_notes};

#[derive(Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub(super) struct SessionStateCapture {
    /// Remains independent of the link, which can be removed before the first run.
    pub(super) request_head: Option<Box<SessionRequestHead>>,
    drafts: Vec<SavedDraft>,
    staged: Vec<Staged>,
    notes: Vec<ReviewNote>,
    reminders: Vec<SessionReminder>,
    requests: Vec<PortableLink>,
    related: Vec<Relation>,
}

#[derive(Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
struct SavedDraft {
    child: Option<ChildHandle>,
    draft: SessionDraft,
    revision: SafeInt<0>,
}

#[derive(Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
struct Staged {
    artifact: ArtifactId,
    pick: ClientUuid,
    at: WireInstant,
    position: SafeInt<0>,
}

#[derive(Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
struct Relation {
    peer: SessionId,
    incoming: bool,
    kind: SessionLinkKind,
    count: SafeInt<1>,
    first: WireInstant,
    last: WireInstant,
}

impl SessionStateCapture {
    pub(super) fn read(
        reader: &Connection,
        plan: &SessionTransferPlan,
        damage: &DamagedFromSequenceReader,
        cancel: &CancellationToken,
    ) -> Result<Self, TransferError> {
        let session = plan.session_id;
        let id = session.to_string();
        let pending = "SELECT 1 FROM session_review_submissions
                        WHERE session_id=? AND publication IS NOT NULL";
        if reader.prepare(pending)?.exists([&id])? {
            return Err(TransferError::Refused("Finish the pending review first"));
        }
        let mut query = reader.prepare(
            "SELECT child_handle FROM session_drafts WHERE session_id=? ORDER BY child_handle",
        )?;
        let children = query.query_map([&id], |row| row.get::<_, String>(0))?;
        let mut drafts = Vec::new();
        for child in children {
            let handle = child?;
            let child = if handle.is_empty() {
                None
            } else {
                Some(ChildHandle::new(handle).ok_or_else(changed)?)
            };
            let held = read_held_draft(reader, &session, child.as_ref())?;
            let mut draft = held.draft;
            draft.extras.workspace_id = None;
            drafts.push(SavedDraft {
                child,
                draft,
                revision: held.revision,
            });
        }
        let staged_sql = "SELECT artifact_id,client_staging_id,staged_at,position
                         FROM session_staged_attachments
                        WHERE session_id=? AND artifact_id IS NOT NULL ORDER BY position";
        let staged = reader
            .prepare(staged_sql)?
            .query_map([&id], |row| {
                Ok(Staged {
                    artifact: text_column(row, 0, |text| ArtifactId::new(&text))?,
                    pick: text_column(row, 1, ClientUuid::new)?,
                    at: text_column(row, 2, WireInstant::try_from)?,
                    position: safe_int_column(row, 3)?,
                })
            })?
            .collect::<rusqlite::Result<_>>()?;
        let related_sql = "SELECT CASE WHEN source_session_id=?1 THEN target_session_id
                                ELSE source_session_id END,
                                target_session_id=?1,kind,use_count,first_at,last_at
                          FROM session_links
                         WHERE source_session_id=?1 OR target_session_id=?1 ORDER BY 1,2,3";
        let related = reader
            .prepare(related_sql)?
            .query_map([&id], |row| {
                Ok(Relation {
                    peer: text_column(row, 0, |text| SessionId::new(&text))?,
                    incoming: row.get(1)?,
                    kind: text_column(row, 2, closed_word)?,
                    count: safe_int_column(row, 3)?,
                    first: text_column(row, 4, WireInstant::try_from)?,
                    last: text_column(row, 5, WireInstant::try_from)?,
                })
            })?
            .collect::<rusqlite::Result<_>>()?;
        let mut reminders = Vec::new();
        if plan.mode == SessionTransferMode::Move {
            let mut remaining = METADATA_BYTES;
            reminders::visit_pending(reader, session, |reminder| {
                check_cancel(cancel)?;
                remaining = remaining
                    .checked_sub(json_utf8_byte_length(&reminder)? + 1)
                    .ok_or_else(files::too_large)?;
                reminders.push(reminder);
                Ok::<_, TransferError>(())
            })?;
        }
        Ok(Self {
            request_head: pending_request_head(reader, session)?,
            drafts,
            staged,
            related,
            notes: portable_notes(reader, &session)?,
            reminders,
            requests: links::portable(reader, session, damage)?,
        })
    }

    pub(super) fn attachments(&self, ids: &mut HashSet<ArtifactId>) {
        for draft in &self.drafts {
            if let Some(files) = &draft.draft.extras.attachments {
                ids.extend(files.0.iter().copied());
            }
        }
        ids.extend(self.staged.iter().map(|item| item.artifact));
    }

    /// A return can drop a manual link. Keep both sets of endpoints so the former
    /// neighbors' scores and subscriptions are refreshed after the write too.
    pub(super) fn affected_sessions(
        &self,
        reader: &Connection,
        session: SessionId,
    ) -> rusqlite::Result<HashSet<SessionId>> {
        let mut affected = HashSet::from([session]);
        affected.extend(self.related.iter().map(|link| link.peer));
        affected.extend(
            link_ends_of(reader, &session)?
                .into_iter()
                .map(|link| link.other_session_id),
        );
        Ok(affected)
    }

    pub(super) fn restore(
        self,
        ids: &mut TransferIds,
    ) -> Result<Vec<WriteStatement>, TransferError> {
        let session = ids.destination;
        let mut statements = links::restore(session, self.requests, ids.copying())?;
        if !ids.copying() {
            // Replace even with an empty schedule. A reminder left on this computer
            // before the last move may have fired while another computer owned it.
            statements.push(WriteStatement {
                sql: Cow::Borrowed(reminders::DELETE_SESSION_REMINDERS_SQL),
                bindings: StatementBindings::Named(vec![text_binding(
                    "@sessionId",
                    session.text().as_str(),
                )]),
                expected_row_count: None,
            });
        }
        // The scheduling index compares stored timestamps as text.
        let stored = |time: &WireInstant| {
            time.timestamp()
                .and_then(WireInstant::from_timestamp)
                .as_ref()
                == Some(time)
        };
        let mut reminder_ids = HashSet::new();
        for reminder in self.reminders {
            if ids.copying()
                || reminder.session_id != session
                || !reminder_ids.insert(reminder.id)
                || !stored(&reminder.set_at)
                || !stored(&reminder.due_at)
            {
                return Err(changed());
            }
            statements.push(reminder.insert());
        }
        let now = WireInstant::now();
        for sql in [
            "DELETE FROM session_staged_attachments WHERE session_id=?",
            "DELETE FROM session_review_notes WHERE session_id=? AND retired=0",
            "DELETE FROM session_drafts WHERE session_id=?",
        ] {
            statements.push(WriteStatement {
                sql: Cow::Borrowed(sql),
                bindings: StatementBindings::Positional(vec![session.to_string().into()]),
                expected_row_count: None,
            });
        }
        for entry in self.drafts {
            let child = entry.child.map(|handle| ids.child(handle)).transpose()?;
            let mut draft = entry.draft;
            draft.extras.workspace_id = None;
            if let Some(files) = &mut draft.extras.attachments {
                for id in &mut files.0 {
                    *id = ids.artifact(*id)?;
                }
            }
            statements.push(WriteStatement {
                sql: Cow::Borrowed(
                    "INSERT INTO session_drafts
                     (session_id,child_handle,text,extras,revision,updated_at)
                     VALUES (?,?,?,?,?,?)",
                ),
                bindings: StatementBindings::Positional(vec![
                    session.to_string().into(),
                    child
                        .as_ref()
                        .map_or("", ChildHandle::as_str)
                        .to_owned()
                        .into(),
                    draft.text.into(),
                    serde_json::to_string(&draft.extras)?.into(),
                    i64::from(SafeInt::<0>::new(entry.revision.get() + 1).ok_or_else(changed)?)
                        .into(),
                    now.as_str().to_owned().into(),
                ]),
                expected_row_count: Some(1),
            });
        }
        for staged in self.staged {
            statements.push(WriteStatement {
                sql: Cow::Borrowed(
                    "INSERT INTO session_staged_attachments
                     (session_id,artifact_id,client_staging_id,staged_at,position)
                     VALUES (?,?,?,?,?)",
                ),
                bindings: StatementBindings::Positional(vec![
                    session.to_string().into(),
                    ids.map(&staged.artifact).into(),
                    staged.pick.as_str().to_owned().into(),
                    staged.at.as_str().to_owned().into(),
                    i64::from(staged.position).into(),
                ]),
                expected_row_count: Some(1),
            });
        }
        for note in self.notes {
            let mut insert = insert_note(session, &note);
            insert.expected_row_count = Some(1);
            statements.push(insert);
        }
        // The current owner's manual links replace the frozen set in both directions.
        // Links that record events are cumulative, including a copy's own parent edge.
        statements.push(WriteStatement {
            sql: Cow::Borrowed(
                "DELETE FROM session_links WHERE kind=?2
                 AND (source_session_id=?1 OR target_session_id=?1)",
            ),
            bindings: StatementBindings::Positional(vec![
                session.to_string().into(),
                <&str>::from(SessionLinkKind::Related).to_owned().into(),
            ]),
            expected_row_count: None,
        });
        let mut seen = HashSet::new();
        for relation in self.related {
            let directed = relation.kind != SessionLinkKind::Related;
            if relation.peer == session
                || relation.peer == ids.source
                || u32::try_from(relation.count.get()).is_err()
                || !seen.insert((relation.peer, relation.kind, directed && relation.incoming))
            {
                return Err(changed());
            }
            let (from, to) = if relation.incoming {
                (relation.peer, session)
            } else {
                (session, relation.peer)
            };
            statements.push(WriteStatement {
                sql: Cow::Borrowed(
                    "INSERT INTO session_links
                     (source_session_id,target_session_id,kind,use_count,first_at,last_at)
                     VALUES (?,?,?,?,?,?) ON CONFLICT DO UPDATE SET
                     use_count=max(use_count,excluded.use_count),
                     first_at=min(first_at,excluded.first_at),
                     last_at=max(last_at,excluded.last_at)",
                ),
                bindings: StatementBindings::Positional(vec![
                    from.to_string().into(),
                    to.to_string().into(),
                    <&str>::from(relation.kind).to_owned().into(),
                    i64::from(relation.count).into(),
                    relation.first.as_str().to_owned().into(),
                    relation.last.as_str().to_owned().into(),
                ]),
                expected_row_count: Some(1),
            });
        }
        if !seen.is_empty() || ids.copying() {
            statements.push(discard_purged_peers_statement(session));
        }
        Ok(statements)
    }
}

impl TransferIds {
    pub(in crate::create) fn child(
        &mut self,
        original: ChildHandle,
    ) -> Result<ChildHandle, TransferError> {
        if !self.copying() {
            return Ok(original);
        }
        if let Some(agent) = child_queue_agent(&original) {
            return Ok(agent_queue_handle(
                AgentId::new(&self.map(&agent)).map_err(super::invalid_field)?,
            ));
        }
        self.mapped
            .get(original.as_str())
            .cloned()
            .and_then(ChildHandle::new)
            .ok_or_else(changed)
    }

    pub(super) fn artifact(&mut self, id: ArtifactId) -> Result<ArtifactId, TransferError> {
        ArtifactId::new(&self.map(&id)).map_err(super::invalid_field)
    }
}
