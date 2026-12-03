//! A session's level and mode moves reached through the driver: the person's own and one that
//! follows a mode Claude Code reported running.

use std::sync::Arc;

use rstest::rstest;
use sidekicks_contracts::free_form_string::FilesystemPath;
use sidekicks_contracts::session::controls::methods::PermissionLevel;

use crate::driver::claude::session::permission_level::ClaudeCommandSandboxCheck;
use crate::driver::claude::session::scripted::channel::ScriptedChannel;
use crate::driver::claude::session::scripted::driver::{ScriptedDriver, sandbox_cannot_run};
use crate::driver::session_control::UpdatePermissionLevelParams;
use crate::run::posture::compose_execution_posture;

// A reported Sandboxed level moved through the driver sends no mode, fails the sandbox closed and
// takes the report as the mode the process runs; where the sandbox cannot start it also tells the
// person, and where it runs it tells no one. Killed by moving a reported level as the person's own
// move, by a `set_permission_mode` sent for a mode Claude Code runs already, by the sandbox
// omitted from the flag settings or sent without failing closed, by the notice dropped or sent
// whatever the check answers, and by the reported mode not taken as the one the process runs.
#[rstest]
#[case::the_sandbox_cannot_run(sandbox_cannot_run, 1)]
#[tokio::test]
async fn a_reported_sandboxed_level_fails_closed_and_tells_only_where_the_sandbox_cannot_run(
    #[case] sandbox_check: ClaudeCommandSandboxCheck,
    #[case] notices: usize,
) {
    let fixture = ScriptedDriver::with_account_folders_and_sandbox_check(None, sandbox_check);
    let channel = Arc::new(ScriptedChannel::default());
    let session_id = fixture.create(&channel).await;
    let parts = fixture.driver.composed_parts().expect("composed");
    let live = parts
        .slots()
        .live_session(session_id)
        .expect("the session is live");
    let sent_before = channel.control_requests().len();
    let work_folder = FilesystemPath::new(fixture.work.to_string_lossy().into_owned())
        .expect("the work folder is a path");

    fixture
        .driver
        .update_permission_level(UpdatePermissionLevelParams {
            session_id,
            execution_posture: compose_execution_posture(PermissionLevel::Sandboxed, work_folder),
            is_provider_reported: true,
        })
        .await
        .expect("the reported level is followed");

    let sent = channel.control_requests().split_off(sent_before);
    assert!(
        sent.iter()
            .all(|request| request["subtype"] != "set_permission_mode")
    );
    let flag_settings: Vec<_> = sent
        .iter()
        .filter(|request| request["subtype"] == "apply_flag_settings")
        .collect();
    assert_eq!(flag_settings.len(), 1);
    let sandbox = &flag_settings[0]["settings"]["sandbox"];
    assert_eq!(sandbox["enabled"], true);
    assert_eq!(sandbox["failIfUnavailable"], true);
    let unavailable: Vec<_> = fixture
        .engine
        .deliveries()
        .into_iter()
        .filter(|delivery| delivery.kind == "sessionNotice")
        .filter_map(|delivery| delivery.payload)
        .filter(|notice| notice["kind"] == "levelUnavailable")
        .collect();
    assert_eq!(unavailable.len(), notices);
    assert!(
        unavailable
            .iter()
            .all(|notice| notice["level"] == "sandboxed")
    );
    live.permission_mode
        .note_report("dontAsk", "system", &live.admitted_provider_account_id());
    assert_eq!(live.permission_mode.reported_level(), None);
}
