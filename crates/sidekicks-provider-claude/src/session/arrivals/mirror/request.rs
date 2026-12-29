//! A transcript entry can supply final counts and the effort Claude used for this
//! request. A turn setting can differ and the provider can omit either independently.

use sidekicks_contracts::agent::definition::binding::ProviderToken;
use sidekicks_std::mutex_lock::lock;

use super::{ClaudeOwnDelivery, ClaudeSessionArrival, ClaudeSessionListener, MirrorEntry};
use crate::frame_routing::{ClaudeHelperContext, MirroredUsage, RequestRow};
use crate::session::frame_observation::ClaudeStreamFrameRead;

/// A request report waiting for delivery on the original run.
pub(crate) struct MirroredRequest {
    /// The source block, scoped to the agent and response.
    pub(crate) row: RequestRow,
    /// The provider's effort for this request, where reported.
    pub(crate) effort: Option<ProviderToken>,
    /// The response's full counts, distinct from the billable growth.
    pub(crate) context: Option<Box<ClaudeHelperContext>>,
    /// When this helper first appeared or what its confirmed counts added.
    pub(crate) usage: Option<MirroredUsage>,
}

impl ClaudeSessionListener {
    pub(super) fn take_mirrored_request(
        &self,
        entry: &MirrorEntry<'_>,
        frame: &ClaudeStreamFrameRead,
    ) {
        let (Some(uuid), Some(request)) = (entry.uuid, frame.request_id()) else {
            return;
        };
        let row = RequestRow::new(uuid, entry.agent_id, request);
        let effort = frame.reported_effort();
        let mut context = None;
        let usage = frame.message_usage().and_then(|reading| {
            lock(&self.band).mirrored_usage(
                row,
                entry.agent_id,
                &self.provider_session_id,
                reading,
                &mut context,
            )
        });
        if usage.is_some() || effort.is_some() || context.is_some() {
            self.arrivals.push(ClaudeSessionArrival::Deliver(
                ClaudeOwnDelivery::MirroredRequest(MirroredRequest {
                    row,
                    effort,
                    usage,
                    context: context.map(Box::new),
                }),
            ));
        }
    }
}
