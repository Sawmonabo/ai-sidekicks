//! The telemetry switches each Codex process the daemon launches carries for its kind of home: a
//! service running the daemon's sessions exports its logs to the daemon's receiver with its
//! launch's own token and tag, every exporter off on a read service, on the executor, on the
//! calibration run and on a short command on a home of the daemon's own, and nothing on the
//! person's own folder's terminal service or short commands, which keep the person's own settings.
//! A launch that exports is registered with the driver's export register there, and a joined
//! service's kept token and tag are admitted again.

use std::sync::Arc;

use serde_json::json;
use sidekicks_provider::pricing::receiver::bearers::TelemetryBearer;
use sidekicks_provider::pricing::receiver::{LOGS_PATH_SUFFIX, TelemetryTarget};

use crate::DESCRIPTOR;
use crate::service::command_line::write_config_override;
use crate::service::home::{CodexHomeKind, CodexServiceKind};
use crate::service::record::KeptLaunchTelemetry;
use crate::service::supervisor::CodexService;
use crate::telemetry::exports::{CODEX_EXPORT_INTERVAL, CodexExportTag};

/// The log exporter's key, set to the daemon's receiver.
const EXPORTER_KEY: &str = "otel.exporter";

/// The log exporter off.
const EXPORTER_OFF: &str = "otel.exporter=\"none\"";

/// The trace exporter off.
const TRACE_EXPORTER_OFF: &str = "otel.trace_exporter=\"none\"";

/// The metrics exporter off, never Codex's own default destination.
const METRICS_EXPORTER_OFF: &str = "otel.metrics_exporter=\"none\"";

/// Every exporter off, in the order a command line carries them.
const EXPORTERS_OFF: [&str; 3] = [EXPORTER_OFF, TRACE_EXPORTER_OFF, METRICS_EXPORTER_OFF];

/// What the daemon's export leaves out of each record: the prompt, tool results, the agent's
/// replies, guardian assessments and streamed deltas.
const RECORD_CONTENT_OFF: [&str; 5] = [
    "otel.log_user_prompt=false",
    "otel.tool_result.max_bytes=0",
    "otel.log_agent_responses=false",
    "otel.log_guardian_assessments=false",
    "otel.log_sse_deltas=false",
];

/// The OTLP/HTTP encoding the receiver reads.
const OTLP_HTTP_PROTOCOL: &str = "binary";

/// The environment variable the log exporter reads its headers from.
const LOGS_HEADERS_VARIABLE: &str = "OTEL_EXPORTER_OTLP_LOGS_HEADERS";

/// The environment variable the SDK reads a process's resource attributes from.
const RESOURCE_ATTRIBUTES_VARIABLE: &str = "OTEL_RESOURCE_ATTRIBUTES";

/// The environment variable the SDK reads its log batch interval from, in milliseconds.
pub(crate) const BATCH_INTERVAL_VARIABLE: &str = "OTEL_BLRP_SCHEDULE_DELAY";

/// The telemetry switches of one Codex service's launch.
#[derive(Default)]
pub(crate) struct TelemetrySwitches {
    /// The `key=value` switches, each passed after a `-c`.
    pub(crate) config_overrides: Vec<String>,
    /// The environment pairs set on the process, past the withhold of the person's settings.
    pub(crate) environment: Vec<(String, String)>,
    /// The launch's tag and the guard of its own token where it exports to the daemon, which the
    /// launch's process keeps until it ends.
    pub(crate) launch: Option<CodexLaunchTelemetry>,
}

/// What a launch exporting to the daemon holds for as long as its process exports: its place in
/// the driver's export register, the guard of its own token and the port its exports go to.
pub(crate) struct CodexLaunchTelemetry {
    /// A guest listener kept until this launch's exports have stopped.
    pub(crate) listener: Option<sidekicks_provider::wsl::ProviderLoopback>,
    /// The launch's tag, whose drop takes the launch out of the register.
    pub(crate) tag: CodexExportTag,
    /// The guard of the token its exports present.
    pub(crate) bearer: TelemetryBearer,
    /// The receiver's loopback port its process exports to, fixed at its launch.
    pub(crate) export_port: u16,
}

/// The switches a launch of `service` carries for its kind of home: the daemon's export, under a
/// tag the driver's export register takes the launch under and the launch's own token minted for
/// it, where the daemon's sessions run and `target` is registered; every exporter off on a read
/// service, a transient one on any home among them, and before `target` is registered;
/// and none on the person's own folder's terminal service. Fails when the token cannot be minted.
pub(crate) fn compose_telemetry_switches(
    service: &Arc<CodexService>,
    target: Option<&TelemetryTarget>,
) -> Result<TelemetrySwitches, getrandom::Error> {
    if service.kind() == CodexServiceKind::Transient {
        return Ok(exporters_off());
    }
    match &service.home().kind {
        CodexHomeKind::Account(_) | CodexHomeKind::ApiKeyAccount(_) | CodexHomeKind::Switching => {
            target.map_or_else(
                || Ok(exporters_off()),
                |target| compose_daemon_export(target, service),
            )
        }
        CodexHomeKind::CapabilityRead
        | CodexHomeKind::McpSignIn
        | CodexHomeKind::RemovedAccount
        | CodexHomeKind::TokenStatusRead => Ok(exporters_off()),
        CodexHomeKind::PersonalFolder => Ok(TelemetrySwitches::default()),
    }
}

/// The `key=value` switches a short command on a home of `home_kind` carries: every exporter off
/// on a home of the daemon's own, and none on the person's own folder.
pub(crate) fn compose_command_telemetry_switches(home_kind: &CodexHomeKind) -> Vec<String> {
    match home_kind {
        CodexHomeKind::Account(_)
        | CodexHomeKind::ApiKeyAccount(_)
        | CodexHomeKind::Switching
        | CodexHomeKind::CapabilityRead
        | CodexHomeKind::McpSignIn
        | CodexHomeKind::RemovedAccount
        | CodexHomeKind::TokenStatusRead => exporters_off_overrides(),
        CodexHomeKind::PersonalFolder => Vec::new(),
    }
}

/// The `key=value` switches that export a Codex process's logs to `target`, with traces, metrics
/// and each record's content off.
pub(crate) fn compose_daemon_export_overrides(target: &TelemetryTarget) -> Vec<String> {
    let exporter = json!({
        "otlp-http": {
            "endpoint": format!(
                "{}{LOGS_PATH_SUFFIX}",
                target.base_endpoint(&DESCRIPTOR.provider_id())
            ),
            "protocol": OTLP_HTTP_PROTOCOL,
        }
    });
    let mut config_overrides = vec![
        write_config_override(EXPORTER_KEY, &exporter)
            .expect("the generated exporter contains only string settings"),
    ];
    config_overrides.extend(
        [TRACE_EXPORTER_OFF, METRICS_EXPORTER_OFF]
            .into_iter()
            .chain(RECORD_CONTENT_OFF)
            .map(str::to_owned),
    );
    config_overrides
}

/// The environment pairs an exporting Codex process carries: `bearer`'s token and `tag`, so the
/// token is never on its command line.
pub(crate) fn compose_daemon_export_environment(
    bearer: &TelemetryBearer,
    tag: &CodexExportTag,
) -> Vec<(String, String)> {
    vec![
        (LOGS_HEADERS_VARIABLE.to_owned(), bearer.exporter_headers()),
        (
            RESOURCE_ATTRIBUTES_VARIABLE.to_owned(),
            tag.resource_attributes(),
        ),
    ]
}

/// The daemon's export of `service`, a lasting service a former daemon launched and this one
/// joined, admitted again from `kept`, its record's token and tag, so its exports reach the
/// register under a launch of this daemon's; `None`, logged, where no telemetry target is
/// registered or the kept token reads as none.
pub(crate) fn restore_daemon_export(
    service: &Arc<CodexService>,
    kept: &KeptLaunchTelemetry,
) -> Option<CodexLaunchTelemetry> {
    let Some(target) = service.dependencies().telemetry_target.port() else {
        tracing::info!("a joined codex service's exports find no telemetry target registered");
        return None;
    };
    let tag = service
        .dependencies()
        .exports
        .joined(service, kept.resource_tag);
    let Some(bearer) =
        target
            .bearers()
            .restore(DESCRIPTOR.provider_id(), tag.holder(), &kept.token)
    else {
        tracing::warn!("a joined codex service's record keeps no token its exports can present");
        return None;
    };
    bearer.keep_during_reads(tag.read_guard());
    Some(CodexLaunchTelemetry {
        listener: None,
        tag,
        bearer,
        export_port: kept.export_port,
    })
}

/// Every exporter off, as the `key=value` switches a process on a scratch home of the daemon's own
/// carries.
pub(crate) fn exporters_off_overrides() -> Vec<String> {
    EXPORTERS_OFF.into_iter().map(str::to_owned).collect()
}

impl CodexLaunchTelemetry {
    /// The token, tag and port the service's record keeps for a later daemon to admit again.
    pub(crate) fn kept(&self) -> KeptLaunchTelemetry {
        KeptLaunchTelemetry {
            token: self.bearer.token_text(),
            resource_tag: self.tag.resource_tag(),
            export_port: self.export_port,
        }
    }
}

// The log export to `target` at Codex's log batch interval and the token minted for the tag the
// launch of `service` takes from the export register. Fails when the token cannot be minted, which
// leaves the launch out of the register.
fn compose_daemon_export(
    target: &TelemetryTarget,
    service: &Arc<CodexService>,
) -> Result<TelemetrySwitches, getrandom::Error> {
    let tag = service.dependencies().exports.launched(service);
    let bearer = target
        .bearers()
        .mint(DESCRIPTOR.provider_id(), tag.holder())?;
    bearer.keep_during_reads(tag.read_guard());
    let mut environment = compose_daemon_export_environment(&bearer, &tag);
    environment.push((
        BATCH_INTERVAL_VARIABLE.to_owned(),
        CODEX_EXPORT_INTERVAL.as_millis().to_string(),
    ));
    Ok(TelemetrySwitches {
        config_overrides: compose_daemon_export_overrides(target),
        environment,
        launch: Some(CodexLaunchTelemetry {
            listener: None,
            tag,
            bearer,
            export_port: target.port(),
        }),
    })
}

fn exporters_off() -> TelemetrySwitches {
    TelemetrySwitches {
        config_overrides: exporters_off_overrides(),
        environment: Vec::new(),
        launch: None,
    }
}
