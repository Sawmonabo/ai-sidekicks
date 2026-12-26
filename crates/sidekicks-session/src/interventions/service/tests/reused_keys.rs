//! A reused key: the saved row's answer or a conflict for an interrupt, and for a `Send now` the
//! first's answer once its message left the queue, the request run again while it waits.

use std::sync::atomic::Ordering;

use futures::FutureExt as _;
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::run::intervention::AgentRunInterveneResponse;
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_provider::driver::contract::MockProviderDriver;

use super::{applied, device, harness, interrupt};
use crate::interventions::service::errors::InterventionError;
use crate::run::engine::test_fixture::stored_run_state;

// A reused key answers what the first request saved without a second dispatch or a hold of the
// queue, and refuses a request that asks for something else, also with no hold. Killed by
// dropping the payload comparison or the saved answer, or by taking the hold before the key's
// read.
#[tokio::test]
async fn a_reused_key_answers_the_saved_result_or_refuses_another_request() {
    let mut driver = MockProviderDriver::new();
    driver
        .expect_apply_intervention()
        .times(1)
        .returning(|_| async { Ok(applied()) }.boxed());
    let harness = harness(driver).await;

    let first = harness
        .service
        .apply_intervention(interrupt(harness.run_id, 1, "stop"), device(), None)
        .await
        .expect("the first request applies")
        .answer;
    let again = harness
        .service
        .apply_intervention(interrupt(harness.run_id, 1, "stop"), device(), None)
        .await
        .expect("the same request answers again")
        .answer;
    let conflict = harness
        .service
        .apply_intervention(
            interrupt(harness.run_id, 1, "another reason"),
            device(),
            None,
        )
        .await
        .expect_err("another request under the key is refused");

    let AgentRunInterveneResponse::Applied {
        intervention_id, ..
    } = first
    else {
        panic!("the first request applies, got {first:?}");
    };
    let AgentRunInterveneResponse::Applied {
        intervention_id: saved,
        ..
    } = again
    else {
        panic!("the same request answers the saved result, got {again:?}");
    };
    assert_eq!(saved, intervention_id);
    let InterventionError::Refused(DomainError { code, detail, .. }) = conflict else {
        panic!("a conflict is a refusal, got {conflict:?}");
    };
    assert_eq!(code, RefusalCode::AgentInterventionIdempotencyConflict);
    let detail = detail.expect("the refusal names the run and the saved intervention");
    assert_eq!(detail["targetRunId"], harness.run_id.text().as_str());
    assert_eq!(detail["interventionId"], intervention_id.text().as_str());
    assert_eq!(harness.stored_rows().len(), 1);
    assert_eq!(harness.holds_taken.load(Ordering::SeqCst), 1);
    assert_eq!(
        stored_run_state(&harness.database, &harness.run_id).0,
        "interrupted"
    );
}
