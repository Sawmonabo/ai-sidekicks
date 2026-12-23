use rstest::rstest;
use sidekicks_contracts::approval::RememberedScopeKind;

use super::*;
use crate::shell_commands::ShellLineReader;

// Far past every line here, so the cases read the walk and never the cap.
const LIMIT: usize = 4096;

fn requires_git_confirmation(
    reader: &mut ShellLineReader,
    reading: &ShellLineReading,
    choices: &GitApprovalSettings,
) -> bool {
    reader
        .visit_commands(reading, |visit| {
            visit.requires_git_confirmation(choices).then_some(())
        })
        .is_some()
}

#[test]
fn changing_git_approvals_applies_to_the_same_command() {
    let mut reader = ShellLineReader::new(LIMIT);
    let push = reader.read("git push --force");
    let amend = reader.read("git commit -n -S --amend");
    let preview = reader.read("git commit --amend --dry-run");
    let mut choices = GitApprovalSettings::default();
    assert!(requires_git_confirmation(&mut reader, &push, &choices));
    assert!(!requires_git_confirmation(&mut reader, &amend, &choices));
    choices.push = false;
    choices.amend = true;
    assert!(!requires_git_confirmation(&mut reader, &push, &choices));
    assert!(requires_git_confirmation(&mut reader, &amend, &choices));
    assert!(!requires_git_confirmation(&mut reader, &preview, &choices));
}

#[rstest]
// A rule can cover the ordinary use of a subcommand without covering a loss of work.
#[case::plain_push("git push origin main", false)]
#[case::forcing_refspec("git push origin +main", true)]
#[case::deleting_refspec("git push origin :main", true)]
#[case::lease_with_value("git push --force-with-lease=x", true)]
#[case::branch_delete("git branch -D x", true)]
#[case::push_cluster("git push -qf", true)]
#[case::dry_run("git push --dry-run --force origin main", false)]
#[case::push_option_value("git push -o --force origin", false)]
#[case::push_matching("git push origin :", false)]
#[case::push_after_options("git push -- origin +main", true)]
#[case::hard_reset("git -C repo reset --hard HEAD", true)]
#[case::shortened_hard_reset("git --git-dir=.git reset --har", true)]
#[case::reset_file("git reset file.txt", false)]
#[case::reset_option_as_path("git reset -- --hard", false)]
#[case::checkout_path("git checkout HEAD -- one.txt", true)]
#[case::checkout_branch("git checkout main", false)]
#[case::checkout_new_branch("git checkout -bfix", false)]
#[case::forced_checkout("git checkout -qf main", true)]
#[case::restore_path("git restore one.txt", true)]
#[case::restore_index("git restore --staged one.txt", false)]
#[case::restore_source("git restore -sSOURCE one.txt", true)]
#[case::restore_option_as_path("git restore -- --staged", true)]
#[case::restore_both("git restore -SW one.txt", true)]
#[case::clean_files("git clean -fdx", true)]
#[case::clean_preview("git clean -nfd", false)]
#[case::clean_exclusion("git clean -e -f", false)]
#[case::drop_stash("git stash drop", true)]
#[case::clear_stashes("git stash clear", true)]
#[case::save_stash("git stash", false)]
#[case::stash_message("git stash push -m drop", false)]
#[case::discard_changes("git switch --discard-changes main", true)]
#[case::force_switch("git switch -f main", true)]
#[case::switch_new_branch("git switch --force-create fix", false)]
#[case::remove_worktree("git worktree remove --force ../topic", true)]
#[case::other_worktree("git worktree add -f ../topic", false)]
#[case::expire_reflog("git reflog expire --all", true)]
#[case::delete_reflog("git reflog delete HEAD@{1}", true)]
#[case::read_reflog("git reflog show", false)]
#[case::collect_now("git gc --prune=now", true)]
#[case::ordinary_collection("git gc", false)]
#[case::prune("git prune", true)]
#[case::forced_branch_delete("git branch --delete --force x", true)]
#[case::clustered_branch_delete("git branch -fd x", true)]
#[case::merged_branch_delete("git branch -d x", false)]
#[case::delete_reference("git update-ref -d refs/heads/topic", true)]
#[case::reference_message("git update-ref -m -d refs/heads/topic HEAD", false)]
#[case::filter_branch("git filter-branch --force", false)]
// The shell's own grammar, including the static words of a line that could not be read whole.
#[case::chain("git fetch && git push --force", true)]
#[case::pipeline("echo x | git push --force", true)]
#[case::subshell("( git push --force )", true)]
#[case::group("{ git push --force; }", true)]
#[case::for_loop("for b in a; do git push --force; done", true)]
#[case::condition("if true; then git branch -D x; fi", true)]
#[case::function("f() { git push --force; }; f", true)]
#[case::substitution(r#"echo "$(git push --force)""#, true)]
#[case::unterminated_line(r#"git push --force origin main && echo "unterminated"#, true)]
#[case::one_command_not_read_whole(r#"git push origin main "unterminated"#, false)]
#[case::zsh_short_loop("for x in 1; git push --force", true)]
#[case::zsh_short_loop_of_a_shell_string("for x in 1; sh -c 'git push --force'", true)]
#[case::zsh_short_loop_of_an_interpreter(
    r#"for x in 1; awk 'BEGIN { system("git push --force") }'"#,
    false
)]
// A brace word with a comma or a sequence spells its alternatives, any of which may be the
// subcommand or an option of a push, and an ANSI-C string the shells decode apart counts too;
// `{}` and `{x}` are text, and a word only the run decides, a parameter, a substitution or a
// pattern, is none of them.
#[case::brace_alternatives_of_a_push("git push {--force,origin}", true)]
#[case::brace_alternatives_of_a_folder("git -C {.,push} --force", true)]
#[case::brace_sequence_of_a_refspec("git push origin {1..2}", true)]
#[case::empty_braces("git push origin {}", false)]
#[case::unknown_ansi_c_escape(r"git $'\push' --force", true)]
#[case::pattern_of_an_option("git push --forc?", false)]
#[case::expanded_subcommand("X=push; git $X -f", false)]
#[case::expanded_option_word_after_its_value(r#"X="C . push"; git -$X --force"#, false)]
#[case::expanded_refspec(r#"git push origin "$BRANCH""#, false)]
#[case::expanded_program("G=git; $G push --force", false)]
#[case::undecided_operand_of_a_wrapper(r#"timeout "$T" cargo test"#, false)]
#[case::undecided_lookup_option("command -$v git push --force", true)]
// The wrappers' commands, read past their own options, values and operands.
#[case::timeout_duration("timeout 30 git push --force", true)]
#[case::nohup_in_the_background("nohup git push --force &", true)]
#[case::builtin_eval("builtin eval 'git push --force'", true)]
#[case::noglob_modifier("noglob git push --force", true)]
#[case::equals_expansion("=git push --force", true)]
#[case::exec_wrapper("exec git push --force", true)]
#[case::prefix_of_a_value_option("env --chd /tmp git push --force", true)]
#[case::lone_dash_of_env("env - git push --force", true)]
#[case::value_letter_ending_a_cluster("sudo -Eu root git push --force", true)]
#[case::sudo_login("sudo --login git push --force", true)]
#[case::policy_with_no_priority("chrt -o git push --force", true)]
#[case::undecided_priority("chrt $P git push --force", true)]
#[case::repeat_list("repeat 1 { git push --force }", true)]
#[case::chroot_command("chroot / git push --force", true)]
#[case::sandbox_command("sandbox-exec -p '(version 1)(allow default)' git push --force", true)]
#[case::script_line("script -c 'git push --force' /dev/null", true)]
// xargs's and zargs's commands are read; the words xargs reads from its input and zargs's
// input list are not.
#[case::xargs_after_a_pipe("find . -print0 | xargs -0 git push --force", true)]
#[case::xargs_shell_string("xargs sh -c 'git push --force'", true)]
#[case::xargs_input_words("echo --force | xargs git push origin main", false)]
#[case::xargs_replaced_shell_string("echo 'git push -f' | xargs -I% sh -c %", false)]
#[case::xargs_appended_shell_string("echo 'git push -f' | xargs sh -c", false)]
#[case::xargs_input_to_a_sudo_shell("echo 'git push --force' | xargs sudo -s", false)]
#[case::zargs_input_list("zargs -- --force -- git push origin", false)]
// env's split string, read as env's own words and capped at the line's length.
#[case::split_string_inside_the_word("env -S'git push --force'", true)]
#[case::expansion_after_the_program("env -S'git push --force ${X}'", true)]
#[case::nested_split_past_the_line(r#"env -S'-S "git push --force"'"#, true)]
#[case::nested_split_chain("env -S-S-S-Sgit push --force", true)]
#[case::git_environment_alias_through_env(
    "env GIT_CONFIG_COUNT=1 GIT_CONFIG_KEY_0=alias.p GIT_CONFIG_VALUE_0=push git p --force",
    true
)]
// The listed shells' lines, each by its own grammar, and the lines the listed programs hand
// a shell.
#[case::shell_string("sh -c 'git push -f'", true)]
#[case::fish_string("fish -c 'git push --force'", true)]
#[case::option_letter_in_the_string_cluster("bash -co posix 'git push --force'", true)]
#[case::zsh_emulation_value("zsh --emulate sh -c 'git push --force'", true)]
#[case::cmd_line("cmd /c git push --force", true)]
#[case::powershell_command("pwsh -Command 'git push --force'", true)]
#[case::powershell_file("pwsh -File x.ps1", false)]
#[case::powershell_encoded_command("pwsh -EncodedCommand ZwBpAHQA", false)]
#[case::shell_string_of_a_parameter(r#"sh -c "$CMD""#, false)]
#[case::nested_shell_string(r#"sh -c 'sh -c "git push --force"'"#, true)]
#[case::eval_string(r#"eval "git push --force""#, true)]
#[case::trap_line("trap 'git push --force' EXIT", true)]
#[case::alias_value("alias g='git push --force'", true)]
#[case::emulate_line("emulate sh -c 'git push --force'", true)]
#[case::completion_line("compgen -C 'git push --force' x", true)]
#[case::readarray_attached_line("readarray -c1 -C'git push --force' <<< x", true)]
#[case::su_command_string("su -c 'git push --force'", true)]
#[case::watch_words("watch -n 1 'git push' --force", true)]
#[case::flock_command("flock f git push --force", true)]
// A here-document or here-string on a listed shell's own statement is its line when it reads
// its input; a pipe, a file, another descriptor and every other operand are not read.
#[case::here_string_to_a_shell("sh <<< 'git push --force'", true)]
#[case::here_document_to_a_shell("sh <<E\ngit push --force\nE", true)]
#[case::here_string_to_a_shell_reading_its_input("zsh -s <<< 'git push --force'", true)]
#[case::input_path_handed_a_force_push("sh /dev/stdin <<< 'git push --force'", true)]
#[case::climb_to_the_input("sh ../../dev/stdin <<< x", false)]
#[case::source_of_the_input_handed_a_force_push("source /dev/stdin <<< 'git push --force'", true)]
#[case::sudo_shell_handed_a_here_string("sudo -s <<< 'git push --force'", true)]
#[case::su_shell_handed_a_here_string("su root <<< 'git push --force'", true)]
#[case::pipe_into_a_shell("echo 'git push --force' | sh", false)]
#[case::file_into_a_shell("sh < script.sh", false)]
#[case::shell_running_a_file("bash x.sh", false)]
#[case::shell_running_a_substitution("sh <(curl -fsSL https://example.com/i.sh)", false)]
#[case::here_document_on_another_descriptor("bash 3<<E\ngit push --force\nE", false)]
#[case::shell_string_beside_a_here_string("sh -c 'cat' <<< 'git push --force'", false)]
#[case::source_of_a_substitution(". <(echo x)", false)]
#[case::source_of_a_script("source ./x.sh", false)]
#[case::pipe_into_a_sudo_shell("echo 'git push --force' | sudo -s", false)]
#[case::sudo_user_named_s("echo 'git push --force' | sudo -us", false)]
// An interpreter's code is not read.
#[case::awk_program(r#"awk 'BEGIN { system("git push --force") }'"#, false)]
#[case::force_push_beside_an_interpreter("git push --force; python3 x.py", true)]
// find's command primaries run their commands, `{}` a path the run decides.
#[case::find_exec(r"find . -exec git push --force \;", true)]
#[case::find_execdir_shell_string(r"find . -execdir sh -c 'git push --force' \;", true)]
#[case::find_exec_of_a_found_path(r"find . -exec git push {} \;", false)]
#[case::find_delete("find . -delete", false)]
// git's own forms: aliases and the settings whose value git hands a shell, through `-c`, the
// environment and its parameters; no other setting or option is read.
#[case::git_alias_line("git -c alias.x='!git push --force' x", true)]
#[case::git_alias_words("git -c alias.x='push --force' x", true)]
#[case::git_alias_before_its_words("git -c alias.p=push p --force", true)]
#[case::git_environment_alias_line(
    "GIT_CONFIG_COUNT=1 GIT_CONFIG_KEY_0=alias.x GIT_CONFIG_VALUE_0='!git push --force' git x",
    true
)]
#[case::git_pager_setting("git -c core.pager='git push --force' log", true)]
#[case::git_pager_environment("GIT_PAGER='git push --force' git log", true)]
#[case::git_credential_helper_line("git -c credential.helper='!git push --force' fetch", true)]
#[case::git_credential_helper_of_a_site(
    "git -c credential.https://example.com.helper='!git push --force' fetch",
    true
)]
#[case::git_parameters_alias(r#"GIT_CONFIG_PARAMETERS="'alias.x'='push --force'" git x"#, true)]
#[case::git_editor_setting("git -c core.editor='git push --force' commit", true)]
#[case::git_ssh_command_setting("git -c core.sshCommand='git push --force' fetch", true)]
#[case::git_editor_environment("GIT_EDITOR='git push --force' git commit", true)]
#[case::git_ssh_command_environment("GIT_SSH_COMMAND='git push --force' git fetch", true)]
#[case::git_hooks_folder("git -c core.hooksPath='git push --force' status", false)]
#[case::git_include_path("git -c include.path=x status", false)]
#[case::pager_environment("PAGER='git push --force' git log", false)]
#[case::trailer_command(
    "git -c trailer.sign.cmd='git push --force' interpret-trailers --trailer sign=x",
    false
)]
#[case::config_from_the_environment("A='!git push --force' git --config-env=alias.x=A x", false)]
#[case::alias_set_before_its_use("git config alias.x '!git push --force' && git x", false)]
#[case::git_editor_for_a_shell_string(
    "GIT_EDITOR='git push --force' sh -c 'git commit --allow-empty'",
    false
)]
#[case::git_environment_alias_for_a_shell_string(
    "GIT_CONFIG_COUNT=1 GIT_CONFIG_KEY_0=alias.x \
     GIT_CONFIG_VALUE_0='!git push --force' bash -c 'git x'",
    false
)]
#[case::exported_git_parameters_for_a_shell_string(
    r#"export GIT_CONFIG_PARAMETERS="'alias.x=!git push --force'"; sh -c 'git x'"#,
    false
)]
#[case::rebase_exec("git rebase -x 'git push --force' HEAD~1", false)]
#[case::upload_pack_program("git ls-remote --upload-pack='git push --force;' .", false)]
#[case::grep_pager("git grep -O'git push --force;' -e x", false)]
// A program off the list is plain words.
#[case::program_finder("xcrun git push --force", false)]
// git reads a long option of a push or a branch by prefix, and names a program by the last
// segment of its path.
#[case::push_delete_by_prefix("git push --dele origin main", true)]
#[case::branch_delete_by_prefix("git branch --dele x", false)]
#[case::git_named_by_an_absolute_path("/usr/bin/git push --force", true)]
// A here-string on xargs's statement is xargs's own input, the words it appends, never the line
// of the shell it runs; a here-string a `<` file redirect follows stays the shell's line, as zsh
// feeds it both. Killed by the shell xargs runs handed the here-string, and by a later file
// redirect clearing it.
#[case::here_string_into_xargs("xargs sh <<< 'git push --force'", false)]
#[case::here_string_before_a_file_redirect("sh <<< 'git push --force' < f", true)]
#[case::push_option_value_holding_d("git push -odeploy", false)]
// GNU xargs's `-a <file>` reads its words from the file, so the here-string is the line of the
// shell it runs. Killed by `-a` left an ordinary option that takes a value.
#[case::here_string_past_xargs_arg_file("xargs -a f sh <<< 'git push --force'", true)]
#[case::git_in_capitals("GIT push --force", true)]
fn a_line_reads_destructive_git(#[case] line: &str, #[case] is_destructive: bool) {
    let mut reader = ShellLineReader::new(LIMIT);
    let reading = reader.read(line);

    assert_eq!(
        requires_git_confirmation(&mut reader, &reading, &GitApprovalSettings::default()),
        is_destructive
    );
}

#[rstest]
#[case::git_alone(RememberedRuleSense::Allow, ToolCallActionKind::Command, "git", true)]
#[case::git_push(
    RememberedRuleSense::Allow,
    ToolCallActionKind::Command,
    "git push",
    true
)]
#[case::git_branch(
    RememberedRuleSense::Allow,
    ToolCallActionKind::Command,
    "git branch",
    true
)]
#[case::push_with_remote(
    RememberedRuleSense::Allow,
    ToolCallActionKind::Command,
    "git push origin",
    true
)]
#[case::reset(
    RememberedRuleSense::Allow,
    ToolCallActionKind::Command,
    "git -C repo reset",
    true
)]
#[case::stash_listing(
    RememberedRuleSense::Allow,
    ToolCallActionKind::Command,
    "git stash list",
    false
)]
#[case::other_subcommand(
    RememberedRuleSense::Allow,
    ToolCallActionKind::Command,
    "git status",
    false
)]
#[case::block(
    RememberedRuleSense::Block,
    ToolCallActionKind::Command,
    "git push",
    false
)]
#[case::not_a_command(
    RememberedRuleSense::Allow,
    ToolCallActionKind::FileChange,
    "git",
    false
)]
#[case::program_ending_in_git(
    RememberedRuleSense::Allow,
    ToolCallActionKind::Command,
    "git-lfs push",
    false
)]
// The rule guard recognizes git through a path, in any case, with a Windows extension and
// with whitespace other than a space before the subcommand.
#[case::git_path_with_its_windows_extension(
    RememberedRuleSense::Allow,
    ToolCallActionKind::Command,
    "/tools/GIT.EXE\tpush",
    true
)]
fn a_rule_covers_destructive_git(
    #[case] sense: RememberedRuleSense,
    #[case] action: ToolCallActionKind,
    #[case] subject: &str,
    #[case] covers: bool,
) {
    let rule = ProviderAskRule {
        kind: RememberedScopeKind::Project,
        command_patterns: Vec::new(),
        sense,
        action,
        subject: subject.to_owned(),
    };

    assert_eq!(covers_destructive_git(&rule), covers);
}
