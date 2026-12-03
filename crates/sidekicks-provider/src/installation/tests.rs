use std::path::PathBuf;

use rusqlite::Connection;
use sidekicks_contracts::place::wsl_place;
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::provider::settings::{ProviderInstallation, ProviderVersion};
use sidekicks_contracts::wire::instant::instant;
use sidekicks_store::database::statement::{WriteStatement, run_statement};
use sidekicks_store::database::writer::test_file::TestDatabase;

use super::{
    CommandTarget, MarkerAnswer, MarkerEtag, forget_place, read_place_reading, read_place_readings,
    record_check, record_marker,
};
use crate::driver::schema::schema_parts;

// Runs `statement` as the writer runs it, holding it to its expected row count.
fn run(connection: &Connection, statement: &WriteStatement) {
    let ran = run_statement(connection, statement).expect("the reading's statement runs");
    if let Some(expected) = statement.expected_row_count {
        assert_eq!(ran.row_count, expected);
    }
}

fn provider() -> ProviderId {
    ProviderId::new("claude".to_owned()).expect("a provider id")
}

fn version(text: &str) -> ProviderVersion {
    ProviderVersion::new(text.to_owned()).expect("a version")
}

fn installed(raw: &str) -> ProviderInstallation {
    ProviderInstallation::Installed {
        raw_version: version(raw),
        parsed_version: None,
        latest_version: None,
    }
}

fn target(path: &str, identity: &str) -> CommandTarget {
    CommandTarget {
        resolved_path: PathBuf::from(path),
        identity: identity.parse().expect("an identity's text"),
        size: 4096,
        modified_at: jiff::Timestamp::new(1_700_000_000, 123_456_789).expect("a time"),
    }
}

#[test]
fn a_place_keeps_its_own_installation_and_marker_until_forgotten() {
    let database = TestDatabase::new(schema_parts());
    let connection = database.opener()().expect("the test creates its database");
    let provider = provider();
    let place = wsl_place("Ubuntu");
    run(
        &connection,
        &record_check(
            &provider,
            None,
            &installed("2.1.316"),
            Some(&target("/opt/claude", "3:4")),
            &instant("2026-11-01T10:00:00.000Z"),
        ),
    );
    assert_eq!(
        read_place_reading(&connection, &provider, Some(&place)).expect("the reading reads"),
        None
    );
    let one_place = read_place_reading(&connection, &provider, None)
        .expect("the one-place reading reads")
        .expect("the one-place reading is stored");
    assert_eq!(one_place.place, None);
    assert_eq!(one_place.installation, installed("2.1.316"));

    let installation = ProviderInstallation::Installed {
        raw_version: version("2.1.309 (Claude Code)"),
        parsed_version: Some(version("2.1.309")),
        latest_version: Some(version("2.1.316")),
    };
    let file = target(
        "/home/me/.local/share/claude/versions/2.1.309",
        "64769:340282366920938463463374607431768211455",
    );
    run(
        &connection,
        &record_check(
            &provider,
            Some(&place),
            &installation,
            Some(&file),
            &instant("2026-11-01T10:00:00.000Z"),
        ),
    );

    let reading = read_place_reading(&connection, &provider, Some(&place))
        .expect("the distribution's reading reads")
        .expect("the distribution's reading is stored");
    assert_eq!(reading.place.as_ref(), Some(&place));
    assert_eq!(reading.installation, installation);
    assert_eq!(reading.target, Some(file));
    assert_eq!(reading.marker, None);

    let answer = MarkerAnswer {
        etag: MarkerEtag::new("\"abc\"".to_owned()).expect("an ETag"),
        build: version("2.1.316"),
    };
    run(
        &connection,
        &record_marker(&provider, Some(&place), &answer),
    );
    let checked_at = instant("2026-11-01T11:00:00.000Z");
    run(
        &connection,
        &record_check(
            &provider,
            Some(&place),
            &ProviderInstallation::NotInstalled {},
            None,
            &checked_at,
        ),
    );
    let readings = read_place_readings(&connection, &provider).expect("the readings read");
    assert_eq!(readings.len(), 2);
    let reading = readings
        .iter()
        .find(|reading| reading.place.as_ref() == Some(&place))
        .expect("the distribution's reading remains stored");
    assert_eq!(reading.installation, ProviderInstallation::NotInstalled {});
    assert_eq!(reading.target, None);
    assert_eq!(reading.checked_at, checked_at);
    assert_eq!(reading.marker, Some(answer));

    run(&connection, &forget_place(&provider, &place));

    let readings = read_place_readings(&connection, &provider).expect("the readings read");
    assert_eq!(readings, [one_place]);
}
