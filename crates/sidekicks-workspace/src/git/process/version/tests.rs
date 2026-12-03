use rstest::rstest;

use super::{GitFeature, GitVersion, KeptProgramFacts};
use crate::git::process::test_git_runner;

// A refusal reads the build again only when the program's stat data changed since the record or
// cannot be read: kept facts answer the kept release, stale or unreadable ones the running git's.
// Fails when every refusal reads git again, when a changed program is never read again, or when a
// stat that fails at the record and again since stands for an unchanged program.
#[rstest]
#[case::unchanged_program_keeps_the_record(KeptProgramFacts::Current)]
#[case::changed_program_is_read_again(KeptProgramFacts::Changed)]
#[case::unreadable_program_is_read_again(KeptProgramFacts::Unreadable)]
#[tokio::test]
async fn a_refusal_reads_the_build_again_only_when_the_program_changed_or_cannot_be_read(
    #[case] kept_facts: KeptProgramFacts,
) {
    let running = test_git_runner()
        .version(None, GitFeature::RepackGeometric)
        .await
        .expect("the running git's version reads");
    let kept = GitVersion::from_version_output(b"git version 2.35.9\n").expect("the version reads");
    let git = test_git_runner()
        .reading_version_as(b"git version 2.35.9\n", kept_facts)
        .await;

    let answered = git
        .version(None, GitFeature::CoreFsync)
        .await
        .expect("the version answers");

    let expected = match kept_facts {
        KeptProgramFacts::Current => kept,
        KeptProgramFacts::Changed | KeptProgramFacts::Unreadable => running,
    };
    assert_eq!(answered, expected);
}
