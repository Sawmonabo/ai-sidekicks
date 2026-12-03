//! The read-only policy for command wrappers and shell precommands.

use super::reads_only;

#[test]
fn reading_wrappers_require_listed_options_and_a_reading_command() {
    for line in [
        "command ls -la",
        "command -p ls",
        // Looking up a command runs nothing, even when that command would write.
        "command -v rm",
        "command -- ls",
        "command",
        "nice ls",
        "nice -n 5 ls",
        "nice -n5 ls",
        "nice --adjustment=5 ls",
        "timeout 5 ls",
        "timeout -sKILL 5 ls",
        "timeout --signal=KILL 5 ls",
        "nice timeout 5 command ls",
    ] {
        assert!(reads_only(line), "{line:?}");
    }

    for line in [
        "command -x ls",
        "command -$x ls",
        "command rm a",
        "nice -n $n ls",
        "nice rm a",
        "timeout 5",
        "timeout $t ls",
        "timeout -s $s 5 ls",
        "timeout 5* ls",
        "timeout --foo 5 ls",
        "timeout 5 rm a",
        "timeout 5 sudo ls",
        "/usr/bin/timeout 5 ls",
    ] {
        assert!(!reads_only(line), "{line:?}");
    }
}

#[test]
fn unlisted_wrappers_cannot_make_a_command_read_only() {
    for line in [
        "env ls",
        "exec -a name ls",
        "nohup ls",
        "time -o out ls",
        "\\time ls",
        "gtimeout 5 nice ls",
        "gnice -n 5 ls",
        "sudo -u root ls",
        "doas -u root ls",
        "su root -c ls",
        "xargs ls",
        "stdbuf -o0 ls",
        "setsid ls",
        "ionice ls",
        "chrt -f 10 ls",
        "taskset 1 ls",
        "caffeinate ls",
        "arch -arm64 env ls",
        "eval ls",
        "builtin echo hi",
        "noglob ls *",
        "nocorrect ls",
        "echo x | sudo -s",
    ] {
        assert!(!reads_only(line), "{line:?}");
    }
}
