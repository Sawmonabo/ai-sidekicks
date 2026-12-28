//! The one-shot pass, run against a stand-in for Codex's program.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use rstest::rstest;
use serde_json::json;
use sidekicks_platforms::{
    StandInAnswer, StandInProgram, read_recorded_arguments, write_stand_in_program,
};
use sidekicks_provider::driver::child_records::UnrecordedChildren;
use sidekicks_provider::driver::contract::generation::PassAdmission;
use sidekicks_provider::driver::ports::DriverPorts;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use super::{filing_over, locked_down_config};
use crate::lifecycle::naming::CODEX_NAMING_DEADLINE;
use crate::lifecycle::naming::lockdown::read_exec_overrides;
use crate::lifecycle::naming::one_shot::name_in_one_shot;
use crate::service::home::{CodexHomeKind, CodexServiceHome, CodexServiceKind};
use crate::service::supervisor::test_service::{
    TestCodexProgram, UnheardEvents, script_codex_service, test_codex_service_dependencies,
};
use crate::service::supervisor::{CodexService, CodexServiceSocket};
use crate::transport::connection::scripted_service::ScriptedService;

// A stand-in for Codex's program in `folder`, and where its exec writes what it ran with: the
// exec's record holds its arguments, then its export's tag and headers, a line each.
struct StandIn {
    program: PathBuf,
    record: PathBuf,
}

// Killed by skipping the server list (`exec` would run with no server named in the failing case,
// and with the listed servers left on in the other), and by dropping the small title model the
// service's catalog offers.
#[rstest]
#[case::a_listed_home(0, true)]
#[case::an_unlisted_home(1, false)]
#[tokio::test]
async fn a_one_shot_pass_disables_every_listed_server_or_runs_no_exec(
    #[case] list_exit: u8,
    #[case] is_listed: bool,
) {
    let folder = tempfile::tempdir().expect("the test makes a folder");
    let listing =
        r#"[{"name": "docs", "enabled": true}, {"name": "team.search", "enabled": true}]"#;
    let stand_in = StandIn::write(folder.path(), (listing, list_exit), ("", 1));
    let (service, mut script) = service_running(
        folder.path(),
        stand_in.program.clone(),
        CodexHomeKind::PersonalFolder,
    );
    // Read only once the servers are listed; the catalog offers the small title model.
    let catalog = is_listed.then(|| {
        tokio::spawn(async move {
            let listed = script.next_sent().await;
            assert_eq!(listed["method"], "model/list");
            script.answer(
                &listed,
                &json!({
                    "data": [{"id": "gpt-5.6-luna", "displayName": "Luna", "hidden": false}],
                    "nextCursor": null,
                }),
            );
            script
        })
    });

    let cancel = CancellationToken::new();
    let named = PassAdmission::run(
        async { Ok::<_, std::convert::Infallible>(true) },
        |admission| {
            name_in_one_shot(
                &service,
                "Name this.",
                Some("gpt-5"),
                Instant::now() + CODEX_NAMING_DEADLINE,
                &cancel,
                filing_over(&DriverPorts::new()),
                admission,
            )
        },
    )
    .await
    .expect("the payer check succeeds")
    .expect("the pass stays on the same account");

    if let Some(catalog) = catalog {
        assert_eq!(
            named.expect("the pass ran"),
            None,
            "the stand-in names nothing"
        );
        catalog.await.expect("the catalog was read");
        let (arguments, _tag, _headers) = stand_in.recorded();
        let mut expected = locked_down_config();
        expected["model"] = json!("gpt-5.6-luna");
        expected["model_reasoning_effort"] = json!("low");
        assert_eq!(read_exec_overrides(&arguments), expected);
    } else {
        assert!(named.is_err(), "an unread list fails the pass");
        assert!(!stand_in.record.exists(), "`exec` never ran");
    }
}

impl StandIn {
    // A stand-in in `folder` whose `mcp list --json`, wherever the home's switches put it, prints
    // `listing` and exits with `list_exit`; any other call records what it ran with, prints
    // `exec_printed` and exits with `exec_exit`.
    fn write(
        folder: &Path,
        (listing, list_exit): (&str, u8),
        (exec_printed, exec_exit): (&str, u8),
    ) -> Self {
        let record = folder.join("record");
        let program = write_stand_in_program(
            folder,
            "codex",
            &StandInProgram {
                answers_by_argument: vec![(
                    "mcp".to_owned(),
                    StandInAnswer {
                        standard_output: listing.to_owned(),
                        exit_code: list_exit,
                        ..StandInAnswer::default()
                    },
                )],
                otherwise: StandInAnswer {
                    standard_output: exec_printed.to_owned(),
                    exit_code: exec_exit,
                    argument_record: Some(record.clone()),
                    recorded_environment: vec![
                        "OTEL_RESOURCE_ATTRIBUTES".to_owned(),
                        "OTEL_EXPORTER_OTLP_LOGS_HEADERS".to_owned(),
                    ],
                    hold: None,
                },
                first_call_wait: None,
            },
        )
        .expect("the stand-in is written");
        Self { program, record }
    }

    // What the exec ran with: its arguments, then its export's tag and headers, each empty where
    // the exec carries none.
    fn recorded(&self) -> (Vec<String>, String, String) {
        let mut lines = read_recorded_arguments(&self.record).expect("the exec wrote its record");
        let headers = lines.pop().expect("the record ends with the headers");
        let tag = lines.pop().expect("the headers follow the tag");
        (lines, tag, headers)
    }
}

// A service on a home of `home_kind` whose program is `program`, with its folders under `folder`,
// up on a connection the test scripts: on the person's own folder a read's transient one, else
// the account's own. A home of the person's own folder carries no store switch, so a stand-in
// reads the server list by its first argument.
fn service_running(
    folder: &Path,
    program: PathBuf,
    home_kind: CodexHomeKind,
) -> (Arc<CodexService>, ScriptedService) {
    let dependencies = test_codex_service_dependencies(
        folder,
        Arc::new(TestCodexProgram {
            program,
            environment: Vec::new(),
        }),
        Arc::new(UnheardEvents),
        Arc::new(UnrecordedChildren),
    );
    let socket = folder.join("codex.sock");
    let kind = if home_kind == CodexHomeKind::PersonalFolder {
        CodexServiceKind::Transient
    } else {
        CodexServiceKind::Account
    };
    script_codex_service(
        CodexServiceHome {
            codex_home: folder.join("home"),
            kind: home_kind,
        },
        CodexServiceSocket {
            path: socket.clone(),
            home_socket: socket,
        },
        kind,
        dependencies,
    )
}
