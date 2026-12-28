//! Direct retry of an idle V1 helper. Its parent supplies durable lineage, never
//! a substitute input target or a fabricated active run.

use std::path::Path;

use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::subagent::SubagentId;
use sidekicks_provider::driver::error_causes::session_process_unavailable;
use sidekicks_provider::driver::session_control::SubagentPolicy;
use sidekicks_provider::run::delivery::HelperApproval;

use super::CodexHelperStart;
use crate::app_server_protocol::TURN_START_METHOD;
use crate::delivery::frames::CodexFrameDelivery;
use crate::delivery::memory::CodexChildRun;
use crate::service::supervisor::routing::CodexMultiAgentVersion;
use crate::session::controls::IdleConversation;
use crate::session::errors::CodexError;
use crate::session::establishment::helpers::bind_codex_helper_run;
use crate::session::helper_roles::effective_role;
use crate::session::slots::no_live_session_refusal;
use crate::session::state::CodexSessionRecord;
use crate::thread::view::CodexThreadReading;

impl CodexFrameDelivery {
    /// Neither a discussion nor an approval may take another input's turn.
    pub(super) fn direct_recipient<'a>(
        &self,
        record: &'a CodexSessionRecord,
        thread: &str,
    ) -> Option<&'a CodexChildRun> {
        let delivery = &record.delivery;
        let resting = delivery.resting_helper_by_thread_id.get(thread)?;
        let stops = &self.dependencies.stopped_helpers;
        (resting.multi_agent_version == CodexMultiAgentVersion::V1
            && !delivery.helper_message_by_thread_id.contains_key(thread)
            && !delivery.child_run_by_thread_id.contains_key(thread)
            && !delivery.waiting_helper_thread_ids.contains(thread)
            && !stops.is_stopped_at_token_limit(record.session_id, thread)
            && !stops.is_stopped_with_every_agent(record.session_id, thread))
        .then_some(resting)
    }

    /// Resolve the original native parent from Codex even if it has since
    /// rested. The engine verifies the stored node and admission before the
    /// approval request. A refused start has no authority to deliver input.
    pub(super) async fn open_approved_run(
        &self,
        record: &mut CodexSessionRecord,
        target: &IdleConversation,
        reading: &CodexThreadReading,
        parent_run_id: RunId,
        denied_run: RunId,
    ) -> Result<(), CodexError> {
        let missing = || no_live_session_refusal(target.session_id);
        let thread = target.thread_id.as_str();
        let resting = self.direct_recipient(record, thread).ok_or_else(missing)?;
        let parent = reading.spawned_by.as_ref().ok_or_else(missing)?;
        let binding_id = record.binding_id.clone().ok_or_else(missing)?;
        let settings = &record.thread_settings;
        let role = effective_role(
            reading.multi_agent_version,
            reading.agent_role.as_deref(),
            resting.role.as_deref(),
        );
        if resting.agent_id != record.lead_agent_id
            || resting.subagent_id.as_str() != thread
            || resting.hook_turn_id != target.last_turn_id
            || role != resting.role.as_deref()
            || !matches!(
                settings.effective_helper_policy(),
                Some(SubagentPolicy::Enabled { .. })
            )
            || reading.folder.as_deref().map(Path::new)
                != Some(settings.working_directory.as_path())
        {
            return Err(missing());
        }
        let parent_subagent_id = if parent == &record.thread_id {
            None
        } else {
            Some(SubagentId::new(parent.clone()).map_err(|error| {
                CodexError::Driver(
                    session_process_unavailable(target.session_id)
                        .with_source(error)
                        .into(),
                )
            })?)
        };
        let start = CodexHelperStart::new(
            None,
            resting.role.clone(),
            None,
            None,
            None,
            None,
            resting.multi_agent_version,
        );
        let approval = HelperApproval {
            denied_run,
            session_id: record.session_id,
            agent_id: resting.agent_id,
            account: target.provider_account_id.clone(),
            root: target.root_thread_id.clone(),
        };
        let mut child = record
            .delivery
            .resting_helper_by_thread_id
            .remove(thread)
            .ok_or_else(missing)?;
        child.hook_turn_id = None;
        child.parent_thread_id = parent.clone();
        child.parent_tool_call_id = None;
        child.binding_id = binding_id;
        child.bound = self
            .deliver_child_start(
                record,
                thread,
                &mut child,
                parent_run_id,
                parent_subagent_id,
                start,
                Some(Box::new(approval)),
                TURN_START_METHOD,
            )
            .await;
        if child.admission.is_some() {
            self.dependencies
                .stopped_helpers
                .release(record.session_id, thread);
        }
        bind_codex_helper_run(
            record,
            &self.dependencies.run_routes,
            thread.to_owned(),
            child,
        );
        Ok(())
    }
}
