//! The provider's notices on a session: a warning, a deprecation or a config warning as the
//! session's notice, a model switch held for its sentence, and the frames that go to the daemon's
//! log only.

use serde_json::{Map, Value};
use sidekicks_contracts::session::controls::events::SessionNoticePostedPayload;
use sidekicks_contracts::session::controls::methods::PermissionLevel;
use sidekicks_provider::record_readers::read_non_empty_string;
use sidekicks_provider::run::delivery::InboundDelivery;

use crate::app_server_protocol::{
    CONFIG_WARNING_METHOD, DEPRECATION_NOTICE_METHOD,
    MODEL_PROVIDER_AUTH_RECOVERY_COMPLETED_METHOD, MODEL_PROVIDER_AUTH_RECOVERY_STARTED_METHOD,
    MODEL_REROUTED_METHOD, MODEL_VERIFICATION_METHOD, TURN_MODERATION_METADATA_METHOD,
    WARNING_METHOD, WINDOWS_WORLD_WRITABLE_WARNING_METHOD,
};
use crate::delivery::children::ChildRunLookup;
use crate::delivery::frames::CodexFrameDelivery;
use crate::delivery::notices::{
    CodexWarningReading, hold_reroute, read_codex_config_warning, read_codex_deprecation_notice,
    read_codex_warning, release_reroute,
};
use crate::session::state::CodexSessionRecord;
use crate::transport::diagnostics::CodexTransportDiagnostic;

/// Frames that draw nothing and go to the daemon's log only.
const CODEX_LOGGED_ONLY_METHODS: [&str; 5] = [
    TURN_MODERATION_METADATA_METHOD,
    MODEL_VERIFICATION_METHOD,
    MODEL_PROVIDER_AUTH_RECOVERY_STARTED_METHOD,
    MODEL_PROVIDER_AUTH_RECOVERY_COMPLETED_METHOD,
    WINDOWS_WORLD_WRITABLE_WARNING_METHOD,
];

// Codex reports its requirements fallback again as a conversation warning.
// Ask already shows that the person is reviewing. Keep every other settings warning.
fn is_manual_review_fallback(record: &CodexSessionRecord, message: &str) -> bool {
    record.effective_level() == PermissionLevel::Ask
        && !message.contains(['\n', '\r'])
        && message.starts_with(
            "Configured value for `approvals_reviewer` is disallowed by requirements; \
             falling back to required value User. Details: ",
        )
}

impl CodexFrameDelivery {
    pub(super) async fn deliver_notice(
        &self,
        record: &mut CodexSessionRecord,
        method: &str,
        members: &Map<String, Value>,
    ) {
        match method {
            WARNING_METHOD => {
                // Codex sends each of its start's config warnings to the conversation again.
                let is_config_warning =
                    read_non_empty_string(members, "message").is_some_and(|message| {
                        is_manual_review_fallback(record, message)
                            || record.delivery.config_warning_summaries.contains(message)
                    });
                if is_config_warning {
                    return;
                }
                match read_codex_warning(&mut record.delivery, record.session_id, members) {
                    CodexWarningReading::Reroute(reroute) => {
                        self.send_row(record, *reroute).await;
                    }
                    CodexWarningReading::Notice(notice) => {
                        self.send_notice(record, notice, method).await;
                    }
                    CodexWarningReading::None => {}
                }
            }
            DEPRECATION_NOTICE_METHOD => {
                if let Some(notice) = read_codex_deprecation_notice(record.session_id, members) {
                    self.send_notice(record, notice, method).await;
                }
            }
            CONFIG_WARNING_METHOD => {
                if let Some(summary) = read_non_empty_string(members, "summary") {
                    if is_manual_review_fallback(record, summary) {
                        return;
                    }
                    record
                        .delivery
                        .config_warning_summaries
                        .insert(summary.to_owned());
                }
                if let Some(notice) =
                    read_codex_config_warning(record.session_id, record.lead_agent_id, members)
                {
                    self.send_notice(record, notice, method).await;
                }
            }
            MODEL_REROUTED_METHOD => {
                let (Some(thread), Some(turn), Some(model)) = (
                    read_non_empty_string(members, "threadId"),
                    read_non_empty_string(members, "turnId"),
                    read_non_empty_string(members, "toModel"),
                ) else {
                    return;
                };
                // A turn id is scoped to its thread. A helper cannot change the lead's input.
                let run = if thread == record.thread_id {
                    if let Some(input) = record.turn_input_by_turn_id.get_mut(turn) {
                        model.clone_into(&mut input.model);
                    }
                    self.dependencies.pricing.mark_in_use(&[model]).await;
                    let Some(run) = self.row_run_for(record, members, method) else {
                        return;
                    };
                    run.row
                } else {
                    let Some(child) = record.delivery.child_run_by_thread_id.get(thread) else {
                        return;
                    };
                    if child.hook_turn_id.as_deref() != Some(turn) {
                        return;
                    }
                    let ChildRunLookup::Bound { run, .. } = record.child_run_on(thread) else {
                        return;
                    };
                    if let Some(settings) = record.delivery.helper_settings.get_mut(thread) {
                        settings.rerouted = Some((turn.to_owned(), model.to_owned()));
                    }
                    self.dependencies.pricing.mark_in_use(&[model]).await;
                    run
                };
                if let Some(replaced) = hold_reroute(&mut record.delivery, members, &run) {
                    self.send_row(record, replaced).await;
                }
            }
            _ if CODEX_LOGGED_ONLY_METHODS.contains(&method) => {
                CodexTransportDiagnostic::ProviderNoticeLogged {
                    method: method.to_owned(),
                    session_id: record.session_id,
                }
                .report();
            }
            _ => {}
        }
    }

    /// An unpaired reroute still belongs to the run whose turn just ended.
    pub(in crate::delivery) async fn finish_reroute(
        &self,
        record: &mut CodexSessionRecord,
        thread: &str,
    ) {
        if let Some(reroute) = release_reroute(&mut record.delivery, thread) {
            self.send_row(record, reroute).await;
        }
    }

    async fn send_notice(
        &self,
        record: &CodexSessionRecord,
        notice: SessionNoticePostedPayload,
        method: &str,
    ) {
        let delivery = InboundDelivery::SessionNotice {
            session_id: record.session_id,
            notice,
        };
        self.send(record, delivery, method).await;
    }
}
