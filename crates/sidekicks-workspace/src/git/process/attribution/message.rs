//! The daemon's prepare-commit-msg mode. Read Git's own paths in the calling checkout.
//! Run interpret-trailers outside the checkout with private config so trailer commands
//! cannot run, then replace the original only while its identity and bytes still match.

use std::io::{self, Write};
use std::path::{Path, PathBuf};

use sidekicks_contracts::run::id::RunId;
use sidekicks_platforms::{
    LoginEnvironment, NULL_DEVICE_PATH, RegularFileChange, ReplacementMode, Spawner, file_mode_of,
    path_from_program_output, real_path, replace_regular_file_while,
};
use sidekicks_std::file::bounded_read::FileSnapshot;
use tokio::runtime::Runtime;

use super::{AgentHook, HOOKS_PATH};
use crate::git::process::{
    CONFIG_UNSET_EXIT_CODE, GIT_OUTPUT_MAX_BYTES, GitCall, GitError, GitLimits, GitRunner,
    background_read, strip_line_end,
};

struct Hook {
    git: GitRunner,
    runtime: Runtime,
}

/// Honor Git's override and repository identity. A failed read, edit or conditional
/// replacement stops the commit and preserves the original message.
pub(super) fn prepare(
    registration: AgentHook,
    common: &Path,
    path: &Path,
    run: RunId,
    explicit: bool,
) -> io::Result<()> {
    let environment = std::env::vars_os()
        .filter_map(|(key, value)| Some((key.into_string().ok()?, value.into_string().ok()?)))
        .collect::<Vec<_>>();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let spawner = Spawner::new(runtime.handle().clone())?;
    let git = GitRunner::new(
        spawner,
        LoginEnvironment::fixed(environment),
        GitLimits::DAEMON,
    );
    let hook = Hook { git, runtime };
    let result = hook.edit(registration, common, path, run, explicit);
    hook.runtime.block_on(hook.git.wait_for_tree_ends());
    result
}

impl Hook {
    fn edit(
        &self,
        registration: AgentHook,
        common: &Path,
        path: &Path,
        run: RunId,
        explicit: bool,
    ) -> io::Result<()> {
        // An explicit -c core.hooksPath overrides the forwarding folder on older Git, but
        // configured hooks run independently of that setting. Check the winning scope there.
        if registration == AgentHook::Configured && self.overridden()? {
            return Ok(());
        }
        if !common.is_absolute() || self.folder("--git-common-dir")? != common {
            return Ok(());
        }
        let name = path.file_name().ok_or(io::ErrorKind::InvalidInput)?;
        if name != "COMMIT_EDITMSG" && name != "MERGE_MSG" {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let folder = self.folder("--absolute-git-dir")?;
        let parent = path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        if real_path(parent)? != real_path(&folder)? {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let message = folder.join(name);
        let original = read_message(&message)?;
        // Do not turn an empty editor template into a commit. With an explicit -m or -F,
        // a subject such as "#123" is real text, even though Git's trailer parser treats a
        // trailing block of such lines as comments. Keep the subject ahead of the footer.
        let body = &original.bytes;
        let comments = body
            .split(|&byte| byte == b'\n')
            .all(|line| line.trim_ascii().is_empty() || line.starts_with(b"#"));
        if body.trim_ascii().is_empty() || (comments && !explicit) {
            return Ok(());
        }
        let edited = if comments {
            let mut message = body.to_vec();
            if !message.ends_with(b"\n") {
                message.push(b'\n');
            }
            message.push(b'\n');
            let footer = self.add_trailer(&[], run)?;
            message.extend_from_slice(footer.trim_ascii_start());
            message
        } else {
            self.add_trailer(body, run)?
        };
        if original.bytes == edited {
            return Ok(());
        }
        let replaced = replace_regular_file_while(
            &folder,
            Path::new(name),
            ReplacementMode::Exact(file_mode_of(original.file())?),
            |file| file.write_all(&edited),
            || {
                Ok(if original.still_matches(&read_message(&message)?)? {
                    RegularFileChange::Replace
                } else {
                    RegularFileChange::Skip
                })
            },
        )?;
        if !replaced {
            return Err(io::Error::other(
                "the commit message changed during the edit",
            ));
        }
        Ok(())
    }

    // These queries need the actual hook settings. A normal background read forces
    // core.hooksPath to the null device and would always look like an explicit opt-out.
    fn query(&self, args: &[&str]) -> Result<Vec<u8>, GitError> {
        let args = std::iter::once("--no-optional-locks").chain(args.iter().copied());
        let mut call = GitCall::write(args);
        for name in [
            "GIT_DIR",
            "GIT_WORK_TREE",
            "GIT_COMMON_DIR",
            "GIT_CONFIG_COUNT",
            "GIT_CONFIG_PARAMETERS",
        ] {
            if let Some(value) = std::env::var_os(name) {
                call = call.with_environment(name, value);
            }
        }
        self.runtime
            .block_on(self.git.run(None, call))
            .map(|output| output.stdout)
    }

    fn overridden(&self) -> io::Result<bool> {
        match self.query(&["config", "--show-scope", "--get", HOOKS_PATH]) {
            Ok(output) => Ok(output.starts_with(b"command\t")),
            Err(error) if error.exit_code() == Some(CONFIG_UNSET_EXIT_CODE) => Ok(false),
            Err(error) => Err(io::Error::other(error)),
        }
    }

    fn folder(&self, option: &str) -> io::Result<PathBuf> {
        let output = self
            .query(&["rev-parse", "--path-format=absolute", option])
            .map_err(io::Error::other)?;
        path_from_program_output(strip_line_end(output))
    }

    fn add_trailer(&self, body: &[u8], run: RunId) -> io::Result<Vec<u8>> {
        let scratch = tempfile::tempdir()?;
        let interpret = |args: &[&str], input: Vec<u8>| {
            let mut arguments =
                background_read(scratch.path(), &["interpret-trailers", "--no-divider"]);
            arguments.extend(args.iter().copied().map(std::ffi::OsString::from));
            let call = GitCall::read(arguments)
                .with_input(input)
                .with_environment("GIT_CONFIG_NOSYSTEM", "1")
                .with_environment("GIT_CONFIG_GLOBAL", NULL_DEVICE_PATH)
                .with_environment(
                    "GIT_CEILING_DIRECTORIES",
                    scratch
                        .path()
                        .parent()
                        .expect("a temporary folder has a parent"),
                );
            self.runtime
                .block_on(self.git.run(None, call))
                .map(|output| output.stdout)
                .map_err(io::Error::other)
        };
        // An amend can inherit a different run. Git identifies the footer so an identical
        // line in the subject or body stays untouched.
        let occurrences = agent_lines(body);
        let input = if occurrences == 0 {
            body.to_vec()
        } else {
            let parsed = interpret(&["--parse"], body.to_vec())?;
            let keep = occurrences
                .checked_sub(agent_lines(&parsed))
                .ok_or(io::ErrorKind::InvalidData)?;
            remove_attribution(body, keep)
        };
        let trailer = format!("Agent-Run: {run}");
        let args = ["--if-exists", "addIfDifferent", "--trailer", &trailer];
        interpret(&args, input)
    }
}

fn read_message(path: &Path) -> io::Result<FileSnapshot> {
    FileSnapshot::read(path, GIT_OUTPUT_MAX_BYTES, |facts| {
        if facts.link_count != 1 {
            return Err(io::ErrorKind::InvalidData.into());
        }
        Ok(())
    })
}

fn agent_line(line: &[u8]) -> bool {
    line.iter()
        .position(|&byte| byte == b':')
        .is_some_and(|colon| {
            line[..colon]
                .trim_ascii_end()
                .eq_ignore_ascii_case(b"Agent-Run")
        })
}

fn agent_lines(bytes: &[u8]) -> usize {
    bytes
        .split(|&byte| byte == b'\n')
        .filter(|line| agent_line(line))
        .count()
}

fn remove_attribution(body: &[u8], mut keep: usize) -> Vec<u8> {
    let mut cleaned = Vec::with_capacity(body.len());
    let mut skipping = false;
    for line in body.split_inclusive(|&byte| byte == b'\n') {
        if skipping && matches!(line.first(), Some(b' ' | b'\t')) {
            continue;
        }
        skipping = false;
        if agent_line(line) {
            if keep == 0 {
                skipping = true;
                continue;
            }
            keep -= 1;
        }
        cleaned.extend_from_slice(line);
    }
    cleaned
}
