use std::path::PathBuf;

use rusqlite::Connection;
use sidekicks_contracts::place::wsl_place;
use sidekicks_contracts::provider::settings::{ProviderInstallation, ProviderVersion};
use sidekicks_contracts::wire::instant::instant;
use sidekicks_store::database::statement::{WriteStatement, run_statement};
use sidekicks_store::database::writer::test_file::TestDatabase;

use super::{
    CommandTarget, MarkerAnswer, MarkerEtag, forget_place, installation_environment,
    read_place_reading, read_place_readings, record_check, record_marker,
};
use crate::driver::schema::schema_parts;
use crate::driver::stand_in_providers::STAND_IN_PROVIDERS;
use crate::driver::test_registry::first_provider;

// Runs `statement` as the writer runs it, holding it to its expected row count.
fn run(connection: &Connection, statement: &WriteStatement) {
    let ran = run_statement(connection, statement).expect("the reading's statement runs");
    if let Some(expected) = statement.expected_row_count {
        assert_eq!(ran.row_count, expected);
    }
}

fn version(text: &str) -> ProviderVersion {
    ProviderVersion::new(text.to_owned()).expect("a version")
}

fn installed(raw: &str) -> ProviderInstallation {
    ProviderInstallation::Installed {
        can_update: true,
        raw_version: Some(version(raw)),
        parsed_version: None,
        latest_version: None,
    }
}

fn target(path: &str, identity: &str) -> CommandTarget {
    CommandTarget {
        command_path: PathBuf::from(path),
        resolved_path: PathBuf::from(path),
        execution: *blake3::hash(identity.as_bytes()).as_bytes(),
    }
}

#[tokio::test]
async fn updates_follow_the_personal_profile_without_using_an_account_or_its_token() {
    let root = tempfile::tempdir().expect("the home is made");
    let data = root.path().join("data");
    let personal = root.path().join("personal");
    let provider = STAND_IN_PROVIDERS[0];
    let home = provider.credential_home_environment_names[0].to_owned();
    let token = provider.withheld_environment_names[0].to_owned();
    let mut login = vec![
        (home, personal.to_string_lossy().into_owned()),
        (token, "private".to_owned()),
    ];
    let environment = installation_environment(&login, provider, &data)
        .await
        .expect("the personal profile resolves");
    assert_eq!(environment, login[..1]);

    login[0].1 = data.join("accounts/one").to_string_lossy().into_owned();
    let environment = installation_environment(&login, provider, &data)
        .await
        .expect("the managed profile resolves");
    assert_eq!(environment, [] as [(String, String); 0]);

    std::fs::create_dir_all(data.join("accounts")).expect("the account folder is made");
    sidekicks_platforms::make_folder_link(&data.join("accounts"), &personal)
        .expect("the personal path links to the account folder");
    login[0].1 = personal.join("one").to_string_lossy().into_owned();
    let environment = installation_environment(&login, provider, &data)
        .await
        .expect("the linked profile resolves");
    assert_eq!(environment, [] as [(String, String); 0]);
}

#[test]
fn a_place_keeps_its_own_installation_and_marker_until_forgotten() {
    let database = TestDatabase::new(schema_parts());
    let connection = database.opener()().expect("the test creates its database");
    let provider = first_provider();
    let place = wsl_place("Ubuntu");
    run(
        &connection,
        &record_check(
            &provider,
            None,
            &installed("2.1.316"),
            Some(&target("/opt/stand-in-a", "3:4")),
            None,
            Some("latest"),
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
        can_update: true,
        raw_version: Some(version("2.1.309 (Stand-in A)")),
        parsed_version: Some(version("2.1.309")),
        latest_version: Some(version("2.1.316")),
    };
    let file = target(
        "/home/me/.local/share/stand-in-a/versions/2.1.309",
        "64769:340282366920938463463374607431768211455",
    );
    run(
        &connection,
        &record_check(
            &provider,
            Some(&place),
            &installation,
            Some(&file),
            None,
            Some("latest"),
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
            None,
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
