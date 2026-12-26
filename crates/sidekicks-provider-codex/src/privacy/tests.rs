use rstest::rstest;

use super::LaunchSettings;
use crate::config_read::{CodexConfigFileError, read_codex_config_file};

#[rstest]
#[case::does_not_parse(
    "model = \"o3\"\n[analytics\nenabled = false\n",
    &["analytics.enabled=false", "feedback.enabled=false"]
)]
#[case::switch_as_text(
    "[analytics]\nenabled = \"false\"\n[feedback]\nenabled = false\n",
    &["analytics.enabled=false", "feedback.enabled=false"]
)]
#[case::table_as_number(
    "feedback = 1\n[analytics]\nenabled = false\n",
    &["analytics.enabled=false", "feedback.enabled=false"]
)]
#[case::switches_set(
    "[analytics]\nenabled = false\n[feedback]\nenabled = true\n",
    &["analytics.enabled=false"]
)]
#[tokio::test]
async fn a_launch_preserves_opt_outs_without_forcing_opt_ins(
    #[case] file: &str,
    #[case] switches: &[&str],
) {
    let personal_home = tempfile::tempdir().expect("a scratch folder is made");
    std::fs::write(personal_home.path().join("config.toml"), file).expect("the file is made");

    let reading = LaunchSettings::on_disk(
        &personal_home.path().join("data"),
        personal_home.path(),
        false,
        false,
        None,
    )
    .await
    .expect("the personal folder is selected");

    assert_eq!(
        reading.restrictions.config_overrides().collect::<Vec<_>>(),
        switches
    );
}

// Killed by the logged reason for a file that does not parse showing the file's text, which can
// hold a token, leaving out its path or dropping the diagnosis.
#[tokio::test]
async fn the_reason_a_file_is_not_taken_names_its_path_and_never_its_text() {
    let personal_home = tempfile::tempdir().expect("a scratch folder is made");
    let path = personal_home.path().join("config.toml");
    std::fs::write(
        &path,
        "model = \"o3\"\n[analytics\nenabled = \"kept-private\"\n",
    )
    .expect("the file is made");

    let Err(failure) = read_codex_config_file(&path).await else {
        panic!("the file does not parse");
    };

    let CodexConfigFileError::Unparsable { line, message, .. } = &failure else {
        panic!("the failure is not a parse failure: {failure:?}");
    };
    assert_eq!(*line, Some(2));
    assert_ne!(message.as_str(), "");
    let detail = failure.to_string();
    assert!(detail.contains(&path.display().to_string()), "{detail}");
    assert!(detail.contains(message.as_str()), "{detail}");
    assert!(!detail.contains("kept-private"), "{detail}");
}
