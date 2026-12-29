//! Claude writes a helper's compaction only to its sidechain. The summary can be
//! a direct child of the boundary or descend through re-injected attachments.

use std::collections::HashSet;
use std::sync::{Arc, OnceLock};

use sidekicks_provider::thread_frame_router::SubagentLifecycleEventType;
use sidekicks_std::mutex_lock::lock;
use uuid::Uuid;

use super::{ClaudeOwnDelivery, ClaudeSessionArrival, ClaudeSessionListener, MirrorEntry};
use crate::delivery::messages::ClaudeMessageFrame;
use crate::frame_routing::ClaudeRoutedObservation;
use crate::session::frame_observation::ClaudeStreamFrameRead;
use crate::session::transport::declarations::ClaudeCompactionBoundaryObservation;

/// Remember boundary UUIDs across task resumes. At the limit never re-emit an old row.
const MAX_BOUNDARIES: usize = 512;

/// One child row, bound to the exact helper invocation seen by the reader.
pub(crate) struct HelperCompaction {
    /// The task whose sidechain supplied the boundary.
    pub(crate) helper: String,
    /// The native invocation shared by this registration and its run.
    pub(crate) invocation: Arc<OnceLock<()>>,
    /// Only counts Claude actually supplied.
    pub(crate) counts: Option<ClaudeCompactionBoundaryObservation>,
    /// The text of a matching summary, with provider framing still intact.
    pub(crate) summary: Option<String>,
}

/// One pending chain per helper. No contents of an attachment are retained.
#[derive(Default)]
pub(crate) struct HelperCompactions {
    seen: HashSet<Uuid>,
    pending: Option<(Uuid, HelperCompaction)>,
}

impl HelperCompactions {
    fn finish(&mut self) -> Option<HelperCompaction> {
        self.pending.take().map(|(_, row)| row)
    }
}

impl ClaudeSessionListener {
    pub(super) fn read_helper_compaction(&self, id: &str, uuid: Uuid, entry: &MirrorEntry<'_>) {
        let boundary = entry.kind == "system" && entry.subtype == Some("compact_boundary");
        let counts = if boundary {
            let Some(frame) = ClaudeStreamFrameRead::read(entry.raw) else {
                return;
            };
            frame.into_observation().compaction_boundary
        } else {
            None
        };
        let mut band = lock(&self.band);
        if band.router.child_attribution_for(id).is_none() {
            return;
        }
        let Some(task) = band.helper_tasks.get_mut(id) else {
            return;
        };
        let Some(start) = &task.registered else {
            return;
        };
        if start.run != task.latest {
            return;
        }
        let row = if boundary {
            let state = task.compactions.get_or_insert_with(Box::default);
            if state.seen.len() >= MAX_BOUNDARIES || !state.seen.insert(uuid) {
                return;
            }
            let previous = state.finish();
            state.pending = Some((
                uuid,
                HelperCompaction {
                    helper: id.to_owned(),
                    invocation: Arc::clone(&start.backgrounded),
                    counts,
                    summary: None,
                },
            ));
            previous
        } else {
            let Some(state) = &mut task.compactions else {
                return;
            };
            let Some((last, pending)) = &mut state.pending else {
                return;
            };
            if entry.parent_uuid != Some(*last)
                || uuid == *last
                || !Arc::ptr_eq(&pending.invocation, &start.backgrounded)
            {
                return;
            }
            if entry.kind == "attachment" {
                *last = uuid;
                return;
            }
            // An ordinary successor closes a boundary that carried no summary.
            state.finish()
        };
        drop(band);
        if let Some(mut row) = row {
            if entry.kind == "user" && entry.is_compact_summary {
                row.summary = serde_json::from_str::<ClaudeMessageFrame>(entry.raw)
                    .ok()
                    .map(|message| message.prompt_text());
            }
            self.queue_helper_compaction(row);
        }
    }

    pub(in crate::session::arrivals) fn flush_ended_compactions(
        &self,
        routed: &ClaudeRoutedObservation,
    ) {
        for emission in &routed.helper_lifecycle {
            if emission.event_type == SubagentLifecycleEventType::Completed {
                self.flush_helper_compaction(&emission.subagent_id);
            }
        }
    }

    pub(in crate::session::arrivals) fn flush_helper_compaction(&self, id: &str) {
        let row = lock(&self.band)
            .helper_tasks
            .get_mut(id)
            .and_then(|task| task.compactions.as_deref_mut())
            .and_then(HelperCompactions::finish);
        if let Some(row) = row {
            self.queue_helper_compaction(row);
        }
    }

    pub(in crate::session::arrivals) fn flush_pending_compactions(&self) {
        let mut band = lock(&self.band);
        for task in band.helper_tasks.values_mut() {
            if let Some(row) = task
                .compactions
                .as_deref_mut()
                .and_then(HelperCompactions::finish)
            {
                self.queue_helper_compaction(row);
            }
        }
    }

    fn queue_helper_compaction(&self, row: HelperCompaction) {
        self.arrivals.push(ClaudeSessionArrival::Deliver(
            ClaudeOwnDelivery::HelperCompaction(row),
        ));
    }
}
