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
            tasks.spawn(async move {
                active
                    .finish(End::Closed(Some("transport_closed".to_owned())))
                    .await;
            });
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
        if let Some(end) = active.frame(method, members).await {
            active.finish(end).await;
            self.remove(&active);
        }
    }
}

impl Active {
    async fn frame(&self, method: &str, members: &Map<String, Value>) -> Option<End> {
        match method {
            THREAD_REALTIME_SDP_METHOD => {
                let answer = read_non_empty_text(members, "sdp")
                    .map(|answer_sdp| VoiceCallStartResponse { answer_sdp })
                    .ok_or_else(|| start_failed("The voice service sent no peer answer."));
                self.answer(answer);
            }
            THREAD_REALTIME_STARTED_METHOD => self
                .call
                .started(&self.model, voices::minute_rate(&self.model)),
            THREAD_REALTIME_CLOSED_METHOD => {
                return Some(if self.stopping.is_cancelled() {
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
                    return Some(End::Error(failure(
                        "The spoken message could not be saved.",
                    )));
                }
            }
            ITEM_COMPLETED_METHOD | ITEM_STARTED_METHOD | TURN_COMPLETED_METHOD => {
                let answer = lock(&self.turns).observe(method, members);
                if let Some(text) = answer
                    && !self.stopping.is_cancelled()
                    && !self.closed.is_cancelled()
                {
                    let params = ThreadRealtimeAppendSpeechParams {
                        thread_id: self.thread.clone(),
                        text,
                    };
                    if let Err(error) = self
                        .connection
                        .request(THREAD_REALTIME_APPEND_SPEECH_METHOD, &params)
                        .await
                    {
                        tracing::warn!(%error,"could not speak the completed answer");
                        return Some(End::Error(failure(
                            "The voice service could not speak the answer.",
                        )));
                    }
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
