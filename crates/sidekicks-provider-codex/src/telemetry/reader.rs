//! The reader the receiver hands each Codex export: the launch or exec its token was minted for
//! checked against the tag its resource carries, and each completed response its records state
//! stamped with the account it ran on and handed off to the drain, or for an exec collected for
//! the exec's caller; a launch whose service is gone charges its last exports, each under the
//! account its service ran on at its time. The receiver holds the tag's guard across the read of
//! an export it admitted, so the launch it was admitted for is still registered.

use std::collections::HashSet;

use futures::future::{BoxFuture, ready};
use opentelemetry_proto::tonic::logs::v1::ResourceLogs;
use serde_json::Map;
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_provider::pricing::receiver::bearers::TelemetryHolderId;
use sidekicks_provider::pricing::receiver::records::{RecordRefusal, read_count, read_text};
use sidekicks_provider::pricing::receiver::{TelemetryExport, TelemetryExportReader};
use sidekicks_std::mutex_lock::lock;
use sidekicks_std::unix_time::read_unix_time_ms;

use crate::DESCRIPTOR;
use crate::telemetry::completed_response::{
    CODEX_EXPORT, CONVERSATION_KEY, SSE_EVENT_NAME, read_codex_completed_responses,
};
use crate::telemetry::drain::CodexExportItem;
use crate::telemetry::exports::{
    CODEX_EXPORT_HAND_OFF_DEPTH, CodexExecResponses, CodexExports, CodexLaunchLookup, CodexTagKind,
};
use crate::telemetry::placement::refuse_unplaced;
use crate::telemetry::sessionless_spend::CodexLaunchCharge;

impl CodexExports {
    // Hands each completed response `resource_logs` states to the drain, when the resource
    // carries the tag of `holder`'s launch, whose token the export presented, and marks that
    // launch exporting; or collects each for `holder`'s exec, when the resource carries its tag.
    // A resource whose tag is absent, unreadable or another's is refused once under the account;
    // the responses of a launch whose service is gone are charged outside any session, each under
    // the account its service ran on at its time, and those of a launch whose tag is gone are each
    // refused, naming their thread.
    fn read_resource_logs(&self, holder: TelemetryHolderId, resource_logs: &ResourceLogs) {
        let launch = self.export_read(holder, read_resource_tag(resource_logs));
        let charge = match &launch {
            CodexLaunchLookup::Read(read, _) => Some(&read.charge),
            CodexLaunchLookup::Ended(charge) => Some(charge),
            _ => None,
        };
        if let (Some(charge), Some(costs)) = (charge, self.turn_costs.get()) {
            costs.receive(resource_logs, charge.accounts());
        }
        let (read, tracker) = match launch {
            CodexLaunchLookup::Read(read, tracker) => (read, tracker),
            CodexLaunchLookup::OtherTag(service) => {
                let provider_account_id = service
                    .upgrade()
                    .and_then(|service| service.provider_account_id());
                RecordRefusal {
                    field: CodexTagKind::Service.key(),
                    reason: "its resource names no launch its token was minted for",
                }
                .report(
                    DESCRIPTOR.provider_id(),
                    provider_account_id.as_ref(),
                    CODEX_EXPORT,
                    SSE_EVENT_NAME,
                    Map::new(),
                );
                return;
            }
            CodexLaunchLookup::Exec(provider_account_id, responses) => {
                collect_exec_responses(resource_logs, &provider_account_id, &responses);
                return;
            }
            CodexLaunchLookup::ExecOtherTag(provider_account_id) => {
                RecordRefusal {
                    field: CodexTagKind::Exec.key(),
                    reason: "its resource names no exec its token was minted for",
                }
                .report(
                    DESCRIPTOR.provider_id(),
                    Some(&provider_account_id),
                    CODEX_EXPORT,
                    SSE_EVENT_NAME,
                    Map::new(),
                );
                return;
            }
            CodexLaunchLookup::Ended(charge) => {
                charge_ended(resource_logs, &charge);
                return;
            }
            CodexLaunchLookup::Gone => {
                refuse_each(resource_logs, "the launch that sent it has ended");
                return;
            }
        };
        let Some(service) = read.service.upgrade() else {
            tracker.export_arrived(|_stops| {});
            charge_ended(resource_logs, &read.charge);
            return;
        };
        let arrived_at_ms = read_unix_time_ms();
        let current_account = service.provider_account_id();
        let mut responses = read_codex_completed_responses(resource_logs, current_account.as_ref());
        for response in &mut responses {
            response.provider_account_id =
                service.account_at(ran_at_ms(response.observed_at_ms, arrived_at_ms));
        }
        if !responses.is_empty()
            && let Some(placement) = read.placement.upgrade()
        {
            let mut placement = lock(&placement);
            responses.retain(|response| !placement.copies().collect_window(response));
        }
        // The export's responses go over together, so the session prices them in one commit.
        if !responses.is_empty() {
            self.offer(CodexExportItem::Responses {
                service: read.service.clone(),
                launch: read.placement.clone(),
                charge: read.charge.clone(),
                responses,
                export_number: read.export_number,
            });
        }
        // Every record's stamp bounds the launch's rollout fallback's reading, set under the
        // status's lock with the stop it ends, so the fallback reads the stop and its end together.
        let newest_record_ms = read_newest_record_ms(resource_logs);
        let threads = read_named_threads(resource_logs);
        tracker.export_arrived(|stops| {
            read.rollouts
                .export_read(stops, threads, newest_record_ms, arrived_at_ms);
        });
        self.offer(CodexExportItem::Retry {
            service: read.service,
            launch: read.placement,
            charge: read.charge,
            export_number: read.export_number,
        });
    }
}

impl TelemetryExportReader for CodexExports {
    fn read_telemetry_export(
        &self,
        holder: TelemetryHolderId,
        export: TelemetryExport,
    ) -> BoxFuture<'_, ()> {
        match export {
            TelemetryExport::Logs(request) => {
                for resource_logs in &request.resource_logs {
                    self.read_resource_logs(holder, resource_logs);
                }
            }
            // Every launch sets Codex's trace exporter off.
            TelemetryExport::Traces(_) => {}
        }
        Box::pin(ready(()))
    }
}

// The newest stamp Codex put on any record `resource_logs` carries, completed response or not, in
// Unix milliseconds; `None` where none is stamped.
fn read_newest_record_ms(resource_logs: &ResourceLogs) -> Option<u64> {
    resource_logs
        .scope_logs
        .iter()
        .flat_map(|scope_logs| &scope_logs.log_records)
        .map(|record| record.observed_time_unix_nano / 1_000_000)
        .filter(|&at_ms| at_ms != 0)
        .max()
}

// The thread each record `resource_logs` carries names, completed response or not, whose rollout
// file the export may have grown.
fn read_named_threads(resource_logs: &ResourceLogs) -> HashSet<String> {
    resource_logs
        .scope_logs
        .iter()
        .flat_map(|scope_logs| &scope_logs.log_records)
        .filter_map(|record| {
            read_text(&record.attributes, CONVERSATION_KEY)
                .ok()
                .flatten()
        })
        .filter(|thread_id| !thread_id.is_empty())
        .map(str::to_owned)
        .collect()
}

// The tag `resource_logs`' resource carries, of either kind; `None` where it carries none a
// reader can read.
fn read_resource_tag(resource_logs: &ResourceLogs) -> Option<(CodexTagKind, u64)> {
    let attributes = &resource_logs.resource.as_ref()?.attributes;
    [CodexTagKind::Service, CodexTagKind::Exec]
        .into_iter()
        .find_map(|kind| Some((kind, read_count(attributes, kind.key()).ok()??)))
}

// Collects each completed response `resource_logs` states into `responses`, an exec's on
// `provider_account_id`, read synchronously so the exporter's answer, which the exec's clean exit
// waits for, comes only once they are collected. One past the hand-off's depth is refused.
fn collect_exec_responses(
    resource_logs: &ResourceLogs,
    provider_account_id: &ProviderAccountId,
    responses: &CodexExecResponses,
) {
    let read = read_codex_completed_responses(resource_logs, Some(provider_account_id));
    let mut collected = lock(responses);
    for mut response in read {
        if collected.len() >= CODEX_EXPORT_HAND_OFF_DEPTH {
            refuse_unplaced(
                &response.conversation_id,
                Some(provider_account_id.clone()),
                "the exec's collected responses are full",
            );
            continue;
        }
        response.provider_account_id = Some(provider_account_id.clone());
        collected.push(response);
    }
}

// When a response Codex observed at `observed_at_ms` ran, in Unix milliseconds: that time, else
// its export's arrival, `arrived_at_ms`, for one carrying no time.
fn ran_at_ms(observed_at_ms: u64, arrived_at_ms: u64) -> u64 {
    match observed_at_ms {
        0 => arrived_at_ms,
        observed_at_ms => observed_at_ms,
    }
}

// Charges each completed response `resource_logs` states outside any session, under the account
// `charge`'s launch's service ran on at the response's time, since its service is gone and no
// session takes it.
fn charge_ended(resource_logs: &ResourceLogs, charge: &CodexLaunchCharge) {
    let arrived_at_ms = read_unix_time_ms();
    let latest_account = charge.account_at(arrived_at_ms);
    let mut responses = read_codex_completed_responses(resource_logs, latest_account.as_ref());
    for response in &mut responses {
        response.provider_account_id =
            charge.account_at(ran_at_ms(response.observed_at_ms, arrived_at_ms));
    }
    charge.charge(responses);
}

// Refuses each completed response `resource_logs` states, naming its thread and `reason`, with no
// account, since no launch's charge outlives its tag to read one.
fn refuse_each(resource_logs: &ResourceLogs, reason: &str) {
    for response in read_codex_completed_responses(resource_logs, None) {
        refuse_unplaced(&response.conversation_id, None, reason);
    }
}
