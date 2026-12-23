//! A workflow step's actions through the permission check: each level's gate, the card a
//! command or a program raises and the rule it offers, and the daemon's session rules over a
//! step.

use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock};

use rstest::rstest;
use serde_json::json;
use sidekicks_contracts::approval::{ApprovalResolveRequest, RememberedRuleSense};
use sidekicks_contracts::mcp::server::{
    McpApprovalMode, McpServerBindingRef, McpServerName, McpToolName,
};
use sidekicks_contracts::session::controls::methods::PermissionLevel;
use sidekicks_contracts::wire::id::mint_uuid_v7;
use sidekicks_policy::tool_call_approval::{
    ASKING_TOOL_REFUSAL, McpBindingLifetime, McpToolAnnotations,
};
use sidekicks_provider::driver::stand_in_providers::STAND_IN_PROVIDERS;
use sidekicks_workflow::runs::step_action::StepAction;

use super::{CheckFixture, STEP_ASKER, command};
use crate::permission_asks::tests::{AsksFixture, device};
use crate::permission_check::step_action::{GIT_FOLDER_REFUSAL, OUTSIDE_CHECKOUT_REFUSAL};
use crate::permission_check::{BLOCKED_BY_RULE_REFUSAL, ToolCallVerdict};
use crate::service::tests::from_json;

// How a step's action settles where the level's table frees it, asks, or refuses it.
const FREE: &str = "allowed by Policy";
const CARD: &str = "card offering a rule: true";

fn file_write(target: &Path) -> StepAction {
    let checkout = PathBuf::from("/work/checkout");
    StepAction::FileWrite {
        target: target.to_path_buf(),
        is_inside: target.starts_with(&checkout),
        changes_git: target.starts_with(checkout.join(".git/hooks"))
            || target.starts_with(checkout.join(".git/config")),
    }
}

fn mcp_call(
    server: &str,
    tool: &str,
    approval_mode: McpApprovalMode,
    annotations: McpToolAnnotations,
) -> StepAction {
    static SERVER: LazyLock<Arc<()>> = LazyLock::new(Arc::default);
    StepAction::McpCall {
        lifetime: McpBindingLifetime::new(&SERVER),
        binding: McpServerBindingRef::User {
            provider: STAND_IN_PROVIDERS[0].provider_id(),
            server_name: McpServerName::new(server.to_owned()).expect("a short server name"),
        },
        tool: McpToolName::new(tool.to_owned()).expect("a short tool name"),
        approval_mode,
        annotations,
    }
}

// A tool its server lists with no annotations, one it marks read-only, one it marks both
// non-destructive and closed-world, and one it marks both read-only and destructive.
const UNMARKED: McpToolAnnotations = McpToolAnnotations {
    read_only_hint: None,
    destructive_hint: None,
    open_world_hint: None,
};
const READ_ONLY: McpToolAnnotations = McpToolAnnotations {
    read_only_hint: Some(true),
    destructive_hint: None,
    open_world_hint: None,
};
const CLOSED_AND_ADDITIVE: McpToolAnnotations = McpToolAnnotations {
    read_only_hint: None,
    destructive_hint: Some(false),
    open_world_hint: Some(false),
};
const READ_ONLY_AND_DESTRUCTIVE: McpToolAnnotations = McpToolAnnotations {
    read_only_hint: Some(true),
    destructive_hint: Some(true),
    open_world_hint: None,
};

// The levels in the order each case lists its verdicts.
const LEVELS: [PermissionLevel; 5] = [
    PermissionLevel::Readonly,
    PermissionLevel::Ask,
    PermissionLevel::Reviewed,
    PermissionLevel::Sandboxed,
    PermissionLevel::Yolo,
];

// A step's file write follows the levels' own table: inside the checkout it asks only at
// Read-only, outside it asks at Read-only, Ask and Reviewed, is refused at Sandboxed and is
// free at YOLO, and Sandboxed refuses the repository's hooks and config inside the checkout
// too. Killed by an inside write at Ask raising a card, by an outside write at Sandboxed
// allowed, and by the hooks left open at Sandboxed.
#[rstest]
#[case::inside("/work/checkout/src/main.rs", [CARD, FREE, FREE, FREE, FREE])]
#[case::outside("/work/notes.md", [CARD, CARD, CARD, OUTSIDE, FREE])]
#[case::git_hooks("/work/checkout/.git/hooks/pre-commit", [CARD, FREE, FREE, GIT, FREE])]
#[case::git_config("/work/checkout/.git/config", [CARD, FREE, FREE, GIT, FREE])]
#[tokio::test]
async fn a_steps_file_write_follows_the_levels_table(
    #[case] target: &str,
    #[case] expected: [&str; 5],
) {
    let fixture = CheckFixture::new().await;
    let mut verdicts = Vec::new();
    for level in LEVELS {
        verdicts.push(
            fixture
                .step_verdict(level, &file_write(Path::new(target)))
                .await,
        );
    }
    let expected: Vec<String> = expected.iter().map(|verdict| step_words(verdict)).collect();
    assert_eq!(verdicts, expected);
}

// A step's tool call follows Codex's own decision for the binding's mode and the tool's
// annotations: a call the mode runs unasked is free at every level, and a call that asks asks
// at each level but Sandboxed, which refuses it. Killed by the annotations ignored, by a
// missing annotation read as unset, by `writes` reading the non-destructive, closed-world
// pair, by a destructive mark overridden by a read-only one under `auto`, by `approve` asking,
// by YOLO never asking, and by Sandboxed running a tool that asks.
#[rstest]
#[case::approve(McpApprovalMode::Approve, UNMARKED, [FREE, FREE, FREE, FREE, FREE])]
#[case::prompt(McpApprovalMode::Prompt, UNMARKED, [CARD, CARD, CARD, ASKING, CARD])]
#[case::writes(McpApprovalMode::Writes, UNMARKED, [CARD, CARD, CARD, ASKING, CARD])]
#[case::auto(McpApprovalMode::Auto, UNMARKED, [CARD, CARD, CARD, ASKING, CARD])]
#[case::auto_read_only(McpApprovalMode::Auto, READ_ONLY, [FREE, FREE, FREE, FREE, FREE])]
#[case::writes_read_only(McpApprovalMode::Writes, READ_ONLY, [FREE, FREE, FREE, FREE, FREE])]
#[case::auto_closed(
    McpApprovalMode::Auto,
    CLOSED_AND_ADDITIVE,
    [FREE, FREE, FREE, FREE, FREE]
)]
#[case::writes_closed(
    McpApprovalMode::Writes,
    CLOSED_AND_ADDITIVE,
    [CARD, CARD, CARD, ASKING, CARD]
)]
#[case::auto_read_only_and_destructive(
    McpApprovalMode::Auto,
    READ_ONLY_AND_DESTRUCTIVE,
    [CARD, CARD, CARD, ASKING, CARD]
)]
#[tokio::test]
async fn a_steps_tool_call_follows_its_bindings_approval_mode(
    #[case] approval_mode: McpApprovalMode,
    #[case] annotations: McpToolAnnotations,
    #[case] expected: [&str; 5],
) {
    let fixture = CheckFixture::new().await;
    let mut verdicts = Vec::new();
    for level in LEVELS {
        let action = mcp_call("docs", "search", approval_mode, annotations);
        verdicts.push(fixture.step_verdict(level, &action).await);
    }
    let expected: Vec<String> = expected.iter().map(|verdict| step_words(verdict)).collect();
    assert_eq!(verdicts, expected);
}

// Stand-ins for the refusals a case expects, in the step module's words.
const OUTSIDE: &str = "outside";
const GIT: &str = "git";
const ASKING: &str = "asking";

fn step_words(verdict: &str) -> String {
    match verdict {
        OUTSIDE => format!("denied: {OUTSIDE_CHECKOUT_REFUSAL}"),
        GIT => format!("denied: {GIT_FOLDER_REFUSAL}"),
        ASKING => format!("denied: {ASKING_TOOL_REFUSAL}"),
        other => other.to_owned(),
    }
}

// An "Always allow" on a step's card keeps a session rule the daemon answers the same action
// with next time, with no card, while a same-named tool on another server still asks, as does a
// tool whose server and name join to the same words; the card is asked by the step that names
// itself. Killed by skipping the rule lookup, by a subject that drops the tool's server, by a
// rule keyed on the joined name alone, and by asking the card as the run's agent.
#[tokio::test]
async fn a_session_rule_answers_a_steps_second_identical_action() {
    let fixture = AsksFixture::new().await;
    let check = &fixture.check;
    let write = file_write(Path::new("/work/notes.md"));
    let docs_search = mcp_call("docs", "search", McpApprovalMode::Prompt, UNMARKED);
    let joined_left = mcp_call("a__b", "c", McpApprovalMode::Prompt, UNMARKED);
    for (action, subject) in [
        (&write, "/work/notes.md"),
        (&docs_search, "search"),
        (&joined_left, "c"),
    ] {
        let card = check
            .check
            .check_step_action(check.step_check(PermissionLevel::Ask, action))
            .await
            .expect("the check decides");
        let ToolCallVerdict::CardRaised(card) = card else {
            panic!("the first {subject} raises its card");
        };
        let requested_by: String = check
            .approvals
            .database
            .reader()
            .query_row(
                "SELECT requested_by FROM approval_requests WHERE id = ?1",
                [card.approval_request_id.text().as_str()],
                |row| row.get(0),
            )
            .expect("the card is stored");
        assert_eq!(requested_by, STEP_ASKER);
        let request: ApprovalResolveRequest = from_json(json!({
            "decision": "approved",
            "approvalRequestId": card.approval_request_id,
            "clientResolutionId": mint_uuid_v7().to_string(),
            "rememberedScope": { "kind": "session", "pattern": subject, "sense": "allow" },
        }));
        fixture
            .asks
            .resolve(&request, device())
            .await
            .expect("the card is answered");
    }
    let mut verdicts = Vec::new();
    for action in [
        &write,
        &docs_search,
        &mcp_call("wiki", "search", McpApprovalMode::Prompt, UNMARKED),
        &mcp_call("a", "b__c", McpApprovalMode::Prompt, UNMARKED),
        &joined_left,
    ] {
        verdicts.push(check.step_verdict(PermissionLevel::Ask, action).await);
    }
    assert_eq!(
        verdicts,
        [
            "allowed by RememberedRule",
            "allowed by RememberedRule",
            CARD,
            CARD,
            "allowed by RememberedRule",
        ]
    );
}

fn command_step(line: &str) -> StepAction {
    StepAction::Command {
        line: line.to_owned(),
        shown_line: line.to_owned(),
    }
}

fn code_step(command: &str) -> StepAction {
    StepAction::Code {
        command: command.to_owned(),
    }
}

// How a card that offers no rule reads.
const BARE_CARD: &str = "card offering a rule: false";

// A command step and a program step ask at Read-only, Ask and Reviewed, since no provider's
// reviewer sees a step the daemon runs, and run free at Sandboxed and YOLO; a command's card
// offers the rule its line names, a program's none. Killed by any level's arm wrong, Reviewed's
// among them, and by a rule offered on a program's launch line.
#[rstest]
#[case::command(command_step("cargo test"), [CARD, CARD, CARD, FREE, FREE])]
#[case::program(code_step("cargo test"), [BARE_CARD, BARE_CARD, BARE_CARD, FREE, FREE])]
#[tokio::test]
async fn a_command_or_program_step_asks_at_the_levels_that_ask(
    #[case] action: StepAction,
    #[case] expected: [&str; 5],
) {
    let fixture = CheckFixture::new().await;
    let mut verdicts = Vec::new();
    for level in LEVELS {
        verdicts.push(fixture.step_verdict(level, &action).await);
    }
    assert_eq!(verdicts, expected);
}

// A command step's card offers a rule only over the one plain command its line names, in the
// words that command's rule names: never over a line of several commands, a wrapped command,
// one after an assignment, or a force push, which is destructive git and shows its rule's words
// with no rule offered; a program's launch line offering none is proven at each level above.
// Killed by a compound or wrapped subject offered, by the command's subject dropped or replaced
// by the whole line, and by skipping the line's category.
#[rstest]
#[case::plain(command_step("cargo test"), ("toolExecution", "cargo test", true))]
#[case::compound(
    command_step("pnpm test && pnpm lint"),
    ("toolExecution", "pnpm test && pnpm lint", false)
)]
#[case::force_push(
    command_step("git push --force"),
    ("destructiveGit", "git push", false)
)]
#[tokio::test]
async fn a_steps_card_offers_a_rule_only_over_one_plain_command(
    #[case] action: StepAction,
    #[case] expected: (&str, &str, bool),
) {
    let fixture = CheckFixture::new().await;
    let verdict = fixture
        .check
        .check_step_action(fixture.step_check(PermissionLevel::Ask, &action))
        .await
        .expect("the check decides");
    let ToolCallVerdict::CardRaised(card) = verdict else {
        panic!("the step raises its card");
    };
    let (category, subject, offered) = fixture.card_offer(&card.approval_request_id);
    assert_eq!((category.as_str(), subject.as_str(), offered), expected);
}

// A command step whose line starts a provider's background work is refused at every level, a
// level that runs commands free and a level that asks alike, before any card, in the provider's
// own words: by a subcommand, by a flag, and by a line a shell string hands on. Killed by
// skipping the refusal, by refusing only where the level asks, and by raising the card first.
#[rstest]
#[case::subcommand("stand-in-a agents")]
#[case::flag("stand-in-a --bg x")]
#[case::shell_string("sh -c 'stand-in-a --bg x'")]
#[tokio::test]
async fn a_command_step_starting_background_work_is_refused_at_every_level(#[case] line: &str) {
    let fixture = CheckFixture::new().await;
    let refusal = STAND_IN_PROVIDERS[0]
        .background_work
        .as_ref()
        .map(|work| format!("denied: {}", work.refusal))
        .expect("the first stand-in declares background work");
    let mut verdicts = Vec::new();
    for level in LEVELS {
        verdicts.push(fixture.step_verdict(level, &command_step(line)).await);
    }
    assert_eq!(verdicts, vec![refusal; LEVELS.len()]);
}

// A command step's card shows its filled, masked line, while its category and the rule it
// offers are read from the line of value references, so a filled value holding a quote, which
// the shell only ever reads as one word, cannot change the rule. Killed by the card showing the
// reference line, by its stored action carrying it, and by reading the filled line for the
// rule, which reads three commands and offers none.
#[tokio::test]
async fn a_command_steps_card_shows_its_filled_line_and_reads_the_rule_from_references() {
    let fixture = CheckFixture::new().await;
    let shown_line = r#"cargo test "x"; rm -rf ~; echo """#;
    let step = StepAction::Command {
        line: r#"cargo test "${SIDEKICKS_VALUE_1}""#.to_owned(),
        shown_line: shown_line.to_owned(),
    };
    let verdict = fixture
        .check
        .check_step_action(fixture.step_check(PermissionLevel::Ask, &step))
        .await
        .expect("the check decides");
    let ToolCallVerdict::CardRaised(card) = verdict else {
        panic!("the step raises its card");
    };
    let (category, subject, offered) = fixture.card_offer(&card.approval_request_id);
    assert_eq!(
        (category.as_str(), subject.as_str(), offered),
        ("toolExecution", "cargo test", true)
    );
    let (scope, command): (String, String) = fixture
        .approvals
        .database
        .reader()
        .query_row(
            "SELECT scope, json_extract(resource_descriptor, '$.action.command')
             FROM approval_requests WHERE id = ?1",
            [card.approval_request_id.text().as_str()],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .expect("the test reads the card");
    assert_eq!((scope.as_str(), command.as_str()), (shown_line, shown_line));
}

// A session rule the daemon keeps over a command's words answers the step whose line names
// them: an allow runs it with no card, a block refuses it, and a revoked allow is no longer in
// force, so the card is raised again. Killed by skipping the rule lookup for a command, by a
// block answered as an allow, and by a revoked rule read as in force.
#[tokio::test]
async fn a_rule_in_force_answers_a_command_step_until_revoked() {
    let fixture = AsksFixture::new().await;
    let check = &fixture.check;
    let step = command_step("cargo test");
    let verdict = check
        .check
        .check_step_action(check.step_check(PermissionLevel::Ask, &step))
        .await
        .expect("the check decides");
    let ToolCallVerdict::CardRaised(card) = verdict else {
        panic!("the first step raises its card");
    };
    let request: ApprovalResolveRequest = from_json(json!({
        "decision": "approved",
        "approvalRequestId": card.approval_request_id,
        "clientResolutionId": mint_uuid_v7().to_string(),
        "rememberedScope": { "kind": "session", "pattern": "cargo test", "sense": "allow" },
    }));
    fixture
        .asks
        .resolve(&request, device())
        .await
        .expect("the card is answered");
    assert_eq!(
        check.step_verdict(PermissionLevel::Ask, &step).await,
        "allowed by RememberedRule"
    );
    let in_force = check
        .rules
        .list(check.approvals.session_id)
        .await
        .expect("the rules read")
        .rules;
    check
        .rules
        .revoke(in_force[0].rule_id)
        .await
        .expect("the rule is revoked");
    assert_eq!(check.step_verdict(PermissionLevel::Ask, &step).await, CARD);

    let blocked = CheckFixture::new().await;
    blocked
        .remember(
            command("cargo test"),
            "cargo test",
            RememberedRuleSense::Block,
            true,
        )
        .await;
    assert_eq!(
        blocked.step_verdict(PermissionLevel::Ask, &step).await,
        format!("denied: {BLOCKED_BY_RULE_REFUSAL}")
    );
}
