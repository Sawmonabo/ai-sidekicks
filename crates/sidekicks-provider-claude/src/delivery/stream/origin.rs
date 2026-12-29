//! Attribute Claude Code's own prompts to turns already opened by the normal
//! command and initialization path. A mirror never opens or completes a run.

use std::num::NonZeroUsize;

use lru::LruCache;
use sidekicks_contracts::wire::text::FreeFormText;
use sidekicks_provider::run::delivery::InboundDelivery;
use uuid::Uuid;

use super::{ClaudeDeliveryStream, ClaudeSessionStream, rows};
use crate::delivery::turn_readings::is_claude_message_start;
use crate::event_normalizer::ClaudeWireFrameKind;
use crate::run::routes::ClaudeBoundRun;
use crate::session::arrivals::mirror::ProviderPrompt;
use crate::session::process::ClaudeStreamFrame;
use crate::session::transport::declarations::ClaudeCommandState;

/// Retain only recent native command bindings and UUIDs of rows already handled.
pub(crate) struct TurnOrigins {
    between_turns: bool,
    recent: LruCache<Uuid, Option<ClaudeBoundRun>>,
}

impl Default for TurnOrigins {
    fn default() -> Self {
        Self {
            between_turns: false,
            recent: LruCache::new(NonZeroUsize::new(512).expect("512 is nonzero")),
        }
    }
}

impl ClaudeDeliveryStream {
    // A Monitor wake follows system/init, before the lead starts answering.
    // Helper output and a steer abort do not mark the lead's turn boundaries.
    pub(super) fn observe_turn_origin(
        &self,
        session: &ClaudeSessionStream,
        kind: &ClaudeWireFrameKind,
        frame: &ClaudeStreamFrame,
        is_turn_ending: bool,
    ) {
        if frame.observation.subagent_id.is_some() {
            return;
        }
        if is_turn_ending {
            session.lock().turn_origins.between_turns = true;
        } else if let Some(command) = &frame.observation.command
            && command.state == ClaudeCommandState::Started
        {
            session.lock().turn_origins.between_turns = false;
            if let Some(run) = self
                .dependencies
                .routes
                .claude_code_turn_run(session.session_id)
                && let Ok(uuid) = Uuid::parse_str(&command.command_uuid)
                && !session
                    .lock_prompts()
                    .was_written(session.session_id, &command.command_uuid)
            {
                let origins = &mut session.lock().turn_origins;
                if !origins.recent.contains(&uuid) {
                    origins.recent.put(uuid, Some(run));
                }
            }
        } else if *kind == ClaudeWireFrameKind::Assistant
            || (*kind == ClaudeWireFrameKind::StreamEvent
                && session.lock().turn_origins.between_turns
                && is_claude_message_start(&frame.text))
        {
            session.lock().turn_origins.between_turns = false;
        }
    }

    pub(super) async fn report_provider_prompt(
        &self,
        session: &ClaudeSessionStream,
        prompt: ProviderPrompt,
    ) {
        let (run, status, details) = match prompt {
            ProviderPrompt::Scheduled(uuid, text) => {
                // A delayed mirror still belongs to the original command, even
                // when a subsequent firing has exactly the same prompt.
                let Some(run) = session
                    .lock()
                    .turn_origins
                    .recent
                    .get_mut(&uuid)
                    .and_then(Option::take)
                else {
                    return;
                };
                (run, "scheduled", vec![text])
            }
            ProviderPrompt::Monitor(uuid, events) => {
                {
                    let origins = &mut session.lock().turn_origins;
                    if origins.recent.contains(&uuid) {
                        return;
                    }
                    // A mid-turn replay must not be mistaken for an idle wake later.
                    origins.recent.put(uuid, None);
                    if !origins.between_turns {
                        return;
                    }
                }
                let Some(run) = self
                    .dependencies
                    .routes
                    .claude_code_turn_run(session.session_id)
                else {
                    return;
                };
                (run, "monitor", events)
            }
        };
        for detail in details {
            let status = FreeFormText::new(status.to_owned()).expect("short fixed origin");
            let row = rows::provider_status(session, &run, status, Some(detail));
            let delivery = InboundDelivery::AfterRunRow {
                binding_id: run.binding_id.clone(),
                row,
                content: None,
            };
            self.send(session, delivery, Some("transcript_mirror"))
                .await;
        }
    }
}
