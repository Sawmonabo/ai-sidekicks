//! Helper starts on a one-turn copy have no stored parent run. Their
//! reservations belong to this exact registration, including its teardown.

use std::sync::Arc;

use serde_json::value::RawValue;
use serde_json::{Map, Value};
use sidekicks_contracts::session::id::SessionId;
use sidekicks_provider::driver::run_control::HelperOpening;
use sidekicks_provider::record_readers::read_non_empty_string;
use tokio_util::sync::CancellationToken;

use super::{CodexServiceThreads, SideQuestionThread};
use crate::app_server_protocol::{
    COLLAB_AGENT_TOOL_CALL_ITEM_TYPE, ITEM_COMPLETED_METHOD, ITEM_STARTED_METHOD,
    SUB_AGENT_ACTIVITY_ITEM_TYPE,
};
use crate::delivery::rows::{
    CODEX_INTERACTED_ACTIVITY_KIND, item_type, read_codex_frame_item, read_tool_failure_status,
};
use crate::hooks::pause::targets::copy_target_matches;
use crate::service::supervisor::CodexService;
use crate::service::supervisor::routing::read_codex_frame_threads;
use crate::transport::connection::read_codex_object;

pub(super) struct Opening {
    call: String,
    thread: Option<String>,
    path: Option<String>,
    _place: Box<dyn HelperOpening>,
}

impl CodexServiceThreads {
    fn current_copy(
        &mut self,
        thread: &str,
        owner: &Arc<CancellationToken>,
    ) -> Option<&mut SideQuestionThread> {
        if owner.is_cancelled() || !self.is_copy_owner(thread, Some(owner)) {
            return None;
        }
        self.side_question_threads.get_mut(thread)
    }
}

impl CodexService {
    /// A message to an active helper uses the place it already occupies.
    pub(crate) fn copy_helper_active(
        &self,
        thread: &str,
        owner: &Arc<CancellationToken>,
        target: &str,
    ) -> bool {
        let matches = copy_target_matches(target);
        self.lock_threads()
            .current_copy(thread, owner)
            .is_some_and(|copy| {
                copy.openings.iter().any(|entry| {
                    entry
                        .thread
                        .as_deref()
                        .is_some_and(|id| matches(id, entry.path.as_deref()))
                })
            })
    }

    /// Recheck the original copy after the awaited admission.
    pub(crate) fn keep_copy_opening(
        &self,
        thread: &str,
        owner: &Arc<CancellationToken>,
        session: SessionId,
        call: &str,
        place: Option<Box<dyn HelperOpening>>,
    ) -> bool {
        let mut threads = self.lock_threads();
        if threads.session_for(thread) != Some(&session) {
            return false;
        }
        let Some(copy) = threads.current_copy(thread, owner) else {
            return false;
        };
        if let Some(place) = place {
            copy.openings.push(Opening {
                call: call.to_owned(),
                thread: None,
                path: None,
                _place: place,
            });
        }
        true
    }

    /// The live and detached readers both see the parent's activity items.
    /// Decode outside the service lock and publish only to the same copy.
    pub(crate) fn observe_copy_helpers(
        &self,
        thread: &str,
        owner: &Arc<CancellationToken>,
        method: &str,
        params: &RawValue,
    ) {
        if !matches!(method, ITEM_STARTED_METHOD | ITEM_COMPLETED_METHOD)
            || self
                .lock_threads()
                .current_copy(thread, owner)
                .is_none_or(|copy| copy.openings.is_empty())
        {
            return;
        }
        let frame = read_codex_frame_threads(method, params);
        if frame.thread_id.as_deref() != Some(thread) {
            return;
        }
        let fields = (method == ITEM_COMPLETED_METHOD)
            .then(|| read_codex_object::<Map<String, Value>>(params.get()))
            .flatten();
        let mut threads = self.lock_threads();
        let Some(copy) = threads.current_copy(thread, owner) else {
            return;
        };
        for helper in frame.spawned_helpers {
            if let Some(entry) = copy
                .openings
                .iter_mut()
                .find(|entry| Some(entry.call.as_str()) == helper.call_id.as_deref())
            {
                entry.thread = Some(helper.thread_id);
                entry.path = helper.provider_path;
            }
        }
        if let Some(item) = fields.as_ref().and_then(read_codex_frame_item) {
            copy.finish_item(item);
        }
    }
}

impl SideQuestionThread {
    // A completed tool can mean only that the task started. Release on
    // failure or a terminal state of the actual recipient.
    fn finish_item(&mut self, item: &Map<String, Value>) {
        let call = read_non_empty_string(item, "id");
        if read_tool_failure_status(item).is_some() {
            self.openings
                .retain(|entry| Some(entry.call.as_str()) != call);
        }
        match item_type(item) {
            Some(SUB_AGENT_ACTIVITY_ITEM_TYPE) => {
                let Some(id) = read_non_empty_string(item, "agentThreadId") else {
                    return;
                };
                match read_non_empty_string(item, "kind") {
                    Some("completed" | "interrupted") => self
                        .openings
                        .retain(|entry| entry.thread.as_deref() != Some(id)),
                    Some(CODEX_INTERACTED_ACTIVITY_KIND) => {
                        if let Some(entry) = self
                            .openings
                            .iter_mut()
                            .find(|entry| Some(entry.call.as_str()) == call)
                        {
                            entry.thread = Some(id.to_owned());
                            entry.path =
                                read_non_empty_string(item, "agentPath").map(str::to_owned);
                        }
                    }
                    _ => {}
                }
            }
            Some(COLLAB_AGENT_TOOL_CALL_ITEM_TYPE) => {
                if let Some([Value::String(id)]) = item
                    .get("receiverThreadIds")
                    .and_then(Value::as_array)
                    .map(Vec::as_slice)
                    && let Some(entry) = self
                        .openings
                        .iter_mut()
                        .find(|entry| Some(entry.call.as_str()) == call)
                {
                    entry.thread = Some(id.clone());
                }
                if let Some(states) = item.get("agentsStates").and_then(Value::as_object) {
                    self.openings.retain(|entry| {
                        let state = entry
                            .thread
                            .as_ref()
                            .and_then(|id| states.get(id)?.get("status")?.as_str());
                        !matches!(
                            state,
                            Some("interrupted" | "completed" | "errored" | "shutdown" | "notFound")
                        )
                    });
                }
            }
            _ => {}
        }
    }
}
