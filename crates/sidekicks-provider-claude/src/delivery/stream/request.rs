//! A mirror can arrive before the assistant block or after its helper has ended.
//! Only the routed block identifies the run. Never look up a replacement by agent id.

use std::sync::{Arc, OnceLock};

use lru::LruCache;
use sidekicks_contracts::agent::definition::binding::ProviderToken;
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::queued::{RunSettingSource, RunSettingSources};
use sidekicks_contracts::run::subagent::SubagentId;
use sidekicks_provider::port::usage_sink::{MeteredUsage, MeteredUsageOwner};
use sidekicks_provider::run::delivery::{InboundDelivery, InboundOutcome, RunMarker};
use sidekicks_std::mutex_lock::lock;

use super::{ClaudeDeliveryStream, ClaudeSessionStream, bound};
use crate::frame_routing::{MirroredUsage, RequestRow, Response, response_cache};
use crate::run::routes::{ClaudeBoundRun, ClaudeChildRunRoute, ClaudeRunRoute};
use crate::session::arrivals::MirroredRequest;
use crate::session::transport::declarations::ClaudeInboundFrameObservation;

#[derive(Clone)]
struct RequestOwner {
    run: ClaudeBoundRun,
    helper: Option<(SubagentId, Arc<OnceLock<()>>)>,
    account: ProviderAccountId,
}

enum Evidence {
    Routed(RequestOwner),
    Mirrored(ProviderToken),
}

/// Per-process joins by block, with one effort report for all blocks of an API response.
pub(crate) struct RequestReports {
    rows: LruCache<RequestRow, Evidence>,
    reported: LruCache<(RunId, blake3::Hash), ()>,
    // A final sidechain entry may outlive the task, never its next response or boundary.
    latest_context: LruCache<RunId, blake3::Hash>,
}

impl Default for RequestReports {
    fn default() -> Self {
        Self {
            rows: response_cache(),
            reported: response_cache(),
            latest_context: response_cache(),
        }
    }
}

impl RequestReports {
    pub(super) fn clear_context(&mut self, run_id: RunId) {
        self.latest_context.pop(&run_id);
    }

    pub(super) fn accepts_context(
        &mut self,
        run_id: RunId,
        response: blake3::Hash,
        is_first: bool,
    ) -> bool {
        if is_first {
            self.latest_context.put(run_id, response);
            return true;
        }
        self.latest_context.get(&run_id) == Some(&response)
    }
}

impl ClaudeDeliveryStream {
    pub(super) async fn take_mirrored_request(
        &self,
        session: &ClaudeSessionStream,
        report: MirroredRequest,
    ) {
        if matches!(report.usage, Some(MirroredUsage::Waiting)) {
            lock(&session.result_pricing).note_waiting(report.row);
        }
        let owner = {
            let reports = &mut session.lock().request_reports;
            match reports.rows.get(&report.row) {
                Some(Evidence::Routed(owner)) => owner.clone(),
                Some(Evidence::Mirrored(_)) => return,
                None => {
                    if let Some(effort) = report.effort {
                        reports.rows.put(report.row, Evidence::Mirrored(effort));
                    }
                    return;
                }
            }
        };
        if let Some(MirroredUsage::Growth(delta)) = report.usage {
            let target = match &owner.helper {
                Some((agent, _)) => MeteredUsageOwner::HelperRun {
                    subagent_id: agent.clone(),
                    run_id: owner.run.run_id,
                },
                None => MeteredUsageOwner::Run,
            };
            self.record_usage(
                session,
                MeteredUsage {
                    session_id: session.session_id,
                    binding_id: Some(owner.run.binding_id.clone()),
                    owner: target,
                    delta: *delta,
                    provider_account_id: Some(owner.account.clone()),
                },
                false,
            )
            .await;
        }
        if let Some(context) = report.context
            && let Some((helper, invocation)) = &owner.helper
            && Arc::ptr_eq(invocation, &context.invocation)
        {
            self.send_helper_context(session, &owner.run, helper.clone(), *context)
                .await;
        }
        if let Some(effort) = report.effort {
            self.report_effort(session, report.row, owner, effort).await;
        }
    }

    pub(super) async fn bind_request(
        &self,
        session: &ClaudeSessionStream,
        run: &ClaudeBoundRun,
        helper: Option<&ClaudeChildRunRoute>,
        frame: &ClaudeInboundFrameObservation,
    ) {
        let (Some(uuid), Some(request)) = (frame.uuid, frame.request_id) else {
            return;
        };
        let row = RequestRow::new(uuid, frame.subagent_id.as_deref(), request);
        if let Some(route) = helper {
            let response = Response::new(Some(route.agent_id.as_str()), request);
            lock(&session.result_pricing).note_helper_response(response);
        }
        let owner = RequestOwner {
            run: run.clone(),
            helper: helper.map(|route| (route.agent_id.clone(), Arc::clone(&route.backgrounded))),
            account: session.provider_account_id(),
        };
        let earlier = {
            let reports = &mut session.lock().request_reports;
            if matches!(reports.rows.get(&row), Some(Evidence::Routed(_))) {
                return;
            }
            reports.rows.put(row, Evidence::Routed(owner.clone()))
        };
        if let Some(Evidence::Mirrored(effort)) = earlier {
            self.report_effort(session, row, owner, effort).await;
        }
    }

    async fn report_effort(
        &self,
        session: &ClaudeSessionStream,
        row: RequestRow,
        owner: RequestOwner,
        effort: ProviderToken,
    ) {
        let run = owner.run;
        let key = (run.run_id, row.message());
        if session.lock().request_reports.reported.contains(&key) {
            return;
        }
        let delivery = InboundDelivery::RunMarker {
            binding: bound(&run),
            marker: RunMarker::EffortReported {
                run_id: run.run_id,
                model_id: None,
                setting_sources: RunSettingSources {
                    model: None,
                    effort: Some(RunSettingSource::Execution),
                },
                effort: Some(effort),
            },
        };
        let outcome = self
            .send(session, delivery, Some("transcript_mirror"))
            .await;
        if let Some(InboundOutcome::Appended { .. }) = outcome {
            // The hook is a fallback for this invocation. A continuation can reuse the run.
            let routes = &self.dependencies.routes;
            if let Some((_, invocation)) = owner.helper
                && let Some(ClaudeRunRoute::Child(route)) = routes.route_of(run.run_id)
                && Arc::ptr_eq(&invocation, &route.backgrounded)
            {
                routes.mark_effort_reported(run.run_id);
            }
            session.lock().request_reports.reported.put(key, ());
        }
    }
}
