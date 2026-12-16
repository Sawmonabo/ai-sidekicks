//! A capture belongs to one daemon or distribution. Startup can fall back to account defaults.
//! Refresh replaces the shared environment only after a complete capture.

use std::io;
use std::path::Path;
use std::time::Duration;

use memchr::memmem;
use sidekicks_platforms::{
    BaseEnvironmentSource, LoginEnvironmentSender, PathRules, SessionCommand, Spawner,
    base_environment_source, name_as_login_shell, quote_powershell_literal, start_session_child,
    windows_drive_mounts,
};
use sidekicks_provider::spawn_environment::remove_environment_names;
use sidekicks_std::random_hex::random_hex;
use tokio::io::{AsyncRead, AsyncReadExt as _};
use tokio_util::sync::CancellationToken;

use crate::daemon::login_shell_environment::printing::{CaptureMarkers, ENVIRONMENT_MODE};
use crate::provider_table::PROVIDERS;

pub(crate) mod printing;

/// How long the login shell may take before the start goes on without it.
pub(crate) const LOGIN_SHELL_DEADLINE: Duration = Duration::from_secs(5);

// A system refuses to start a program with an environment past its argument limit (1 MiB on
// macOS, 2 MiB on Linux), so more output than this holds no usable environment.
const MAX_CAPTURE_BYTES: usize = 4 * 1024 * 1024;

// The most one read of the shell's output takes. The capture keeps every byte it reads up to
// `MAX_CAPTURE_BYTES` anyway, so a larger read only means fewer reads and marker searches.
const CAPTURE_CHUNK_BYTES: usize = 64 * 1024;

// The search path a login gets before any profile runs: `_PATH_DEFPATH`, the same on macOS and in
// glibc.
const DEFAULT_LOGIN_PATH: &str = "/usr/bin:/bin";

// Tells the startup files that the daemon is only reading their environment, so one that starts
// a terminal program or prompts can skip it.
const RESOLVING_ENVIRONMENT: &str = "SIDEKICKS_RESOLVING_ENVIRONMENT";

// The names the capture leaves out: the shell's own nesting depth and folders, which name the
// capture's shell and not a provider's, and the variable above.
const LEFT_OUT_NAMES: [&str; 4] = ["SHLVL", "PWD", "OLDPWD", RESOLVING_ENVIRONMENT];

// The random bytes in each marker, fresh at every start, so no startup file prints one by chance.
const MARKER_RANDOM_BYTES: usize = 16;

/// What one run of the login shell gave.
#[derive(Debug, PartialEq, Eq)]
enum CaptureOutcome {
    /// The pairs it printed between the markers.
    Captured(Vec<(String, String)>),
    /// Why it gave none, finishing the sentence "The login shell …".
    Failed(String),
}

// How the login shell is started for one capture: under its login name or not, and its arguments.
struct CaptureLaunch {
    is_named_as_login: bool,
    arguments: Vec<String>,
}

// What a login gives before any profile runs.
struct DefaultEnvironment {
    home_folder: String,
    shell: Option<String>,
    account_name: String,
    temporary_folder: Option<String>,
}

#[derive(Clone, Copy)]
enum Capture {
    Startup,
    Refresh,
}

/// Reads the initial login environment, using account defaults on shell failure. Fails when
/// the account cannot be read.
pub(crate) async fn capture_provider_base_environment(
    spawner: &Spawner,
    home_folder: &Path,
    stop: &CancellationToken,
) -> io::Result<Vec<(String, String)>> {
    capture(spawner, home_folder, stop, Capture::Startup).await
}

/// Replaces the login environment for future launches. A failed capture keeps the old value
/// and returns its cause to the installer.
pub(crate) async fn refresh_provider_base_environment(
    spawner: &Spawner,
    home_folder: &Path,
    stop: &CancellationToken,
    sender: &LoginEnvironmentSender,
) -> io::Result<()> {
    // One place per process. Overlapping installs must publish in capture order.
    static REFRESH: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    let Some(_hold) = stop.run_until_cancelled(REFRESH.lock()).await else {
        return Err(io::ErrorKind::Interrupted.into());
    };
    let captured = capture(spawner, home_folder, stop, Capture::Refresh).await;
    publish_capture(captured, stop, sender)
}

fn publish_capture(
    captured: io::Result<Vec<(String, String)>>,
    stop: &CancellationToken,
    sender: &LoginEnvironmentSender,
) -> io::Result<()> {
    let pairs = captured.inspect_err(|error| {
        tracing::warn!(
            error = error as &(dyn std::error::Error + 'static),
            "The login environment could not be refreshed. Keeping the previous capture."
        );
    })?;
    if stop.is_cancelled() {
        return Err(io::ErrorKind::Interrupted.into());
    }
    drop(sender.send_replace(pairs.into()));
    Ok(())
}

async fn capture(
    spawner: &Spawner,
    home_folder: &Path,
    stop: &CancellationToken,
    purpose: Capture,
) -> io::Result<Vec<(String, String)>> {
    let mut pairs = match tokio::task::spawn_blocking(base_environment_source).await?? {
        BaseEnvironmentSource::AccountEnvironment(pairs) => pairs,
        BaseEnvironmentSource::LoginShell {
            account_name,
            shell,
            temporary_folder,
        } => {
            let account = DefaultEnvironment {
                home_folder: home_folder.to_string_lossy().into_owned(),
                shell: shell
                    .as_ref()
                    .map(|path| path.to_string_lossy().into_owned()),
                account_name,
                temporary_folder,
            };
            let outcome = match shell {
                Some(shell) => {
                    run_login_shell(spawner, &shell, home_folder, LOGIN_SHELL_DEADLINE, stop).await
                }
                None => CaptureOutcome::Failed("is missing from the account".to_owned()),
            };
            purpose.environment(outcome, account)?
        }
    };
    leave_out_host_session_names(&mut pairs);
    Ok(pairs)
}

impl Capture {
    fn environment(
        self,
        outcome: CaptureOutcome,
        account: DefaultEnvironment,
    ) -> io::Result<Vec<(String, String)>> {
        match outcome {
            CaptureOutcome::Captured(pairs) => Ok(pairs),
            CaptureOutcome::Failed(reason) => match self {
                Self::Startup => {
                    tracing::warn!(
                        "The login shell {reason}. Using the account's default environment."
                    );
                    Ok(account.pairs())
                }
                Self::Refresh => Err(io::Error::other(format!("The login shell {reason}."))),
            },
        }
    }
}

/// The service's own environment without host session identifiers, for an isolated start.
pub(crate) fn service_environment() -> Vec<(String, String)> {
    let mut pairs: Vec<(String, String)> = std::env::vars_os()
        .map(|(name, value)| {
            (
                name.to_string_lossy().into_owned(),
                value.to_string_lossy().into_owned(),
            )
        })
        .collect();
    leave_out_host_session_names(&mut pairs);
    pairs
}

// A host app that started the daemon, or the person's shell, can hold the app's own session id,
// which would make every provider process and command the daemon starts claim that session.
fn leave_out_host_session_names(pairs: &mut Vec<(String, String)>) {
    let names: Vec<&str> = PROVIDERS
        .iter()
        .flat_map(|descriptor| descriptor.host_session_environment_names())
        .copied()
        .collect();
    remove_environment_names(pairs, &names, PathRules::NATIVE);
}

async fn run_login_shell(
    spawner: &Spawner,
    shell: &Path,
    home_folder: &Path,
    deadline: Duration,
    stop: &CancellationToken,
) -> CaptureOutcome {
    let program = match std::env::current_exe() {
        Ok(program) => program,
        Err(error) => {
            return CaptureOutcome::Failed(format!(
                "was not run, since the daemon's own program was not found ({error})"
            ));
        }
    };
    match run_capture(spawner, shell, &program, home_folder, deadline, stop).await {
        CaptureOutcome::Captured(pairs) => {
            match tokio::task::spawn_blocking(move || leave_out_windows_drives(pairs))
                .await
                .map_err(io::Error::other)
                .and_then(std::convert::identity)
            {
                Ok(pairs) => CaptureOutcome::Captured(pairs),
                Err(error) => CaptureOutcome::Failed(format!(
                    "returned a search path whose drive mounts could not be read ({error})"
                )),
            }
        }
        failure @ CaptureOutcome::Failed(_) => failure,
    }
}

// Runs one capture: `shell` runs `program`'s `environment` mode in `home_folder`.
async fn run_capture(
    spawner: &Spawner,
    shell: &Path,
    program: &Path,
    home_folder: &Path,
    deadline: Duration,
    stop: &CancellationToken,
) -> CaptureOutcome {
    if stop.is_cancelled() {
        return CaptureOutcome::Failed("was not run, since the start is stopping".to_owned());
    }
    let token = match random_hex(MARKER_RANDOM_BYTES) {
        Ok(token) => token,
        Err(error) => {
            return CaptureOutcome::Failed(format!(
                "was not run, since no markers were drawn ({error})"
            ));
        }
    };
    let Some(program_text) = program.to_str() else {
        return CaptureOutcome::Failed(
            "was not run, since the daemon's own program's path is not Unicode".to_owned(),
        );
    };
    let markers = CaptureMarkers::new(&token);
    let launch = capture_launch(shell, program_text, &token);
    let mut command = SessionCommand {
        program: shell.to_path_buf(),
        argument_zero: shell.as_os_str().to_owned(),
        arguments: launch.arguments,
        added_environment: vec![(RESOLVING_ENVIRONMENT.to_owned(), "1".to_owned())],
        working_folder: home_folder.to_path_buf(),
    };
    if launch.is_named_as_login {
        name_as_login_shell(&mut command, shell);
    }
    let daemon_pid = std::process::id();
    // Its own session, so an interactive shell run from a daemon in a terminal does not stop
    // itself, and a failed capture ends whatever the startup files started with it.
    let started = spawner
        .run(move || start_session_child(&command, daemon_pid))
        .await
        .and_then(|started| started);
    let mut child = match started {
        Ok(child) => child,
        Err(error) => return CaptureOutcome::Failed(format!("could not be started ({error})")),
    };
    let outcome = tokio::select! {
        () = stop.cancelled() => {
            CaptureOutcome::Failed("was ended, since the start is stopping".to_owned())
        }
        read = tokio::time::timeout(deadline, read_capture(child.output_mut(), &markers)) => {
            read.unwrap_or_else(|_| {
                CaptureOutcome::Failed(format!(
                    "did not finish within {} ms",
                    deadline.as_millis()
                ))
            })
        }
    };
    // A capture that failed ends the shell's whole group, whatever the startup files started with
    // it, the shell itself ended or not, a group already empty being done; a captured one leaves
    // the group alone, so an agent a profile started keeps running, and the child's drop ends
    // only a shell still printing.
    if let CaptureOutcome::Failed(_) = &outcome
        && let Err(error) = child.end_group().await
    {
        tracing::warn!(
            error = &error as &(dyn std::error::Error + 'static),
            "The login shell's group could not be ended."
        );
    }
    outcome
}

// The arguments each shell takes to run `program`'s `environment` mode for `token` as a login and
// interactive shell, by the shell's file name, the program's path quoted as that shell reads a
// word; a shell not named runs as a POSIX shell does.
fn capture_launch(shell: &Path, program: &str, token: &str) -> CaptureLaunch {
    let name = shell
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or_default();
    let command = |call: &str, quoted_program: String| {
        format!("{call}{quoted_program} {ENVIRONMENT_MODE} {token}")
    };
    let posix_word = || {
        PathRules::Posix
            .quote_shell_word(program)
            .expect("a POSIX shell takes every word")
    };
    let (is_named_as_login, arguments) = match name {
        // csh and tcsh take a login only from their name, and `-l` only alone.
        "csh" | "tcsh" => (
            true,
            vec![
                "-i".to_owned(),
                "-c".to_owned(),
                command("", quote_csh_word(program)),
            ],
        ),
        "fish" => (
            false,
            vec![
                "-l".to_owned(),
                "-i".to_owned(),
                "-c".to_owned(),
                command("", quote_fish_word(program)),
            ],
        ),
        // `-e` runs the text, then stays interactive unless the text exits.
        "nu" => (
            false,
            vec![
                "-l".to_owned(),
                "-e".to_owned(),
                format!("{}; exit", command("^", quote_nu_word(program))),
            ],
        ),
        "pwsh" | "powershell" => (
            false,
            vec![
                "-Login".to_owned(),
                "-Command".to_owned(),
                command("& ", quote_powershell_literal(program)),
            ],
        ),
        "xonsh" => (
            false,
            vec![
                "-i".to_owned(),
                "-l".to_owned(),
                "-c".to_owned(),
                command("", posix_word()),
            ],
        ),
        _ => (
            false,
            vec![
                "-l".to_owned(),
                "-i".to_owned(),
                "-c".to_owned(),
                command("", posix_word()),
            ],
        ),
    };
    CaptureLaunch {
        is_named_as_login,
        arguments,
    }
}

// `word` in single quotes for csh and tcsh, which expand `!` even there and end the quotes at a
// line break: each `'`, `!` and `\` is escaped outside the quotes, and a line break inside them.
fn quote_csh_word(word: &str) -> String {
    let mut quoted = String::with_capacity(word.len() + 2);
    let mut is_quoting = false;
    for character in word.chars() {
        if matches!(character, '\'' | '!' | '\\') {
            if is_quoting {
                quoted.push('\'');
                is_quoting = false;
            }
            quoted.push('\\');
        } else {
            if !is_quoting {
                quoted.push('\'');
                is_quoting = true;
            }
            if character == '\n' {
                quoted.push('\\');
            }
        }
        quoted.push(character);
    }
    if is_quoting {
        quoted.push('\'');
    }
    quoted
}

// `word` in single quotes for fish, inside which `\` and `'` are escaped with a backslash.
fn quote_fish_word(word: &str) -> String {
    format!("'{}'", word.replace('\\', "\\\\").replace('\'', "\\'"))
}

// `word` for nu: in single quotes, which escape nothing, or in double quotes with `\` and `"`
// escaped where it holds a `'`.
fn quote_nu_word(word: &str) -> String {
    if word.contains('\'') {
        format!("\"{}\"", word.replace('\\', "\\\\").replace('"', "\\\""))
    } else {
        format!("'{word}'")
    }
}

// Reads the shell's output until the end marker, answering the pairs between the markers. Fails
// past the cap, at the output's end without both markers, and on a read error.
async fn read_capture(
    mut output: impl AsyncRead + Unpin,
    markers: &CaptureMarkers,
) -> CaptureOutcome {
    let end = format!("\n{}\n", markers.end_line);
    let mut text = Vec::new();
    let mut chunk = vec![0_u8; CAPTURE_CHUNK_BYTES];
    loop {
        let read = match output.read(&mut chunk).await {
            Ok(0) => {
                return CaptureOutcome::Failed(
                    "printed no environment between the markers".to_owned(),
                );
            }
            Ok(read) => read,
            Err(error) => return CaptureOutcome::Failed(format!("could not be read ({error})")),
        };
        // Only the bytes that could start the end marker across a chunk's edge are searched again.
        let searched_from = text.len().saturating_sub(end.len() - 1);
        text.extend_from_slice(&chunk[..read.min(MAX_CAPTURE_BYTES - text.len())]);
        if memmem::find(&text[searched_from..], end.as_bytes()).is_some()
            && let Some(pairs) = read_between_markers(&text, markers)
        {
            return CaptureOutcome::Captured(pairs);
        }
        if text.len() == MAX_CAPTURE_BYTES {
            return CaptureOutcome::Failed("printed more than an environment can hold".to_owned());
        }
    }
}

// The pairs the `environment` mode printed between the marker lines, or `None` until both have
// arrived. Entries end in NUL, so a value may hold newlines; a name the capture leaves out is
// dropped.
fn read_between_markers(text: &[u8], markers: &CaptureMarkers) -> Option<Vec<(String, String)>> {
    let begin = format!("{}\n", markers.begin_line);
    let body_start = memmem::find(text, begin.as_bytes())? + begin.len();
    let end = format!("\n{}\n", markers.end_line);
    let body_end = body_start + memmem::find(&text[body_start..], end.as_bytes())?;
    Some(
        text[body_start..body_end]
            .split(|byte| *byte == 0)
            .filter_map(|entry| {
                let separator = entry.iter().position(|byte| *byte == b'=')?;
                let name = String::from_utf8_lossy(&entry[..separator]).into_owned();
                (separator > 0 && !LEFT_OUT_NAMES.contains(&name.as_str())).then(|| {
                    (
                        name,
                        String::from_utf8_lossy(&entry[separator + 1..]).into_owned(),
                    )
                })
            })
            .collect(),
    )
}

// Programs on a Windows drive cannot run a Linux provider's dependencies inside WSL.
fn leave_out_windows_drives(mut pairs: Vec<(String, String)>) -> io::Result<Vec<(String, String)>> {
    let mounts = windows_drive_mounts()?;
    if mounts.is_empty() {
        return Ok(pairs);
    }
    for (name, value) in &mut pairs {
        if name == "PATH" {
            *value = value
                .split(':')
                .filter(|folder| {
                    !mounts
                        .iter()
                        .any(|mount| Path::new(folder).starts_with(mount))
                })
                .collect::<Vec<_>>()
                .join(":");
        }
    }
    Ok(pairs)
}

impl DefaultEnvironment {
    fn pairs(self) -> Vec<(String, String)> {
        let mut pairs = vec![("HOME".to_owned(), self.home_folder)];
        if let Some(shell) = self.shell {
            pairs.push(("SHELL".to_owned(), shell));
        }
        pairs.push(("USER".to_owned(), self.account_name.clone()));
        pairs.push(("LOGNAME".to_owned(), self.account_name));
        pairs.push(("PATH".to_owned(), DEFAULT_LOGIN_PATH.to_owned()));
        if let Some(temporary_folder) = self.temporary_folder {
            pairs.push(("TMPDIR".to_owned(), temporary_folder));
        }
        pairs
    }
}

#[cfg(test)]
mod tests {
    use std::io::Write as _;
    use std::path::{Path, PathBuf};
    use std::time::Duration;

    use sidekicks_platforms::{
        BaseEnvironmentSource, Spawner, base_environment_source, create_new_file,
        pin_running_process,
    };
    use tokio::io::AsyncReadExt as _;
    use tokio_util::sync::CancellationToken;

    use super::{
        Capture, CaptureMarkers, CaptureOutcome, DefaultEnvironment, MAX_CAPTURE_BYTES,
        capture_launch, leave_out_host_session_names, read_capture, run_capture,
    };
    use crate::provider_table::PROVIDERS;

    fn markers() -> CaptureMarkers {
        CaptureMarkers::new("0123")
    }

    #[tokio::test]
    async fn a_value_holding_a_newline_is_read_whole_and_the_shell_s_own_names_are_left_out() {
        let output = b"motd line\n__sidekicks_environment_0123_begin__\nA=one\nline two\0SHLVL=2\0\
            SIDEKICKS_RESOLVING_ENVIRONMENT=1\0=nameless\0PWD=/\0OLDPWD=/tmp\0B=x=y\0\n\
            __sidekicks_environment_0123_end__\n";
        let outcome = read_capture(&output[..], &markers()).await;
        assert_eq!(
            outcome,
            CaptureOutcome::Captured(vec![
                ("A".to_owned(), "one\nline two".to_owned()),
                ("B".to_owned(), "x=y".to_owned()),
            ])
        );
    }

    #[tokio::test]
    async fn output_past_the_cap_is_refused() {
        let output = tokio::io::repeat(b'x').take(u64::try_from(MAX_CAPTURE_BYTES).unwrap() + 2);
        let outcome = read_capture(output, &markers()).await;
        assert_eq!(
            outcome,
            CaptureOutcome::Failed("printed more than an environment can hold".to_owned())
        );
    }

    // Fails when a name some provider's host app sets about its own session stays in the base.
    #[test]
    fn a_captured_host_session_id_is_left_out_of_the_base() {
        let names: Vec<&str> = PROVIDERS
            .iter()
            .flat_map(|descriptor| descriptor.host_session_environment_names())
            .copied()
            .collect();
        assert!(
            !names.is_empty(),
            "some provider names a host session variable"
        );
        let home = ("HOME".to_owned(), "/home/ada".to_owned());
        let mut pairs: Vec<(String, String)> = names
            .iter()
            .map(|name| ((*name).to_owned(), "local_0123abcd".to_owned()))
            .chain([home.clone()])
            .collect();

        leave_out_host_session_names(&mut pairs);

        assert_eq!(pairs, [home]);
    }

    #[test]
    fn tcsh_runs_under_its_login_name_with_the_program_s_path_quoted_past_its_history_expansion() {
        let launch = capture_launch(
            Path::new("/bin/tcsh"),
            "/opt/it's here!/sidekicks-daemon",
            "0123",
        );
        assert!(launch.is_named_as_login);
        assert_eq!(
            launch.arguments,
            [
                "-i",
                "-c",
                r"'/opt/it'\''s here'\!'/sidekicks-daemon' environment 0123"
            ]
        );
    }

    /// The account's login shell, where the system has one.
    fn login_shell() -> Option<PathBuf> {
        match base_environment_source().expect("the account reads") {
            BaseEnvironmentSource::LoginShell { shell, .. } => shell,
            BaseEnvironmentSource::AccountEnvironment(_) => None,
        }
    }

    /// Writes `script` as a program at `path`, which only this account may change.
    fn write_program(path: &Path, script: &str) {
        let mut file = create_new_file(path, 0o700).expect("the program is made");
        file.write_all(script.as_bytes())
            .expect("the program is written");
    }

    // Fails when the program's path reaches the shell unquoted or the shell starts in the daemon's
    // folder: the stand-in prints the folder it runs in and a value under the token's markers.
    #[tokio::test(flavor = "multi_thread")]
    async fn the_login_shell_runs_the_program_at_a_quoted_path_in_the_home_folder() {
        let Some(shell) = login_shell() else {
            return;
        };
        let scratch = tempfile::tempdir().expect("a scratch folder");
        let folder = scratch.path().join("it's a test!");
        std::fs::create_dir(&folder).expect("the folder is made");
        let program = folder.join("print environment");
        write_program(
            &program,
            "#!/bin/sh\nprintf '__sidekicks_environment_%s_begin__\\nFOLDER=%s\\0PROBE=a b\\0\\n\
             __sidekicks_environment_%s_end__\\n' \"$2\" \"$(pwd -P)\" \"$2\"\n",
        );
        let home = scratch.path().join("home");
        std::fs::create_dir(&home).expect("the home folder is made");
        let spawner = Spawner::new(tokio::runtime::Handle::current()).expect("the spawner starts");

        let outcome = run_capture(
            &spawner,
            &shell,
            &program,
            &home,
            Duration::from_secs(30),
            &CancellationToken::new(),
        )
        .await;

        let home = std::fs::canonicalize(&home).expect("the home folder resolves");
        assert_eq!(
            outcome,
            CaptureOutcome::Captured(vec![
                ("FOLDER".to_owned(), home.to_string_lossy().into_owned()),
                ("PROBE".to_owned(), "a b".to_owned()),
            ])
        );
    }

    // Fails when the group's kill waits on the shell still running: the shell exits at once, and
    // the job it left behind must still end with its group.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_failed_capture_ends_the_job_a_shell_that_already_exited_left_running() {
        let Some(shell) = login_shell() else {
            return;
        };
        let scratch = tempfile::tempdir().expect("a scratch folder");
        let job_id_file = scratch.path().join("job");
        let program = scratch.path().join("start job");
        write_program(
            &program,
            &format!(
                "#!/bin/sh\n/bin/sleep 60 >/dev/null 2>&1 &\necho $! > '{}'\n",
                job_id_file.display()
            ),
        );
        let spawner = Spawner::new(tokio::runtime::Handle::current()).expect("the spawner starts");

        let outcome = run_capture(
            &spawner,
            &shell,
            &program,
            scratch.path(),
            Duration::from_secs(30),
            &CancellationToken::new(),
        )
        .await;

        assert!(matches!(outcome, CaptureOutcome::Failed(_)), "{outcome:?}");
        let job_id: u32 = std::fs::read_to_string(&job_id_file)
            .expect("the job's id was written")
            .trim()
            .parse()
            .expect("the job's id is a number");
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        while pin_running_process(job_id)
            .expect("the job is read")
            .is_some()
        {
            assert!(
                tokio::time::Instant::now() < deadline,
                "the job outlived the failed capture"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    #[tokio::test]
    async fn a_missing_capture_uses_defaults_only_on_startup() {
        // This test program, given a shell's switches, prints nothing on its output and exits.
        let shell = std::env::current_exe().expect("the test program's path is read");
        let spawner = Spawner::new(tokio::runtime::Handle::current()).expect("the spawner starts");
        let scratch = tempfile::tempdir().expect("a scratch folder");
        let account = || DefaultEnvironment {
            home_folder: "/home/ada".to_owned(),
            shell: Some("/bin/zsh".to_owned()),
            account_name: "ada".to_owned(),
            temporary_folder: Some("/tmp/ada".to_owned()),
        };
        let outcome = super::run_login_shell(
            &spawner,
            &shell,
            scratch.path(),
            Duration::from_secs(30),
            &CancellationToken::new(),
        )
        .await;
        let sender = sidekicks_platforms::LoginEnvironmentSender::new([].into());
        let login = sidekicks_platforms::LoginEnvironment::new(&sender);
        let places = crate::daemon::process::providers::native_session_places(&login);
        let stop = CancellationToken::new();
        let path = vec![("PATH".to_owned(), "/installed/bin".to_owned())];
        super::publish_capture(Ok(path.clone()), &stop, &sender).unwrap();
        let error = super::publish_capture(
            Capture::Refresh.environment(outcome, account()),
            &stop,
            &sender,
        )
        .unwrap_err();
        assert_eq!(places[0].login_shell.snapshot().as_ref(), path);
        assert!(error.to_string().contains("printed no environment"));
        let pairs = Capture::Startup
            .environment(CaptureOutcome::Failed(error.to_string()), account())
            .unwrap();
        let expected = [
            ("HOME", "/home/ada"),
            ("SHELL", "/bin/zsh"),
            ("USER", "ada"),
            ("LOGNAME", "ada"),
            ("PATH", "/usr/bin:/bin"),
            ("TMPDIR", "/tmp/ada"),
        ]
        .map(|(name, value)| (name.to_owned(), value.to_owned()));
        assert_eq!(pairs, expected);
    }
}
