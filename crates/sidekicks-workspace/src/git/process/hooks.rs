//! Configured hooks run independently of the hooks directory. Apply these
//! settings to the selected process only, after its own global options.

use std::ffi::OsString;
use std::io;

use super::version::GitFeature;
use super::{CONFIG_UNSET_EXIT_CODE, GitError, GitHooks, GitLaunch, GitRunner, PreparedCall};

const INDEX: &str = "post-index-change";
const REFS: &str = "reference-transaction";

fn disable(settings: &mut Vec<OsString>, name: &str) {
    settings.push("-c".into());
    settings.push(format!("hook.{name}.enabled=false").into());
}

impl GitRunner {
    /// Suppress the events a read or private ref transaction can trigger.
    /// Fail before launching the operation if its hook names cannot be read.
    pub(super) async fn disable_configured_hooks(
        &self,
        executable: &GitLaunch,
        hooks: GitHooks,
        settings: &mut Vec<OsString>,
        command: &[OsString],
        environment: &[(OsString, OsString)],
    ) -> Result<(), GitError> {
        let events: &[&str] = match hooks {
            GitHooks::Repository => return Ok(()),
            GitHooks::PrivateRefs => &[REFS],
            GitHooks::Off => match command.first().and_then(|name| name.to_str()) {
                Some(
                    "add" | "apply" | "checkout-index" | "read-tree" | "update-index"
                    | "write-tree",
                ) => &[INDEX],
                Some("diff" | "status")
                    if !settings.iter().any(|arg| arg == "--no-optional-locks") =>
                {
                    &[INDEX]
                }
                Some("update-ref" | "fetch") => &[REFS],
                Some("checkout" | "switch") => &[INDEX, REFS, "post-checkout"],
                Some("worktree") if command.get(1).is_some_and(|arg| arg == "add") => {
                    &[INDEX, REFS, "post-checkout"]
                }
                _ => return Ok(()),
            },
        };
        let version = self
            .local_version(executable, GitFeature::HookEventSwitch)
            .await?;
        if version.has(GitFeature::HookEventSwitch) {
            for event in events {
                disable(settings, event);
            }
        } else if version.has(GitFeature::ConfiguredHooks) {
            // Git 2.54 understands only friendly names. Query the same checkout,
            // config includes and environment without preparing another Git call.
            let mut read = PreparedCall::of(settings.clone());
            read.environment = environment.to_vec();
            read.arguments.extend([
                OsString::from("config"),
                "--null".into(),
                "--name-only".into(),
                "--get-regexp".into(),
                r"^hook\..*\.event$".into(),
                format!("^({})$", events.join("|")).into(),
            ]);
            let keys = match self.run_git(executable, read, self.limits.timeout).await {
                Ok(output) => output.stdout,
                Err(GitError::Exited {
                    code: Some(CONFIG_UNSET_EXIT_CODE),
                    stdout,
                    stderr,
                    ..
                }) if stdout.is_empty() && stderr.is_empty() => return Ok(()),
                Err(error) => return Err(error),
            };
            let keys = std::str::from_utf8(&keys)
                .map_err(|error| GitError::Read(io::Error::other(error)))?;
            let invalid = || GitError::Read(io::Error::other("invalid configured Git hook name"));
            for key in keys.strip_suffix('\0').ok_or_else(invalid)?.split('\0') {
                // An equals sign would split a -c setting inside the name.
                let name = key
                    .strip_prefix("hook.")
                    .and_then(|key| key.strip_suffix(".event"))
                    .filter(|name| !name.is_empty() && !name.contains('='))
                    .ok_or_else(invalid)?;
                disable(settings, name);
            }
        }
        Ok(())
    }
}
