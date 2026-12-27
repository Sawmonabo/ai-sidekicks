//! `sidekicks daemon status`: the background service's own facts, as text on the person's clock or
//! with `--json` as the service sent them, the exit saying whether it serves (0) or serves with a
//! fault (1). A service on a protocol this command does not speak gets one line naming both
//! protocols. The text closes with whether the service starts at login or runs while the person is
//! logged out, where the system registers it. Only an absent listener triggers a lookup of
//! local startup and stop records. A disabled login item or a recorded failure then explains
//! the missing service and the command exits 69.

use std::io::{self, Write};

use anyhow::Context as _;
use clap::Args;
use garde::Validate as _;
use serde::Deserialize;
use serde_json::value::{RawValue, to_raw_value};
use sidekicks_client::daemon_connection::DaemonConnection;
use sidekicks_client::error::ClientError;
use sidekicks_client::transport::json_rpc::RawRequest;
use sidekicks_contracts::channel::direct_path::ChannelPath;
use sidekicks_contracts::daemon::recovery::{
    DaemonRecoverySession, DaemonRecoverySessionState, DaemonRecoveryState, DaemonRecoveryStatus,
};
use sidekicks_contracts::daemon::service_status::ServiceStatusFile;
use sidekicks_contracts::daemon::status::{
    self, DaemonHostedAccount, DaemonMachineKey, DaemonProcessState, DaemonRelayDevice,
    DaemonRelayStatus, DaemonSecretsFile, DaemonSecretsFileUnopened, DaemonStatusRead,
    DaemonStatusReadResponse, DaemonWorkspaceStatus, DaemonWslDistribution,
    DaemonWslDistributionStatus,
};
use sidekicks_contracts::jsonrpc::negotiation::CURRENT_PROTOCOL_VERSION;
use sidekicks_contracts::machine::settings::MachineSettingsRead;
use sidekicks_contracts::method::Method;
use sidekicks_contracts::method_descriptor::EmptyPayload;
use sidekicks_contracts::process_identity::ProcessIdentity;
use sidekicks_platforms::service::{
    SERVICE_MISMATCH, ScheduledProcess, ScheduledRegistration, ScheduledStartup, WhileSignedOut,
    scheduled_service,
};
use sidekicks_platforms::wsl::GuestCli;
use sidekicks_platforms::{DaemonInstance, service_registration};
use tokio_util::sync::CancellationToken;

use crate::command_context::CommandContext;
use crate::commands::account::describe_sign_out;
use crate::commands::daemon::registration::{LoginStart, read_login_start};
use crate::commands::daemon::service_status::{
    StopRecordReader, describe_cannot_start, describe_failed_stop, read_status_file,
};
use crate::commands::{on_off, one_line};
use crate::connected_command::{MissingGateway, run_connected};
use crate::exit_codes::ExitCode;
use crate::local::LocalClock;

/// `daemon status`'s options.
#[derive(Debug, Args)]
pub(crate) struct StatusArgs {
    /// Write the background service's reply as JSON, exactly as it sent it.
    #[arg(long)]
    json: bool,
}

/// The status reply as the service sent it, and whether this command speaks its protocol.
enum StatusReply {
    /// The service speaks this command's protocol.
    Compatible {
        json: Box<RawValue>,
        remote_control: Option<bool>,
    },
    /// The service speaks another protocol, named.
    Incompatible {
        json: Box<RawValue>,
        service_protocol: String,
    },
}

/// Show the background service's status. When no listener exists, report a disabled
/// login agent or a recorded failure on stderr and exit 69. Propagate other connection,
/// call, reply and output failures.
pub(crate) fn show_status<Output: Write, ErrorOutput: Write>(
    args: &StatusArgs,
    guest: Option<GuestCli>,
    context: &mut CommandContext<Output, ErrorOutput>,
) -> anyhow::Result<ExitCode> {
    let clock = if args.json {
        None
    } else {
        Some(LocalClock::read()?)
    };
    let reply = match run_connected(
        &context.instance,
        guest,
        MissingGateway::Status { json: args.json },
        async |connection, cancel| read_status(connection, cancel, !args.json).await,
    ) {
        Ok(reply) => reply,
        Err(failure) if guest.is_some() => return Err(failure),
        Err(failure) => return report_missing_listener(failure, clock.is_some(), context),
    };
    let login = if clock.is_some() && guest.is_none() {
        read_status_login_start(&context.instance, &mut context.stderr)?
    } else {
        None
    };
    write_status(&reply, clock.as_ref(), login.as_ref(), &mut context.stdout)
}

// Both lines reflect the same scheduler read, even during a task update.
struct ServiceLogin {
    start: LoginStart,
    notice: Option<&'static str>,
    process: Option<ScheduledProcess>,
}

impl ServiceLogin {
    fn scheduled(task: ScheduledStartup, registration: ScheduledRegistration) -> Self {
        let start = if matches!(
            task.while_signed_out,
            WhileSignedOut::On | WhileSignedOut::WslSessionsWait
        ) {
            LoginStart::SystemService {
                is_turned_off: false,
            }
        } else if task.is_login_enabled {
            LoginStart::Installed
        } else if task.program.is_some() {
            LoginStart::Disabled(registration)
        } else {
            LoginStart::NotInstalled
        };
        let notice = match task.while_signed_out {
            WhileSignedOut::PasswordOutOfDate => Some(status::DAEMON_PASSWORD_OUT_OF_DATE),
            WhileSignedOut::WslSessionsWait => Some(status::DAEMON_WSL_SESSIONS_WAIT),
            WhileSignedOut::Off
                if registration == ScheduledRegistration::UserService && task.is_login_enabled =>
            {
                Some(
                    "The background service stops at logout. Run sidekicks daemon install to keep \
                     it running.",
                )
            }
            WhileSignedOut::On | WhileSignedOut::Off => None,
        };
        let process = (task.is_login_enabled
            || matches!(start, LoginStart::SystemService { .. })
            || (registration == ScheduledRegistration::LoginTasks
                && matches!(task.process, ScheduledProcess::Unavailable { .. })))
        .then_some(task.process);
        Self {
            start,
            notice,
            process,
        }
    }

    fn line(&self, is_answering: bool, identity: Option<&ProcessIdentity>) -> String {
        if let Some(process) = &self.process {
            if let ScheduledProcess::Unavailable { reason, .. } = process {
                return (*reason).to_owned();
            }
            if is_answering && identity.is_some_and(|id| process.verify(id).is_err()) {
                return SERVICE_MISMATCH.to_owned();
            }
            if !is_answering && process.is_active() {
                return "The registered background service is not answering.".to_owned();
            }
        }
        let line = self.start.line(is_answering);
        match self.notice {
            None => line.to_owned(),
            Some(notice) => format!("{line}\n{notice}"),
        }
    }
}

/// Whether the service starts at login, for the text form; `None` on a system with no
/// registration, and where the read failed, whose cause is written to `stderr` as a warning so
/// the status still shows. Fails as that write does.
fn read_status_login_start(
    instance: &DaemonInstance,
    stderr: &mut impl Write,
) -> io::Result<Option<ServiceLogin>> {
    if instance.isolated_home().is_some() {
        return Ok(None);
    }
    let login = if let Some(schedule) = scheduled_service() {
        schedule
            .service
            .read()
            .map(|task| ServiceLogin::scheduled(task, schedule.registration))
            .map_err(anyhow::Error::new)
    } else if let Some(registration) = service_registration() {
        read_login_start(registration)
            .map(|start| ServiceLogin {
                start,
                notice: None,
                process: None,
            })
            .map_err(anyhow::Error::new)
    } else {
        return Ok(None);
    };
    match login {
        Ok(login) => Ok(Some(login)),
        Err(failure) => {
            writeln!(
                stderr,
                "warning: could not read whether the background service starts at login: \
                 {failure:#}"
            )?;
            Ok(None)
        }
    }
}

/// Reads `daemon.status.read` unread, so `--json` writes the reply as sent and a service on
/// another protocol, whose other members may not read here, still names its state.
async fn read_status(
    connection: &DaemonConnection,
    cancel: &CancellationToken,
    show_switch: bool,
) -> anyhow::Result<StatusReply> {
    let request = RawRequest {
        descriptor: const { &<DaemonStatusRead as Method>::DESCRIPTOR },
        params: Some(to_raw_value(&EmptyPayload {})?),
        attachments: Vec::new(),
    };
    let reply = connection.client().call_raw(request, cancel).await?;
    let handshake = connection.initialize_response();
    Ok(if handshake.compatible {
        // A degraded service can still report its status when settings are unavailable.
        let remote_control = if show_switch {
            match connection
                .client()
                .call_current::<MachineSettingsRead>(&EmptyPayload {}, cancel)
                .await
            {
                Ok(reading) => Some(reading.settings.remote_control),
                Err(ClientError::Canceled) => return Err(ClientError::Canceled.into()),
                Err(_) => None,
            }
        } else {
            None
        };
        StatusReply::Compatible {
            json: reply.json,
            remote_control,
        }
    } else {
        StatusReply::Incompatible {
            json: reply.json,
            service_protocol: handshake.protocol_version.as_str().to_owned(),
        }
    })
}

/// Writes `reply` to `stdout` in one write, as JSON when `clock` is `None` and else as text on
/// `clock` closed by `login` as a block of its own, and answers the exit its state names. A
/// compatible reply is read whole and held to its contract before anything is written; fails as
/// that read or the write does.
fn write_status(
    reply: &StatusReply,
    clock: Option<&LocalClock>,
    login: Option<&ServiceLogin>,
    stdout: &mut impl Write,
) -> anyhow::Result<ExitCode> {
    let (mut text, code, identity) = match reply {
        StatusReply::Compatible {
            json,
            remote_control,
        } => {
            let response = serde_json::from_str::<DaemonStatusReadResponse>(json.get())
                .context("the background service's status does not read")?;
            response
                .validate()
                .context("the background service's status breaks its contract")?;
            let text = match clock {
                None => format!("{}\n", json.get()),
                Some(clock) => describe_status(&response, clock, *remote_control),
            };
            (
                text,
                exit_code_for_state(Some(response.process_state)),
                Some(response.process_identity),
            )
        }
        StatusReply::Incompatible {
            json,
            service_protocol,
        } => {
            let text = match clock {
                None => format!("{}\n", json.get()),
                Some(_) => format!(
                    "The background service speaks protocol {service_protocol}; this command \
                     speaks {CURRENT_PROTOCOL_VERSION}. Update the one that is older.\n"
                ),
            };
            (text, exit_code_for_state(read_process_state(json)), None)
        }
    };
    if let Some(login) = login
        && (identity.is_some() || login.process.is_none())
    {
        text.push('\n');
        text.push_str(&login.line(true, identity.as_ref()));
        text.push('\n');
    }
    stdout.write_all(text.as_bytes())?;
    stdout.flush()?;
    Ok(code)
}

/// The service's state from a reply on another protocol, read alone; `None` where it is absent or
/// a state this command does not know.
fn read_process_state(json: &RawValue) -> Option<DaemonProcessState> {
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct StatusState {
        process_state: serde_json::Value,
    }

    let state = serde_json::from_str::<StatusState>(json.get()).ok()?;
    serde_json::from_value(state.process_state).ok()
}

/// The exit a status ends with: 1 for a service serving with a fault, else 0, a state this command
/// cannot read among them, since it names no fault.
fn exit_code_for_state(state: Option<DaemonProcessState>) -> ExitCode {
    match state {
        Some(DaemonProcessState::Degraded) => ExitCode::Unhealthy,
        Some(
            DaemonProcessState::Running
            | DaemonProcessState::Starting
            | DaemonProcessState::Stopping,
        )
        | None => ExitCode::Success,
    }
}

/// Only consult local startup and stop records for an absent listener. Preserve
/// every other connection failure, including a lost reply to the status request.
fn report_missing_listener<Output: Write, ErrorOutput: Write>(
    failure: anyhow::Error,
    is_text: bool,
    context: &mut CommandContext<Output, ErrorOutput>,
) -> anyhow::Result<ExitCode> {
    if !failure
        .chain()
        .find_map(|cause| cause.downcast_ref::<ClientError>())
        .is_some_and(ClientError::is_not_listening)
    {
        return Err(failure);
    }
    if is_text && let Some(login) = read_status_login_start(&context.instance, &mut context.stderr)?
    {
        if login.start.is_turned_off() {
            writeln!(context.stderr, "{}", status::DAEMON_LOGIN_ITEMS_DISABLED)?;
            context.stderr.flush()?;
            return Ok(ExitCode::Unavailable);
        }
        writeln!(context.stdout, "{}", login.line(false, None))?;
        context.stdout.flush()?;
    }
    let file = match read_status_file(&context.instance, &mut context.stderr) {
        Ok(Some(file)) => file,
        Ok(None) => return Err(failure),
        Err(unread) => return Err(failure.context(format!("{unread:#}"))),
    };
    let lines = match &file {
        ServiceStatusFile::CannotStart(cannot_start) => describe_cannot_start(cannot_start),
        ServiceStatusFile::Stopping(_) | ServiceStatusFile::CannotStop(_) => {
            match describe_failed_stop(&file, StopRecordReader::Status) {
                Ok(Some(lines)) => lines,
                Ok(None) => return Err(failure),
                Err(unpinned) => {
                    return Err(failure.context(format!(
                        "could not read whether the background service's stop happened: {:#}",
                        anyhow::Error::new(unpinned)
                    )));
                }
            }
        }
    };
    context.stderr.write_all(lines.as_bytes())?;
    context.stderr.flush()?;
    Ok(ExitCode::Unavailable)
}

/// The status as text on `clock`: the service's own lines, then each block it carries, a blank
/// line between blocks.
fn describe_status(
    response: &DaemonStatusReadResponse,
    clock: &LocalClock,
    remote_control: Option<bool>,
) -> String {
    let mut service = describe_service(response, clock);
    service.push(format!(
        "Remote Control: {}",
        remote_control.map_or("unavailable", on_off)
    ));
    let mut blocks = vec![service];
    if let DaemonHostedAccount::SignedOut { cause: Some(cause) } = &response.hosted_account {
        blocks.push(vec![describe_sign_out(*cause)]);
    }
    if let Some(relay) = &response.relay
        && let Some(block) = describe_relay(relay)
    {
        blocks.push(block);
    }
    if let Some(wsl) = &response.wsl {
        blocks.push(describe_wsl(wsl.as_slice(), clock));
    }
    if let Some(secrets_file) = &response.secrets_file {
        blocks.push(describe_secrets_file(secrets_file));
    }
    if let Some(machine_key) = response.machine_key {
        blocks.push(describe_machine_key(machine_key));
    }
    blocks
        .iter()
        .map(|block| ended_lines(block))
        .collect::<Vec<_>>()
        .join("\n")
}

/// The service's own lines: its state, start, uptime and version, then each fact on a labeled
/// row, its readings with their times, and its recovery.
fn describe_service(response: &DaemonStatusReadResponse, clock: &LocalClock) -> Vec<String> {
    let state = match response.process_state {
        DaemonProcessState::Running => "Running",
        DaemonProcessState::Starting => "Starting",
        DaemonProcessState::Stopping => "Stopping",
        DaemonProcessState::Degraded => "Degraded",
    };
    let processor = response.processor.as_ref().map_or_else(
        || "Not read yet".to_owned(),
        |reading| {
            format!(
                "{} · Last updated {}",
                describe_percent(reading.percent.get()),
                clock.time(&reading.read_at)
            )
        },
    );
    let memory = response.memory.as_ref().map_or_else(
        || "Not read yet".to_owned(),
        |reading| {
            format!(
                "{} · Last updated {}",
                describe_byte_count(reading.resident_bytes.get()),
                clock.time(&reading.read_at)
            )
        },
    );
    let mut lines = vec![
        format!(
            "{state} · started {} · up {} · version {}",
            clock.date_and_time(&response.started_at),
            describe_duration(response.uptime_ms.get()),
            response.version.as_str()
        ),
        format!("Protocol  {}", response.protocol_version.as_str()),
        format!("Process  {}", response.process_identity.process_id.get()),
        format!("Listening at  {}", response.transport_endpoint.as_str()),
        format!("Data folder  {}", response.data_directory.as_str()),
    ];
    describe_workspaces(&mut lines, response.workspaces.as_ref());
    lines.push(format!("Processor  {processor}"));
    lines.push(format!("Memory  {memory}"));
    lines.extend(describe_recovery(&response.recovery, clock));
    lines
}

fn describe_workspaces(lines: &mut Vec<String>, reading: Option<&DaemonWorkspaceStatus>) {
    let Some(reading) = reading else {
        lines.push("Workspaces  Unavailable".to_owned());
        return;
    };
    let omitted = reading.omitted_count.get();
    let folders = reading.folders.as_slice();
    if folders.is_empty() && omitted == 0 {
        lines.push("Workspaces  None".to_owned());
        return;
    }
    for folder in folders {
        let path = one_line(folder.path.as_str());
        lines.push(match &folder.place {
            Some(place) => format!("Workspace  {} · {path}", one_line(place.distro.as_str())),
            None => format!("Workspace  {path}"),
        });
    }
    if omitted > 0 {
        lines.push(format!("Workspaces  {omitted} more"));
    }
}

/// The recovery's line, then one line under it for each session that is not healthy.
fn describe_recovery(recovery: &DaemonRecoveryStatus, clock: &LocalClock) -> Vec<String> {
    let overall = match recovery.overall {
        DaemonRecoveryState::Healthy => "Every session takes writes",
        DaemonRecoveryState::Rebuilding => {
            "Rebuilding sessions after the restart; writes wait until it finishes"
        }
        DaemonRecoveryState::Degraded => "Some sessions have damaged history",
        DaemonRecoveryState::Blocked => "Saved sessions cannot be reached; nothing can be written",
    };
    let mut lines = vec![format!("Recovery  {overall}")];
    lines.extend(
        recovery
            .sessions
            .iter()
            .map(|session| describe_recovery_session(session, clock)),
    );
    lines
}

/// One session that is not healthy: its id, where it stands, and the runs that wait on the person.
fn describe_recovery_session(session: &DaemonRecoverySession, clock: &LocalClock) -> String {
    let mut parts = vec![session.session_id.to_string()];
    match session.state {
        DaemonRecoverySessionState::Rebuilding => parts.push("rebuilding".to_owned()),
        DaemonRecoverySessionState::Degraded => {
            parts.push("damaged history".to_owned());
            if let Some(sequence) = session.last_applied_sequence {
                let at = session
                    .last_applied_at
                    .as_ref()
                    .map_or_default(|instant| format!(" from {}", clock.date_and_time(instant)));
                parts.push(format!("opens at event {}{at}", sequence.get()));
            }
            if let Some(sequence) = session.damaged_from_sequence {
                parts.push(format!("damaged from event {}", sequence.get()));
            }
        }
        DaemonRecoverySessionState::Damaged => parts.push("no event can be read".to_owned()),
        DaemonRecoverySessionState::Blocked => parts.push("a run waits on you".to_owned()),
    }
    if let Some(runs) = &session.halted_runs {
        parts.push(count_of(runs.len(), "run needs you", "runs need you"));
    }
    format!("  {}", parts.join(" · "))
}

/// Show a displacement even when no devices are connected. Never print an empty block.
fn describe_relay(relay: &DaemonRelayStatus) -> Option<Vec<String>> {
    if relay.devices.is_empty() && !relay.pin_refused && !relay.displaced {
        return None;
    }
    let title = if relay.displaced {
        "relay: stopped · connected somewhere else too"
    } else {
        "Relay"
    };
    let mut lines = vec![title.to_owned()];
    lines.extend(relay.devices.iter().map(describe_relay_device));
    if relay.pin_refused {
        lines.push(
            "  refused: the relay's key does not match the one pinned when it was linked"
                .to_owned(),
        );
    }
    Some(lines)
}

/// A direct channel can keep carrying frames while the relay is disconnected.
fn describe_relay_device(device: &DaemonRelayDevice) -> String {
    let mut parts = vec![
        one_line(device.name.as_str()),
        if device.connected {
            "connected"
        } else {
            "not connected"
        }
        .to_owned(),
    ];
    if let Some(path) = device.path {
        let carrier = match path {
            ChannelPath::DirectLocalNetwork => "direct (local network)",
            ChannelPath::DirectInternet => "direct (internet)",
            ChannelPath::Relay => "relay",
        };
        parts.push(carrier.to_owned());
    }
    if let Some(age) = device.last_frame_out_age_ms {
        parts.push(format!("out {}", describe_duration(age.get())));
    }
    if let Some(age) = device.last_frame_in_age_ms {
        parts.push(format!("in {}", describe_duration(age.get())));
    }
    parts.push(format!("reconnects {}", device.reconnect_count.get()));
    parts.push(format!("rejected {}", device.rejected_frame_count.get()));
    format!("  {}", parts.join(" · "))
}

/// The WSL block: `Ubuntu: running · 3 sessions`, `Arch: not answering since 2:14 PM`.
fn describe_wsl(distributions: &[DaemonWslDistribution], clock: &LocalClock) -> Vec<String> {
    let mut lines = vec!["WSL".to_owned()];
    lines.extend(distributions.iter().map(|distribution| {
        let sessions = count_of(
            usize::try_from(distribution.session_count.get()).unwrap_or(usize::MAX),
            "session",
            "sessions",
        );
        let stands = match &distribution.status {
            DaemonWslDistributionStatus::Running {} => format!("running · {sessions}"),
            DaemonWslDistributionStatus::Stopped {} => format!("stopped · {sessions}"),
            DaemonWslDistributionStatus::NotAnswering { since } => {
                format!("not answering since {}", clock.time(since))
            }
        };
        let mut line = format!("  {}: {stands}", distribution.distro.as_str());
        if let Some(rollback) = &distribution.rollback {
            use std::fmt::Write as _;
            write!(
                line,
                "\n    Could not start {} · {}\n    Back on {}",
                rollback.attempted.as_str(),
                rollback.reason.as_str(),
                rollback.restored.as_str(),
            )
            .expect("writing to a string succeeds");
        }
        line
    }));
    lines
}

/// The secrets file's notice: a title over one line, then the file's path on its own row.
fn describe_secrets_file(secrets_file: &DaemonSecretsFile) -> Vec<String> {
    let (title, line, path) = match secrets_file {
        DaemonSecretsFile::SealedWithChip { path, cannot_open } => (
            sealed_title(*cannot_open),
            cannot_open.map_or(
                status::DAEMON_SECRETS_CHIP,
                DaemonSecretsFileUnopened::action,
            ),
            path,
        ),
        DaemonSecretsFile::SealedWithSystemKey { path, cannot_open } => (
            sealed_title(*cannot_open),
            cannot_open.map_or(
                status::DAEMON_SECRETS_SYSTEM_KEY,
                DaemonSecretsFileUnopened::action,
            ),
            path,
        ),
        DaemonSecretsFile::Plain { path, .. } => (
            status::DAEMON_SECRETS_PLAIN,
            status::DAEMON_SECRETS_ACCESS,
            path,
        ),
    };
    vec![
        title.to_owned(),
        line.to_owned(),
        format!("File  {}", path.as_str()),
    ]
}

fn sealed_title(cannot_open: Option<DaemonSecretsFileUnopened>) -> &'static str {
    match cannot_open {
        None => status::DAEMON_SECRETS_SEALED,
        Some(_) => status::DAEMON_SECRETS_UNOPENED,
    }
}

/// Where this computer's keys for other devices stand, then what the person does about it.
fn describe_machine_key(machine_key: DaemonMachineKey) -> Vec<String> {
    let stands = machine_key.state.description();
    let mut lines = vec![format!("Keys for other devices  {stands}")];
    lines.extend(machine_key.action().map(str::to_owned));
    lines
}

/// `count` with the noun its number takes: `1 session`, `3 sessions`.
fn count_of(count: usize, one: &str, many: &str) -> String {
    format!("{count} {}", if count == 1 { one } else { many })
}

/// A share of the machine in percent: whole where it is, else to one decimal, `3%`, `0.4%`.
fn describe_percent(percent: f64) -> String {
    let rounded = (percent * 10.0).round() / 10.0;
    if rounded.fract() == 0.0 {
        format!("{rounded:.0}%")
    } else {
        format!("{rounded:.1}%")
    }
}

/// A byte count in the largest binary unit it reaches, to one decimal under 100: `212 MiB`,
/// `1.5 GiB`, `512 B`.
fn describe_byte_count(byte_count: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    #[expect(
        clippy::cast_precision_loss,
        reason = "a safe integer of bytes, shown to one decimal at most"
    )]
    let mut scaled = byte_count as f64;
    let mut unit = 0;
    while scaled >= 1024.0 && unit < UNITS.len() - 1 {
        scaled /= 1024.0;
        unit += 1;
    }
    if unit == 0 || (scaled * 10.0).round() / 10.0 >= 100.0 {
        format!("{scaled:.0} {}", UNITS[unit])
    } else {
        format!("{scaled:.1} {}", UNITS[unit])
    }
}

/// A duration in milliseconds: tenths of a second under a minute, `0.4 s`, else whole units from
/// the hour down, `6 m 41 s`, `3 h 12 m 5 s`, each truncated so a span never claims a boundary it
/// did not cross.
fn describe_duration(milliseconds: u64) -> String {
    if milliseconds < 60_000 {
        let tenths = milliseconds / 100;
        return format!("{}.{} s", tenths / 10, tenths % 10);
    }
    let seconds = milliseconds / 1_000;
    let (hours, minutes, seconds) = (seconds / 3_600, seconds % 3_600 / 60, seconds % 60);
    if hours > 0 {
        format!("{hours} h {minutes} m {seconds} s")
    } else {
        format!("{minutes} m {seconds} s")
    }
}

/// `lines`, each ended by a newline.
pub(crate) fn ended_lines(lines: &[String]) -> String {
    lines.iter().fold(String::new(), |mut ended, line| {
        ended.push_str(line);
        ended.push('\n');
        ended
    })
}

#[cfg(test)]
mod tests {
    use serde_json::value::RawValue;

    use super::{StatusReply, write_status};
    use crate::exit_codes::ExitCode;

    #[test]
    fn a_degraded_service_reports_an_unhealthy_exit_with_its_status_json() {
        let sent = concat!(
            r#"{
            "processState": "degraded",
            "processIdentity": { "processId": 4242, "bootId": "test-boot", "#,
            r#""processStartTime": "1761743760" },
            "version": "0.1.0",
            "protocolVersion": "2026-05-01",
            "transportEndpoint": "/run/daemon.sock",
            "startedAt": "2026-10-29T13:16:00.000Z",
            "uptimeMs": 1000,
            "dataDirectory": "/home/person/.ai-sidekicks",
            "workspaces": { "folders": [], "omittedCount": 0 },
            "processor": null,
            "memory": null,
            "recovery": { "overall": "degraded", "sessions": [] },
            "hostedAccount": { "state": "signedOut" }
        }"#,
        );
        let reply = StatusReply::Compatible {
            json: RawValue::from_string(sent.to_owned()).expect("the reply is JSON"),
            remote_control: None,
        };
        let mut stdout = Vec::new();

        let code = write_status(&reply, None, None, &mut stdout).expect("the status is written");

        assert_eq!(code, ExitCode::Unhealthy);
        assert_eq!(stdout, format!("{sent}\n").as_bytes());
    }
}
