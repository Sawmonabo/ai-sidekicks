//! A session's completed responses from Codex's log export, on a sink that decides each sighting
//! by the usage record's own statements: each counted once on its session whichever of the stream,
//! the export and the rollout line comes first, a reviewer fork's joined to its review window or
//! live turn, a request turn's settle arming one export check, and the session's rollout file read
//! for what no export carried while the export is stopped, each pass on from the last and on past
//! the export's return.

use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, UNIX_EPOCH};

use opentelemetry_proto::tonic::logs::v1::LogRecord;
use serde_json::{Value, json};
use sidekicks_std::unix_time::read_unix_time_ms;
use tokio::sync::watch;

use super::usage::{GatedUsage, answer_region_read, token_usage_frame};
use super::{LiveCodexSession, TEST_TURN};
use crate::driver::codex::session::test_fixture::{TEST_THREAD, turn_completed, turn_started};
use crate::driver::codex::telemetry::completed_response::tests::{
    codex_record, completed_response_attributes,
};
use crate::driver::codex::telemetry::exports::tests::export_tagged;
use crate::driver::codex::telemetry::exports::{CodexExportTag, CodexExports};
use crate::pricing::receiver::TelemetryExportReader as _;
use crate::usage_delta_accountant::UsageAxisCounts;

/// A live session on a paused clock, its run open on its turns, its spend recorded through an
/// open gate, [`TEST_TURN`] started and its service's launch registered with the drain running.
pub(super) struct ExportingSession {
    pub(super) live: LiveCodexSession,
    pub(super) usage: Arc<GatedUsage>,
    exports: Arc<CodexExports>,
    tag: CodexExportTag,
    // Whether the launch's one region read was answered.
    is_launch_region_answered: bool,
}

impl ExportingSession {
    pub(super) async fn start(turns: &[&str]) -> Self {
        let live = LiveCodexSession::on_turns(turns).await;
        tokio::time::pause();
        let usage = Arc::new(GatedUsage::new(watch::channel(true).1));
        assert!(
            live.driver
                .ports
                .usage
                .register(Arc::clone(&usage) as _)
                .is_ok()
        );
        // The scripted service's own register, which its scheduler is reached through.
        let exports = Arc::clone(&live.scripted.service.dependencies().exports);
        let drain = exports
            .take_drain()
            .expect("the register's drain is untaken");
        tokio::spawn(drain.run(tokio_util::task::TaskTracker::new()));
        let tag = exports.launched(&live.scripted.service);
        live.scripted.script.send(&turn_started(TEST_TURN));
        Self {
            live,
            usage,
            exports,
            tag,
            is_launch_region_answered: false,
        }
    }

    // Answers the launch's region read, which its first export's work, or its first pass reading
    // its rollout files, makes before anything else; once per launch. The session's recorder reads
    // the same way, so whichever comes first is answered here and the other by the test.
    async fn answer_launch_region_read(&mut self) {
        if !self.is_launch_region_answered {
            answer_region_read(&mut self.live.scripted).await;
            self.is_launch_region_answered = true;
        }
    }

    // A reading stating one response of `counts` as both the thread's total and its last.
    fn state(&self, counts: &UsageAxisCounts) {
        let wire = wire_counts(counts);
        self.live
            .scripted
            .script
            .send(&token_usage_frame(TEST_THREAD, &wire, &wire));
    }

    // An export of one completed response of `counts` on the session's thread.
    async fn export(&mut self, counts: &UsageAxisCounts) {
        let record = codex_record(completed_response_attributes(TEST_THREAD, counts));
        self.export_records(vec![record]).await;
    }

    // An export of `records` under the launch's tag, the launch's region read answered.
    pub(super) async fn export_records(&mut self, records: Vec<LogRecord>) {
        self.exports
            .read_telemetry_export(self.tag.holder(), export_tagged(&self.tag, records))
            .await;
        self.answer_launch_region_read().await;
    }

    // Relaunches the session's service, its old tag let go, and sweeps the register, which ends
    // the old launch.
    pub(super) fn relaunch(&mut self) {
        let relaunch = self.exports.launched(&self.live.scripted.service);
        drop(std::mem::replace(&mut self.tag, relaunch));
        self.is_launch_region_answered = false;
        self.exports.is_exporting(self.live.scripted.service.id());
    }

    pub(super) fn complete_turn(&self) {
        self.live
            .scripted
            .script
            .send(&turn_completed(TEST_THREAD, TEST_TURN, "completed"));
    }

    // Appends `lines` to the rollout file at `path`.
    fn append_rollout(path: &Path, lines: &[String]) {
        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .open(path)
            .expect("the rollout file opens");
        file.write_all((lines.join("\n") + "\n").as_bytes())
            .expect("the lines are written");
    }

    // Writes the rollout under the service home in the local day folder of its first line.
    fn write_rollout(&self, thread_id: &str, at_ms: u64, lines: &[String]) -> PathBuf {
        let day = jiff::Timestamp::from_millisecond(i64::try_from(at_ms).expect("a test stamp"))
            .expect("the test's stamp is a time")
            .to_zoned(jiff::tz::TimeZone::system())
            .date();
        let folder = self
            .live
            .scripted
            .service
            .home()
            .codex_home
            .join("sessions")
            .join(format!("{:04}", day.year()))
            .join(format!("{:02}", day.month()))
            .join(format!("{:02}", day.day()));
        std::fs::create_dir_all(&folder).expect("the day folder is made");
        let path = folder.join(format!("rollout-2026-11-09T10-00-00-{thread_id}.jsonl"));
        let mut file = std::fs::File::create(&path).expect("the rollout file is made");
        file.write_all((lines.join("\n") + "\n").as_bytes())
            .expect("the lines are written");
        // The filesystem's clock can put a fresh file just before the launch's registration.
        file.set_modified(UNIX_EPOCH + Duration::from_millis(at_ms))
            .expect("the rollout has its recorded time");
        path
    }

    // Answers a fallback pass's listing of the recent helpers with none, the launch's region read
    // answered first.
    pub(super) async fn answer_helper_listing(&mut self) {
        self.answer_launch_region_read().await;
        let listing = self.live.scripted.next_request("thread/list").await;
        self.live
            .scripted
            .script
            .answer(&listing, &json!({"data": [], "nextCursor": null}));
    }
}

pub(super) fn counts(input: u64, output: u64) -> UsageAxisCounts {
    UsageAxisCounts {
        input: Some(input),
        output: Some(output),
        total: Some(input + output),
        ..UsageAxisCounts::default()
    }
}

// `counts` as a usage reading's breakdown carries them.
pub(super) fn wire_counts(counts: &UsageAxisCounts) -> Value {
    json!({
        "inputTokens": counts.input,
        "outputTokens": counts.output,
        "totalTokens": counts.total,
    })
}

// A completed response on `thread_id` carrying `counts` and the person's identity, observed at
// `observed_at_ms`.
pub(super) fn stamped_record(
    thread_id: &str,
    counts: &UsageAxisCounts,
    observed_at_ms: u64,
) -> LogRecord {
    LogRecord {
        observed_time_unix_nano: observed_at_ms * 1_000_000,
        ..codex_record(completed_response_attributes(thread_id, counts))
    }
}

// One rollout line of `kind` holding `payload`, stamped at `at_ms`.
pub(super) fn rollout_line(at_ms: u64, kind: &str, payload: &Value) -> String {
    let at = i64::try_from(at_ms)
        .ok()
        .and_then(|at_ms| jiff::Timestamp::from_millisecond(at_ms).ok())
        .expect("the test's stamp is a time");
    json!({"timestamp": at.to_string(), "type": kind, "payload": payload}).to_string()
}

// The usage record of `response_id` on the session's thread and `turn_id`, stamped at `at_ms`.
pub(super) fn rollout_record(
    at_ms: u64,
    turn_id: &str,
    response_id: &str,
    input: u64,
    output: u64,
) -> String {
    let usage = json!({
        "input_tokens": input,
        "cached_input_tokens": 0,
        "output_tokens": output,
        "reasoning_output_tokens": 0,
        "total_tokens": input + output,
    });
    let payload = json!({
        "thread_id": TEST_THREAD,
        "turn_id": turn_id,
        "response_id": response_id,
        "usage": usage,
    });
    rollout_line(at_ms, "token_usage_record", &payload)
}

// The context line of `turn_id`, naming its model, stamped at `at_ms`.
pub(super) fn turn_context(at_ms: u64, turn_id: &str) -> String {
    rollout_line(
        at_ms,
        "turn_context",
        &json!({"turn_id": turn_id, "model": "gpt-5"}),
    )
}

// The session's thread's rollout file through [`TEST_TURN`]: its thread named, the response the
// stream states and a warm-up it never states, each stamped at `at_ms`.
fn first_turn_rollout(at_ms: u64) -> Vec<String> {
    vec![
        rollout_line(
            at_ms,
            "session_meta",
            &json!({"id": TEST_THREAD, "source": "cli"}),
        ),
        turn_context(at_ms, TEST_TURN),
        rollout_record(at_ms, TEST_TURN, "response-stated", 1_000, 500),
        rollout_record(at_ms, TEST_TURN, "response-warm-up", 2, 0),
    ]
}

/// The session's second turn, after [`TEST_TURN`] settles.
pub(super) const SECOND_TURN: &str = "turn-2";

// A response whose export comes late, after the pass priced its line, counts once: the late export
// is passed over by its sighting, and the export's other response counts. Killed by an export's
// key composed apart from the line's (the late response counted twice, five rows).
#[tokio::test]
async fn a_late_export_s_response_read_first_from_the_file_counts_once() {
    let mut session = ExportingSession::start(&[TEST_TURN]).await;
    let at_ms = read_unix_time_ms();
    let mut lines = first_turn_rollout(at_ms);
    lines.push(rollout_record(at_ms, TEST_TURN, "response-late", 7, 1));
    session.write_rollout(TEST_THREAD, at_ms, &lines);
    session.state(&counts(1_000, 500));
    answer_region_read(&mut session.live.scripted).await;
    session.complete_turn();
    session.answer_helper_listing().await;
    assert_eq!(
        session.usage.rows_once_decided(4).await,
        [
            (Some(1_000), Some(500)),
            (Some(2), Some(0)),
            (Some(7), Some(1))
        ]
    );

    // Logged before its line was written; the later record is of a response no line states yet.
    session
        .export_records(vec![
            stamped_record(TEST_THREAD, &counts(7, 1), at_ms - 5),
            stamped_record(TEST_THREAD, &counts(4, 4), at_ms + 10),
        ])
        .await;

    let mut rows = session.usage.rows_once_decided(6).await;
    rows.sort_unstable();
    assert_eq!(
        rows,
        [
            (Some(2), Some(0)),
            (Some(4), Some(4)),
            (Some(7), Some(1)),
            (Some(1_000), Some(500)),
        ]
    );
}

// A turn event of `kind` on `turn_id` in a rollout file, stamped at `at_ms`.
fn turn_event(at_ms: u64, kind: &str, turn_id: &str) -> String {
    rollout_line(
        at_ms,
        "event_msg",
        &json!({"type": kind, "turn_id": turn_id}),
    )
}

// After the export returns, the session's file is read on at each export until the turn live at
// the returning export's newest record ends: a response whose export was lost, its line written
// after the last pass, counts once from the file at the next export, and each exported response
// counts once. Killed by letting the file go as the export returns (the lost response counted
// nowhere, four rows) and by the returned export's response priced from the file too (six rows).
#[tokio::test]
async fn a_lost_response_written_after_the_export_returns_counts_once_from_the_file() {
    let mut session = ExportingSession::start(&[TEST_TURN]).await;
    let at_ms = read_unix_time_ms();
    let rollout = session.write_rollout(TEST_THREAD, at_ms, &first_turn_rollout(at_ms));
    session.state(&counts(1_000, 500));
    answer_region_read(&mut session.live.scripted).await;
    session.complete_turn();
    session.answer_helper_listing().await;
    assert_eq!(
        session.usage.rows_once_decided(3).await,
        [(Some(1_000), Some(500)), (Some(2), Some(0))]
    );

    let returned_at_ms = at_ms + 1_000;
    ExportingSession::append_rollout(
        &rollout,
        &[
            turn_context(returned_at_ms, SECOND_TURN),
            turn_event(returned_at_ms, "task_started", SECOND_TURN),
            rollout_record(returned_at_ms + 5, SECOND_TURN, "response-returned", 7, 1),
        ],
    );
    session
        .export_records(vec![stamped_record(
            TEST_THREAD,
            &counts(7, 1),
            returned_at_ms,
        )])
        .await;
    assert_eq!(session.usage.rows_once_decided(5).await.len(), 3);

    ExportingSession::append_rollout(
        &rollout,
        &[
            rollout_record(returned_at_ms + 60, SECOND_TURN, "response-lost", 9, 3),
            turn_event(returned_at_ms + 70, "task_complete", SECOND_TURN),
        ],
    );
    session
        .export_records(vec![stamped_record(
            TEST_THREAD,
            &counts(4, 4),
            returned_at_ms + 100,
        )])
        .await;

    let mut rows = session.usage.rows_once_decided(7).await;
    rows.sort_unstable();
    assert_eq!(
        rows,
        [
            (Some(2), Some(0)),
            (Some(4), Some(4)),
            (Some(7), Some(1)),
            (Some(9), Some(3)),
            (Some(1_000), Some(500)),
        ]
    );
}
