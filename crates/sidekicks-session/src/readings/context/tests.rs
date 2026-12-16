//! A follow and an undo across process restarts.

use std::time::Duration;

use sidekicks_contracts::session::inspector::{
    SessionContextBreakdown, SessionContextCategory, SessionContextCategoryKind, SessionContextPart,
};
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_contracts::wire::text::ComposedText;
use sidekicks_ipc::stream::feed::{CreditGate, Feed as _};
use sidekicks_ipc::stream::latest_value::LatestValueFeed;
use sidekicks_store::database::schema::session_directory::insert_session_row;
use sidekicks_store::database::writer::test_file::{TestDatabase, test_session_id};
use sidekicks_store::events::log_service::test_fixture::open_log;
use tokio::time::timeout;

use super::*;
use crate::questions::schema::schema_parts;
use crate::readings::READINGS_STATEMENT_CAPACITY;

// A reading whose usage names a bucket with a part, so its kept JSON is read back whole, and
// whose stops hold a fraction.
fn reading(session_id: SessionId) -> SessionContextReading {
    let name = |text: &str| ComposedText::new(text.to_owned()).expect("a test name holds text");
    let tokens = |count: u64| SafeInt::new(count).expect("a test count is a safe integer");
    let percent = |share: f64| Percent::new(share).expect("a test share is a percent");
    SessionContextReading {
        session_id,
        window_tokens: SafeInt::new(200_000).expect("a test window is a safe integer"),
        compaction: SessionCompactionBound {
            model_window_tokens: SafeInt::new(200_000).expect("valid window"),
            bound_percent: percent(80.0),
            top_stop_percent: percent(92.5),
            bottom_stop_percent: Some(percent(14.0)),
            session_override: true,
        },
        usage: Some(SessionContextUsage {
            used_tokens: tokens(120_000),
            used_percent: percent(60.0),
            breakdown: SessionContextBreakdown::Buckets {
                categories: vec![SessionContextCategory {
                    name: name("MCP tools"),
                    tokens: tokens(3_000),
                    kind: SessionContextCategoryKind::Used,
                    parts: Some(vec![SessionContextPart {
                        name: name("search"),
                        tokens: tokens(3_000),
                    }]),
                }],
                cached_input_tokens: None,
                input_tokens: None,
                output_tokens: None,
                reasoning_tokens: None,
            },
        }),
        is_compacting: false,
    }
}

#[tokio::test]
async fn a_follow_after_a_restart_answers_the_kept_reading_without_compacting() {
    let database = TestDatabase::new(schema_parts());
    let session_id = test_session_id();
    let log = open_log(&database, None).await;
    insert_session_row(&database.reader(), session_id.text().as_str(), None, None);
    let pool = Arc::new(DatabaseReadPool::new(
        database.path(),
        READINGS_STATEMENT_CAPACITY,
    ));
    let published = reading(session_id);

    let open_sessions = OpenSessions::new(&log.followers);
    open_sessions
        .take_in_stored(&pool)
        .await
        .expect("the open sessions read");
    let readings = ContextReadings::new(Arc::clone(&pool), Arc::clone(&log.writer), &open_sessions);
    readings.publish_compacting(session_id, true);
    let provider = sidekicks_provider::driver::registry::test_provider();
    let stops = readings.watch_provider_stops();
    readings.publish_context_reading(provider.clone(), published.clone(), Some(1));
    let bound = stops
        .borrow()
        .bound_for(&provider, None)
        .expect("both stops reported");
    assert_eq!(bound.lowest.get(), 14);
    assert_eq!(bound.highest.get(), 92);
    assert_eq!(bound.value.get(), 90);
    log.writer.flush().await;
    // As at a restart: nothing the first readings held in memory is left.
    drop(readings);

    let reopened = OpenSessions::new(&log.followers);
    reopened
        .take_in_stored(&pool)
        .await
        .expect("the open sessions read");
    let restarted = ContextReadings::new(pool, Arc::clone(&log.writer), &reopened);
    let following = &restarted;
    let mut feed =
        LatestValueFeed::open(
            |outlet| async move { Ok(following.follow(session_id, outlet).await?) },
        )
        .await
        .expect("the follow opens");
    let answered = timeout(
        Duration::from_secs(5),
        feed.next(&CreditGate::with_credit(1)),
    )
    .await
    .expect("the kept reading is answered at once")
    .expect("the follow does not fail")
    .expect("the follow goes on");
    assert_eq!(answered, published);

    // A cut keeps the earlier usage, including after the process that reported it is gone.
    let mut later = published.clone();
    let usage = later.usage.as_mut().expect("reported usage");
    usage.used_tokens = SafeInt::new(180_000).expect("valid usage");
    usage.used_percent = Percent::new(90.0).expect("valid percentage");
    restarted.publish_context_reading(provider, later, Some(2));
    restarted.restore_after_cut(session_id, 1).await;
    assert_eq!(restarted.readings.latest(&session_id), Some(published));
    restarted.restore_after_cut(session_id, 0).await;
    let empty = restarted
        .readings
        .latest(&session_id)
        .expect("reading remains");
    assert!(empty.usage.is_none());
}
