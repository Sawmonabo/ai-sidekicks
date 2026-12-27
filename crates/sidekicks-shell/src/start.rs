//! Each new tab starts the account's login shell in the session's working folder. Only a host
//! with no login shell uses its default program.

use std::io;
use std::path::Path;

use serde::{Deserialize, Serialize};
use sidekicks_platforms::{
    LocaleCategory, ShellLaunchFailure, default_terminal_shell, login_shell, stable_working_folder,
    system_locale,
};
use sidekicks_provider::driver::child_records::SPAWN_NONCE_ENVIRONMENT_NAME;
use sidekicks_provider::spawn_environment::{
    SessionEnvironment, build_project_command_environment, remove_environment_names,
};
use sidekicks_terminal::{CommandLine, ShellCommand, SpawnRequest};

use crate::integration::injection::{
    ShellMarkNonce, ShellStartupError, ShellStartupFolders, prepare_shell_launch,
};
use crate::resize::ShellSize;
use crate::spawn_cwd_translator::{SpawnCwdError, SpawnCwdStrategy, translate_spawn_cwd};

/// The size a shell starts at before any pane sizes it: the conventional terminal's.
pub(crate) const INITIAL_SHELL_SIZE: ShellSize = ShellSize {
    columns: 80,
    rows: 24,
};

/// The terminal type a shell's `TERM` names: the one every pane draws.
const SHELL_TERMINAL_NAME: &str = "xterm-256color";

/// The color depth a shell's `COLORTERM` names: every pane draws 24-bit color.
const SHELL_COLOR_DEPTH: &str = "truecolor";

/// The terminal program a shell's `TERM_PROGRAM` names, and the name its terminal answers a
/// program asking its name and version with.
pub(crate) const SHELL_TERMINAL_PROGRAM: &str = "sidekicks";

/// The `LANG` a shell gets where neither its environment nor the person's settings name a locale
/// with a region.
const FALLBACK_SHELL_LANG: &str = "en_US.UTF-8";

/// What one shell's start is prepared from, read at each open.
pub(crate) struct ShellStartInput<'a> {
    /// The tab's last size on restore, or the initial size for a new tab.
    pub(crate) size: ShellSize,
    /// The login program read on the host that starts this shell.
    pub(crate) program: &'a str,
    /// The captured base environment with the session's rows, as a project's command gets it.
    pub(crate) environment: SessionEnvironment<'a>,
    /// Whether `Simplify for a screen reader` is on.
    pub(crate) is_screen_reader_mode_on: bool,
    /// The variables each provider reads as the screen-reader switch, from its driver's descriptor.
    pub(crate) screen_reader_environment_names: &'a [&'a str],
    /// The folders every shell's start writes its scripts and nonce file in.
    pub(crate) startup_folders: &'a ShellStartupFolders,
    /// The session's working folder, which the shell starts in.
    pub(crate) folder: &'a Path,
    /// The nonce the orphan registry finds the shell by.
    pub(crate) spawn_nonce: &'a str,
    /// The mark nonce minted for this open.
    pub(crate) mark_nonce: &'a ShellMarkNonce,
    /// The daemon's shell mode with its arguments.
    pub(crate) shell_mode: CommandLine,
    /// This build's release version, which a shell reads as `TERM_PROGRAM_VERSION`.
    pub(crate) release_version: &'a str,
}

/// The program the tab names, even if its launch fails before the PTY opens.
#[derive(Serialize, Deserialize)]
pub(crate) struct ShellInspection {
    /// The host's login shell or, when the account has none, its default shell.
    pub(crate) program: String,
    /// A failure looking up the account or reading the working folder.
    pub(crate) failure: Option<ShellLaunchFailure>,
}

/// Why a shell's start could not be planned.
#[derive(Debug, thiserror::Error)]
pub(crate) enum ShellStartPlanError {
    /// A startup script or the nonce file could not be written.
    #[error(transparent)]
    Startup(#[from] ShellStartupError),
    /// The blocking task reading the default shell language ended prematurely.
    #[error("the shell's language could not be read")]
    Language(#[from] tokio::task::JoinError),
    /// The shell's start could not be moved off the session's working folder.
    #[error("the shell's start could not be moved off the session's working folder")]
    SpawnFolder(#[from] SpawnCwdError),
}

/// Reads the local account's login program at each open.
pub(crate) async fn read_program() -> ShellInspection {
    let login = tokio::task::spawn_blocking(|| {
        login_shell().map(|path| {
            path.filter(|path| !path.as_os_str().is_empty())
                .unwrap_or_else(default_terminal_shell)
        })
    })
    .await;
    let (program, failure) = match login {
        Ok(Ok(path)) => (path, None),
        Ok(Err(error)) => (
            default_terminal_shell(),
            Some(ShellLaunchFailure::from_error(&error)),
        ),
        Err(error) => (
            default_terminal_shell(),
            Some(ShellLaunchFailure::from_error(&error)),
        ),
    };
    ShellInspection {
        program: program.to_string_lossy().into_owned(),
        failure,
    }
}

/// Looks up the shell and checks the folder on the machine that owns it.
pub(crate) async fn inspect_shell(folder: Option<&Path>) -> ShellInspection {
    let mut inspection = read_program().await;
    if inspection.failure.is_some() {
        return inspection;
    }
    inspection.failure = if let Some(folder) = folder {
        match tokio::fs::metadata(folder).await {
            Ok(facts) if facts.is_dir() => None,
            Ok(_) => Some(ShellLaunchFailure::folder(
                &io::ErrorKind::NotADirectory.into(),
            )),
            Err(error) => Some(ShellLaunchFailure::folder(&error)),
        }
    } else {
        Some(ShellLaunchFailure::folder(&io::ErrorKind::NotFound.into()))
    };
    inspection
}

/// Prepares one launch in the session folder with the mode itself in a stable folder.
/// Fails if a startup script cannot be written, the language lookup is interrupted or
/// the folder cannot be translated.
pub(crate) async fn plan_shell_start(
    input: ShellStartInput<'_>,
) -> Result<SpawnRequest, ShellStartPlanError> {
    let request = SpawnRequest {
        starts_with_agent: false,
        shell: shell_command(&input).await?,
        working_directory: input.folder.to_path_buf(),
        rows: input.size.rows,
        columns: input.size.columns,
        shell_start: input.shell_mode,
    };
    Ok(translate_spawn_cwd(
        request,
        SpawnCwdStrategy::ShellFolder,
        &stable_working_folder(),
    )?)
}

// The `LANG` the person's messages locale names, `<language>_<REGION>.UTF-8`, or the fallback
// where the system names no locale or one without a region.
fn system_lang() -> String {
    system_locale(LocaleCategory::Messages)
        .and_then(|locale| {
            let region = locale.id.region?;
            Some(format!(
                "{}_{}.UTF-8",
                locale.id.language.as_str(),
                region.as_str()
            ))
        })
        .unwrap_or_else(|| FALLBACK_SHELL_LANG.to_owned())
}

// The one place a shell's launch and environment are put together, in order: the captured base
// with the session's rows over it, as a project's command gets it, the pairs that load the marks
// script laid over that, `SHLVL` left out so the shell counts from its own start, the screen-reader
// switch, set while it is on and never carried in from the base while it is off, `LANG` where
// nothing before names one, then the color depth, the terminal program and its version, the
// terminal's type and the orphan registry's nonce, each of these last set over any value before.
async fn shell_command(input: &ShellStartInput<'_>) -> Result<ShellCommand, ShellStartPlanError> {
    let rules = input.environment.rules;
    let launch = prepare_shell_launch(
        input.program,
        build_project_command_environment(&input.environment),
        input.startup_folders,
        input.mark_nonce,
    )
    .await?;
    let environment = terminal_environment(
        launch.environment,
        rules,
        input.is_screen_reader_mode_on,
        input.screen_reader_environment_names,
        input.release_version,
        Some(input.spawn_nonce),
    )
    .await?;
    Ok(ShellCommand {
        program: launch.program,
        arguments: launch.arguments,
        environment,
        folder: input.folder.to_path_buf(),
        raw_command_tail: None,
    })
}

/// Apply the terminal's own variables after the selected program composes its environment.
pub(crate) async fn terminal_environment(
    mut environment: Vec<(String, String)>,
    rules: sidekicks_platforms::PathRules,
    is_screen_reader_mode_on: bool,
    screen_reader_environment_names: &[&str],
    release_version: &str,
    spawn_nonce: Option<&str>,
) -> Result<Vec<(String, String)>, ShellStartPlanError> {
    let app_set_names: Vec<&str> = screen_reader_environment_names
        .iter()
        .copied()
        .chain([
            "SHLVL",
            "COLORTERM",
            "TERM_PROGRAM",
            "TERM_PROGRAM_VERSION",
            "TERM",
            SPAWN_NONCE_ENVIRONMENT_NAME,
        ])
        .collect();
    remove_environment_names(&mut environment, &app_set_names, rules);
    if is_screen_reader_mode_on {
        environment.extend(
            screen_reader_environment_names
                .iter()
                .map(|name| ((*name).to_owned(), "1".to_owned())),
        );
    }
    if rules.environment_value(&environment, "LANG").is_none() {
        let language = tokio::task::spawn_blocking(system_lang).await?;
        environment.push(("LANG".to_owned(), language));
    }
    environment.extend([
        ("COLORTERM".to_owned(), SHELL_COLOR_DEPTH.to_owned()),
        ("TERM_PROGRAM".to_owned(), SHELL_TERMINAL_PROGRAM.to_owned()),
        (
            "TERM_PROGRAM_VERSION".to_owned(),
            release_version.to_owned(),
        ),
        ("TERM".to_owned(), SHELL_TERMINAL_NAME.to_owned()),
    ]);
    if let Some(nonce) = spawn_nonce {
        environment.push((SPAWN_NONCE_ENVIRONMENT_NAME.to_owned(), nonce.to_owned()));
    }
    Ok(environment)
}

#[cfg(test)]
mod tests {
    use sidekicks_platforms::{PathRules, create_private_folder, stable_working_folder};
    use sidekicks_provider::spawn_environment::{ReservedEnvironmentNames, SessionEnvironment};
    use sidekicks_terminal::CommandLine;

    use super::{ShellStartInput, plan_shell_start};
    use crate::integration::injection::{ShellStartupFolders, mint_mark_nonce};

    // Fails when a shell's start is left in the session's folder rather than the `shell` mode
    // spawning in the stable folder and starting the shell in the session's folder; dropping the
    // `translate_spawn_cwd` call in `plan_shell_start` kills it.
    #[tokio::test]
    async fn a_planned_shell_spawns_in_the_stable_folder_and_starts_in_the_session_s_folder() {
        let scratch = tempfile::tempdir().expect("a scratch folder");
        let worktree = scratch.path().join("work");
        let startup_folder = scratch.path().join("startup");
        let nonce_folder = startup_folder.join("nonces");
        for folder in [&worktree, &nonce_folder] {
            create_private_folder(folder).expect("a folder is made");
        }
        let startup_folders = ShellStartupFolders {
            startup_folder,
            nonce_folder,
        };
        let mark_nonce = mint_mark_nonce(&startup_folders)
            .await
            .expect("the nonce file is written");
        let reserved_names = ReservedEnvironmentNames::of_providers(&[]);

        let plan = plan_shell_start(ShellStartInput {
            size: super::INITIAL_SHELL_SIZE,
            program: "/bin/sh",
            environment: SessionEnvironment {
                base: &[],
                every_project_rows: &[],
                project_rows: &[],
                reserved_names: &reserved_names,
                rules: PathRules::NATIVE,
            },
            is_screen_reader_mode_on: false,
            screen_reader_environment_names: &[],
            startup_folders: &startup_folders,
            folder: &worktree,
            spawn_nonce: "spawn-nonce",
            mark_nonce: &mark_nonce,
            shell_mode: CommandLine {
                program: "/daemon".to_owned(),
                arguments: vec!["shell".to_owned()],
            },
            release_version: "0.0.0-test",
        })
        .await
        .expect("the start is planned");

        assert_eq!(plan.working_directory, stable_working_folder());
        assert_eq!(plan.shell.folder, worktree);
    }
}
