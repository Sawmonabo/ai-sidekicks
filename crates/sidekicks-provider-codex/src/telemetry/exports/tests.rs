use std::sync::Arc;
use std::time::Duration;

use opentelemetry_proto::tonic::collector::logs::v1::ExportLogsServiceRequest;
use opentelemetry_proto::tonic::common::v1::any_value::Value;
use opentelemetry_proto::tonic::common::v1::{AnyValue, KeyValue};
use opentelemetry_proto::tonic::logs::v1::{LogRecord, ResourceLogs, ScopeLogs};
use opentelemetry_proto::tonic::resource::v1::Resource;
use rstest::rstest;
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_provider::bounded_poll::poll_until;
use sidekicks_provider::driver::diagnostics::RecordedEvents;
use sidekicks_provider::driver::ports::DriverPorts;
use sidekicks_provider::pricing::receiver::{TelemetryExport, TelemetryExportReader as _};
use sidekicks_provider::usage_delta_accountant::UsageAxisCounts;
use sidekicks_std::port_registration::PortRegistration;
use sidekicks_std::scheduler::Scheduler;
use sidekicks_std::scheduler::test_wall_clock::TestWallClock;
use tokio::sync::watch;
use tokio::time::Instant;
use tokio_util::task::TaskTracker;

use super::{CodexExportTag, CodexExports};
use crate::pricing::compose_codex_live_pricing;
use crate::service::supervisor::test_service::{
    ScriptedCodexService, start_scripted_account_service_for, start_scripted_codex_service,
};
use crate::session::inbound::CodexSessionInbound;
use crate::session::test_fixture::{TEST_THREAD, TestCodexSession};
use crate::telemetry::completed_response::tests::{codex_record, completed_response_attributes};
use crate::telemetry::exported_response::CodexExportedResponse;

// Two launches on one register whose drain runs: A on its own account, and B with a session on
// `TEST_THREAD` attached and a request turn settled, so B's export check is armed.
struct TwoLaunches {
    scheduler: Arc<Scheduler>,
    exports: Arc<CodexExports>,
    _a: ScriptedCodexService,
    tag_a: CodexExportTag,
    tag_b: CodexExportTag,
    b_session: TestCodexSession,
}

/// What names another launch in a record read under launch A's token.
enum ForeignRecord {
    /// The resource carries B's tag.
    OtherLaunchTag,
    /// The resource carries A's tag, the response B's thread, which A never streamed.
    OtherLaunchThread,
}

// A foreign record reaches no session: a forged tag is refused and counted once, and a response
// on a thread B streams that A never streamed is charged to A's account outside any session,
// refused nowhere; a response B's own token posts next is the first B's session takes, which the
// drain routes after A's. Killed by the launch found by the resource's tag alone, by a forged tag
// only logged, and by a thread of another launch's service filed on that launch's session (the
// foreign response reaches B's session first).
#[rstest]
#[case::other_launch_tag(ForeignRecord::OtherLaunchTag, 1)]
#[case::other_launch_thread(ForeignRecord::OtherLaunchThread, 0)]
#[tokio::test]
async fn a_record_under_one_launch_s_token_naming_another_launch_reaches_no_session(
    #[case] foreign: ForeignRecord,
    #[case] expected_refused: usize,
) {
    let recorded = RecordedEvents::default();
    let _recording = recorded.record_until_dropped();
    let mut two = TwoLaunches::start().await;
    let tag = match foreign {
        ForeignRecord::OtherLaunchTag => &two.tag_b,
        ForeignRecord::OtherLaunchThread => &two.tag_a,
    };
    two.exports
        .read_telemetry_export(
            two.tag_a.holder(),
            export_tagged(tag, vec![response_on(TEST_THREAD, 111)]),
        )
        .await;
    poll_until(|| refused(&recorded), |count| *count >= expected_refused).await;
    assert_eq!(
        export_checks(&two.scheduler),
        1,
        "B's export check is armed"
    );

    two.exports
        .read_telemetry_export(
            two.tag_b.holder(),
            export_tagged(&two.tag_b, vec![response_on(TEST_THREAD, 222)]),
        )
        .await;
    let first = two.next_exported().await;
    assert_eq!(first.response.counts.input, Some(222));
    assert_eq!(refused(&recorded), expected_refused);
}

/// How many export checks `scheduler` holds.
pub(crate) fn export_checks(scheduler: &Scheduler) -> usize {
    scheduler
        .waiting_job_names()
        .into_iter()
        .filter(|name| *name == "telemetry export check")
        .count()
}

/// A log export whose one resource carries `tag`, as Codex's SDK reads it from the launch, and
/// holds `records`.
pub(crate) fn export_tagged(tag: &CodexExportTag, records: Vec<LogRecord>) -> TelemetryExport {
    export_carrying(&tag.resource_attributes(), records)
}

/// A log export whose one resource carries `attributes`, a process's `OTEL_RESOURCE_ATTRIBUTES`
/// holding one pair, and holds `records`.
pub(crate) fn export_carrying(attributes: &str, records: Vec<LogRecord>) -> TelemetryExport {
    let (key, value) = attributes.split_once('=').expect("the tag is a pair");
    TelemetryExport::Logs(ExportLogsServiceRequest {
        resource_logs: vec![ResourceLogs {
            resource: Some(Resource {
                attributes: vec![KeyValue {
                    key: key.to_owned(),
                    value: Some(AnyValue {
                        value: Some(Value::StringValue(value.to_owned())),
                    }),
                    ..Default::default()
                }],
                ..Default::default()
            }),
            scope_logs: vec![ScopeLogs {
                log_records: records,
                ..Default::default()
            }],
            ..Default::default()
        }],
    })
}

// A completed response on `thread_id` of `input` input tokens, as Codex logs it.
fn response_on(thread_id: &str, input: u64) -> LogRecord {
    let counts = UsageAxisCounts {
        input: Some(input),
        output: Some(10),
        total: Some(input + 10),
        ..UsageAxisCounts::default()
    };
    codex_record(completed_response_attributes(thread_id, &counts))
}

/// How many records were refused and counted.
pub(crate) fn refused(recorded: &RecordedEvents) -> usize {
    recorded
        .counters()
        .iter()
        .filter(|counter| *counter == "driver.telemetry.recordRefused")
        .count()
}

/// The account launch A runs on, apart from B's.
fn launch_a_account() -> ProviderAccountId {
    ProviderAccountId::new("account-a".to_owned()).expect("the test's account id is valid")
}

impl TwoLaunches {
    async fn start() -> Self {
        let scheduler = Arc::new(Scheduler::start(
            Arc::new(TestWallClock::default()),
            None,
            watch::channel(0).1,
        ));
        let exports = Arc::new(CodexExports::new(
            Arc::clone(&scheduler),
            Arc::new(PortRegistration::new("request held")),
            Arc::new(PortRegistration::new("usage")),
            compose_codex_live_pricing(&DriverPorts::new()),
            TaskTracker::new(),
        ));
        let drain = exports
            .take_drain()
            .expect("the register's drain is untaken");
        tokio::spawn(drain.run(TaskTracker::new()));
        let a = start_scripted_account_service_for(launch_a_account());
        let b_session = TestCodexSession::start_on(start_scripted_codex_service()).await;
        let tag_a = exports.launched(&a.service);
        let tag_b = exports.launched(&b_session.scripted.service);
        exports.turn_settled(
            b_session.scripted.service.id(),
            b_session.task.record.session_id,
            true,
            Instant::now(),
        );
        assert_eq!(export_checks(&scheduler), 1);
        Self {
            scheduler,
            exports,
            _a: a,
            tag_a,
            tag_b,
            b_session,
        }
    }

    // The first completed response of the next hand-over B's session's queue takes, past every
    // other item.
    async fn next_exported(&mut self) -> CodexExportedResponse {
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let CodexSessionInbound::ExportedResponses(exported) =
                    self.b_session.task.next_item().await
                    && let Some(first) = exported.into_iter().next()
                {
                    return first;
                }
            }
        })
        .await
        .expect("a completed response reaches the session")
    }
}
