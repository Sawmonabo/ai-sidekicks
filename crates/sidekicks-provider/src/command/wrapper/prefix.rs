//! Protected launch is a different protocol from the ordinary fail-open line wrapper.
//! It cannot execute anything until the channel owner has answered this very party.

use std::io;
use std::path::Path;
use std::process::{Command, ExitCode};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use sidekicks_platforms::sandbox_programs::PrefixInput;
use sidekicks_platforms::{POSIX_SHELL, exec_command, take_in_orphans};

use super::{command_group, run_child, run_line, shell_line, without_party_secret};
use crate::command::channel::party::{PartyLaunch, PartyStart};
use crate::command::channel::prefix::{HookInput, Negotiation, Verdict};
use crate::command::channel::{DaemonRequest, PartyRecord};
use crate::driver::ProviderDescriptorLookup;
use crate::driver::command_sandbox::stdio::apply_server_environment;

/// Allow a slow initial sandbox wrap, but never start on a missed decision.
pub(super) const LIMIT: Duration = Duration::from_secs(45);
const REFUSED: ExitCode = ExitCode::FAILURE;

/// Join before taking the protected input. The initial join restarts this same process.
pub(super) fn run(
    launch: PartyLaunch<'_>,
    provider: &str,
    find_descriptor: &ProviderDescriptorLookup,
) -> ExitCode {
    let Some(prefix) = find_descriptor(provider).and_then(|d| d.shell_prefix_command.as_ref())
    else {
        return REFUSED;
    };
    let Ok(PartyStart::Joined(mut party)) = launch.join(false) else {
        return REFUSED;
    };
    let Ok(input) = PrefixInput::take() else {
        return REFUSED;
    };
    let (proof, negotiation) = input
        .inspect(|bytes, writer| {
            let proof = writer.and_then(|creator| {
                let (session, event) = (prefix.read_prefix_hook)(bytes)?;
                let line = input.line().to_str()?;
                Some(HookInput {
                    creator,
                    session,
                    event,
                    line: *blake3::hash(line.as_bytes()).as_bytes(),
                })
            });
            (proof, starts_negotiation(bytes))
        })
        .unwrap_or_default();
    let agent = input.line().to_str().and_then(prefix.read_agent_command);
    if party
        .records
        .send(&PartyRecord::Prefix {
            proof,
            negotiation: Negotiation::for_line(input.line(), negotiation),
            agent_line: agent
                .as_ref()
                .map(|line| *blake3::hash(line.as_bytes()).as_bytes()),
        })
        .is_err()
    {
        return REFUSED;
    }
    let deadline = Some(Instant::now() + LIMIT);
    let Ok(Some(DaemonRequest::Prefix { verdict, .. })) = party.requests.next_request(deadline)
    else {
        return REFUSED;
    };
    match *verdict {
        Verdict::Refuse => REFUSED,
        Verdict::Hook | Verdict::StartupHook => replace(native(&input, Path::new(POSIX_SHELL))),
        Verdict::Native => {
            let Some(command) = agent else {
                return REFUSED;
            };
            // Only after native isolation and command approval can the provider's
            // choice of shell be used to interpret the line it composed.
            let mut shells = input.environment().filter_map(|(name, value)| {
                (name == prefix.shell_variable).then(|| Path::new(value))
            });
            let Some(shell) = shells.next() else {
                return REFUSED;
            };
            if shells.next().is_some()
                || !shell.is_absolute()
                || !shell.is_file()
                || take_in_orphans().is_err()
            {
                return REFUSED;
            }
            let program = without_party_secret(native(&input, shell));
            let records = Arc::new(Mutex::new(Some(party.records)));
            run_line(program, command, records, Some(party.requests), true)
        }
        Verdict::Protected(plan) => {
            let Ok(Some(owner)) = plan.owner.pin() else {
                return REFUSED;
            };
            if take_in_orphans().is_err() {
                return REFUSED;
            }
            let records = Arc::new(Mutex::new(None));
            let Some(state) = command_group(&records, true) else {
                return REFUSED;
            };
            let mut command = plan.command();
            if input.forward(&mut command).is_err() {
                return REFUSED;
            }
            run_child(command, &state, &records, Some(party.requests), Some(owner))
        }
    }
}

// A server can negotiate while initialize is outstanding. Only decide whether
// waiting for settings is safe here. Neither method exempts a command from isolation.
fn starts_negotiation(bytes: &[u8]) -> bool {
    let Ok(message) = serde_json::from_slice::<serde_json::Value>(bytes) else {
        return false;
    };
    message.get("jsonrpc").and_then(|v| v.as_str()) == Some("2.0")
        && message
            .get("id")
            .is_some_and(|v| v.is_number() || v.is_string())
        && matches!(
            message.get("method").and_then(|v| v.as_str()),
            Some("initialize" | "server/discover")
        )
}

fn native(input: &PrefixInput, shell: &Path) -> Command {
    let mut command = shell_line(shell, input.line());
    command.env_clear().envs(input.environment());
    command
}

fn replace(command: Command) -> ExitCode {
    let _ = exec_command(&mut without_party_secret(command));
    REFUSED
}

/// Inside the sandbox, restore the original line and server settings with the same
/// proxy, scratch and credential handling as the service's own stdio connections.
pub fn run_protected_target() -> ExitCode {
    let Ok(input) = PrefixInput::receive() else {
        return REFUSED;
    };
    let mut command = shell_line(Path::new(POSIX_SHELL), input.line());
    apply_server_environment(&mut command, input.environment());
    replace(command)
}
