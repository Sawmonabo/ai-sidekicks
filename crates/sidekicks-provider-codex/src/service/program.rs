//! The installed Codex build every service starts from: the command resolved again at each start,
//! in the environment the home's processes take, so a restart runs what the command names now. On
//! every home the daemon owns that environment withholds the person's telemetry settings and every
//! variable that would sign Codex in as another account than the home's own.

use std::path::PathBuf;
use std::sync::Arc;

use futures::FutureExt;
use futures::future::BoxFuture;
use sidekicks_platforms::PathRules;
use sidekicks_provider::command_search::ProviderCommandSearch;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::spawn_environment::{
    ProviderEnvironmentRequest, ReservedEnvironmentNames, SessionEnvironment,
    WithheldEnvironmentNames, build_provider_process_environment,
};
use sidekicks_provider::spawned_version::{
    ResolvedProviderExecutable, resolve_provider_executable,
};

use crate::DESCRIPTOR;
use crate::service::home::{CodexHomeKind, CodexServiceHome};
use crate::service::supervisor::CodexProgramResolver;

// What a Codex process on a daemon-owned home never inherits from the person's shell.
const DAEMON_HOME_WITHHELD: WithheldEnvironmentNames<'static> = WithheldEnvironmentNames {
    // The person's telemetry settings, so the exports reach only the daemon's receiver.
    prefixes: &["OTEL_"],
    names: &[
        // A token or key Codex signs in with ahead of the home's own sign-in.
        "CODEX_ACCESS_TOKEN",
        "CODEX_API_KEY",
        // A workload identity, which replaces the home's sign-in and refuses a sign-in or sign-out.
        "OPENAI_FEDERATION_RULE_ID",
        "OPENAI_IDENTITY_TOKEN_FILE",
        "OPENAI_IDENTITY_TOKEN_SOURCE",
        "OPENAI_SPIFFE_AUDIENCE",
        "OPENAI_SPIFFE_ID",
        "OPENAI_WORKLOAD_IDENTITY_CONTEXT",
        "SPIFFE_ENDPOINT_SOCKET",
        // The token Codex's built-in apps server signs in with instead of the home's account.
        "CODEX_CONNECTORS_TOKEN",
        // The issuer and its client id, a pair, so a sign-in and its refresh reach the issuer the
        // home's login names.
        "CODEX_APP_SERVER_LOGIN_ISSUER",
        "CODEX_APP_SERVER_LOGIN_CLIENT_ID",
    ],
};

/// The build the configured Codex command names, resolved at every start in the home's
/// environment: the login shell's, with the home as `CODEX_HOME`.
pub(crate) struct CodexInstalledProgram {
    command_search: Arc<ProviderCommandSearch>,
    home_folder: PathBuf,
    base_environment: sidekicks_platforms::LoginEnvironment,
    reserved_names: Arc<ReservedEnvironmentNames>,
}

impl CodexInstalledProgram {
    /// The build `command_search` finds below `home_folder` when the environment's `PATH` holds
    /// none, each start's environment composed from `base_environment`.
    pub(crate) fn new(
        command_search: Arc<ProviderCommandSearch>,
        home_folder: PathBuf,
        base_environment: sidekicks_platforms::LoginEnvironment,
        reserved_names: Arc<ReservedEnvironmentNames>,
    ) -> Self {
        Self {
            command_search,
            home_folder,
            base_environment,
            reserved_names,
        }
    }
}

impl CodexProgramResolver for CodexInstalledProgram {
    fn resolve<'call>(
        &'call self,
        home: &'call CodexServiceHome,
    ) -> BoxFuture<'call, Result<ResolvedProviderExecutable, DriverError>> {
        async move {
            let environment = compose_environment(
                &self.base_environment.snapshot(),
                &self.reserved_names,
                PathRules::NATIVE,
                &home.kind,
                &home.codex_home,
            )?;
            let command = self.command_search.native_command(&DESCRIPTOR).await?;
            resolve_provider_executable(
                &self.command_search,
                &DESCRIPTOR,
                command,
                environment,
                &self.home_folder,
            )
            .await?
            .into_launch()
            .map_err(|error| DriverError::Internal(Box::new(error)))
        }
        .boxed()
    }
}

/// The command resolver of one Linux service, whose home the guest must see in its own spelling.
pub(crate) struct CodexGuestProgram {
    /// The original distribution, account roots and wake policy.
    pub(crate) guest: Arc<sidekicks_provider::wsl::GuestHome>,
    /// Refreshes the selected executable before each launch.
    pub(crate) command_search: Arc<ProviderCommandSearch>,
    /// Prepares the guest login and checks the selected build.
    pub(crate) spawner: sidekicks_platforms::Spawner,
    /// Environment names that must stay under provider control.
    pub(crate) reserved_names: Arc<ReservedEnvironmentNames>,
    /// The service home as seen by the guest.
    pub(crate) codex_home: PathBuf,
    /// The disposable local database of a credential read whose home is mounted.
    pub(crate) sqlite_home: Option<PathBuf>,
}

impl CodexProgramResolver for CodexGuestProgram {
    fn resolve<'call>(
        &'call self,
        home: &'call CodexServiceHome,
    ) -> BoxFuture<'call, Result<ResolvedProviderExecutable, DriverError>> {
        async move {
            let updated = sidekicks_provider::wsl::prepare_home(
                &self.spawner,
                sidekicks_provider::wsl::GuestTarget::Selected(&self.guest),
                &DESCRIPTOR,
                None,
            )
            .await
            .map_err(|error| DriverError::Internal(Box::new(error)))?;
            let mut environment = compose_environment(
                &updated.environment,
                &self.reserved_names,
                PathRules::Posix,
                &home.kind,
                &self.codex_home,
            )?;
            if !matches!(home.kind, CodexHomeKind::PersonalFolder) {
                environment.retain(|(name, _)| name != "CODEX_SQLITE_HOME");
                if let Some(sqlite) = &self.sqlite_home {
                    environment.push((
                        "CODEX_SQLITE_HOME".to_owned(),
                        sqlite.to_string_lossy().into_owned(),
                    ));
                }
            }
            // A reused service keeps its account, original roots and wake
            // policy. Only this launch takes the login that supplied its env.
            let mut selected = self
                .guest
                .with_current_command(&self.command_search, &DESCRIPTOR)
                .await?;
            let login = Arc::make_mut(&mut selected);
            login.user_home = updated.user_home;
            login.environment = updated.environment;
            selected
                .resolve_build(&self.spawner, &DESCRIPTOR, &environment)
                .await
        }
        .boxed()
    }
}

fn compose_environment(
    base: &[(String, String)],
    reserved_names: &ReservedEnvironmentNames,
    rules: PathRules,
    kind: &CodexHomeKind,
    codex_home: &std::path::Path,
) -> Result<Vec<(String, String)>, DriverError> {
    let credential_homes: Vec<(String, String)> = DESCRIPTOR
        .credential_home_environment_names
        .iter()
        .map(|name| {
            (
                (*name).to_owned(),
                codex_home.to_string_lossy().into_owned(),
            )
        })
        .collect();
    build_provider_process_environment(
        &ProviderEnvironmentRequest {
            session: SessionEnvironment {
                base,
                every_project_rows: &[],
                project_rows: &[],
                reserved_names,
                rules,
            },
            descriptor: &DESCRIPTOR,
            // A disposable home must also own its database. A guest may set its
            // own local database explicitly after filtering the login environment.
            deny_env_vars: if kind.is_temporary_read() {
                &["CODEX_SQLITE_HOME"]
            } else {
                &[]
            },
            credential_homes: &credential_homes,
        },
        &[],
        withheld_on(kind),
    )
    .map_err(|error| DriverError::Internal(Box::new(error)))
}

// What a Codex process on a home of `kind` withholds: the person's telemetry settings and sign-in
// variables on every home the daemon owns, nothing on the person's own folder, which keeps theirs.
fn withheld_on(kind: &CodexHomeKind) -> WithheldEnvironmentNames<'static> {
    match kind {
        CodexHomeKind::Account(_)
        | CodexHomeKind::ApiKeyAccount(_)
        | CodexHomeKind::Switching
        | CodexHomeKind::CapabilityRead
        | CodexHomeKind::McpSignIn
        | CodexHomeKind::RemovedAccount
        | CodexHomeKind::TokenStatusRead => DAEMON_HOME_WITHHELD,
        CodexHomeKind::PersonalFolder => WithheldEnvironmentNames::NONE,
    }
}

#[cfg(test)]
mod tests {
    use rstest::rstest;
    use sidekicks_platforms::PathRules;
    use sidekicks_provider::runtime_binding::test_store::test_provider_account_id;
    use sidekicks_provider::spawn_environment::{
        ProviderEnvironmentRequest, ReservedEnvironmentNames, SessionEnvironment,
        build_provider_process_environment,
    };

    use super::withheld_on;
    use crate::DESCRIPTOR;
    use crate::service::home::CodexHomeKind;

    // A service on an account's home loses the person's exporter settings and the token Codex
    // would sign in with ahead of the home's own sign-in, and one on the person's own folder keeps
    // both. Killed by withholding on the person's folder, and by withholding either on no home.
    #[rstest]
    #[case::account_home(CodexHomeKind::Account(test_provider_account_id()), false)]
    #[case::personal_folder(CodexHomeKind::PersonalFolder, true)]
    fn a_daemon_owned_home_withholds_the_persons_telemetry_and_sign_in(
        #[case] kind: CodexHomeKind,
        #[case] is_kept: bool,
    ) {
        let base = vec![
            (
                "OTEL_EXPORTER_OTLP_HEADERS".to_owned(),
                "authorization=person".to_owned(),
            ),
            ("CODEX_ACCESS_TOKEN".to_owned(), "person-token".to_owned()),
        ];
        let reserved_names = ReservedEnvironmentNames::of_providers(&[&DESCRIPTOR]);
        let request = ProviderEnvironmentRequest {
            session: SessionEnvironment {
                base: &base,
                every_project_rows: &[],
                project_rows: &[],
                reserved_names: &reserved_names,
                rules: PathRules::Posix,
            },
            descriptor: &DESCRIPTOR,
            deny_env_vars: &[],
            credential_homes: &[],
        };

        let environment = build_provider_process_environment(&request, &[], withheld_on(&kind))
            .expect("the service's environment builds");

        assert_eq!(
            PathRules::Posix.environment_value(&environment, "OTEL_EXPORTER_OTLP_HEADERS"),
            is_kept.then_some("authorization=person")
        );
        assert_eq!(
            PathRules::Posix.environment_value(&environment, "CODEX_ACCESS_TOKEN"),
            is_kept.then_some("person-token")
        );
    }
}
