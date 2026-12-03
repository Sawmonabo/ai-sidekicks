use std::sync::Arc;

use secrecy::SecretString;
use serde_json::{Value, json};
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::workflow::run::id::WorkflowRunId;
use sidekicks_contracts::workflow::run::step::record::WorkflowStepKey;
use sidekicks_std::mutex_lock::lock;

use super::{
    EngineDecision, EngineIntent, EngineOutcome, EngineRecorder, StepEnding, StepTransition,
};
use crate::engine::ports::{EngineRecordSink, KeptEngineRecords};
use crate::kinds::{StepFailure, coded_step_error};
use crate::secrets::redaction::RunRedaction;

#[tokio::test]
async fn interleaved_diagnostics_correlate_each_runs_intents_without_leaking_secrets() {
    const RUN: &str = "0190a2b4-7c3d-7e5f-8a1b-2c3d4e5f6a7c";
    const OTHER_RUN: &str = "0190a2b4-7c3d-7e5f-8a1b-2c3d4e5f6a7b";
    const SECRET: &str = "correct-horse-battery-staple";
    let sink = Arc::new(KeptEngineRecords::default());
    let recorder = EngineRecorder::new(Arc::clone(&sink) as Arc<dyn EngineRecordSink>);
    let run = recorder.for_run(
        run_id(RUN),
        Arc::new(RunRedaction::new(&[SecretString::from(SECRET)])),
    );
    let other_run = recorder.for_run(run_id(OTHER_RUN), Arc::new(RunRedaction::new(&[])));
    let other_intent = other_run.intent(None, EngineIntent::DispatchingStep).await;
    let node_id = format!("deploy-{SECRET}");
    let step = step(RUN, &node_id);
    let failure = StepFailure::Failed(Box::new(coded_step_error(
        RefusalCode::WorkflowStepTimedOut,
        format!("the call with token {SECRET} timed out"),
        json!({}),
        None,
    )));

    run.decision(
        Some(&step),
        EngineDecision::StepReported(StepTransition::Settled(StepEnding::Failed(&failure))),
    )
    .await;
    run.decision(
        Some(&step),
        EngineDecision::Refused(RefusalCode::WorkflowRunNotCancelable),
    )
    .await;
    let resume = run
        .intent(
            Some(&step),
            EngineIntent::DispatchingResume {
                session_id: SessionId::new("0190a2b4-7c3d-7e5f-8a1b-2c3d4e5f6a7d")
                    .expect("the test's session id is a UUID"),
            },
        )
        .await;
    other_run.outcome(other_intent, EngineOutcome::Done).await;
    run.outcome(resume, EngineOutcome::Done).await;

    let lines = sink.lines();
    let sequence = |run: &str| {
        lines
            .iter()
            .filter(|line| line["workflowRunId"] == json!(run))
            .map(|line| {
                (
                    line["sequence"].clone(),
                    line.get("intentSequence").cloned(),
                )
            })
            .collect::<Vec<_>>()
    };
    assert_eq!(
        sequence(RUN),
        [
            (json!(1), None),
            (json!(2), None),
            (json!(3), None),
            (json!(4), Some(json!(3)))
        ]
    );
    assert_eq!(
        sequence(OTHER_RUN),
        [(json!(1), None), (json!(2), Some(json!(1)))]
    );
    recorder.end_run(run_id(OTHER_RUN));
    assert!(!lock(&recorder.sequences).contains_key(&run_id(OTHER_RUN)));
    assert_eq!(lines[1]["settlement"], json!("failed"));
    assert_eq!(lines[1]["failure"], json!("workflow.step.timedOut"));
    assert_eq!(lines[2]["code"], json!("workflow.run.notCancelable"));
    for line in &lines {
        let text = Value::Object(line.clone()).to_string();
        assert!(!text.contains(SECRET), "a line carries the secret: {text}");
        assert!(
            !text.contains("timed out"),
            "a line carries the message: {text}"
        );
    }
    let recorded_node = lines[1]["nodeId"].as_str().expect("the node id is text");
    assert!(recorded_node.starts_with("deploy-") && recorded_node != node_id);
}

/// The run of `uuid`'s text.
fn run_id(uuid: &str) -> WorkflowRunId {
    WorkflowRunId::new(uuid).expect("the test's run id is a UUID")
}

/// The first execution of node `node_id` in the run of `run_uuid`.
fn step(run_uuid: &str, node_id: &str) -> WorkflowStepKey {
    serde_json::from_value(json!({
        "workflowRunId": run_uuid, "nodeId": node_id, "attempt": 1, "executionIndex": 0,
    }))
    .expect("the test's step key reads")
}
