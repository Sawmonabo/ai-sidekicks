//! Routing stays on the session's ordered delivery path so a final transcript is committed
//! before a later notification can open the work it delegated.

use serde_json::{Map, Value};
use sidekicks_contracts::voice::VoiceCallStartResponse;
use sidekicks_contracts::wire::text::NonEmptyText;
use sidekicks_provider::record_readers::{read_non_empty_string, read_non_empty_text};
use sidekicks_provider::voice::call::End;
use sidekicks_std::mutex_lock::lock;
use std::sync::Arc;
use tokio_util::task::TaskTracker;

use super::{Active, Calls, start_failed, voices};
use crate::app_server_protocol::{
    ITEM_COMPLETED_METHOD, ITEM_STARTED_METHOD, THREAD_REALTIME_APPEND_SPEECH_METHOD,
    THREAD_REALTIME_CLOSED_METHOD, THREAD_REALTIME_ERROR_METHOD,
    THREAD_REALTIME_ITEM_COMPLETED_METHOD, THREAD_REALTIME_SDP_METHOD,
    THREAD_REALTIME_STARTED_METHOD, THREAD_REALTIME_TRANSCRIPT_DELTA_METHOD,
    THREAD_REALTIME_TRANSCRIPT_DONE_METHOD, TURN_COMPLETED_METHOD,
    ThreadRealtimeAppendSpeechParams,
};
use crate::service::supervisor::CodexService;
use crate::session::state::CodexSessionRecord;

impl Calls {
    /// A service that went away cannot deliver a closing frame after recovery.
    pub(crate) fn service_closed(&self, service: &Arc<CodexService>, tasks: &TaskTracker) {
        let active = lock(&self.0).take_if(|active| Arc::ptr_eq(&active.service, service));
        if let Some(active) = active {
            tasks.spawn(active.finish(End::Closed(Some("transport_closed".to_owned()))));
        }
    }

    /// Parses only notifications for this exact service and conversation.
    pub(crate) async fn deliver(
        &self,
        record: &CodexSessionRecord,
        method: &str,
        members: &Map<String, Value>,
    ) {
        let realtime = method.starts_with("thread/realtime/");
        if !realtime
            && !matches!(
                method,
                ITEM_COMPLETED_METHOD | ITEM_STARTED_METHOD | TURN_COMPLETED_METHOD
            )
        {
            return;
        }
        let active = lock(&self.0).clone().filter(|active| {
            active.call.session == record.session_id
                && Arc::ptr_eq(&active.service, &record.service)
                && read_non_empty_string(members, "threadId") == Some(active.thread.as_str())
        });
        let Some(active) = active else {
            if realtime {
                tracing::debug!(method, "voice notification outside a live call");
            }
            return;
        };
        // A matching acknowledgment and the terminal frames still settle the old
        // payer's clock during teardown. Only the live owner can negotiate or speak.
        let authorized = || {
            record.provider_account_id == active.call.owner.binding.account_id
                && active.authorized()
        };
        match method {
            THREAD_REALTIME_CLOSED_METHOD | THREAD_REALTIME_ERROR_METHOD => {}
            THREAD_REALTIME_STARTED_METHOD => {
                if !read_non_empty_string(members, "realtimeSessionId")
                    .map_or_else(authorized, |id| id == active.id)
                {
                    return;
                }
            }
            _ if !authorized() => return,
            _ => {}
        }
        if let Some(end) = active.frame(method, members).await {
            // Keep settlement alive if the session task is replaced during this write.
            let (local_stop, settlement) = {
                let _route = lock(&self.0);
                (
                    active.stopping.is_cancelled(),
                    active.tasks.spawn(active.finish(end)),
                )
            };
            if let Err(error) = settlement.await {
                tracing::error!(%error, "the call ended before its duration could be saved");
            }
            if !local_stop {
                self.remove(&active);
            }
        }
    }
}

impl Active {
    async fn fail(self: &Arc<Self>, message: &str) {
        if !self.begin_stop() {
            return;
        }
        *lock(&self.failure) = Some(failure(message));
        let (stopped, ()) =
            tokio::join!(self.send_stop(), self.finish(End::Error(failure(message))));
        if let Err(error) = stopped {
            tracing::warn!(%error, "the failed call did not accept a stop");
        }
        if let Some(route) = self.route.upgrade() {
            route.remove(self);
        }
    }

    async fn frame(self: &Arc<Self>, method: &str, members: &Map<String, Value>) -> Option<End> {
        match method {
            THREAD_REALTIME_SDP_METHOD => {
                let answer = read_non_empty_text(members, "sdp")
                    .map(|answer_sdp| VoiceCallStartResponse { answer_sdp })
                    .ok_or_else(|| start_failed("The voice service sent no peer answer."));
                self.answer(answer);
            }
            THREAD_REALTIME_STARTED_METHOD => {
                let model = self
                    .model
                    .as_deref()
                    .filter(|_| read_non_empty_string(members, "version") == Some("v3"));
                self.call
                    .started(model, model.and_then(voices::minute_rate));
            }
            THREAD_REALTIME_CLOSED_METHOD => {
                return Some(if let Some(error) = lock(&self.failure).take() {
                    End::Error(error)
                } else if self.stopping.is_cancelled() {
                    End::Stopped
                } else {
                    End::Closed(read_non_empty_string(members, "reason").map(str::to_owned))
                });
            }
            THREAD_REALTIME_ERROR_METHOD => {
                return Some(End::Error(
                    read_non_empty_text(members, "message")
                        .unwrap_or_else(|| failure("The voice service failed.")),
                ));
            }
            THREAD_REALTIME_TRANSCRIPT_DELTA_METHOD => {
                if read_non_empty_string(members, "role") == Some("user")
                    && let Some(delta) = read_non_empty_string(members, "delta")
                {
                    self.call.heard(delta);
                }
            }
            THREAD_REALTIME_ITEM_COMPLETED_METHOD => {
                let item = members.get("item")?.as_object()?;
                if read_non_empty_string(item, "type") == Some("transcriptSegment")
                    && read_non_empty_string(item, "role") == Some("assistant")
                    && let Some(id) = read_non_empty_string(item, "id")
                {
                    lock(&self.turns).segment(id);
                }
            }
            THREAD_REALTIME_TRANSCRIPT_DONE_METHOD => {
                let text = members.get("text")?.as_str()?;
                let id = match read_non_empty_string(members, "role")? {
                    "user" => {
                        lock(&self.turns).user_done(text);
                        None
                    }
                    "assistant" => Some(lock(&self.turns).answer_id(&self.thread, &self.id)),
                    _ => return None,
                };
                if let Err(error) = self.call.settled(text.to_owned(), id.as_deref()).await {
                    tracing::error!(%error,"could not store a spoken message");
                    let active = Arc::clone(self);
                    self.tasks.spawn(async move {
                        active.fail("The spoken message could not be saved.").await;
                    });
                }
            }
            ITEM_COMPLETED_METHOD | ITEM_STARTED_METHOD | TURN_COMPLETED_METHOD => {
                let answer = lock(&self.turns).observe(method, members);
                if let Some(text) = answer
                    && self.live()
                {
                    let params = ThreadRealtimeAppendSpeechParams {
                        thread_id: self.thread.clone(),
                        text,
                    };
                    // The ordinary turn must finish even if the speech service stalls.
                    let active = Arc::clone(self);
                    self.tasks.spawn(async move {
                        if !active.live() {
                            return;
                        }
                        let response = active
                            .connection
                            .request_guarded_start(
                                THREAD_REALTIME_APPEND_SPEECH_METHOD,
                                &params,
                                &active.guards(),
                            )
                            .await;
                        if let Err(error) = response
                            && active.live()
                        {
                            tracing::warn!(%error, "could not speak the completed answer");
                            active
                                .fail("The voice service could not speak the answer.")
                                .await;
                        }
                    });
                }
            }
            _ => {}
        }
        None
    }
}

fn failure(message: &str) -> NonEmptyText {
    NonEmptyText::new(message.to_owned()).expect("a static voice failure carries words")
}
