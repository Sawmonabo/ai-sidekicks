use std::sync::Arc;

use rstest::rstest;
use sidekicks_contracts::machine::settings::{
    CommitTextModel, MachineSettings, MachineSettingsChange, ProviderKnobs,
    SettingsFileRepairCause, SettingsFileRepairSource,
};
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_contracts::wire::record::Record;
use sidekicks_platforms::make_folder_link;

use super::{
    BROKEN_FILE_EXTENSION, LAST_GOOD_COPY_EXTENSION, MachineSettingsFile,
    machine_settings_file_path, parse_settings_file,
};

// A missing file whose folder cannot be made, a link to a folder that is gone standing where
// it must go, reads as the defaults with no repair claimed and nothing written. A link stops
// the make for root too, which a read-only folder would not. Killed by failing the read on the
// rewrite's failure.
#[tokio::test]
async fn a_missing_file_that_cannot_be_written_reads_as_the_defaults() {
    let home_folder = tempfile::tempdir().expect("a scratch folder is made");
    let file_path = machine_settings_file_path(home_folder.path());
    let data_folder = file_path.parent().expect("the file has a folder");
    make_folder_link(&home_folder.path().join("gone"), data_folder).expect("the link is made");
    let file = MachineSettingsFile::new(file_path.clone());

    let reading = file.read().await.expect("the missing file reads");

    assert_eq!(reading.settings, MachineSettings::default());
    assert_eq!(reading.repair, None);
    assert!(!file_path.exists());
}

// A broken file is kept beside it as `.bad` and the last good copy put back, or the defaults
// when the copy is broken too; the reading names which, its repair is carried until a change
// is written, a reader of the watch holds the settings and hears the change, and the change
// leaves its own bytes as the copy. Killed by a repair that reads the defaults over a good
// copy, loses the broken bytes, or leaves the copy behind the file.
#[rstest]
#[case::from_the_last_good_copy(false, SettingsFileRepairSource::LastGoodCopy)]
#[case::from_the_defaults(true, SettingsFileRepairSource::Defaults)]
#[tokio::test]
async fn an_unparsable_file_is_repaired_and_the_repair_carried_until_the_next_write(
    #[case] is_copy_broken: bool,
    #[case] restored_from: SettingsFileRepairSource,
) {
    let folder = tempfile::tempdir().expect("a scratch folder is made");
    let file_path = machine_settings_file_path(folder.path());
    let copy_path = file_path.with_added_extension(LAST_GOOD_COPY_EXTENSION);
    let broken_path = file_path.with_added_extension(BROKEN_FILE_EXTENSION);
    let file = Arc::new(MachineSettingsFile::new(file_path.clone()));
    file.update(MachineSettingsChange::UpdatesAutomatic(false))
        .await
        .expect("the change is written");
    let mut watched = file.watch().await.expect("the saved file reads");
    std::fs::remove_file(&file_path).expect("the saved file is removed");
    let missing = file.read().await.expect("the missing file reads");
    assert_eq!(missing.settings, MachineSettings::default());
    assert_eq!(missing.repair, None);
    assert_eq!(*watched.borrow_and_update(), missing.settings);
    // Breaking the defaults written for a missing file still recovers the person's last save.
    std::fs::write(&file_path, "{ not json").expect("the broken file is written");
    if is_copy_broken {
        std::fs::write(&copy_path, "{ not json either").expect("the broken copy is written");
    }
    let kept = match restored_from {
        SettingsFileRepairSource::LastGoodCopy => MachineSettings {
            updates_automatic: false,
            ..MachineSettings::default()
        },
        SettingsFileRepairSource::Defaults => MachineSettings::default(),
    };

    let first = file.read().await.expect("the broken file reads");
    assert_eq!(first.settings, kept);
    let repair = first.repair.expect("the reading carries the repair");
    assert_eq!(repair.cause, SettingsFileRepairCause::Unparsable);
    assert_eq!(repair.restored_from, restored_from);
    assert_eq!(
        std::fs::read(&broken_path).expect("the broken file is kept"),
        b"{ not json"
    );
    let rewritten = std::fs::read(&file_path).expect("the repaired file reads");
    assert_eq!(parse_settings_file(&rewritten), Ok(kept.clone()));

    let second = file.read().await.expect("the repaired file reads");
    assert_eq!(second.repair, Some(repair));
    assert_eq!(*watched.borrow_and_update(), kept);

    let settings = file
        .update(MachineSettingsChange::KeepCrashReports(false))
        .await
        .expect("the change is written");
    assert!(!settings.keep_crash_reports);
    assert!(
        watched
            .has_changed()
            .expect("the file keeps the watch's sender")
    );
    assert!(!watched.borrow_and_update().keep_crash_reports);
    let third = file.read().await.expect("the changed file reads");
    assert_eq!(third.repair, None);
    assert_eq!(third.settings, settings);
    assert_eq!(
        std::fs::read(&copy_path).expect("the copy reads"),
        std::fs::read(&file_path).expect("the changed file reads")
    );
}

// A helper limit written through the provider writer leaves every other member as the file
// held it, the provider members beside it included. Killed by writing from the defaults.
#[tokio::test]
async fn a_provider_knob_write_leaves_every_other_member_as_it_was() {
    let folder = tempfile::tempdir().expect("a scratch folder is made");
    let file_path = machine_settings_file_path(folder.path());
    std::fs::create_dir_all(file_path.parent().expect("the file has a folder"))
        .expect("the data folder is made");
    let held = serde_json::json!({
        "updatesAutomatic": false,
        "editorId": "zed",
        "providerSettings": { "claude": { "advisor": "opus" } },
        "providerCommandPaths": { "codex": [{ "path": "/opt/codex/bin/codex" }] },
        "providerKnobs": { "claude": { "availableForNewSessions": false } },
        "voice": { "mode": "tap", "callVoice": null, "dictationLanguage": null },
    });
    std::fs::write(&file_path, held.to_string()).expect("the file is written");
    let file = MachineSettingsFile::new(file_path.clone());
    let pick: CommitTextModel = serde_json::from_value(serde_json::json!({
        "provider": "listed-provider", "modelId": "paired", "largerWindow": true
    }))
    .expect("a larger window choice");
    file.update(MachineSettingsChange::CommitTextModel(Some(pick.clone())))
        .await
        .expect("the choice is saved");
    let before = file.read().await.expect("the file reads");
    assert_eq!(before.repair, None);
    let before = serde_json::to_value(before.settings).expect("settings serialize");

    let codex: ProviderId = serde_json::from_value("codex".into()).expect("a provider id");
    file.update_provider(|members| {
        let mut knobs = members.knobs.clone().into_map();
        knobs.insert(
            codex,
            ProviderKnobs {
                helpers_at_once: Some(Some(SafeInt::new(3).expect("3 is a safe integer"))),
                ..ProviderKnobs::default()
            },
        );
        *members.knobs = Record::new(knobs).expect("no provider id is __proto__");
    })
    .await
    .expect("the change is written");

    let written: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&file_path).expect("the written file reads"))
            .expect("the written file is JSON");
    let before = before.as_object().expect("settings serialize as an object");
    let written = written.as_object().expect("the written file is an object");
    assert_eq!(
        written["providerKnobs"],
        serde_json::json!({
            "claude": { "availableForNewSessions": false },
            "codex": { "helpersAtOnce": 3 },
        })
    );
    assert_eq!(written.len(), before.len());
    for (member, value) in before {
        if member != "providerKnobs" {
            assert_eq!(
                serde_json::to_vec(&written[member]).expect("a member serializes"),
                serde_json::to_vec(value).expect("a member serializes"),
                "{member}"
            );
        }
    }

    let reopened = MachineSettingsFile::new(file_path);
    let reading = reopened
        .read()
        .await
        .expect("the new reader opens the file");
    assert_eq!(reading.settings.commit_text_model, Some(pick));
    reopened
        .update(MachineSettingsChange::CommitTextModel(None))
        .await
        .expect("Automatic is saved");
    let automatic = file
        .read()
        .await
        .expect("the original reader sees the change");
    assert_eq!(automatic.repair, None);
    assert_eq!(automatic.settings.commit_text_model, None);
}
