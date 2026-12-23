//! A session's conversation resumed in place on its service, after the service crashed or its
//! connection came back, or once it left the old service for a new build: the resume sent with
//! every setting the record holds, its history read back, and the record moved onto it.

use std::sync::Arc;

use sidekicks_contracts::provider::driver::runtime_binding::RuntimeBindingId;
use sidekicks_contracts::run::id::RunId;
use sidekicks_provider::runtime_binding::resume::ResumeFunctionLegs;

use super::adoption::answer_codex_resumed_turns;
use super::resumed_thread::{
    CodexResumedThread, ContinuationSettings, prepare_adoption, read_resumed_thread,
};
use super::{
    CodexInPlaceOutcome, CodexInPlaceResume, CodexSessionEstablishment, compose_failed_resume,
};
use crate::exec_relay::session_environments::{SessionEnvironment, add_codex_session_environment};
use crate::notification_routing::CodexRoutedFrames;
use crate::service::supervisor::CodexService;
use crate::session::calls::CodexSessionTask;
use crate::session::errors::CodexError;
use crate::session::slots::let_go_codex_thread;
use crate::session::state::CodexSessionRecord;
use crate::thread::settings::CodexThreadSettings;
use crate::thread::settings::tool_servers::CodexDaemonToolServers;
use crate::transport::diagnostics::CodexTransportDiagnostic;

// Staged across retries. Installation follows the last check that can fail.
struct PreparedResume {
    resumed: CodexResumedThread,
    settings: CodexThreadSettings,
    tool_servers: Option<CodexDaemonToolServers>,
}

impl CodexSessionEstablishment {
    /// Resumes the session's conversation on `service` in place, on the session's task: after its
    /// service crashed or its connection came back, or once it left the old service for a new
    /// build. The resume carries the settings the record holds now, under `binding_id`, which the
    /// caller minted and opened, the resumed conversation reporting on `function_legs`' status
    /// sink, and the conversation's turns come back with the result, so a caller can end the ones
    /// that ended unseen. A resume refused while another runtime still writes the conversation is
    /// tried again each time `writer_left` answers `true`. Every failure answers `Failed`,
    /// reported.
    pub(crate) async fn resume_in_place<WriterLeft>(
        &self,
        task: &mut CodexSessionTask<'_>,
        service: Arc<CodexService>,
        binding_id: RuntimeBindingId,
        function_legs: ResumeFunctionLegs,
        should_continue: bool,
        mut writer_left: impl FnMut() -> WriterLeft,
    ) -> CodexInPlaceResume
    where
        WriterLeft: Future<Output = bool>,
    {
        // Stage both once for all writer retries. Frames wait on the session's task until adoption.
        let resumed = async {
            let mut settings = task
                .record
                .fresh_thread_settings(&self.dependencies.services)
                .await?;
            settings.skill_pack = service.load_skill_pack(task.record.session_id).await?;
            let tool_servers = self
                .open_tool_servers(
                    &service,
                    task.record.session_id,
                    task.record.callback_tools(),
                )
                .await?;
            if let Some(servers) = &tool_servers {
                servers
                    .callback_tools
                    .proxy
                    .set_status(function_legs.on_mcp_server_status.clone());
            }
            crate::hooks::agents::prepare(
                &mut settings,
                &service,
                task.record.session_id,
                &task.record.provider_account_id,
                tool_servers.as_ref(),
            )
            .await?;
            loop {
                match self
                    .resume_thread(task.record, &settings, &service, tool_servers.as_ref())
                    .await
                {
                    Err(error) if error.is_active_writer_refusal() && writer_left().await => {}
                    Ok(resumed) => {
                        break Ok(PreparedResume {
                            resumed,
                            settings,
                            tool_servers,
                        });
                    }
                    Err(error) => {
                        if let Some(tool_servers) = tool_servers {
                            tool_servers.rollback();
                        }
                        break Err(error);
                    }
                }
            }
        }
        .await;
        match self
            .adopt_resumed_thread(
                task,
                Arc::clone(&service),
                binding_id,
                function_legs,
                should_continue,
                resumed,
            )
            .await
        {
            Ok(resumed) => resumed,
            Err(error) => {
                let is_service_lost = service.connection().is_err() || error.is_connection_closed();
                let result = compose_failed_resume(Some(&service), &error).await;
                CodexTransportDiagnostic::ConversationResumeFailed {
                    thread_id: task.record.thread_id.clone(),
                    error: Box::new(error),
                }
                .report();
                CodexInPlaceResume {
                    outcome: CodexInPlaceOutcome {
                        result,
                        is_service_lost,
                    },
                    listed_turns: Vec::new(),
                    status: None,
                    routed: CodexRoutedFrames::default(),
                }
            }
        }
    }

    // Install the new binding and rebase its usage only after Codex confirms its settings.
    async fn adopt_resumed_thread(
        &self,
        task: &mut CodexSessionTask<'_>,
        service: Arc<CodexService>,
        binding_id: RuntimeBindingId,
        function_legs: ResumeFunctionLegs,
        should_continue: bool,
        prepared: Result<PreparedResume, CodexError>,
    ) -> Result<CodexInPlaceResume, CodexError> {
        let PreparedResume {
            mut resumed,
            settings,
            tool_servers,
        } = prepared?;
        let runs = answer_codex_resumed_turns(
            resumed.status,
            &resumed.listed_turns,
            group_turns_by_run(&task.record.active_turns),
        );
        let continuation = (resumed.was_held && should_continue).then_some(ContinuationSettings {
            settings: &settings,
            services: &self.dependencies.services,
            tool_servers: tool_servers.as_ref(),
        });
        let adopted = prepare_adoption(
            task.record,
            &service,
            &resumed,
            &binding_id,
            runs,
            continuation,
        )
        .await;
        let (result, fork) = match adopted {
            Ok(adopted) => adopted,
            Err(error) => {
                if !resumed.was_held {
                    let_go_codex_thread(&service, &task.record.thread_id).await;
                }
                if let Some(tool_servers) = tool_servers {
                    tool_servers.rollback();
                }
                return Err(error);
            }
        };
        let record = &mut *task.record;
        if fork.is_none()
            && let Some(hooks) = &settings.agent_hooks
        {
            hooks.bind_lead(&record.thread_id);
        }
        record.thread_settings = settings;
        record.has_daemon_hook_rows = resumed.has_daemon_hook_rows;
        record.service = service;
        record.daemon_tool_servers = tool_servers;
        let retired = record.binding_id.replace(binding_id);
        record.end_mcp_server_status_leg();
        record.on_mcp_server_status = function_legs.on_mcp_server_status;
        if let Some(proxy) = record.mcp_proxy() {
            proxy.set_status(record.on_mcp_server_status.clone());
            proxy.report_bindings();
        }
        // An `Allow once` held on the retired binding's blocks can be pressed again.
        if let (Some(retired), Some(denials)) = (retired, self.dependencies.reviewer_denials.port())
        {
            denials.release_held_presses(&retired);
        }
        record.turn_boundaries = resumed
            .listed_turns
            .iter()
            .map(|listed| listed.id.clone())
            .collect();
        record.daybreak_enabled = resumed.daybreak_enabled;
        record.declared_output_speed = resumed.declared_output_speed;
        record.reasoning_effort = resumed.reasoning_effort;
        record.note_resumed_profile(resumed.profile_fallback.take(), resumed.was_held);
        record.thread_paths = resumed.thread_paths;
        self.record_service_process(record.session_id, &record.service);
        self.dependencies
            .provider_commands
            .discard_listing(record.session_id);
        let delivery = &self.dependencies.delivery;
        let routed = if let Some(fork) = fork {
            let previous = fork.install(record).await;
            let thread_id = record.thread_id.clone();
            task.routing
                .move_session_thread(delivery, record, thread_id, &previous)
                .await
        } else {
            let thread_id = record.thread_id.clone();
            task.routing
                .rebind_session_thread(delivery, record, thread_id)
                .await
        };
        Ok(CodexInPlaceResume {
            outcome: CodexInPlaceOutcome {
                result,
                is_service_lost: false,
            },
            listed_turns: resumed.listed_turns,
            status: resumed.status,
            routed,
        })
    }

    // `thread/resume` with every setting the record holds, the session's environment added first
    // where the service has not had it since its start, so a turn it still runs reaches the relay
    // again, then the turn history read back page by page. A reply naming another conversation
    // fails: Codex started a replacement.
    async fn resume_thread(
        &self,
        record: &CodexSessionRecord,
        settings: &CodexThreadSettings,
        service: &CodexService,
        tool_servers: Option<&CodexDaemonToolServers>,
    ) -> Result<CodexResumedThread, CodexError> {
        let connection = service.connection()?;
        add_codex_session_environment(
            service,
            &connection,
            SessionEnvironment::conversation(
                record.session_id,
                record.thread_settings.agent.as_deref(),
            ),
        )
        .await?;
        let _claim = service.begin_thread_claim();
        let was_held = service
            .threads_of(&record.session_id)
            .contains(&record.thread_id);
        let kind = if was_held {
            super::ResumeKind::Held
        } else {
            super::ResumeKind::Cold
        };
        let accepted = Self::request_resume_with_settings(
            &self.dependencies.services,
            record,
            settings,
            service,
            &connection,
            tool_servers,
            kind,
        )
        .await?;
        // Registered before the history read, so the thread's frames reach the session from now.
        service.register_thread(record.thread_id.clone(), record.session_id);
        match read_resumed_thread(record, &connection, accepted, was_held).await {
            Ok(resumed) => Ok(resumed),
            Err(error) => {
                if !was_held {
                    let_go_codex_thread(service, &record.thread_id).await;
                }
                Err(error)
            }
        }
    }
}

// Each run of `turns`, live turns with their runs, with its turns' ids, in the order the runs
// first appear.
fn group_turns_by_run(turns: &[(String, RunId)]) -> Vec<(RunId, Vec<&str>)> {
    let mut grouped: Vec<(RunId, Vec<&str>)> = Vec::new();
    for (turn_id, run_id) in turns {
        match grouped
            .iter_mut()
            .find(|(grouped_run, _)| grouped_run == run_id)
        {
            Some((_, turn_ids)) => turn_ids.push(turn_id),
            None => grouped.push((*run_id, vec![turn_id])),
        }
    }
    grouped
}
