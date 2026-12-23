use std::fmt::Write as _;
use std::sync::Arc;

use garde::Validate as _;
use rstest::rstest;
use rusqlite::params;
use serde_json::{Value, json};
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::session::event_cursor::encode_event_cursor;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::transcript::limits::TRANSCRIPT_ROW_BODY_INLINE_MAX_BYTES;
use sidekicks_contracts::transcript::operations::{TranscriptReadRequest, TranscriptReadResponse};
use sidekicks_contracts::wire::id::mint_uuid_v7;
use sidekicks_provider::driver::contract::{MockProviderDriver, ProviderDriver};
use sidekicks_provider::driver::task_list::TaskListChange;
use sidekicks_store::database::writer::test_file::{TestDatabase, insert_lead, test_session_id};
use sidekicks_store::events::test_log::AT;

use super::{TranscriptReadError, read_transcript_window};
use crate::questions::schema::schema_parts;
use crate::transcript::block_cut::{BlockParse, MARKDOWN_PARSE};
use crate::transcript::body::starts_cache::BlockCuts;
use crate::transcript::test_log::{
    STALLING_TEXT, TranscriptTestLog, stalling_parse, wire_block_starts, wire_message,
};

#[test]
fn an_anchored_read_lands_a_standing_row_and_refuses_one_that_left() {
    let database = TestDatabase::new(schema_parts());
    let writer = database.opener()().expect("the test creates its database");
    let session_id = test_session_id();
    let session = session_id.text();
    for sequence in 0..5 {
        writer
            .execute(
                "INSERT INTO session_events
                   (id, session_id, sequence, occurred_at, monotonic_ns, category, type,
                    payload)
                 VALUES (?1, ?2, ?3, ?4, 0, 'sessionLifecycle', 'session.pinned', ?5)",
                params![
                    mint_uuid_v7().to_string(),
                    session.as_str(),
                    sequence,
                    AT,
                    json!({ "sessionId": session_id, "at": AT }).to_string()
                ],
            )
            .expect("the test writes its row");
    }
    // The row at sequence 2 is left out of every read, as a skipped damaged row is.
    writer
        .execute(
            "INSERT INTO session_events
               (id, session_id, sequence, occurred_at, monotonic_ns, category, type, payload)
             VALUES (?1, ?2, 5, ?3, 0, 'recoveryEvents', 'session.damagedEvents.skipped', ?4)",
            params![
                mint_uuid_v7().to_string(),
                session.as_str(),
                AT,
                json!({ "sessionId": session_id, "fromSequence": 2, "toSequence": 2 }).to_string()
            ],
        )
        .expect("the test writes the skip");
    let reader = database.reader();
    let no_damage = |_: &SessionId| None;

    let TranscriptReadResponse::Continuing(page) = read_transcript_window(
        &reader,
        &no_damage,
        &|_| None,
        &anchored_read(&session_id, 3),
        MARKDOWN_PARSE,
    )
    .expect("a standing row answers its window") else {
        panic!("rows remain before the window, so the page continues");
    };
    let sequences: Vec<u64> = page
        .entries
        .as_slice()
        .iter()
        .map(|row| row.sequence().get())
        .collect();
    assert_eq!(sequences, [1, 3, 4]);
    assert_eq!(
        page.next_cursor,
        encode_event_cursor(0).expect("a test position is a cursor")
    );

    assert_eq!(
        refusal_code(read_transcript_window(
            &reader,
            &no_damage,
            &|_| None,
            &anchored_read(&session_id, 2),
            MARKDOWN_PARSE,
        )),
        RefusalCode::TranscriptRowNotFound
    );
    assert_eq!(
        refusal_code(read_transcript_window(
            &reader,
            &no_damage,
            &|_| None,
            &anchored_read(&test_session_id(), 3),
            MARKDOWN_PARSE,
        )),
        RefusalCode::SessionNotFound
    );
}

// Killed by an ask's row filed off its holder's run, or a row naming no run refused off the run arm
// by its type or its category, a workflow wait's ask or a stop of every child: each fails the
// whole page's contract. A message moved while it waited files under the run that took it and
// keeps the run it was sent toward in its payload; killed by refusing that row's contract, by
// filing it under the run it was sent toward, or by rewriting its payload.
#[test]
fn a_page_of_asks_a_child_stop_and_a_moved_message_files_each_row_under_its_run() {
    let log = TranscriptTestLog::new(schema_parts());
    let session_id = log.session_log.session_id;
    let run_id = log.session_log.run_id;
    let wait = json!({
        "kind": "wait",
        "workflowRunId": mint_uuid_v7().to_string(),
        "waitId": mint_uuid_v7().to_string(),
    });
    for holder in [json!({ "kind": "run", "runId": run_id }), wait] {
        let ask = json!({
            "sessionId": session_id,
            "holder": holder,
            "approvalRequestId": mint_uuid_v7().to_string(),
            "category": "toolExecution",
            "scope": session_id,
        });
        let mut requested = ask.clone();
        requested["requestedBy"] = json!("Bash");
        requested["resourceDescriptor"] = json!({
            "subject": "git push", "standingAllowOffered": false,
            "projectScopeOffered": false, "editable": false,
        });
        let mut approved = ask;
        approved["effectiveScope"] = json!(session_id);
        approved["deviceId"] = json!("device-1");
        approved["clientResolutionId"] = json!(mint_uuid_v7().to_string());
        for (event_type, payload) in [
            ("approval.requested", requested),
            ("approval.approved", approved),
        ] {
            log.session_log
                .write(json!({ "type": event_type, "payload": payload }), None);
        }
    }
    log.session_log.write(
        json!({
            "type": "agent.children.stopped",
            "payload": { "word": "stopped", "reached": [], "names": [] },
        }),
        None,
    );
    let took_it = mint_uuid_v7().to_string();
    let queue_item_id = mint_uuid_v7().to_string();
    for (event_type, payload) in [
        (
            "user.message.sent",
            json!({
                "sessionId": session_id,
                "queueItemId": queue_item_id,
                "runId": run_id,
                "actor": "device-1",
                "message": "carry on",
                "firstWords": "carry on",
            }),
        ),
        (
            "user.message.moved",
            json!({ "sessionId": session_id, "queueItemId": queue_item_id, "runId": took_it }),
        ),
    ] {
        log.session_log
            .write(json!({ "type": event_type, "payload": payload }), None);
    }
    let request: TranscriptReadRequest = serde_json::from_value(json!({ "sessionId": session_id }))
        .expect("the test's request reads");

    let response = read_transcript_window(
        &log.session_log.reader(),
        &|_: &SessionId| None,
        &|_| None,
        &request,
        MARKDOWN_PARSE,
    )
    .expect("the window reads");

    response
        .validate()
        .expect("a page of asks, a child stop and a moved message keeps its contract");
    let page = wire_message(&response).0;
    let rows: Vec<(&str, &str, Option<&str>, Option<&str>)> = page["entries"]
        .as_array()
        .expect("a page holds entries")
        .iter()
        .map(|row| {
            (
                row["type"].as_str().expect("a row has a type"),
                row["kind"].as_str().expect("a row has a kind"),
                row["runId"].as_str(),
                row["payload"]["runId"].as_str(),
            )
        })
        .collect();
    let run = Some(run_id.to_string());
    let run = run.as_deref();
    let took_it = Some(took_it.as_str());
    assert_eq!(
        rows,
        [
            ("approval.requested", "run", run, None),
            ("approval.approved", "run", run, None),
            ("approval.requested", "general", None, None),
            ("approval.approved", "general", None, None),
            ("agent.children.stopped", "general", None, None),
            ("user.message.sent", "run", took_it, run),
            ("user.message.moved", "run", took_it, took_it),
        ]
    );
}

// One step of a reply's log.
#[derive(Clone, Copy, Debug)]
enum Step {
    // A reply piece: its message, its block and its text.
    Reply(&'static str, Option<(u64, u64)>, &'static str),
    // A completed tool call.
    Tool,
}

// Killed by keying the join on the message alone, on the block alone, or on adjacency.
#[rstest]
#[case::blocks_of_one_message_stay_apart(
    &[
        Step::Reply("m1", Some((0, 1)), "Let me look."),
        Step::Tool,
        Step::Reply("m1", Some((2, 1)), "Found it."),
    ],
    &["Let me look.", "tool", "Found it."]
)]
#[case::a_tool_result_inside_a_block(
    &[
        Step::Reply("m1", Some((0, 1)), "Reading "),
        Step::Tool,
        Step::Reply("m1", Some((0, 1)), "the file."),
    ],
    &["Reading the file.", "tool"]
)]
#[case::a_plan_block_inside_a_message(
    &[
        Step::Reply("item", Some((0, 1)), "Step one, "),
        Step::Reply("item", Some((1, 1)), "1. Read"),
        Step::Reply("item", Some((0, 1)), "step two."),
    ],
    &["Step one, step two.", "1. Read"]
)]
#[case::the_same_block_of_two_messages(
    &[Step::Reply("m1", Some((0, 1)), "First."), Step::Reply("m2", Some((0, 1)), "Second.")],
    &["First.", "Second."]
)]
fn a_reply_rejoins_only_the_pieces_of_its_message_and_block(
    #[case] steps: &[Step],
    #[case] rows: &[&str],
) {
    let log = TranscriptTestLog::new(crate::questions::schema::schema_parts());
    for step in steps {
        match *step {
            Step::Reply(message_id, block, body) => {
                log.session_log.reply(message_id, block, body);
            }
            Step::Tool => {
                log.session_log
                    .tool_completion(log.session_log.run_id, "call-1", None, Some("ok"));
            }
        }
    }
    assert_eq!(row_bodies(&read(&log, json!({}))), rows);
}

// Killed by a body read of the anchor's own piece, and by a part cut inside a character.
#[test]
fn compressed_replies_and_tool_output_read_back_whole_in_parts() {
    let log = TranscriptTestLog::new(crate::questions::schema::schema_parts());
    // Each piece is stored compressed, and the three together are over one page.
    let pieces: Vec<String> = ["\u{e9}", "\u{1f600}", "\u{5b57}"]
        .iter()
        .map(|character| format!("{}.", character.repeat(120_000)))
        .collect();
    let (_, row_id) = log.session_log.reply("long", Some((0, 1)), &pieces[0]);
    log.session_log.reply("long", Some((0, 1)), &pieces[1]);
    log.session_log.reply("long", Some((0, 1)), &pieces[2]);
    let whole = pieces.concat();
    assert!(whole.len() > sidekicks_contracts::jsonrpc::page::PAGE_MAX_BYTES);

    assert_body_parts(&log, &row_id, &whole);

    let session_log = &log.session_log;
    let mut whole = String::new();
    for line in 0..160_000 {
        writeln!(whole, "{line:>6} \u{e9}output").expect("a string takes text");
    }
    let (sequence, row_id) =
        session_log.tool_completion(session_log.run_id, "call-1", None, Some(&whole));
    let stored_bytes: i64 = session_log
        .reader()
        .query_row(
            "SELECT length(content_payload) FROM session_events WHERE sequence = ?1",
            [sequence],
            |row| row.get(0),
        )
        .expect("the row reads");
    assert!(usize::try_from(stored_bytes).expect("a length") < whole.len() / 2);

    let page = read(&log, json!({}));
    let output = page["entries"]
        .as_array()
        .expect("the page holds entries")
        .iter()
        .find(|row| row["id"].as_str() == Some(row_id.as_str()))
        .expect("the tool output is listed");
    let content = &output["content"];
    assert_eq!(content["contentLength"], whole.len());
    assert!(content.get("body").is_none(), "{content}");

    assert_body_parts(&log, &row_id, &whole);
}

// Killed by the window's cut call removed, by an open row cut as ended, whose last starts could
// still move, by a later row of the run ending it, by its turn's end not ending it, by a stalled
// cut not refused, and by one row's failed cut failing the page or another row.
#[test]
fn a_window_cuts_reply_rows_into_blocks_and_a_failed_cut_fails_its_row_alone() {
    let log = TranscriptTestLog::new(crate::questions::schema::schema_parts());
    let text = "First.\n\nSecond.\n\nThird.\n\nFourth.\n";
    log.session_log.reply("m1", Some((0, 1)), &text[..17]);
    log.session_log.reply("m1", Some((0, 1)), &text[17..]);
    let stalling = format!("Before.\n\n{STALLING_TEXT}\n");
    log.session_log.reply("m2", Some((0, 1)), &stalling);

    let (open_page, open_attachments) = read_with_attachments(&log, json!({}), stalling_parse);
    let open = wire_block_starts(
        &row_with_body(&open_page, text)["content"]["blockStarts"],
        &open_attachments,
    );
    log.turn_end(log.session_log.run_id, 1);
    let (page, attachments) = read_with_attachments(&log, json!({}), stalling_parse);
    let ended = wire_block_starts(
        &row_with_body(&page, text)["content"]["blockStarts"],
        &attachments,
    );
    assert_eq!(ended, [0, 8, 17, 25]);
    assert!(!open.is_empty() && open.len() < ended.len());
    assert_eq!(open, ended[..open.len()]);
    let failed = &row_with_body(&page, &stalling)["content"];
    assert_eq!(failed["blockCutFailure"], "stalled");
    assert!(failed.get("blockStarts").is_none());
}

// A read whose stretches are all task-list calls past the request's cap answers an empty page that
// continues after the last stretch it passed over, and the read from there finds the row behind
// them. Killed by passing over stretches without a cap (the first page reads on to the row), and
// by a capped page continuing from where it was asked to read (the second page is empty again).
#[test]
fn a_read_past_its_cap_of_task_list_stretches_continues_empty_after_them() {
    const LIMIT: usize = 2;
    let log = TranscriptTestLog::new(schema_parts());
    let session_log = &log.session_log;
    insert_lead(
        &session_log.database,
        session_log.session_id,
        "test-provider",
    );
    let tool_row = |event_type: &str, tool_name: &str, call: usize, body: &str| {
        session_log
            .write(
                json!({
                    "type": event_type,
                    "payload": {
                        "sessionId": session_log.session_id,
                        "runId": session_log.run_id,
                        "toolName": tool_name,
                        "toolCallId": format!("{tool_name}-call-{call}"),
                    },
                }),
                Some(body),
            )
            .0
    };
    let task_list_events = super::PASSED_OVER_STRETCHES_MAX * LIMIT;
    let mut last_task_list_event = 0;
    for call in 0..task_list_events / 2 {
        tool_row(
            "agent.toolCall.invoked",
            "task-list",
            call,
            r#"{"tasks":[]}"#,
        );
        last_task_list_event = tool_row("agent.toolCall.completed", "task-list", call, "Updated.");
    }
    let read_opening = tool_row("agent.toolCall.invoked", "read", 0, "{}");
    let mut driver = MockProviderDriver::new();
    driver
        .expect_task_list_change()
        .returning(|call| (call.tool_name == "task-list").then_some(TaskListChange::Nothing));
    let driver: Arc<dyn ProviderDriver> = Arc::new(driver);
    let driver_of = move |_: &ProviderId| Some(Arc::clone(&driver));
    let read_after = |after: Value| {
        read_transcript_window(
            &session_log.reader(),
            &|_: &SessionId| None,
            &driver_of,
            &serde_json::from_value(json!({
                "sessionId": session_log.session_id,
                "afterCursor": after,
                "limit": LIMIT,
            }))
            .expect("the test's request reads"),
            MARKDOWN_PARSE,
        )
        .expect("the window reads")
    };

    let TranscriptReadResponse::Continuing(capped) = read_after(cursor(0)) else {
        panic!("the capped page continues");
    };
    let rest = read_after(serde_json::to_value(&capped.next_cursor).expect("a cursor writes"));

    assert_eq!(capped.entries.as_slice(), []);
    assert_eq!(
        Some(capped.next_cursor),
        encode_event_cursor(last_task_list_event).ok()
    );
    let TranscriptReadResponse::Terminal(rest) = rest else {
        panic!("the read after the capped page reaches the end of the log");
    };
    let sequences: Vec<i64> = rest
        .entries
        .as_slice()
        .iter()
        .map(|row| i64::from(row.sequence()))
        .collect();
    assert_eq!(sequences, [read_opening]);
}

// Killed by the forward count taken from the newest, largest rows, which keeps fewer rows, and by
// the cut continuing after the whole stretch, which skips the rows it cut.
#[test]
fn pages_cut_by_the_budget_continue_in_both_directions() {
    let log = TranscriptTestLog::new(schema_parts());
    let sequences = growing_replies(&log);

    let first = read(&log, json!({ "limit": 64 }));
    assert_eq!(first["hasMore"], true);
    assert_eq!(row_indices(&first), (0..31).collect::<Vec<_>>());

    let mut read_back = row_indices(&first);
    let mut page = first;
    while page["hasMore"] == true {
        page = read(
            &log,
            json!({ "afterCursor": page["nextCursor"], "limit": 64 }),
        );
        read_back.extend(row_indices(&page));
    }
    assert_eq!(read_back, (0..40).collect::<Vec<_>>());

    let head = *sequences.last().expect("the case writes replies");

    let first = read(&log, json!({ "beforeCursor": cursor(head), "limit": 64 }));
    assert_eq!(first["hasMore"], true);
    assert_eq!(row_indices(&first), (10..40).collect::<Vec<_>>());

    let mut pages = vec![row_indices(&first)];
    let mut page = first;
    while page["hasMore"] == true {
        page = read(
            &log,
            json!({ "beforeCursor": page["nextCursor"], "limit": 64 }),
        );
        pages.push(row_indices(&page));
    }
    let read_back: Vec<usize> = pages.into_iter().rev().flatten().collect();
    assert_eq!(read_back, (0..40).collect::<Vec<_>>());
}

// Forty-one replies of one size near the inline maximum, read around the 21st with room for 20
// rows on each side, so only the cut leaves rows before the page. Killed by the budget counted in
// log order, which keeps the oldest rows and answers `Terminal`; by the cut continuing before the
// whole stretch, which skips the rows it cut; and by the page continuing only when the read found
// more rows than it keeps, which answers `Terminal` with rows left before it.
#[test]
fn an_anchored_page_the_budget_cuts_keeps_the_rows_nearest_its_anchor_and_continues_before_them() {
    let log = TranscriptTestLog::new(schema_parts());
    let sequences = write_replies(&log, [32_000; 41]);

    let first = read(
        &log,
        json!({ "aroundCursor": cursor(sequences[20]), "limit": 41 }),
    );
    assert_eq!(first["hasMore"], true);
    let kept = row_indices(&first);
    assert_eq!(kept, (6..36).collect::<Vec<_>>());
    assert_eq!(first["nextCursor"], cursor(sequences[6] - 1));

    let mut pages = Vec::new();
    let mut page = first;
    while page["hasMore"] == true {
        page = read(
            &log,
            json!({ "beforeCursor": page["nextCursor"], "limit": 41 }),
        );
        pages.push(row_indices(&page));
    }
    let earlier: Vec<usize> = pages.into_iter().rev().flatten().collect();
    assert_eq!(earlier, (0..6).collect::<Vec<_>>());
}

// Writes one reply per size in `sizes`, each its own message, whose body is its index in two
// digits then filler to that size; answers each reply's sequence.
fn write_replies(log: &TranscriptTestLog, sizes: impl IntoIterator<Item = usize>) -> Vec<i64> {
    sizes
        .into_iter()
        .enumerate()
        .map(|(index, size)| {
            assert!(size <= TRANSCRIPT_ROW_BODY_INLINE_MAX_BYTES);
            let body = format!("{index:02}{}", "x".repeat(size - 2));
            log.session_log
                .reply(&format!("m{index}"), Some((0, 1)), &body)
                .0
        })
        .collect()
}

// The index each row of `page` was written at.
fn row_indices(page: &Value) -> Vec<usize> {
    row_bodies(page)
        .iter()
        .map(|body| body[..2].parse().expect("each body starts with its index"))
        .collect()
}

// Forty replies, each larger than the one before, that together pass the budget well before the
// limit.
fn growing_replies(log: &TranscriptTestLog) -> Vec<i64> {
    write_replies(log, (0..40).map(|index| 30_000 + 60 * index))
}

fn assert_body_parts(log: &TranscriptTestLog, row_id: &str, expected: &str) {
    let block_cuts = BlockCuts::default();
    let mut read_back = String::new();
    let mut offset = Some(0);
    let mut parts = 0;
    while let Some(part_offset) = offset {
        let part = log
            .read_body_part(row_id, part_offset, &block_cuts)
            .expect("the body part reads");
        assert_eq!(part["offset"], part_offset);
        assert_eq!(part["contentLength"], expected.len());
        read_back.push_str(part["body"].as_str().expect("the part is available"));
        offset = part["nextOffset"].as_u64();
        parts += 1;
    }
    assert!(parts > 1);
    assert_eq!(read_back, expected);
}

// The first row of `page` whose inline body is `body`.
fn row_with_body<'page>(page: &'page Value, body: &str) -> &'page Value {
    page["entries"]
        .as_array()
        .expect("a page holds entries")
        .iter()
        .find(|row| row["content"]["body"] == body)
        .expect("the row is on the page")
}

fn cursor(position: i64) -> Value {
    json!(encode_event_cursor(position).expect("a test position is a cursor"))
}

// The page `request` reads on `log`'s session, its replies cut by `parse`, as JSON, beside its
// attachments.
fn read_with_attachments(
    log: &TranscriptTestLog,
    request: Value,
    parse: BlockParse,
) -> (Value, Vec<bytes::Bytes>) {
    let mut request = request;
    request["sessionId"] = json!(log.session_log.session_id);
    let request: TranscriptReadRequest =
        serde_json::from_value(request).expect("the test's request reads");
    let response = read_transcript_window(
        &log.session_log.reader(),
        &|_: &SessionId| None,
        &|_| None,
        &request,
        parse,
    )
    .expect("the window reads");
    wire_message(&response)
}

// The page `request` reads on `log`'s session, as JSON.
fn read(log: &TranscriptTestLog, request: Value) -> Value {
    read_with_attachments(log, request, MARKDOWN_PARSE).0
}

// Each row of `page`: a tool row as `tool`, any other as its inline body.
fn row_bodies(page: &Value) -> Vec<String> {
    page["entries"]
        .as_array()
        .expect("a page holds entries")
        .iter()
        .map(|row| {
            if row["type"] == "agent.toolCall.completed" {
                "tool".to_owned()
            } else {
                row["content"]["body"]
                    .as_str()
                    .expect("the row's body travels inline")
                    .to_owned()
            }
        })
        .collect()
}

fn anchored_read(session_id: &SessionId, sequence: i64) -> TranscriptReadRequest {
    serde_json::from_value(json!({
        "sessionId": session_id,
        "aroundCursor": encode_event_cursor(sequence).expect("a test position is a cursor"),
        "limit": 3,
    }))
    .expect("the test's request reads")
}

fn refusal_code(result: Result<TranscriptReadResponse, TranscriptReadError>) -> RefusalCode {
    let Err(TranscriptReadError::Refused(refusal)) = result else {
        panic!("the read is refused");
    };
    refusal.code
}
