//! The payload store the tests write through: it keeps each write and answers its bytes back.

use std::sync::Mutex;

use futures::future::BoxFuture;
use sidekicks_contracts::artifacts::id::ArtifactId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::id::mint_uuid_v7;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_contracts::wire::text::{BoundedText, NonEmptyText};
use sidekicks_contracts::workflow::definition::item::WorkflowBinaryRef;
use sidekicks_contracts::workflow::run::id::WorkflowRunId;
use sidekicks_contracts::workflow::run::step::record::WorkflowStepKey;
use sidekicks_store::events::session::appender::SessionEventDraft;
use tokio::io::AsyncReadExt as _;
use tokio::sync::Notify;

use super::artifacts::{ArtifactSource, ArtifactStream, StepArtifact, StepPayloadSource};

use crate::engine::ports::{PortError, REFUSED_PORT_CALL, StepPayloadArtifacts};

/// A payload the test's store kept, with the artifact it was written as.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct KeptPayload {
    /// The session the payload was written in.
    pub(crate) session_id: SessionId,
    /// The run that owns the reference, even when the step was replayed.
    pub(crate) owner: WorkflowRunId,
    /// The step that wrote it.
    pub(crate) step: WorkflowStepKey,
    /// The bytes written.
    pub(crate) bytes: Vec<u8>,
    /// How many items they hold.
    pub(crate) item_count: u64,
    /// The artifact it was written as.
    pub(crate) artifact_id: ArtifactId,
}

/// A payload store that keeps what each write was given, or refuses every write past a count once
/// told to, or leaves every write past a count unanswered once told to until told to answer it,
/// reads each kept artifact's bytes back and keeps each artifact id it is asked to delete.
#[derive(Default)]
pub(crate) struct KeptPayloads {
    writes: Mutex<Vec<KeptPayload>>,
    deletes: Mutex<Vec<ArtifactId>>,
    /// How many writes it keeps in all before refusing the rest; `None` keeps every one.
    write_limit: Mutex<Option<usize>>,
    /// How many writes it answers in all before keeping the rest unanswered; `None` answers each.
    hold_limit: Mutex<Option<usize>>,
    /// Woken when a write is kept unanswered.
    held: Notify,
    /// Woken once for each write kept unanswered that is to be answered.
    released: Notify,
}

impl KeptPayloads {
    /// Every write, in order.
    pub(crate) fn writes(&self) -> Vec<KeptPayload> {
        self.writes
            .lock()
            .expect("the test's payloads lock")
            .clone()
    }

    /// Every artifact deleted, in order.
    pub(crate) fn deletes(&self) -> Vec<ArtifactId> {
        self.deletes
            .lock()
            .expect("the test's payloads lock")
            .clone()
    }

    /// Keeps `count` writes in all, those already kept among them, and refuses every one past them.
    pub(crate) fn refuse_writes_past(&self, count: usize) {
        *self.write_limit.lock().expect("the test's payloads lock") = Some(count);
    }

    /// Keeps each write past `count` in all, those already kept among them, and answers it only
    /// once released, as a store a stop cuts off, or a slow one, before its caller hears back.
    pub(crate) fn hold_writes_past(&self, count: usize) {
        *self.hold_limit.lock().expect("the test's payloads lock") = Some(count);
    }

    /// Waits until a write is kept unanswered.
    pub(crate) async fn held_write(&self) {
        self.held.notified().await;
    }

    /// Answers the write kept unanswered, and every later write at once.
    pub(crate) fn release_held_write(&self) {
        *self.hold_limit.lock().expect("the test's payloads lock") = None;
        self.released.notify_one();
    }
}

impl StepPayloadArtifacts for KeptPayloads {
    fn saved_outputs(
        &self,
        _connection: &rusqlite::Connection,
        _run_id: sidekicks_contracts::workflow::run::id::WorkflowRunId,
    ) -> rusqlite::Result<Vec<WorkflowBinaryRef>> {
        Ok(Vec::new())
    }

    fn post_files(
        &self,
        files: &mut [WorkflowBinaryRef],
        _session_id: SessionId,
    ) -> Vec<sidekicks_store::database::statement::WriteStatement> {
        assert_eq!(files, []);
        Vec::new()
    }

    fn open(
        &self,
        session_id: SessionId,
        artifact_id: ArtifactId,
    ) -> BoxFuture<'_, Result<ArtifactStream, PortError>> {
        let payload = self
            .writes()
            .into_iter()
            .find(|kept| kept.session_id == session_id && kept.artifact_id == artifact_id);
        Box::pin(async move {
            let bytes = payload.ok_or(REFUSED_PORT_CALL)?.bytes;
            Ok(ArtifactStream {
                size: bytes.len() as u64,
                reader: Box::new(std::io::Cursor::new(bytes)),
            })
        })
    }

    fn publish<'call>(
        &'call self,
        session_id: SessionId,
        step: &'call WorkflowStepKey,
        output: StepArtifact,
    ) -> BoxFuture<'call, Result<WorkflowBinaryRef, PortError>> {
        Box::pin(async move {
            let bytes = match output.source {
                ArtifactSource::Bytes(bytes) | ArtifactSource::Tab(bytes) => bytes,
                ArtifactSource::Stored(id) => self.read(&id).await?,
                ArtifactSource::Stream { mut reader, size } => {
                    let mut bytes = Vec::new();
                    reader.read_to_end(&mut bytes).await?;
                    if size.is_some_and(|size| size != bytes.len() as u64) {
                        return Err(REFUSED_PORT_CALL.into());
                    }
                    bytes
                }
            };
            let artifact_id = ArtifactId::try_from(mint_uuid_v7()).expect("a minted artifact id");
            let reference = WorkflowBinaryRef {
                artifact_id,
                mime_type: NonEmptyText::new(output.media_type).ok_or(REFUSED_PORT_CALL)?,
                file_name: BoundedText::new(output.name).ok_or(REFUSED_PORT_CALL)?,
                size: SafeInt::new(bytes.len() as u64).ok_or(REFUSED_PORT_CALL)?,
            };
            self.write(
                session_id,
                step,
                artifact_id,
                StepPayloadSource::Bytes(bytes),
                1,
                None,
            )
            .await?;
            Ok(reference)
        })
    }

    fn write<'call>(
        &'call self,
        session_id: SessionId,
        step: &'call WorkflowStepKey,
        artifact_id: ArtifactId,
        source: StepPayloadSource,
        item_count: u64,
        _on_start: Option<&'call mut Vec<SessionEventDraft>>,
    ) -> BoxFuture<'call, Result<(), PortError>> {
        let limit = *self.write_limit.lock().expect("the test's payloads lock");
        let hold = *self.hold_limit.lock().expect("the test's payloads lock");
        let mut writes = self.writes.lock().expect("the test's payloads lock");
        if limit.is_some_and(|limit| writes.len() >= limit) {
            return Box::pin(async { Err(REFUSED_PORT_CALL.into()) });
        }
        let (bytes, owner) = match source {
            StepPayloadSource::Bytes(bytes) => (bytes, step.workflow_run_id),
            StepPayloadSource::Reused {
                session_id,
                artifact_id,
                owner,
            } => {
                let Some(original) = writes
                    .iter()
                    .find(|kept| kept.artifact_id == artifact_id && kept.session_id == session_id)
                else {
                    return Box::pin(async { Err(REFUSED_PORT_CALL.into()) });
                };
                (original.bytes.clone(), owner)
            }
        };
        writes.push(KeptPayload {
            session_id,
            owner,
            step: step.clone(),
            bytes,
            item_count,
            artifact_id,
        });
        if hold.is_some_and(|hold| writes.len() > hold) {
            self.held.notify_one();
            return Box::pin(async {
                self.released.notified().await;
                Ok(())
            });
        }
        Box::pin(async { Ok(()) })
    }

    fn read<'call>(
        &'call self,
        artifact_id: &'call ArtifactId,
    ) -> BoxFuture<'call, Result<Vec<u8>, PortError>> {
        let writes = self.writes.lock().expect("the test's payloads lock");
        let bytes = writes
            .iter()
            .find(|kept| kept.artifact_id == *artifact_id)
            .map(|kept| kept.bytes.clone());
        Box::pin(async move { bytes.ok_or_else(|| REFUSED_PORT_CALL.into()) })
    }

    fn delete<'call>(
        &'call self,
        artifact_id: &'call ArtifactId,
        _owner: Option<WorkflowRunId>,
    ) -> BoxFuture<'call, Result<(), PortError>> {
        self.deletes
            .lock()
            .expect("the test's payloads lock")
            .push(*artifact_id);
        Box::pin(async { Ok(()) })
    }
}
