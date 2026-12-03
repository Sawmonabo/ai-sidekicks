//! The usage record's sightings: a request its provider sees from several sources is priced once,
//! whatever order its sightings arrive in.

use rstest::rstest;
use sidekicks_contracts::event::usage::UsageSighting;
use sidekicks_contracts::event::usage::UsageSightingSource;
use sidekicks_contracts::event::usage::UsageSightingSource::{Export, File, Stream};
use sidekicks_contracts::wire::text::BoundedText;
use sidekicks_provider::account::usage_turns::sightings::release_account_sightings_statement;
use sidekicks_provider::port::usage_sink::{MeteredUsageOwner, UsageSink};
use sidekicks_provider::run::state_entry::RunStateEntry;
use sidekicks_store::database::statement::{StatementBindings, WriteStatement, named_bindings};

use super::{Harness, account};
use crate::run::state_change::{RunStateChange, RunWriteCompanions};
use crate::usage_record::reads::read_tally_seed;

// The key every sighting of a case carries: its two requests, where it has two, are equal in it.
const MATCH_KEY: &str = "thread-1:110:0:0:10:0:0";

// One sighting: its source, for a file line the line's own id of its request, and whether it was
// filed as the session's own spend, with no live turn; `None` for a reading with no sighting, as a
// provider that sees each request once sends.
type Seen = Option<(UsageSightingSource, Option<&'static str>, bool)>;

const S: Seen = Some((Stream, None, false));
const E: Seen = Some((Export, None, false));
const E_ON_SESSION: Seen = Some((Export, None, true));
const F1: Seen = Some((File, Some("resp-1"), false));
const F2: Seen = Some((File, Some("resp-2"), false));

// Replay can arrive from any of the three sources. A file line's own key prevents duplicate
// pricing even when it is seen first, while equal match keys cannot merge distinct requests.
// When a session sighting prices first, a later run sighting must count its tokens exactly once,
// including after a rebuild.
#[rstest]
#[case::export_line_stream(&[E, F1, S], 1, 110)]
#[case::line_stream_export(&[F1, S, E], 1, 110)]
#[case::line_read_again_after_all_three(&[S, E, F1, F1], 1, 110)]
#[case::line_read_again_alone(&[F1, F1], 1, 110)]
#[case::two_requests_interleaved(&[S, E, S, E], 2, 220)]
#[case::two_requests_lines_read_again(&[F1, E, F2, E, F1, F2], 2, 220)]
#[case::readings_with_no_sighting(&[None, None], 2, 220)]
#[case::session_only(&[E_ON_SESSION], 1, 0)]
#[case::two_requests_on_the_session_first(&[E_ON_SESSION, E_ON_SESSION, S, S, F1, F2], 2, 220)]
#[tokio::test]
async fn each_request_is_priced_once_whatever_order_its_sightings_arrive_in(
    #[case] arrivals: &[Seen],
    #[case] priced: i64,
    #[case] run_tokens: u64,
) {
    let harness = Harness::new(Some(1_000_000), true).await;

    for seen in arrivals {
        harness.see(*seen).await;
    }

    assert_eq!(harness.priced_rows(), priced);
    assert_eq!(harness.run_tokens().await, run_tokens);
    assert_eq!(harness.seeded_run_tokens(), run_tokens);
}

// An account's removal while the run is interrupted keeps the record the run counts, so once the
// run is continued its count read again after a restart still holds the request a sighting on the
// session priced; a second interrupt keeps the record too, and once the run ends for good it goes.
// Killed by a removal that deletes every sighting of the account or reads an interrupt as the
// run's end (no sightings left, the rebuilt count at 0), by an interrupt that lets the record go
// (no sightings left after the second), and by a final state that keeps the removed account's
// record (two sightings left).
#[tokio::test]
async fn an_accounts_removal_keeps_what_a_live_run_counts_until_the_run_ends() {
    let harness = Harness::new(Some(1_000_000), true).await;
    let interrupted = || RunStateEntry::Interrupted {
        intended_close: None,
        trigger: None,
    };
    harness.see(E_ON_SESSION).await;
    harness.see(S).await;
    harness.move_lead_run(interrupted()).await;

    harness.run(&release_account_sightings_statement(&account()));
    harness
        .database
        .reader()
        .execute("DELETE FROM provider_accounts", [])
        .expect("the account's row is deleted");

    assert_eq!(harness.sightings(), 2);
    harness
        .move_lead_run(RunStateEntry::Running {
            execution_posture: None,
        })
        .await;
    assert_eq!(harness.seeded_run_tokens(), 110);
    harness.move_lead_run(interrupted()).await;
    assert_eq!(harness.sightings(), 2);
    harness
        .move_lead_run(RunStateEntry::Stopped {
            intended_close: None,
            trigger: None,
        })
        .await;
    assert_eq!(harness.sightings(), 0);
}

impl Harness {
    // Records one reading of 110 tokens with `seen` as its sighting, on the lead's run unless the
    // sighting was filed as the session's spend.
    async fn see(&self, seen: Seen) {
        let owner = match seen {
            Some((_, _, true)) => MeteredUsageOwner::Session,
            Some((_, _, false)) | None => MeteredUsageOwner::Run,
        };
        let mut metered = self.metered(owner, None, 100, 10, 0);
        metered.delta.sighting = seen.map(|(source, response_id, _)| UsageSighting {
            match_key: BoundedText::new(MATCH_KEY.to_owned()).expect("the key fits"),
            source,
            sighting_key: response_id.and_then(|id| BoundedText::new(id.to_owned())),
        });
        self.record
            .record_metered(metered)
            .await
            .expect("the reading is recorded or passed over");
    }

    // How many rows the session's log priced.
    fn priced_rows(&self) -> i64 {
        self.database
            .reader()
            .query_row(
                "SELECT count(*) FROM session_events WHERE type = 'usage.tokenCount.recorded'",
                [],
                |row| row.get(0),
            )
            .expect("the rows count")
    }

    // The tokens the lead run's count holds when rebuilt from the store, as after a restart.
    fn seeded_run_tokens(&self) -> u64 {
        read_tally_seed(&self.database.reader(), self.session_id, self.lead_run_id)
            .expect("the run's count reads")
            .map_or(0, |tally| tally.token_count)
    }

    // Runs `statement` on the store as its write would, reading through any rows it returns.
    fn run(&self, statement: &WriteStatement) {
        let bindings = match &statement.bindings {
            StatementBindings::Named(bindings) => Some(bindings),
            StatementBindings::None | StatementBindings::Positional(_) => None,
        }
        .expect("the statement binds by name");
        let connection = self.database.reader();
        let mut prepared = connection
            .prepare(&statement.sql)
            .expect("the statement prepares");
        let mut rows = prepared
            .query(named_bindings(bindings).as_slice())
            .expect("the statement runs");
        while rows.next().expect("the statement's rows read").is_some() {}
    }

    // How many sightings the store keeps.
    fn sightings(&self) -> i64 {
        self.database
            .reader()
            .query_row("SELECT count(*) FROM usage_sightings", [], |row| row.get(0))
            .expect("the sightings count")
    }

    // Moves the lead run into the state `entry` names, as the run engine writes it.
    async fn move_lead_run(&self, entry: RunStateEntry) {
        self.engine
            .transition(
                RunStateChange::new(self.lead_run_id, entry),
                RunWriteCompanions::default(),
            )
            .await
            .expect("the lead run moves");
    }

    // The tokens the lead run's count holds.
    async fn run_tokens(&self) -> u64 {
        let slot = self.engine.run_usage_tally(self.lead_run_id);
        slot.lock()
            .await
            .as_ref()
            .map_or(0, |tally| tally.token_count)
    }
}
