//! A resend claims its key before any stops. A committed cut or finished result
//! retains the identity so only this request can resume or read the saved draft.

use std::borrow::Cow;
use std::collections::HashSet;
use std::sync::{Arc, LazyLock};

use rusqlite::{Connection, OptionalExtension as _, named_params};
use serde::{Deserialize, Serialize};
use sidekicks_contracts::canonical_json::digest_canonical_json;
use sidekicks_contracts::event::registry::SessionEventType;
use sidekicks_contracts::release_manifest::Sha256Hex;
use sidekicks_contracts::run::control::RunRecoveryUndo;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::intervention::InterventionId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::session::restore::{
    SessionRestoreOutcome, SessionRestoreRequest, SessionRestoreScope,
};
use sidekicks_contracts::trust_statement::DeviceId;
use sidekicks_contracts::wire::id::ClientUuid;
use sidekicks_provider::driver::native_helpers::HelperRewind;
use sidekicks_store::database::statement::{
    DATABASE_NOW_SQL, StatementBindings, WriteStatement, json_list_binding, nullable_text_binding,
    text_binding,
};
use sidekicks_store::database::stored_column::{
    StoredJsonFault, optional_text_column, text_column,
};

use super::Checkpoint;
use super::predecessor::{Reinstated, reinstate};
use crate::checkpoints::after_images::AfterImage;
use crate::checkpoints::put_back::PreparedFiles;
use crate::checkpoints::put_back::progress::PathResult;
use crate::checkpoints::restore_cuts::{FilesPutBack, record_cut_statement};
use crate::queue_store::QueueItemReader;

static RECORD: LazyLock<String> = LazyLock::new(|| {
    format!(
        "INSERT INTO session_restores
           (session_id, client_idempotency_key, request_digest, recovery_request,
            accepted, outcome, created_at)
         VALUES (@sessionId, @key, @digest, @recovery, @accepted, @outcome, {DATABASE_NOW_SQL})
         ON CONFLICT (session_id, client_idempotency_key) DO UPDATE SET
           outcome = excluded.outcome, accepted = NULL, files_plan = NULL,
           files_checkpoint = NULL, files_sequence = NULL, files_result = NULL
         WHERE request_digest = excluded.request_digest AND outcome IS NULL
           AND excluded.outcome IS NOT NULL"
    )
});

// Read the grant and both effects in one snapshot. A missing expected cut or
// plan must never authorize a second cut or a broader set of files.
const READ: &str = "SELECT receipt.request_digest, receipt.outcome, pending,
       kept.restore_digest, (receipt.files_plan IS NOT NULL AND receipt.outcome IS NULL),
       json_type(receipt.accepted, '$.helper') IS 'object'
  FROM (SELECT EXISTS (SELECT 1 FROM session_restore_cuts
         WHERE session_id = @sessionId AND client_idempotency_key = @key) AS pending)
  LEFT JOIN session_restores AS receipt
    ON receipt.session_id = @sessionId AND receipt.client_idempotency_key = @key
  LEFT JOIN session_restore_resends AS kept
    ON kept.session_id = @sessionId AND kept.client_idempotency_key = @key";

/// The original request, including the edit before the queue combines it with other messages.
#[derive(Clone, PartialEq, Eq, Hash)]
pub struct RestoreIdentity {
    /// The session whose undo order owns the key.
    pub session_id: SessionId,
    /// The session-scoped client key, recovery question or applied interruption.
    pub key: ClientUuid,
    /// The proof accepted before the first stop, independently of any later composition.
    pub(crate) digest: Sha256Hex,
    /// The session writer that owns the edit.
    pub(crate) device: DeviceId,
    resends: bool,
    scope: SessionRestoreScope,
    recovery_request: Option<Arc<str>>,
    /// The original grant retained for resuming a committed selection.
    pub(in crate::checkpoints) accepted: Option<Arc<str>>,
}

/// Whether the caller can proceed, replay a result or do neither.
pub enum RestoreReceipt {
    /// A fresh request.
    Proceed,
    /// The service owns the edit, including any pre-cut return to the draft.
    Reserved,
    /// The provider may have received this request. There is no committed cut yet.
    AwaitingHelper,
    /// A matching authorization with work left to do.
    Pending,
    /// The original request finished.
    Finished(Box<SessionRestoreOutcome>),
    /// The key belongs to another request or the record is inconsistent.
    Conflict,
}

impl RestoreIdentity {
    /// Bind the typed request to its caller and distinguish the recovery answer from a
    /// regular restore under the same key. Keep the original inputs until completion.
    pub fn new(
        request: &SessionRestoreRequest,
        device: &DeviceId,
        recovery: Option<(RunId, &RunRecoveryUndo)>,
    ) -> Self {
        let mut request = request.clone();
        request.client_idempotency_key = request.client_idempotency_key.receipt_key();
        Self {
            session_id: request.session_id,
            key: request.client_idempotency_key.clone(),
            device: device.clone(),
            digest: digest_canonical_json(&serde_json::json!([request, device, recovery]))
                .expect("a restore request has bounded nesting"),
            resends: request.resend.is_some(),
            scope: request.scope,
            accepted: Some(Arc::from(
                serde_json::to_string(&AcceptedRestore {
                    helper: None,
                    request: request.clone(),
                    device: device.clone(),
                    recovery: recovery.map(|(run, consent)| (run, consent.clone())),
                })
                .expect("the accepted restore is JSON"),
            )),
            recovery_request: recovery.filter(|_| request.resend.is_none()).map(|_| {
                Arc::from(serde_json::to_string(&request).expect("a restore request is JSON"))
            }),
        }
    }

    /// A person's Stop may take back its original prompt only once. The interruption
    /// already binds its caller's key, requested version and pending choice.
    pub fn for_interrupt(
        session_id: SessionId,
        run: RunId,
        id: InterventionId,
        device: &DeviceId,
    ) -> Self {
        Self {
            session_id,
            key: ClientUuid::new(id.to_string()).expect("an intervention id is a UUID"),
            device: device.clone(),
            digest: digest_canonical_json(&serde_json::json!(["interrupt", run, id, device]))
                .expect("an intervention identity has bounded nesting"),
            resends: false,
            scope: SessionRestoreScope::Conversation,
            recovery_request: None,
            accepted: None,
        }
    }

    /// Recover the parameters derived from a preview that the cut itself removed. This
    /// never authorizes a retry. Check the digest against its run, consent and caller in
    /// the ordinary restore order before returning a result or acting on the files.
    pub fn recovery_request(
        reader: &Connection,
        session_id: SessionId,
        key: &ClientUuid,
    ) -> rusqlite::Result<Option<SessionRestoreRequest>> {
        let request: Option<SessionRestoreRequest> = reader
            .prepare_cached(
                "SELECT recovery_request FROM session_restores
                 WHERE session_id = ? AND client_idempotency_key = ?
                   AND recovery_request IS NOT NULL",
            )?
            .query_row([session_id.text().as_str(), key.as_str()], |row| {
                text_column(row, 0, |text| {
                    serde_json::from_str(&text).map_err(StoredJsonFault::from)
                })
            })
            .optional()?;
        Ok(request.filter(|request| {
            request.session_id == session_id
                && request.client_idempotency_key.receipt_key() == key.receipt_key()
                && request.scope == SessionRestoreScope::ConversationAndFiles
                && request.resend.is_none()
        }))
    }

    /// Check the original grant before returning a draft or allowing the queue to take its hold.
    pub fn read(&self, reader: &Connection) -> rusqlite::Result<RestoreReceipt> {
        reader.prepare_cached(READ)?.query_row(
            named_params! {
                "@sessionId": self.session_id.text().as_str(),
                "@key": self.key.as_str(),
            },
            |row| {
                let cut = row.get::<_, bool>(2)?;
                let files = row.get::<_, bool>(4)?;
                let pending = cut || files;
                let kept = row.get::<_, Option<String>>(3)?;
                if kept
                    .as_deref()
                    .is_some_and(|digest| digest != self.digest.as_str())
                {
                    return Ok(RestoreReceipt::Conflict);
                }
                let Some(digest) = row.get::<_, Option<String>>(0)? else {
                    // Only a committed cut could have sent the edit. A queue item
                    // already using a fresh edit's key belongs to another send.
                    if pending
                        || (self.resends
                            && (crate::messaging::receipts::addressed(
                                reader,
                                self.session_id,
                                &self.key,
                            )? || QueueItemReader::new(reader)
                                .get_by_idempotency_key(&self.session_id, &self.key)?
                                .is_some()))
                    {
                        return Ok(RestoreReceipt::Conflict);
                    }
                    return Ok(if kept.is_some() {
                        RestoreReceipt::Reserved
                    } else {
                        RestoreReceipt::Proceed
                    });
                };
                if digest != self.digest.as_str() {
                    return Ok(RestoreReceipt::Conflict);
                }
                let outcome = optional_text_column(row, 1, |text| {
                    serde_json::from_str(&text).map_err(StoredJsonFault::from)
                })?;
                Ok(match (outcome, pending) {
                    (Some(result), false) => RestoreReceipt::Finished(result),
                    (None, true)
                        if !cut
                            && files
                            && row.get::<_, bool>(5)?
                            && self.recovery_request.is_some()
                            && !self.resends =>
                    {
                        RestoreReceipt::AwaitingHelper
                    }
                    (None, true)
                        if cut == (self.scope != SessionRestoreScope::Files)
                            && files == (self.scope != SessionRestoreScope::Conversation)
                            && kept.is_some() == self.resends =>
                    {
                        RestoreReceipt::Pending
                    }
                    _ => RestoreReceipt::Conflict,
                })
            },
        )
    }

    /// A fresh undo can read or retire checkpoint versions still owned by an
    /// interrupted restore. Check under the session undo lock, after matching
    /// this key. A plain Stop returns only an untouched prompt, with no grant.
    pub fn waits_for_files(&self, reader: &Connection) -> rusqlite::Result<bool> {
        if self.accepted.is_none() {
            return Ok(false);
        }
        // A terminal failure retains its plan solely as recovery evidence.
        reader
            .prepare_cached(
                "SELECT EXISTS (SELECT 1 FROM session_restores
                  WHERE session_id = ? AND client_idempotency_key <> ?
                    AND accepted IS NOT NULL AND outcome IS NULL AND files_plan IS NOT NULL)",
            )?
            .query_row(
                [self.session_id.text().as_str(), self.key.as_str()],
                |row| row.get(0),
            )
    }

    /// Record a pending cut or finish the original request once. A conflicting write
    /// refuses the whole rollback or completion append.
    pub fn record(&self, outcome: Option<&SessionRestoreOutcome>) -> WriteStatement {
        // The question resolves with the cut only. A direct failure leaves it open.
        let recovery = if outcome.is_none() {
            self.recovery_request.as_deref()
        } else {
            None
        };
        let accepted = outcome
            .is_none()
            .then_some(self.accepted.as_deref())
            .flatten();
        let outcome = outcome.map(|value| serde_json::to_string(value).expect("a restore is JSON"));
        WriteStatement {
            sql: Cow::Borrowed(RECORD.as_str()),
            bindings: StatementBindings::Named(vec![
                text_binding("@sessionId", self.session_id.text().as_str()),
                text_binding("@key", self.key.as_str()),
                text_binding("@digest", self.digest.as_str()),
                nullable_text_binding("@recovery", recovery),
                nullable_text_binding("@accepted", accepted),
                nullable_text_binding("@outcome", outcome.as_deref()),
            ]),
            expected_row_count: Some(1),
        }
    }
}

/// Evidence recorded before a provider can change a helper's conversation.
/// Only a matching provider read can promote this to a committed cut after a crash.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HelperCut {
    /// Exact live owner, turn suffix and native history on either side of the cut.
    pub target: HelperRewind,
    /// Checkpoint whose files were frozen before dispatch.
    pub point: Checkpoint,
    /// The complete compared record in the approved preview.
    pub proof: Sha256Hex,
    /// Agreement and local anchors that must survive the cut.
    pub agreement: Sha256Hex,
}

/// The original authorization for a restore that did not reach its final receipt.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AcceptedRestore {
    /// Present between dispatch authorization and confirmation only.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub helper: Option<Box<HelperCut>>,
    /// All the choices the person accepted, including the original edit.
    pub request: SessionRestoreRequest,
    /// The device that owns that edit.
    pub device: DeviceId,
    /// Only a recovery answer has a run and a reviewed preview.
    pub recovery: Option<(RunId, RunRecoveryUndo)>,
}

impl AcceptedRestore {
    /// Recompute the original grant before taking a hold or opening a checkout.
    pub fn identity(&self) -> RestoreIdentity {
        RestoreIdentity::new(
            &self.request,
            &self.device,
            self.recovery.as_ref().map(|(run, consent)| (*run, consent)),
        )
    }
}

/// A prepared plan may be applied only to its original point and before any later turn.
pub struct PendingFiles {
    /// The point accepted after the stops and after-captures.
    pub checkpoint: Checkpoint,
    /// The frozen sources and per-path verification state.
    pub plan: PreparedFiles,
    /// The report for the latest durable path states, if verification completed.
    pub result: Option<FilesPutBack>,
    /// A newer turn or another restore can own these paths now.
    pub superseded: bool,
}

// The last sequence in a checkpoint can be reused. Match its recording,
// owner and caller, even if a later turn has started on the same path.
const SAVED_WRITES: &str = "SELECT versions.rowid FROM json_each(@writes) AS saved
    JOIN checkpoint_versions AS versions
      ON versions.checkpoint_id = saved.value ->> '$.checkpoint_id'
     AND versions.sequence = saved.value ->> '$.sequence'
     AND versions.recorded_at = saved.value ->> '$.recorded_at'
     AND versions.window_id IS saved.value ->> '$.window_id'
     AND versions.tool_call_id IS saved.value ->> '$.tool_call_id'
     AND versions.executing_run_id IS saved.value ->> '$.executing_run_id'
    JOIN session_checkpoints AS checkpoints
      ON checkpoints.checkpoint_id = versions.checkpoint_id
   WHERE checkpoints.session_id = saved.value ->> '$.session_id'
     AND versions.after_image IS NOT NULL";

impl PendingFiles {
    /// A replaced after-image can no longer authorize another Undo, including
    /// when the write belonged to a different session or the grant was superseded.
    /// Only a verified helper publication can retire the selected versions.
    pub fn settle_writes(self, identity: &RestoreIdentity) -> Vec<WriteStatement> {
        let point = &self.checkpoint;
        let calls = point.helper_calls_json();
        let statement = |sql, mut bindings: Vec<_>| {
            bindings.extend([
                text_binding("@sessionId", identity.session_id.text().as_str()),
                text_binding("@runId", point.run_id.text().as_str()),
                nullable_text_binding("@helperCalls", calls.as_deref()),
            ]);
            WriteStatement {
                sql: Cow::Borrowed(sql),
                bindings: StatementBindings::Named(bindings),
                expected_row_count: None,
            }
        };
        let mut invalidated = Vec::new();
        let mut restored_patch = Vec::new();
        let mut writes = Vec::new();
        let mut updates = Vec::new();
        for (first, result) in self.plan.into_path_results() {
            let Some(history) = first.history else {
                continue;
            };
            let latest = if history.latest.session_id == identity.session_id {
                Some(history.latest)
            } else {
                // The foreign write authorized this publication. Its removal
                // must not expose the displaced owner's old result either.
                if !matches!(result, PathResult::AlreadyRestored) {
                    invalidated.push(history.latest);
                }
                None
            };
            let mut own = history.earlier_own_writes.into_iter().chain(latest);
            match result {
                PathResult::Published(shadow) if calls.is_some() => {
                    if let (Some(previous), Some(published)) = (history.predecessor, shadow)
                        && previous.mode == published.mode
                    {
                        updates.push(Reinstated {
                            previous,
                            path: first.version.path,
                            facts: published.facts,
                        });
                    }
                    writes.extend(own);
                }
                // Count this patch's verified original on another partial retry,
                // even if the person had already put it back before this attempt.
                PathResult::Published(_) | PathResult::AlreadyRestored if point.is_bring_back() => {
                    restored_patch.extend(own);
                }
                PathResult::AlreadyRestored => {}
                PathResult::Unconfirmed | PathResult::Published(_) => {
                    invalidated.extend(own.next_back());
                }
            }
        }
        static INVALIDATE: LazyLock<String> = LazyLock::new(|| {
            format!(
                "UPDATE checkpoint_versions
                    SET after_image = json_replace(after_image, '$.image', json(@image))
                  WHERE rowid IN ({SAVED_WRITES}
                    AND (versions.after_image -> '$.image') <> @restoredPatch
                    AND (checkpoints.session_id <> @sessionId OR {}))",
                helper_versions!()
            )
        });
        let mut statements = Vec::new();
        let patch =
            serde_json::to_string(&AfterImage::RestoredPatch).expect("a patch marker is JSON");
        for (selected, image) in [
            (
                invalidated,
                serde_json::to_string(&AfterImage::Unverified).expect("a file result is JSON"),
            ),
            (restored_patch, patch.clone()),
        ] {
            if !selected.is_empty() {
                statements.push(statement(
                    INVALIDATE.as_str(),
                    vec![
                        json_list_binding("@writes", &selected),
                        text_binding("@restoredPatch", &patch),
                        text_binding("@image", &image),
                    ],
                ));
            }
        }
        if calls.is_none() || (writes.is_empty() && statements.is_empty()) {
            return statements;
        }
        static VERSIONS: LazyLock<String> = LazyLock::new(|| {
            format!(
                "DELETE FROM checkpoint_versions WHERE rowid IN ({SAVED_WRITES}
                AND checkpoints.session_id = @sessionId AND {})",
                helper_versions!()
            )
        });
        const WINDOWS: &str = concat!(
            "DELETE FROM checkpoint_commands AS commands
              WHERE commands.window_id IN (SELECT value FROM json_each(@windows))
                AND commands.covered IS 1 AND ",
            selected_commands!(),
            " AND EXISTS (SELECT 1 FROM session_checkpoints
                            WHERE checkpoint_id = commands.checkpoint_id
                              AND session_id = @sessionId)
              AND NOT EXISTS (SELECT 1 FROM checkpoint_versions
                               WHERE checkpoint_id = commands.checkpoint_id
                                 AND window_id = commands.window_id)"
        );
        let confirmed = WriteStatement {
            sql: Cow::Borrowed(
                "SELECT 1 FROM session_restore_cuts WHERE session_id = @sessionId
                    AND client_idempotency_key = @key AND checkpoint = @point",
            ),
            bindings: StatementBindings::Named(vec![
                text_binding("@sessionId", identity.session_id.text().as_str()),
                text_binding("@key", identity.key.as_str()),
                text_binding(
                    "@point",
                    &serde_json::to_string(point).expect("a point is JSON"),
                ),
            ]),
            expected_row_count: Some(1),
        };
        statements.insert(0, confirmed);
        if !writes.is_empty() {
            statements.push(statement(
                VERSIONS.as_str(),
                vec![json_list_binding("@writes", &writes)],
            ));
        }
        if !updates.is_empty() {
            statements.push(reinstate(identity.session_id, &updates));
        }
        let windows = writes
            .iter()
            .filter_map(|write| write.window_id)
            .collect::<HashSet<_>>();
        if !windows.is_empty() {
            statements.push(statement(
                WINDOWS,
                vec![json_list_binding("@windows", &windows)],
            ));
        }
        statements
    }
}

const PENDING: &str = "session_id = @sessionId AND client_idempotency_key = @key
    AND request_digest = @digest AND accepted IS NOT NULL AND outcome IS NULL";

/// A later turn, intervention, destination change or restore withdraws the
/// authorization to publish more paths or resend. Verified results still stand.
pub(crate) static SUPERSEDED: LazyLock<String> = LazyLock::new(|| {
    let events = [
        SessionEventType::AgentTurnStarted,
        SessionEventType::AgentInterventionAccepted,
        SessionEventType::AgentInterventionApplied,
        SessionEventType::AgentRunStopped,
        SessionEventType::AgentProviderBindingChanged,
        SessionEventType::SessionArchived,
        SessionEventType::SessionClosed,
        SessionEventType::SessionBranchChanged,
        SessionEventType::SessionSweptToCheckout,
    ]
    .map(|event| format!("'{}'", event.as_str()))
    .join(",");
    format!(
        "EXISTS (SELECT 1 FROM session_events AS event
                  WHERE event.session_id = pending.session_id
                  AND event.sequence > pending.files_sequence AND event.type IN ({events}))
             OR EXISTS (SELECT 1 FROM session_restores AS later
                WHERE later.session_id = pending.session_id AND later.rowid > pending.rowid)"
    )
});

impl RestoreIdentity {
    fn pending_write(&self, sql: String) -> WriteStatement {
        WriteStatement {
            sql: Cow::Owned(sql),
            bindings: StatementBindings::Named(vec![
                text_binding("@sessionId", self.session_id.text().as_str()),
                text_binding("@key", self.key.as_str()),
                text_binding("@digest", self.digest.as_str()),
            ]),
            expected_row_count: Some(1),
        }
    }

    /// Save the native boundary in the original grant alongside the frozen files.
    pub fn stage_helper(&self, cut: &HelperCut) -> WriteStatement {
        self.helper_write(
            "UPDATE session_restores SET accepted = json_set(accepted,'$.helper',json(@helper))",
            "json_type(accepted,'$.helper') IS NULL",
            cut,
        )
    }

    /// Remove dispatch authority in the same transaction as the verified native cut.
    pub fn confirm_helper(&self, cut: &HelperCut) -> [WriteStatement; 2] {
        [
            self.helper_write(
                "UPDATE session_restores SET accepted = json_remove(accepted,'$.helper')",
                "json_extract(accepted,'$.helper') = json(@helper)",
                cut,
            ),
            record_cut_statement(self.session_id, &self.key, &cut.point, &[], None),
        ]
    }

    /// An explicit refusal, unchanged history or Keep releases an unconfirmed grant.
    pub fn withdraw_helper(&self, cut: &HelperCut) -> WriteStatement {
        self.helper_write(
            "DELETE FROM session_restores",
            "json_extract(accepted,'$.helper') = json(@helper)",
            cut,
        )
    }

    fn helper_write(&self, action: &str, guard: &str, cut: &HelperCut) -> WriteStatement {
        let mut write = self.pending_write(format!(
            "{action} WHERE {PENDING} AND {guard}
               AND files_plan IS NOT NULL AND files_checkpoint = json_extract(@helper,'$.point')
               AND NOT EXISTS (SELECT 1 FROM session_restore_cuts
                 WHERE session_id = @sessionId AND client_idempotency_key = @key)"
        ));
        if let StatementBindings::Named(bindings) = &mut write.bindings {
            bindings.push(text_binding(
                "@helper",
                &serde_json::to_string(cut).expect("a verified helper boundary is JSON"),
            ));
        }
        write
    }

    /// Read only an unconfirmed helper cut for this question, authenticating
    /// the saved grant exactly as the startup pass does.
    pub fn awaiting_helper(
        reader: &Connection,
        session: SessionId,
        key: &ClientUuid,
    ) -> rusqlite::Result<Option<AcceptedRestore>> {
        reader
            .prepare_cached(
                "SELECT accepted, session_id, client_idempotency_key, request_digest
               FROM session_restores
              WHERE session_id = ? AND client_idempotency_key = ?
                AND json_type(accepted,'$.helper') = 'object' AND outcome IS NULL",
            )?
            .query_row([session.text().as_str(), key.as_str()], read_grant)
            .optional()
    }

    /// Attach the exact plan to the receipt, in the cut's write or before the first
    /// files-only replacement. A repeated request cannot replace this plan.
    pub fn freeze_files(
        &self,
        checkpoint: &Checkpoint,
        plan: &PreparedFiles,
    ) -> Result<WriteStatement, serde_json::Error> {
        let mut write = self.pending_write(format!(
            "UPDATE session_restores SET
            files_checkpoint = @point, files_plan = @plan,
            files_sequence = (SELECT COALESCE(MAX(sequence), 0) FROM session_events
                               WHERE session_id = @sessionId)
            WHERE {PENDING} AND files_plan IS NULL"
        ));
        if let StatementBindings::Named(bindings) = &mut write.bindings {
            bindings.push(text_binding("@point", &serde_json::to_string(checkpoint)?));
            bindings.push(text_binding("@plan", &serde_json::to_string(plan)?));
        }
        Ok(write)
    }

    /// Settle an exhausted attempt once. Keep its immutable recovery evidence and
    /// saved images, without authorizing any further automatic replacements.
    pub fn unresolved(&self, outcome: &SessionRestoreOutcome) -> WriteStatement {
        let mut write = self.pending_write(format!(
            "UPDATE session_restores SET outcome = @report
              WHERE {PENDING} AND files_plan IS NOT NULL"
        ));
        if let StatementBindings::Named(bindings) = &mut write.bindings {
            bindings.push(text_binding(
                "@report",
                &serde_json::to_string(outcome).expect("a restore is JSON"),
            ));
        }
        write
    }

    /// Keep a prepared replacement or verified result under the original authorization.
    /// A report from before this write cannot certify the new progress, even if
    /// this was the final path and a restart finds no more work to publish.
    pub fn save_files(
        &self,
        plan: &PreparedFiles,
        index: usize,
    ) -> Result<WriteStatement, serde_json::Error> {
        let mut write = self.pending_write(format!(
            "UPDATE session_restores AS pending SET files_result = NULL,
                files_plan = json_replace(files_plan, @path, json(@entry))
              WHERE {PENDING} AND json_type(files_plan, @path) IS NOT NULL
              AND (json_type(@entry, '$.Pending[1]') IS NOT 'object' OR NOT ({}))",
            *SUPERSEDED
        ));
        if let StatementBindings::Named(bindings) = &mut write.bindings {
            bindings.push(text_binding("@path", &format!("$.batch.paths[{index}]")));
            bindings.push(text_binding("@entry", &plan.path_json(index)?));
        }
        Ok(write)
    }

    /// Save the latest verified aggregate before the queue releases the lead.
    pub fn record_files(&self, files: &FilesPutBack) -> WriteStatement {
        let mut write = self.pending_write(format!(
            "UPDATE session_restores SET files_result = @result
              WHERE {PENDING} AND files_plan IS NOT NULL"
        ));
        if let StatementBindings::Named(bindings) = &mut write.bindings {
            bindings.push(text_binding(
                "@result",
                &serde_json::to_string(files).expect("a file result is JSON"),
            ));
        }
        write
    }

    /// Read the immutable selection and the latest verified progress. A later turn or
    /// another accepted restore makes the plan unsafe even if the lead is idle again.
    pub fn pending_files(&self, reader: &Connection) -> rusqlite::Result<Option<PendingFiles>> {
        let sql = format!(
            "SELECT files_checkpoint, files_plan, files_result, {}
             FROM session_restores AS pending WHERE {PENDING} AND files_plan IS NOT NULL",
            *SUPERSEDED
        );
        reader
            .prepare_cached(&sql)?
            .query_row(
                named_params! {
                    "@sessionId": self.session_id.text().as_str(),
                    "@key": self.key.as_str(),
                    "@digest": self.digest.as_str(),
                },
                |row| {
                    Ok(PendingFiles {
                        checkpoint: text_column(row, 0, |text| serde_json::from_str(&text))?,
                        plan: text_column(row, 1, |text| serde_json::from_str(&text))?,
                        result: optional_text_column(row, 2, |text| serde_json::from_str(&text))?,
                        superseded: row.get(3)?,
                    })
                },
            )
            .optional()
    }
}

/// Only unfinished accepted restores can resume. Interruptions have no such grant.
/// Invalid or inconsistent keys cannot authorize a new request.
pub fn recoverable_restores(reader: &Connection) -> rusqlite::Result<Vec<AcceptedRestore>> {
    reader
        .prepare_cached(
            "SELECT accepted, session_id, client_idempotency_key, request_digest
           FROM session_restores
          WHERE accepted IS NOT NULL AND outcome IS NULL ORDER BY rowid",
        )?
        .query_map([], read_grant)?
        .filter_map(|grant| match grant {
            Ok(grant) => Some(Ok(grant)),
            Err(
                error @ (rusqlite::Error::InvalidQuery
                | rusqlite::Error::FromSqlConversionFailure(..)),
            ) => {
                tracing::warn!(
                    error = &error as &(dyn std::error::Error + 'static),
                    "an interrupted restore has no verifiable authorization"
                );
                None
            }
            Err(error) => Some(Err(error)),
        })
        .collect()
}

fn read_grant(row: &rusqlite::Row<'_>) -> rusqlite::Result<AcceptedRestore> {
    let grant: AcceptedRestore = text_column(row, 0, |text| serde_json::from_str(&text))?;
    let identity = grant.identity();
    if identity.session_id.text().as_str() != row.get::<_, String>(1)?
        || identity.key.as_str() != row.get::<_, String>(2)?
        || identity.digest.as_str() != row.get::<_, String>(3)?
    {
        return Err(rusqlite::Error::InvalidQuery);
    }
    Ok(grant)
}
