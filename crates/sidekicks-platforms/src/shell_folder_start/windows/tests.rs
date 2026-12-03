use std::path::Path;

use rstest::rstest;

use super::compose_shell_folder_start;
use crate::path::rules::windows::command_line::{COMMAND_LINE_UNITS, compose_command_line};
use crate::shell_folder_start::ShellFolderStart;

const SYSTEM_FOLDER: &str = r"C:\Windows\System32";

// The launch keeps a relative script in its requested folder and treats a folder name as data
// when adding it to PowerShell or cmd input.
#[rstest]
#[case::pwsh_with_a_trailing_separator(
    r"C:\Program Files\PowerShell\7\pwsh.exe",
    &["-Login", "-ep", "Bypass"],
    r"C:\wt\it's\",
    &["-NoLogo", "-WorkingDirectory", r"C:\wt\it's", "-Login", "-ep", "Bypass"],
    SYSTEM_FOLDER,
    &[],
    None
)]
#[case::pwsh_with_the_user_s_script_by_a_prefix(
    "pwsh",
    &["-WindowStyle", "Hidden", "\u{2013}FI", "start.ps1"],
    r"C:\wt",
    &["-WindowStyle", "Hidden", "\u{2013}FI", "start.ps1"],
    r"C:\wt",
    &[],
    None
)]
#[case::windows_powershell_with_a_switch_it_does_not_know(
    "powershell.exe",
    &["-Foo"],
    r"C:\wt",
    &["-Foo"],
    r"C:\wt",
    &[],
    None
)]
#[case::windows_powershell_as_the_developer_shell_on_a_folder_named_to_break_its_quotes(
    "powershell.exe",
    &["-NoExit", "-Command", r#"&{Import-Module "C:\VS\DevShell.dll"; Enter-VsDevShell 1a2b}"#],
    "C:\\wt\\it's \u{2018}\u{201A}\u{201B}\\a\u{2019};calc;\u{2019}",
    &[
        "-NoExit",
        "-Command",
        "Microsoft.PowerShell.Management\\Set-Location -LiteralPath 'C:\\wt\\it''s \
         \u{2018}\u{2018}\u{201A}\u{201A}\u{201B}\u{201B}\
         \\a\u{2019}\u{2019};calc;\u{2019}\u{2019}'; \
         Microsoft.PowerShell.Utility\\Invoke-Expression \
         '&{Import-Module \"C:\\VS\\DevShell.dll\"; Enter-VsDevShell 1a2b}'",
    ],
    SYSTEM_FOLDER,
    &[],
    None
)]
#[case::windows_powershell_with_a_command_holding_single_quotes(
    "powershell.exe",
    &["-Command", "Write-Output 'it''s' \u{2019}x\u{2019}"],
    r"C:\wt",
    &[
        "-Command",
        "Microsoft.PowerShell.Management\\Set-Location -LiteralPath 'C:\\wt'; \
         Microsoft.PowerShell.Utility\\Invoke-Expression \
         'Write-Output ''it''''s'' \u{2019}\u{2019}x\u{2019}\u{2019}'",
    ],
    SYSTEM_FOLDER,
    &[],
    None
)]
#[case::cmd_on_a_share(
    "cmd.exe",
    &["-Login"],
    r"\\server\share\a&b 100%\",
    &["-Login"],
    SYSTEM_FOLDER,
    &[],
    Some(r#"/K pushd "\\server\share\a&b 100%%cd:~,%""#)
)]
#[case::msys_bash(
    r"C:\Program Files\Git\bin\bash.exe",
    &["-Login"],
    r"C:\wt",
    &["-Login"],
    r"C:\wt",
    &[("CHERE_INVOKING", "1")],
    None
)]
#[case::wsl_launcher_bash(
    r"c:\windows\system32\BASH.EXE",
    &["-Login"],
    r"C:\wt",
    &["-Login"],
    r"C:\wt",
    &[],
    None
)]
#[case::wsl_in_the_home_folder("wsl.exe", &["~"], r"C:\wt", &["~"], SYSTEM_FOLDER, &[], None)]
fn a_windows_shell_is_told_its_folder_by_its_own_means(
    #[case] program: &str,
    #[case] arguments: &[&str],
    #[case] folder: &str,
    #[case] started_arguments: &[&str],
    #[case] shell_folder: &str,
    #[case] added_environment: &[(&str, &str)],
    #[case] raw_command_tail: Option<&str>,
) {
    fn owned(words: &[&str]) -> Vec<String> {
        words.iter().map(|&word| word.to_owned()).collect()
    }

    let start =
        compose_shell_folder_start(program, &owned(arguments), folder, Path::new(SYSTEM_FOLDER));

    assert_eq!(
        start,
        ShellFolderStart {
            program: program.to_owned(),
            arguments: owned(started_arguments),
            spawn_folder: SYSTEM_FOLDER.into(),
            shell_folder: shell_folder.into(),
            added_environment: added_environment
                .iter()
                .map(|&(name, value)| (name.to_owned(), value.to_owned()))
                .collect(),
            raw_command_tail: raw_command_tail.map(str::to_owned),
        }
    );
}

// The units of `start`'s line as the `shell` mode hands it to Windows: the program and arguments
// as Windows quotes them, its NUL, and the raw tail after one space.
fn start_units(start: &ShellFolderStart) -> usize {
    compose_command_line(start.program.encode_utf16(), &start.arguments).len()
        + start
            .raw_command_tail
            .as_ref()
            .map_or(0, |tail| 1 + tail.encode_utf16().count())
}

// Fails when a folder start whose line passes Windows' bound is still taken, so the shell cannot
// start, or when one that fills the line to its last unit is refused: for Windows PowerShell's
// wrapped text, for cmd's raw tail on a share (its leading space or its whole length left out of
// the count), and for pwsh's `-WorkingDirectory` and wsl's `--cd`. Past the bound each starts in
// the worktree with its arguments unchanged.
#[rstest]
#[case::windows_powershell("powershell.exe", &["-Command"], r"C:\wt")]
#[case::cmd_on_a_share("cmd.exe", &["/Q"], r"\\srv\share\x")]
#[case::pwsh("pwsh.exe", &["-Command"], r"C:\wt")]
#[case::wsl("wsl.exe", &["-e"], r"C:\wt")]
fn a_shell_takes_its_folder_start_only_within_the_command_line(
    #[case] program: &str,
    #[case] leading_arguments: &[&str],
    #[case] folder: &str,
) {
    let start = |filler_length: usize| {
        let arguments: Vec<String> = leading_arguments
            .iter()
            .map(|&argument| argument.to_owned())
            .chain(["a".repeat(filler_length)])
            .collect();
        (
            compose_shell_folder_start(program, &arguments, folder, Path::new(SYSTEM_FOLDER)),
            arguments,
        )
    };
    let filler_length = COMMAND_LINE_UNITS - start_units(&start(1).0) + 1;

    let (filling, _) = start(filler_length);
    let (overfilled, overfilled_arguments) = start(filler_length + 1);

    assert_eq!(start_units(&filling), COMMAND_LINE_UNITS);
    assert_eq!(filling.shell_folder, Path::new(SYSTEM_FOLDER));
    assert_eq!(
        overfilled,
        ShellFolderStart {
            program: program.to_owned(),
            arguments: overfilled_arguments,
            spawn_folder: SYSTEM_FOLDER.into(),
            shell_folder: folder.into(),
            added_environment: Vec::new(),
            raw_command_tail: None,
        }
    );
}

// Fails when Windows PowerShell's text is measured as given, not with its single quotes doubled:
// a text of quotes fits as given and passes the line only once they are doubled.
#[test]
fn windows_powershell_measures_its_text_with_its_quotes_doubled() {
    let quotes = "'".repeat(COMMAND_LINE_UNITS / 2);
    let arguments = ["-Command".to_owned(), quotes];

    let quoted = compose_shell_folder_start(
        "powershell.exe",
        &arguments,
        r"C:\wt",
        Path::new(SYSTEM_FOLDER),
    );

    assert_eq!(quoted.arguments, arguments);
    assert_eq!(quoted.shell_folder, Path::new(r"C:\wt"));
    assert!(start_units(&quoted) <= COMMAND_LINE_UNITS);
}
