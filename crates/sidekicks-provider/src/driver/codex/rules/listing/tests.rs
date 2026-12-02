use super::revoke_codex_standing_rule;
use super::test_machine::{CAT_CALL, LS_CALL, Machine, home_scope};
use crate::driver::codex::rules::CodexRulesError;

// A rule of the system folder, which Codex reads for every home, is never revoked: the revoke is
// refused and the file left as it was. Killed by letting the revoke edit a system file.
#[tokio::test]
async fn a_system_rule_is_refused_and_its_file_left_as_it_was() {
    let machine = Machine::new();
    machine.write_rule_files();
    let before = machine.read("system/rules/system.rules");
    let system_rule = machine
        .list()
        .await
        .into_iter()
        .find(|rule| rule.scope.is_none() && rule.text.as_str() == LS_CALL)
        .expect("the system ls rule is listed")
        .rule_id;

    let refused = revoke_codex_standing_rule(&machine.sources(), &system_rule).await;

    assert!(
        matches!(refused, Err(CodexRulesError::RuleInUneditedFile { .. })),
        "{refused:?}"
    );
    assert_eq!(machine.read("system/rules/system.rules"), before);
}

// A call whose removal would leave a file Codex refuses, the one statement of a loop's body or
// one of two calls on one line, is refused with the file left as it was, since Codex would then
// drop every rule file's rules. Killed by writing the edited text without evaluating it first.
#[tokio::test]
async fn a_revoke_that_would_leave_an_unloadable_file_is_refused_and_writes_nothing() {
    let loop_body = "for word in [\"ls\"]:\n    prefix_rule(pattern = [word])\n";
    let one_line = format!("{LS_CALL}; {CAT_CALL}\n");
    for (text, revoked_text) in [
        (loop_body.to_owned(), "prefix_rule(pattern = [word])"),
        (one_line, LS_CALL),
    ] {
        let machine = Machine::new();
        machine.write_rule_files();
        machine.write("home-a/codex/rules/default.rules", &text);
        let revoked = machine
            .list()
            .await
            .into_iter()
            .find(|rule| rule.scope == Some(home_scope("a")) && rule.text.as_str() == revoked_text)
            .expect("home a's rule is listed")
            .rule_id;

        let refused = revoke_codex_standing_rule(&machine.sources(), &revoked).await;

        assert!(
            matches!(refused, Err(CodexRulesError::RevokeRefused { .. })),
            "{text}: {refused:?}"
        );
        assert_eq!(machine.read("home-a/codex/rules/default.rules"), text);
    }
}
