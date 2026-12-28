//! Opening a shell: one open per key, the session's checks, the orphan registry's record around
//! the terminal's start, and the shell's record whether or not its terminal started.

use std::collections::HashSet;
use std::error::Error;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use futures::future::BoxFuture;
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::place::Place;
use sidekicks_contracts::provider::driver::runtime_binding::RuntimeBindingId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::session::methods::SessionShape;
use sidekicks_contracts::terminal::{
    TerminalId, TerminalOpenRequest, TerminalOpenResponse, TerminalShellStatus,
    TerminalStartFailure,
};
use sidekicks_contracts::wire::id::mint_uuid_v7;
use sidekicks_ipc::not_found::session::session_not_found;
use sidekicks_ipc::registry::{HandlerContext, HandlerError};
use sidekicks_platforms::{PathRules, ShellLaunchFailure};
use sidekicks_provider::cloud::terminal::{
    CloudTerminal, OpenConversation, ProviderTerminal, handoff_refused,
};
use sidekicks_provider::driver::child_records::DaemonChildRecords as _;
use sidekicks_provider::process_registry::TerminalWriter;
use sidekicks_provider::run::posture::SharedShellAccess;
use sidekicks_provider::spawn_environment::SessionEnvironment;
use sidekicks_terminal::SpawnedTerminal;
use sidekicks_terminal::TerminalError;
use sidekicks_terminal::wsl::PtyStream;
use sidekicks_workspace::folder::canonical_path::folder_key_with_spawner;
use tokio::sync::watch;

use crate::integration::injection::{ShellMarkNonce, discard_mark_nonce_file, mint_mark_nonce};
use crate::list::ShellListFollowers;
use crate::output::screen::ShellScreenListener;
use crate::output::stream::ShellOutputEnd;
use crate::output::stream::ShellOutputSource as _;
use crate::record::{ShellOpenKey, ShellOrigin, ShellRecord};
use crate::refusals::chat_unsupported;
use crate::sandbox::{Sandbox, SandboxStartError};
use crate::start::{
    INITIAL_SHELL_SIZE, ShellInspection, ShellStartInput, inspect_shell, plan_shell_start,
    read_program,
};
use crate::table::output::drain_output;
use crate::table::{ShellTable, TableShared, log_failure};

/// The daemon keeps admission through release, writer reservation and startup.
pub(super) type ContinueInTerminal = Arc<
    dyn Fn(
            SessionId,
            RuntimeBindingId,
            PathBuf,
            OpenConversation,
        ) -> BoxFuture<'static, Result<(), HandlerError>>
        + Send
        + Sync,
>;

enum Launch {
    Local {
        request: Box<sidekicks_terminal::SpawnRequest>,
        marks: ShellMarkNonce,
        spawn_nonce: String,
    },
    Attached {
        nonce: String,
        stream: PtyStream,
        rules: PathRules,
    },
}

impl ShellTable {
    /// An accepted open is already a writer, including before the PTY has a process id.
    pub fn occupies_session(&self, session_id: &SessionId) -> bool {
        self.shared
            .lock_sessions()
            .get(session_id)
            .is_some_and(|session| {
                !session.opening.is_empty()
                    || session
                        .shells
                        .values()
                        .any(|shell| matches!(shell.status(), TerminalShellStatus::Running {}))
            })
    }

    /// Subscribe before reading occupancy, so a final shell exit cannot be missed.
    pub fn activity(&self) -> watch::Receiver<()> {
        self.shared.activity.subscribe()
    }

    /// A conversation transfer is only available on the device hosting this session.
    /// Refuses another device, even if it can open a regular shell.
    pub fn require_host(
        &self,
        context: &HandlerContext,
        method: &'static str,
    ) -> Result<(), HandlerError> {
        if !context.called_on_this_machine(method, &self.shared.deps.machine_device_id)? {
            return Err(handoff_refused());
        }
        Ok(())
    }

    /// Starts one shell per key or takes an explicit provider handoff. Automatic
    /// opens share a tab, including a failed start with its cause.
    pub async fn open(
        &self,
        request: TerminalOpenRequest,
    ) -> Result<TerminalOpenResponse, HandlerError> {
        self.open_for(request, None, None).await
    }

    /// Reserving a key admits a visible tab. The accepted open owns every
    /// subsequent startup step and cleanup, even if the command is withdrawn.
    pub(super) async fn open_for(
        &self,
        request: TerminalOpenRequest,
        sandbox: Option<Sandbox>,
        access: Option<&SharedShellAccess>,
    ) -> Result<TerminalOpenResponse, HandlerError> {
        let session_id = request.session_id;
        let automatic = request.ended_on_arrival.is_some();
        let handoff = request.resume_binding_id.is_some();
        if (automatic && handoff)
            || ((automatic || handoff) && (sandbox.is_some() || access.is_some()))
        {
            return Err(handoff_refused());
        }
        let ended = request
            .ended_on_arrival
            .as_ref()
            .map(|tabs| tabs.as_slice().iter().collect::<HashSet<_>>());
        let key = ShellOpenKey {
            resume_binding_id: request.resume_binding_id,
            client_idempotency_key: request.client_idempotency_key,
            sandbox: sandbox.as_ref().map(|sandbox| sandbox.owner.clone()),
        };
        let (opening, open_sequence) = loop {
            let mut waiting = {
                let mut sessions = self.shared.lock_sessions();
                let session = self.shared.session_of(&mut sessions, &session_id);
                if session.close_holds > 0 {
                    return Err(session_not_found(&session_id).into());
                }
                if let Some(shell) = session
                    .shells
                    .values()
                    .find(|shell| shell.key == key && !shell.is_removed())
                {
                    return Ok(TerminalOpenResponse {
                        terminal_id: shell.terminal_id.clone(),
                    });
                }
                // The order contains just this session's visible tabs. Ignore an id from
                // the opening list only while that same tab really is ended. Another
                // pane may already have started a shell that failed or exited immediately.
                if let Some(ended) = &ended
                    && let Some(id) = session.order.iter().find(|id| {
                        session.shells.get(*id).is_some_and(|shell| {
                            !ended.contains(*id)
                                || matches!(shell.status(), TerminalShellStatus::Running {})
                        })
                    })
                {
                    return Ok(TerminalOpenResponse {
                        terminal_id: id.clone(),
                    });
                }
                let waiting = if automatic {
                    session.opening.values().next()
                } else {
                    session.opening.get(&key)
                };
                if let Some(waiting) = waiting {
                    waiting.clone()
                } else {
                    let (opening, waiting) = watch::channel(());
                    let reserve = || session.opening.insert(key.clone(), waiting);
                    if let Some(access) = access {
                        access.admit(reserve).ok_or(HandlerError::Canceled)?;
                    } else {
                        reserve();
                    }
                    session.list.note_activity();
                    break (opening, self.shared.next_sequence());
                }
            };
            // The open under way never sends; its sender drops once it settles.
            while waiting.changed().await.is_ok() {}
        };
        // Once admitted the open owns its key and cleanup, even if the connection disappears.
        let table = Arc::clone(&self.shared);
        self.shared
            .deps
            .runtime
            .spawn(async move {
                let started = table
                    .start_shell(
                        &session_id,
                        key.clone(),
                        sandbox.as_ref(),
                        open_sequence,
                        None,
                    )
                    .await;
                {
                    let mut sessions = table.lock_sessions();
                    if let Some(session) = sessions.get_mut(&session_id) {
                        session.opening.remove(&key);
                        session.list.note_activity();
                    }
                }
                drop(opening);
                table.forget_if_idle(&session_id);
                started
            })
            .await
            .map_err(|error| HandlerError::Internal(Box::new(error)))?
    }
}

impl TableShared {
    pub(super) async fn start_shell(
        self: &Arc<Self>,
        session_id: &SessionId,
        key: ShellOpenKey,
        sandbox: Option<&Sandbox>,
        open_sequence: u64,
        restored: Option<super::restart::SavedTab>,
    ) -> Result<TerminalOpenResponse, HandlerError> {
        self.refuse_if_closing(session_id)?;
        let terminal_id =
            TerminalId::new(mint_uuid_v7().to_string()).expect("a minted UUID is a terminal id");
        if let Some(binding) = key.resume_binding_id.clone() {
            return self
                .start_conversation(*session_id, terminal_id, key, binding, open_sequence)
                .await;
        }
        let mut program = None;
        let (mut origin, history) = match restored {
            Some(tab) => tab.into_launch(),
            None => (
                ShellOrigin {
                    folder: PathBuf::new(),
                    place: None,
                    size: INITIAL_SHELL_SIZE,
                    restored_tab_id: None,
                },
                bytes::Bytes::new(),
            ),
        };
        let launch = match self
            .prepare_launch(
                session_id,
                &terminal_id,
                open_sequence,
                &mut program,
                &mut origin,
                sandbox,
            )
            .await
        {
            Err(HandlerError::Refused(refusal))
                if matches!(
                    refusal.code,
                    RefusalCode::SessionNotFound
                        | RefusalCode::TerminalChatUnsupported
                        | RefusalCode::SessionChangeRefused
                ) =>
            {
                return Err(HandlerError::Refused(refusal));
            }
            result => result,
        };
        let program = match program {
            Some(program) => program,
            None => read_program().await.program,
        };
        let title = Path::new(&program).file_name().map_or_else(
            || program.clone(),
            |name| name.to_string_lossy().into_owned(),
        );
        let list = self
            .session_of(&mut self.lock_sessions(), session_id)
            .list
            .clone();
        let record = ShellRecord::new(
            *session_id,
            terminal_id.clone(),
            key,
            title,
            origin,
            Arc::clone(&self.record_deps),
            list.clone(),
        );
        match launch {
            Ok(launch) => self.launch_shell(&record, list, launch, history).await,
            Err(HandlerError::Internal(error)) => record_failure(&record, error.as_ref()),
            Err(error @ (HandlerError::Canceled | HandlerError::Refused(_))) => {
                record_failure(&record, &error);
            }
        }
        self.publish_shell(&record)
    }

    fn publish_shell(
        self: &Arc<Self>,
        record: &Arc<ShellRecord>,
    ) -> Result<TerminalOpenResponse, HandlerError> {
        let session_id = &record.session_id;
        let terminal_id = record.terminal_id.clone();
        let is_closing = {
            let mut sessions = self.lock_sessions();
            let session = self.session_of(&mut sessions, session_id);
            session
                .shells
                .insert(terminal_id.clone(), Arc::clone(record));
            session.order.push(terminal_id.clone());
            session.list.mark_changed();
            session.close_holds > 0
        };
        if is_closing {
            // The session's deletion began while the shell started; it waited for this open, so it
            // ends the shell with the rest.
            return Err(session_not_found(session_id).into());
        }
        Ok(TerminalOpenResponse { terminal_id })
    }

    async fn start_conversation(
        self: &Arc<Self>,
        session_id: SessionId,
        terminal_id: TerminalId,
        key: ShellOpenKey,
        binding: RuntimeBindingId,
        open_sequence: u64,
    ) -> Result<TerminalOpenResponse, HandlerError> {
        let start = self
            .deps
            .continue_in_terminal
            .as_ref()
            .ok_or_else(handoff_refused)?;
        let (working, folder) = loop {
            let working = (self.deps.read_working_folder)(session_id).await?;
            if working.shape == SessionShape::Chat {
                return Err(chat_unsupported(&session_id).into());
            }
            let folder = working.working_folder.clone().ok_or_else(handoff_refused)?;
            if !self
                .wait_for_folder_hold(
                    &session_id,
                    &folder,
                    working.place.as_ref(),
                    open_sequence,
                    true,
                )
                .await?
            {
                break (working, folder);
            }
        };
        let table = Arc::clone(self);
        let launch_folder = folder.clone();
        let id = terminal_id.clone();
        let open: OpenConversation = Box::new(move |program, writer| {
            Box::pin(async move {
                let place = match &working.place {
                    Some(Place::Wsl(place)) => Some(place),
                    _ => None,
                };
                if program.distribution() != place
                    || (table.deps.read_working_folder)(session_id).await? != working
                {
                    return Err(handoff_refused());
                }
                table.refuse_if_closing(&session_id)?;
                let list = table
                    .session_of(&mut table.lock_sessions(), &session_id)
                    .list
                    .clone();
                let record = ShellRecord::new(
                    session_id,
                    id,
                    key,
                    program.title.clone(),
                    ShellOrigin {
                        folder,
                        place: working.place,
                        size: INITIAL_SHELL_SIZE,
                        restored_tab_id: None,
                    },
                    Arc::clone(&table.record_deps),
                    list,
                );
                table.launch_conversation(&record, program, writer).await?;
                table.publish_shell(&record)?;
                Ok(())
            })
        });
        start(session_id, binding, launch_folder, open)
            .await
            .map_err(|error| match error {
                HandlerError::Canceled => HandlerError::Canceled,
                HandlerError::Refused(refusal)
                    if matches!(
                        refusal.code,
                        RefusalCode::SessionNotFound | RefusalCode::SessionChangeRefused
                    ) =>
                {
                    HandlerError::Refused(refusal)
                }
                HandlerError::Refused(_) | HandlerError::Internal(_) => handoff_refused(),
            })?;
        Ok(TerminalOpenResponse { terminal_id })
    }

    async fn launch_conversation(
        self: &Arc<Self>,
        record: &Arc<ShellRecord>,
        mut program: ProviderTerminal,
        writer: TerminalWriter,
    ) -> Result<(), HandlerError> {
        let settings = (self.deps.read_shell_settings)(record.session_id).await?;
        let (rules, nonce) = if program.distribution().is_some() {
            (PathRules::Posix, None)
        } else {
            (
                PathRules::NATIVE,
                Some(
                    self.deps
                        .orphan_guard
                        .prepare_spawn()
                        .await
                        .map_err(HandlerError::Internal)?,
                ),
            )
        };
        let owner = CloudTerminal {
            terminals: Arc::clone(&self.deps.terminals),
            shell_start: self.deps.shell_mode.clone(),
        };
        let started = async {
            let environment = std::mem::take(program.environment());
            *program.environment() = crate::start::terminal_environment(
                environment,
                rules,
                settings.is_screen_reader_mode_on,
                &self.deps.screen_reader_environment_names,
                &self.deps.release_version,
                nonce.as_deref(),
            )
            .await
            .map_err(internal)?;
            self.refuse_if_closing(&record.session_id)?;
            program
                .spawn(
                    &owner,
                    Some(record.terminal_id.clone()),
                    INITIAL_SHELL_SIZE.rows,
                    INITIAL_SHELL_SIZE.columns,
                    |answers| record.listen(answers),
                )
                .await
                .map_err(internal)
        }
        .await;
        let (spawned, _) = match started {
            Ok(started) => started,
            Err(error) => {
                if let Some(nonce) = nonce {
                    self.deps.orphan_guard.retire(&nonce).await;
                }
                return Err(error);
            }
        };
        // Native consent prompts can precede registration. Let the person see
        // and answer them while the exact PTY keeps the desktop from writing.
        let exited = spawned.output.child_exited();
        self.deps.runtime.spawn(async move {
            exited.await;
            drop(writer);
        });
        self.observe_start(record, spawned, None, nonce).await;
        Ok(())
    }

    // A move may have changed the session's folder or its place. Read both again after the hold.
    async fn prepare_launch(
        self: &Arc<Self>,
        session_id: &SessionId,
        terminal_id: &TerminalId,
        open_sequence: u64,
        program: &mut Option<String>,
        origin: &mut ShellOrigin,
        sandbox: Option<&Sandbox>,
    ) -> Result<Launch, HandlerError> {
        let place = loop {
            let mut working = (self.deps.read_working_folder)(*session_id).await?;
            if working.shape == SessionShape::Chat {
                return Err(chat_unsupported(session_id).into());
            }
            if origin.restored_tab_id.is_some() {
                // Never reinterpret a saved path in a different distribution or on the host.
                if working.place != origin.place || working.working_folder.is_none() {
                    return Err(session_not_found(session_id).into());
                }
                working.working_folder = Some(origin.folder.clone());
            }
            let inspection = match &working.place {
                Some(Place::Wsl(place)) => crate::wsl::inspect(
                    self.deps.terminals.spawner(),
                    place,
                    working.working_folder.clone(),
                )
                .await
                .map_err(internal)?,
                Some(Place::Windows(_)) | None => {
                    inspect_shell(working.working_folder.as_deref()).await
                }
            };
            let ShellInspection {
                program: path,
                failure,
            } = inspection;
            *program = Some(path);
            // A folder may appear missing between the move and the session's new path.
            // Wait for that move before deciding whether the failed read ends this tab.
            if let Some(path) = &working.working_folder
                && self
                    .wait_for_folder_hold(
                        session_id,
                        path,
                        working.place.as_ref(),
                        open_sequence,
                        false,
                    )
                    .await?
            {
                continue;
            }
            if let Some(error) = failure {
                return Err(internal(error));
            }
            origin.folder = working.working_folder.expect("the inspected folder exists");
            origin.place.clone_from(&working.place);
            break working.place;
        };
        let folder = &mut origin.folder;
        let program = program.as_deref().expect("the account's program was read");
        let settings = (self.deps.read_shell_settings)(*session_id).await?;
        if let Some(sandbox) = sandbox {
            let rules = if matches!(&place, Some(Place::Wsl(_))) {
                PathRules::Posix
            } else {
                PathRules::NATIVE
            };
            let key =
                folder_key_with_spawner(self.deps.terminals.spawner(), place.as_ref(), folder)
                    .await
                    .map_err(|error| internal(ShellLaunchFailure::folder(&error)))?;
            let (nonce, stream) = sandbox
                .open(&self.deps, &settings, place, folder, program)
                .await
                .map_err(internal)?;
            *folder = key;
            return Ok(Launch::Attached {
                nonce,
                stream,
                rules,
            });
        }
        if let Some(Place::Wsl(place)) = place {
            let (nonce, stream) = crate::wsl::open(
                &self.deps,
                &settings,
                &place,
                folder,
                terminal_id.clone(),
                program,
                origin.size,
            )
            .await
            .map_err(internal)?;
            return Ok(Launch::Attached {
                nonce,
                stream: stream.into(),
                rules: PathRules::Posix,
            });
        }
        let spawn_nonce = self
            .deps
            .orphan_guard
            .prepare_spawn()
            .await
            .map_err(HandlerError::Internal)?;
        let marks = match mint_mark_nonce(&self.deps.startup_folders).await {
            Ok(marks) => marks,
            Err(error) => {
                self.deps.orphan_guard.retire(&spawn_nonce).await;
                return Err(internal(error));
            }
        };
        let request = plan_shell_start(ShellStartInput {
            size: origin.size,
            program,
            environment: SessionEnvironment {
                base: &self.deps.base_environment.snapshot(),
                every_project_rows: &settings.every_project_rows,
                project_rows: &settings.project_rows,
                reserved_names: &self.deps.reserved_names,
                rules: PathRules::NATIVE,
            },
            is_screen_reader_mode_on: settings.is_screen_reader_mode_on,
            screen_reader_environment_names: &self.deps.screen_reader_environment_names,
            startup_folders: &self.deps.startup_folders,
            folder,
            spawn_nonce: &spawn_nonce,
            mark_nonce: &marks,
            shell_mode: self.deps.shell_mode.clone(),
            release_version: &self.deps.release_version,
        })
        .await;
        match request {
            Ok(request) => Ok(Launch::Local {
                request: Box::new(request),
                marks,
                spawn_nonce,
            }),
            Err(error) => {
                discard_unread_nonce(&marks).await;
                self.deps.orphan_guard.retire(&spawn_nonce).await;
                Err(internal(error))
            }
        }
    }

    async fn launch_shell(
        self: &Arc<Self>,
        record: &Arc<ShellRecord>,
        list: ShellListFollowers,
        launch: Launch,
        history: bytes::Bytes,
    ) {
        let listening = Arc::clone(record);
        let listen = move |answers| listening.listen(answers);
        let (spawned, mark_nonce, spawn_nonce) = match launch {
            Launch::Local {
                request,
                marks,
                spawn_nonce,
            } => {
                let filter = record
                    .marks
                    .mark_filter(&marks.nonce, list)
                    .with_history(history);
                let started = self.deps.terminals.spawn(*request, listen, filter).await;
                (started, Some(marks), Some(spawn_nonce))
            }
            Launch::Attached {
                nonce,
                stream,
                rules,
            } => {
                let filter = record.marks.mark_filter(&nonce, list).with_history(history);
                let size = record.size();
                let started = self.deps.terminals.attach(
                    stream,
                    rules,
                    size.rows,
                    size.columns,
                    listen,
                    filter,
                );
                (started, None, None)
            }
        };
        match spawned {
            Ok(spawned) => {
                self.observe_start(record, spawned, mark_nonce, spawn_nonce)
                    .await;
            }
            Err(error) => {
                if let Some(mark_nonce) = mark_nonce {
                    discard_unread_nonce(&mark_nonce).await;
                }
                if let Some(spawn_nonce) = spawn_nonce {
                    self.deps.orphan_guard.retire(&spawn_nonce).await;
                }
                record_failure(record, &error);
            }
        }
    }

    async fn observe_start(
        self: &Arc<Self>,
        record: &Arc<ShellRecord>,
        spawned: SpawnedTerminal<ShellScreenListener>,
        mark_nonce: Option<ShellMarkNonce>,
        spawn_nonce: Option<String>,
    ) {
        record.record_started(
            spawned.handle,
            spawned.screen,
            mark_nonce,
            spawn_nonce.clone(),
        );
        if let (Some(process_id), Some(spawn_nonce)) = (spawned.process_id, spawn_nonce) {
            self.record_child(record, &spawn_nonce, process_id).await;
        }
        if record.handle().is_some() {
            self.deps.runtime.spawn(drain_output(
                Arc::downgrade(self),
                Arc::clone(record),
                spawned.output,
            ));
        }
    }

    // Refuses an open while the session is being deleted.
    fn refuse_if_closing(&self, session_id: &SessionId) -> Result<(), HandlerError> {
        let is_closing = self
            .lock_sessions()
            .get(session_id)
            .is_some_and(|session| session.close_holds > 0);
        if is_closing {
            return Err(session_not_found(session_id).into());
        }
        Ok(())
    }

    // Records the started child in the orphan registry; one that cannot be recorded is ended, so
    // no child runs unrecorded, and its shell reads as one that did not start.
    async fn record_child(
        self: &Arc<Self>,
        record: &Arc<ShellRecord>,
        spawn_nonce: &str,
        process_id: u32,
    ) {
        let Err(error) = self
            .deps
            .orphan_guard
            .complete_spawn(spawn_nonce, process_id)
            .await
        else {
            return;
        };
        record_failure(record, error.as_ref());
        if let Err(error) = self.finish_shell(record, ShellOutputEnd::DidNotStart).await {
            log_failure(record, "could not close its unrecorded child", &error);
        }
    }
}

fn internal(error: impl Error + Send + Sync + 'static) -> HandlerError {
    HandlerError::Internal(Box::new(error))
}

fn record_failure(record: &ShellRecord, error: &(dyn Error + 'static)) {
    let cause = if let Some(SandboxStartError::Launch(cause)) = error.downcast_ref() {
        cause.clone()
    } else if matches!(
        error.downcast_ref::<TerminalError>(),
        Some(TerminalError::Draining)
    ) {
        TerminalStartFailure::ServiceStopping {}
    } else {
        ShellLaunchFailure::from_error(error).cause
    };
    tracing::warn!(
        session_id = %record.session_id,
        terminal = record.terminal_id.as_str(),
        ?cause,
        error,
        "a terminal could not start"
    );
    record.record_did_not_start(cause);
}

/// Removes a nonce file a shell has read or never will, logging a failure.
pub(super) async fn discard_unread_nonce(mark_nonce: &ShellMarkNonce) {
    if let Err(error) = discard_mark_nonce_file(mark_nonce).await {
        tracing::warn!(
            error = &error as &(dyn Error + 'static),
            "a shell's nonce file could not be removed"
        );
    }
}
