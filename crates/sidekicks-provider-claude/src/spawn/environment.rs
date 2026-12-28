//! The one place a Claude Code process's environment is composed: the session's environment with
//! the run's credential variables and the withheld names (the person's telemetry settings among
//! them) removed, then the home it runs on: an account's folders with the scratch folder the
//! daemon keeps in the providers' scratch folder for each configuration home, the daemon's plugin
//! home signed in nowhere with its scratch folder beside it, a throwaway folder that holds all
//! three for one read, or a throwaway folder on an account's own credential store. Terminal
//! status and server variable expansion leave the home unset. Session defaults travel in the launch
//! environment so Claude Code's settings can override them. The settings document carries the
//! variables the app sets on every process.

use std::path::{Path, PathBuf};

use sidekicks_contracts::machine::settings::EnvironmentRow;
use sidekicks_contracts::wire::record::Record;
use sidekicks_contracts::wire::text::is_ecmascript_whitespace;
use sidekicks_platforms::PathRules;
use sidekicks_provider::command_search::ProviderCommandSearch;
use sidekicks_provider::driver::ProviderAccountFolders;
use sidekicks_provider::driver::agent_run::memory::DISABLE_AGENT_MEMORY;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::scratch_folder::scratch_folder_key;
use sidekicks_provider::spawn_environment::{
    ProviderEnvironmentRequest, ReservedEnvironmentNames, SessionEnvironment,
    SpawnEnvironmentError, WithheldEnvironmentNames, build_provider_process_environment,
    remove_environment_names,
};

use crate::DESCRIPTOR;
use crate::account::credentials::{
    API_KEY_VARIABLE, CONFIG_FOLDER_VARIABLE, OAUTH_REFRESH_TOKEN_VARIABLE, OAUTH_SCOPES_VARIABLE,
    OAUTH_TOKEN_VARIABLE, SECURE_STORAGE_FOLDER_VARIABLE,
};
use crate::settings_rows::ClaudeCommandTimeout;
use crate::spawn::settings::telemetry_switches::CLAUDE_TELEMETRY_VARIABLES;

// The person's telemetry settings no Claude Code process inherits, so its exports reach only the
// daemon's receiver: every `OTEL_` name, the undocumented `ANT_OTEL_` aliases and the switches
// Claude Code reads beside them. The person's opt-outs of Anthropic's own telemetry
// (`DISABLE_TELEMETRY`, `CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC`) are kept.
const CLAUDE_TELEMETRY_WITHHELD: WithheldEnvironmentNames<'static> = WithheldEnvironmentNames {
    prefixes: &["OTEL_", "ANT_OTEL_"],
    names: &CLAUDE_TELEMETRY_VARIABLES,
};

/// The key that has a resumed Claude Code process continue the turn its conversation left
/// interrupted, which it otherwise leaves as it is.
pub(crate) const CLAUDE_RESUME_INTERRUPTED_TURN_KEY: &str = "CLAUDE_CODE_RESUME_INTERRUPTED_TURN";

/// The key that has the continued turn keep the tool calls the interruption cut off, marked so.
pub(crate) const CLAUDE_RESUME_SHOWS_CUT_OFF_CALLS_KEY: &str =
    "CLAUDE_CODE_RESUME_SHOWS_CUT_OFF_CALLS";

/// The key whose value replaces the words Claude Code sends to continue the interrupted turn.
pub(crate) const CLAUDE_RESUME_PROMPT_KEY: &str = "CLAUDE_CODE_RESUME_PROMPT";

/// The key bounding how old the conversation's last message may be for its turn to continue; a
/// positive bound replaces the six hours Claude Code holds some turns to.
pub(crate) const CLAUDE_RESUME_MAX_AGE_KEY: &str = "CLAUDE_CODE_RESUME_INTERRUPTED_TURN_MAX_AGE_MS";

// The largest finite double, in milliseconds, so a turn interrupted however long ago continues.
const CLAUDE_RESUME_ANY_AGE_MS: &str = "1.7976931348623157e308";

// Every key that continues an interrupted turn, which only the resume's own process carries.
const CLAUDE_RESUME_INTERRUPTED_TURN_KEYS: [&str; 4] = [
    CLAUDE_RESUME_INTERRUPTED_TURN_KEY,
    CLAUDE_RESUME_SHOWS_CUT_OFF_CALLS_KEY,
    CLAUDE_RESUME_PROMPT_KEY,
    CLAUDE_RESUME_MAX_AGE_KEY,
];

// The key and token a shell signs Claude Code in with, beside the withheld sign-in token.
const CLAUDE_SIGN_IN_VARIABLES: [&str; 2] = [API_KEY_VARIABLE, "ANTHROPIC_AUTH_TOKEN"];

// Additional credentials that can override the provider's own login during discovery.
const CLAUDE_GATEWAY_CREDENTIALS: [&str; 5] = [
    "ANTHROPIC_AWS_API_KEY",
    "ANTHROPIC_FOUNDRY_API_KEY",
    "ANTHROPIC_FOUNDRY_AUTH_TOKEN",
    "AWS_BEARER_TOKEN_BEDROCK",
    "ANTHROPIC_CUSTOM_HEADERS",
];

// The switch that keeps Anthropic's nonessential traffic off, set on.
const CLAUDE_NONESSENTIAL_TRAFFIC_OFF: (&str, &str) =
    ("CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC", "1");

/// The variable naming the descriptor of the pipe a pasted token is handed on, which only the
/// daemon's start sets.
pub(crate) const CLAUDE_OAUTH_TOKEN_DESCRIPTOR_VARIABLE: &str =
    "CLAUDE_CODE_OAUTH_TOKEN_FILE_DESCRIPTOR";

/// The switches that each move Claude Code to a provider other than Anthropic's own API, in the
/// order it reads them.
pub(crate) const CLAUDE_PROVIDER_SWITCH_VARIABLES: [&str; 6] = [
    "CLAUDE_CODE_USE_BEDROCK",
    "CLAUDE_CODE_USE_FOUNDRY",
    "CLAUDE_CODE_USE_ANTHROPIC_AWS",
    "CLAUDE_CODE_USE_ANTHROPIC_GOOGLE_CLOUD",
    "CLAUDE_CODE_USE_MANTLE",
    "CLAUDE_CODE_USE_VERTEX",
];

/// The switch Claude Code reads, with `ANTHROPIC_BASE_URL` and a token, to make its provider the
/// gateway.
pub(crate) const CLAUDE_GATEWAY_SWITCH_VARIABLE: &str = "CLAUDE_CODE_USE_GATEWAY";

/// Every variable that signs Claude Code in or routes its model requests, which would take a
/// process off its account's own sign-in: withheld from the environment of every process that signs
/// in as an account, and set in the settings document of a process on an account's home over the
/// person's settings copy there. A process on no account's sign-in keeps them as the person's
/// terminal does, but for `CLAUDE_CODE_OAUTH_TOKEN`, which the descriptor withholds from every
/// process. The network proxies are not among them.
pub(crate) const CLAUDE_SIGN_IN_AND_ROUTING_VARIABLES: [&str; 41] = [
    // The sign-ins.
    CLAUDE_SIGN_IN_VARIABLES[0],
    CLAUDE_SIGN_IN_VARIABLES[1],
    OAUTH_TOKEN_VARIABLE,
    OAUTH_REFRESH_TOKEN_VARIABLE,
    OAUTH_SCOPES_VARIABLE,
    "ANTHROPIC_PROFILE",
    "ANTHROPIC_FEDERATION_RULE_ID",
    "ANTHROPIC_ORGANIZATION_ID",
    "ANTHROPIC_WORKSPACE_ID",
    CLAUDE_GATEWAY_CREDENTIALS[0],
    CLAUDE_GATEWAY_CREDENTIALS[1],
    CLAUDE_GATEWAY_CREDENTIALS[2],
    CLAUDE_GATEWAY_CREDENTIALS[3],
    CLAUDE_GATEWAY_CREDENTIALS[4],
    // The endpoints.
    "ANTHROPIC_BASE_URL",
    "ANTHROPIC_AWS_BASE_URL",
    "ANTHROPIC_AWS_WORKSPACE_ID",
    "ANTHROPIC_BEDROCK_BASE_URL",
    "ANTHROPIC_BEDROCK_MANTLE_BASE_URL",
    "ANTHROPIC_FOUNDRY_BASE_URL",
    "ANTHROPIC_FOUNDRY_RESOURCE",
    "ANTHROPIC_GOOGLE_CLOUD_BASE_URL",
    "ANTHROPIC_GOOGLE_CLOUD_PROJECT",
    "ANTHROPIC_GOOGLE_CLOUD_LOCATION",
    "ANTHROPIC_GOOGLE_CLOUD_WORKSPACE_ID",
    "ANTHROPIC_VERTEX_BASE_URL",
    "ANTHROPIC_VERTEX_PROJECT_ID",
    // The provider switches, and the switches that skip a provider's own sign-in.
    CLAUDE_PROVIDER_SWITCH_VARIABLES[0],
    CLAUDE_PROVIDER_SWITCH_VARIABLES[1],
    CLAUDE_PROVIDER_SWITCH_VARIABLES[2],
    CLAUDE_PROVIDER_SWITCH_VARIABLES[3],
    CLAUDE_PROVIDER_SWITCH_VARIABLES[4],
    CLAUDE_PROVIDER_SWITCH_VARIABLES[5],
    CLAUDE_GATEWAY_SWITCH_VARIABLE,
    "CLAUDE_CODE_SKIP_BEDROCK_AUTH",
    "CLAUDE_CODE_SKIP_VERTEX_AUTH",
    "CLAUDE_CODE_SKIP_FOUNDRY_AUTH",
    "CLAUDE_CODE_SKIP_MANTLE_AUTH",
    "CLAUDE_CODE_SKIP_ANTHROPIC_AWS_AUTH",
    "CLAUDE_CODE_SKIP_ANTHROPIC_GOOGLE_CLOUD_AUTH",
    // The switch that hands the routing to a host app, which then ignores the person's own.
    "CLAUDE_CODE_PROVIDER_MANAGED_BY_HOST",
];

/// Whether `name` is one of the person's telemetry settings no Claude Code process inherits.
pub(crate) fn is_claude_telemetry_name(name: &str) -> bool {
    CLAUDE_TELEMETRY_WITHHELD
        .prefixes
        .iter()
        .any(|prefix| name.starts_with(prefix))
        || CLAUDE_TELEMETRY_WITHHELD.names.contains(&name)
}

/// The folders of an account the daemon manages, which Claude Code reads through
/// `CLAUDE_CONFIG_DIR` and `CLAUDE_SECURESTORAGE_CONFIG_DIR`; each an absolute path.
pub(crate) struct ClaudeAccountFolders {
    /// The configuration home.
    pub(crate) config_folder: String,
    /// The account's credential store.
    pub(crate) credential_store_folder: String,
}

/// Where one Claude Code process keeps its config.
pub(crate) struct ClaudeConfigPlaces {
    /// Its config folder.
    pub(crate) config_folder: PathBuf,
    /// The folder its `.claude.json` sits in.
    pub(crate) config_file_folder: PathBuf,
}

impl ClaudeConfigPlaces {
    /// The places in `home` where no config folder is named: `.claude` in it, and `.claude.json`
    /// in the home itself.
    fn in_home(home: PathBuf, rules: PathRules) -> Self {
        let config_folder = home.to_str().map_or_else(
            || home.join(".claude"),
            |home| PathBuf::from(rules.join(home, ".claude")),
        );
        Self {
            config_folder,
            config_file_folder: home,
        }
    }
}

/// The Claude Code home one process runs on.
pub(crate) enum ClaudeProcessHome<'a> {
    /// Preserve the terminal's profile and folder selection without injecting a login.
    TerminalStatus,
    /// An account's folders, its configuration home possibly the one a switch left its
    /// conversation in, with the scratch folder the daemon keeps for that home.
    Account {
        /// The account's folders.
        folders: &'a ClaudeAccountFolders,
    },
    /// The person's own config and secure storage for terminal plugin commands.
    Plugins {
        /// The config folder.
        folder: &'a Path,
    },
    /// A folder the daemon made for one read and removes after it, an absolute path: the
    /// configuration home, the credential store and the scratch folder all sit in it, so the read
    /// signs in nowhere and keeps nothing.
    Throwaway {
        /// The folder.
        folder: &'a Path,
    },
    /// A folder the daemon made for one read of an account and removes after it, an absolute
    /// path, holding the configuration home and the scratch folder, over the account's own
    /// credential store: the read signs in as that account and keeps nothing in its home.
    AccountStore {
        /// The folder.
        folder: &'a Path,
        /// The account's credential store.
        credential_store_folder: &'a str,
    },
}

/// The daemon's services every Claude Code process's environment is composed over, which a
/// session's spawn and an account's legs both lend.
pub(crate) struct ClaudeEnvironmentSources<'a> {
    /// The login shell's environment, every process's base.
    pub(crate) base_environment: std::sync::Arc<[(String, String)]>,
    /// The names no environment row may set.
    pub(crate) reserved_names: &'a ReservedEnvironmentNames,
    /// The providers' scratch folder, which holds each home's scratch folder.
    pub(crate) provider_scratch_folder: &'a Path,
}

impl ClaudeEnvironmentSources<'_> {
    /// The environment a process starts with on `home`, with the environment rows given and
    /// `deny_env_vars` removed. Fails as the environment cannot be composed.
    pub(crate) fn compose_on(
        &self,
        home: ClaudeProcessHome<'_>,
        every_project_rows: &[EnvironmentRow],
        project_rows: &[EnvironmentRow],
        deny_env_vars: &[&str],
    ) -> Result<Vec<(String, String)>, DriverError> {
        compose_claude_process_environment(
            ClaudeProcessEnvironmentRequest {
                session: self.session_environment(every_project_rows, project_rows),
                deny_env_vars,
                home,
                provider_scratch_folder: self.provider_scratch_folder,
            },
            &[],
        )
        .map_err(|error| DriverError::Internal(Box::new(error)))
    }

    /// The environment a process would start with on no home of the daemon's, with the
    /// environment rows given and no config, credential or scratch folder, so a read of a
    /// server's address fills its variables as the process would. It withholds what
    /// [`compose_claude_process_environment`] withholds from a process that signs in as no
    /// account: the descriptor's names and the person's telemetry settings. Fails as the
    /// environment cannot be composed: an inherited account folder variable that is empty.
    pub(crate) fn compose_without_home(
        &self,
        every_project_rows: &[EnvironmentRow],
        project_rows: &[EnvironmentRow],
    ) -> Result<Vec<(String, String)>, DriverError> {
        build_provider_process_environment(
            &ProviderEnvironmentRequest {
                session: self.session_environment(every_project_rows, project_rows),
                descriptor: &DESCRIPTOR,
                deny_env_vars: &[],
                credential_homes: &[],
            },
            &[],
            CLAUDE_TELEMETRY_WITHHELD,
        )
        .map_err(|error| DriverError::Internal(Box::new(error)))
    }

    /// The base environment with the rows given, under the native path rules.
    pub(crate) fn session_environment<'rows>(
        &'rows self,
        every_project_rows: &'rows [EnvironmentRow],
        project_rows: &'rows [EnvironmentRow],
    ) -> SessionEnvironment<'rows> {
        SessionEnvironment {
            base: &self.base_environment,
            every_project_rows,
            project_rows,
            reserved_names: self.reserved_names,
            rules: PathRules::NATIVE,
        }
    }
}

/// What one Claude Code process's environment is built from.
pub(crate) struct ClaudeProcessEnvironmentRequest<'a> {
    /// The session's environment.
    pub(crate) session: SessionEnvironment<'a>,
    /// The run's credential variables to remove.
    pub(crate) deny_env_vars: &'a [&'a str],
    /// The home the process runs on.
    pub(crate) home: ClaudeProcessHome<'a>,
    /// The providers' scratch folder, an absolute path, which holds each home's scratch folder.
    pub(crate) provider_scratch_folder: &'a Path,
}

/// The daemon's own scratch folder for the Claude Code configuration home `config_folder`, in
/// `provider_scratch_folder`, named by the home's short key rather than its path: every process of
/// that home takes it as `CLAUDE_CODE_TMPDIR`, whichever account it signs in to, so a session's
/// temporary files stay apart from every other home's and sit where its purge finds them.
pub(crate) fn compose_claude_scratch_folder(
    provider_scratch_folder: &Path,
    config_folder: &Path,
) -> PathBuf {
    provider_scratch_folder.join(scratch_folder_key(config_folder))
}

/// The config folder a Claude Code process started in `spawn_environment`, in a place that spells
/// paths by `rules`, reads: `CLAUDE_CONFIG_DIR` where set and not empty, else `.claude` in that
/// environment's home, else in the daemon's own. `None` where no home is known at all.
pub(crate) fn claude_config_folder(
    spawn_environment: &[(String, String)],
    rules: PathRules,
) -> Option<PathBuf> {
    claude_config_places(spawn_environment, rules).map(|places| places.config_folder)
}

/// Where a Claude Code process started in `spawn_environment` keeps its config: its config folder,
/// as [`claude_config_folder`] reads it, and the folder its `.claude.json` sits in, that config
/// folder where `CLAUDE_CONFIG_DIR` moved it and else the home. `None` where no home is known.
pub(crate) fn claude_config_places(
    spawn_environment: &[(String, String)],
    rules: PathRules,
) -> Option<ClaudeConfigPlaces> {
    claude_configured_places(spawn_environment, rules)
        .or_else(|| claude_home_places(spawn_environment, rules))
}

/// Resolve a personal profile using the process environment and the login home of
/// that same place. A guest without HOME must never fall back to the host's home.
pub(crate) fn claude_profile_places(
    environment: &[(String, String)],
    rules: PathRules,
    login_home: &Path,
) -> ClaudeConfigPlaces {
    claude_configured_places(environment, rules).unwrap_or_else(|| {
        let home = rules
            .environment_value(environment, rules.home_environment_name())
            .map_or_else(|| login_home.to_owned(), PathBuf::from);
        ClaudeConfigPlaces::in_home(home, rules)
    })
}

/// The places `CLAUDE_CONFIG_DIR` names in `spawn_environment`, both in that folder; `None` where
/// it is unset or empty.
fn claude_configured_places(
    spawn_environment: &[(String, String)],
    rules: PathRules,
) -> Option<ClaudeConfigPlaces> {
    rules
        .environment_value(spawn_environment, CONFIG_FOLDER_VARIABLE)
        .filter(|configured| !configured.is_empty())
        .map(|configured| ClaudeConfigPlaces {
            config_folder: PathBuf::from(configured),
            config_file_folder: PathBuf::from(configured),
        })
}

/// Where a Claude Code process started in `spawn_environment` keeps its config when no config
/// folder is named: `.claude` in that environment's home, else in the daemon's own, and its
/// `.claude.json` in that home. `None` where no home is known at all.
pub(crate) fn claude_home_places(
    spawn_environment: &[(String, String)],
    rules: PathRules,
) -> Option<ClaudeConfigPlaces> {
    rules
        .environment_value(spawn_environment, rules.home_environment_name())
        .map(PathBuf::from)
        .or_else(std::env::home_dir)
        .map(|home| ClaudeConfigPlaces::in_home(home, rules))
}

/// The value of the text variable `name` in `environment` as Claude Code reads it: trimmed of
/// ECMAScript white space, an empty value read as unset.
pub(crate) fn claude_text_variable<'environment>(
    environment: &'environment [(String, String)],
    name: &str,
) -> Option<&'environment str> {
    PathRules::NATIVE
        .environment_value(environment, name)
        .map(|value| value.trim_matches(is_ecmascript_whitespace))
        .filter(|value| !value.is_empty())
}

/// The whole environment a session process, a relaunch or the sign-in check starts with, the
/// person's telemetry settings withheld, and on a home that signs in as an account every variable
/// of [`CLAUDE_SIGN_IN_AND_ROUTING_VARIABLES`] too, with `additional_mandated_pairs` (a pair a
/// caller sets on this one process) over it. Fails as `build_provider_process_environment` does:
/// a mandated name claimed twice, or an account or scratch folder that is relative or ends up
/// empty.
pub(crate) fn compose_claude_process_environment(
    request: ClaudeProcessEnvironmentRequest<'_>,
    additional_mandated_pairs: &[(String, String)],
) -> Result<Vec<(String, String)>, SpawnEnvironmentError> {
    let (config_folder, credential_store_folder, scratch_folder, signs_in_as_account) =
        match request.home {
            ClaudeProcessHome::TerminalStatus => {
                // A status command must not inject a login, move the CLI's config file,
                // or change the keychain service by setting a folder override.
                let denied: Vec<_> = request
                    .deny_env_vars
                    .iter()
                    .copied()
                    .chain(CLAUDE_SIGN_IN_VARIABLES)
                    .chain(CLAUDE_GATEWAY_CREDENTIALS)
                    .chain([OAUTH_REFRESH_TOKEN_VARIABLE, OAUTH_SCOPES_VARIABLE])
                    .collect();
                return build_provider_process_environment(
                    &ProviderEnvironmentRequest {
                        session: request.session,
                        descriptor: &DESCRIPTOR,
                        deny_env_vars: &denied,
                        credential_homes: &[],
                    },
                    additional_mandated_pairs,
                    CLAUDE_TELEMETRY_WITHHELD,
                );
            }
            ClaudeProcessHome::Account { folders } => (
                folders.config_folder.clone(),
                folders.credential_store_folder.clone(),
                compose_claude_scratch_folder(
                    request.provider_scratch_folder,
                    Path::new(&folders.config_folder),
                )
                .to_string_lossy()
                .into_owned(),
                true,
            ),
            ClaudeProcessHome::Plugins { folder } => {
                let scratch_folder =
                    compose_claude_scratch_folder(request.provider_scratch_folder, folder);
                let folder = folder.to_string_lossy().into_owned();
                (
                    folder.clone(),
                    request
                        .session
                        .rules
                        .environment_value(request.session.base, SECURE_STORAGE_FOLDER_VARIABLE)
                        .filter(|path| !path.is_empty())
                        .map_or(folder, str::to_owned),
                    scratch_folder.to_string_lossy().into_owned(),
                    false,
                )
            }
            ClaudeProcessHome::Throwaway { folder } => {
                let folder = folder.to_string_lossy().into_owned();
                (folder.clone(), folder.clone(), folder, false)
            }
            ClaudeProcessHome::AccountStore {
                folder,
                credential_store_folder,
            } => {
                let folder = folder.to_string_lossy().into_owned();
                (
                    folder.clone(),
                    credential_store_folder.to_owned(),
                    folder,
                    true,
                )
            }
        };
    // A process that signs in as an account takes none of the person's own sign-in or routing,
    // which would come ahead of the account's.
    let deny_env_vars: Vec<&str> = if signs_in_as_account {
        request
            .deny_env_vars
            .iter()
            .copied()
            .chain(CLAUDE_SIGN_IN_AND_ROUTING_VARIABLES)
            .chain(["CLAUDE_CODE_PLUGIN_CACHE_DIR"])
            .collect()
    } else {
        request.deny_env_vars.to_vec()
    };
    let scratch_folder = if request.session.rules == PathRules::Posix {
        PathRules::NATIVE.posix_form(Path::new(&scratch_folder))
    } else {
        scratch_folder
    };
    let credential_homes = [
        (CONFIG_FOLDER_VARIABLE.to_owned(), config_folder),
        (
            SECURE_STORAGE_FOLDER_VARIABLE.to_owned(),
            credential_store_folder,
        ),
        ("CLAUDE_CODE_TMPDIR".to_owned(), scratch_folder),
    ];
    let mut mandated_pairs = additional_mandated_pairs.to_vec();
    mandated_pairs.push((STARTUP_FAILURE_RESULTS.to_owned(), "1".to_owned()));
    if signs_in_as_account {
        mandated_pairs.push(("CLAUDE_CODE_SYNC_PLUGIN_INSTALL".to_owned(), "1".to_owned()));
    }
    build_provider_process_environment(
        &ProviderEnvironmentRequest {
            session: request.session,
            descriptor: &DESCRIPTOR,
            deny_env_vars: &deny_env_vars,
            credential_homes: &credential_homes,
        },
        &mandated_pairs,
        CLAUDE_TELEMETRY_WITHHELD,
    )
}

/// Ask Claude Code to publish a structured result when it fails before initialize.
pub(crate) const STARTUP_FAILURE_RESULTS: &str = "CLAUDE_CODE_STARTUP_FAILURE_RESULTS";

/// The environment of a process that switches a server in the person's own config: the person's
/// home and config folder as the daemon's environment names them, the names
/// [`compose_claude_process_environment`] withholds withheld, signed in nowhere, with no key or
/// token of the person's shell and the empty credential store `credential_store_folder`, an
/// absolute path, and Anthropic's nonessential traffic off. Fails as
/// `build_provider_process_environment` does: a relative or empty folder.
pub(crate) fn compose_claude_person_config_environment(
    session: SessionEnvironment<'_>,
    credential_store_folder: &Path,
) -> Result<Vec<(String, String)>, SpawnEnvironmentError> {
    build_provider_process_environment(
        &ProviderEnvironmentRequest {
            session,
            descriptor: &DESCRIPTOR,
            deny_env_vars: &CLAUDE_SIGN_IN_VARIABLES,
            credential_homes: &[(
                SECURE_STORAGE_FOLDER_VARIABLE.to_owned(),
                credential_store_folder.to_string_lossy().into_owned(),
            )],
        },
        &[(
            CLAUDE_NONESSENTIAL_TRAFFIC_OFF.0.to_owned(),
            CLAUDE_NONESSENTIAL_TRAFFIC_OFF.1.to_owned(),
        )],
        CLAUDE_TELEMETRY_WITHHELD,
    )
}

/// Adds defaults only to the session process, after merging the launch environment. An explicit
/// value, even an empty one, wins. Claude Code applies its own settings and policy over these
/// values and decides which calls qualify under its disable switches and timing thresholds.
pub(crate) async fn with_headless_defaults(
    mut environment: Vec<(String, String)>,
    rules: PathRules,
    command_search: Option<&ProviderCommandSearch>,
) -> Result<Vec<(String, String)>, DriverError> {
    const AUTO: &str = "CLAUDE_AUTO_BACKGROUND_TASKS";
    const MAXIMUM: &str = "BASH_MAX_TIMEOUT_MS";
    if rules.environment_value(&environment, AUTO).is_none() {
        environment.push((AUTO.to_owned(), "1".to_owned()));
    }
    if rules.environment_value(&environment, MAXIMUM).is_none() {
        let rows = match command_search {
            Some(search) => search.provider_rows(&DESCRIPTOR.provider_id()).await?,
            None => Record::default(),
        };
        let maximum = ClaudeCommandTimeout::read(&rows).maximum();
        environment.push((MAXIMUM.to_owned(), maximum.as_millis().to_string()));
    }
    Ok(environment)
}

/// `environment` without the inherited auto-memory variable where the session set its `Auto memory`
/// switch, since that variable outranks every settings file, the switch's `--settings` included;
/// a switch never set leaves it as inherited. Names are compared under `rules`.
pub(crate) fn withhold_claude_auto_memory_variable(
    environment: &mut Vec<(String, String)>,
    auto_memory: Option<bool>,
    rules: PathRules,
) {
    if auto_memory.is_some() {
        remove_environment_names(environment, &[DISABLE_AGENT_MEMORY], rules);
    }
}

/// The keys a resumed process continues its interrupted turn with: the turn continued however old,
/// its cut-off calls shown, and `prompt` as the words it continues with, where given; without one,
/// Claude Code's own words stand.
pub(crate) fn interrupted_turn_resume_environment(prompt: Option<&str>) -> Vec<(String, String)> {
    [
        (CLAUDE_RESUME_INTERRUPTED_TURN_KEY, Some("1")),
        (CLAUDE_RESUME_SHOWS_CUT_OFF_CALLS_KEY, Some("1")),
        (CLAUDE_RESUME_MAX_AGE_KEY, Some(CLAUDE_RESUME_ANY_AGE_MS)),
        (CLAUDE_RESUME_PROMPT_KEY, prompt),
    ]
    .into_iter()
    .filter_map(|(name, value)| Some((name.to_owned(), value?.to_owned())))
    .collect()
}

/// Separate one launch's validated continuation from all shared process settings.
pub(crate) fn take_interrupted_turn_resume(
    environment: &mut Vec<(String, String)>,
) -> Vec<(String, String)> {
    let (resume, shared) = std::mem::take(environment)
        .into_iter()
        .partition(|(name, _)| CLAUDE_RESUME_INTERRUPTED_TURN_KEYS.contains(&name.as_str()));
    *environment = shared;
    resume
}

/// `environment` without the keys that continue an interrupted turn, which a resume sets on the one
/// process it starts, so no later process started from the same environment continues it.
pub(crate) fn without_interrupted_turn_resume(
    environment: Vec<(String, String)>,
) -> Vec<(String, String)> {
    environment
        .into_iter()
        .filter(|(name, _)| !CLAUDE_RESUME_INTERRUPTED_TURN_KEYS.contains(&name.as_str()))
        .collect()
}

impl From<&sidekicks_provider::wsl::GuestAccount> for ClaudeAccountFolders {
    fn from(account: &sidekicks_provider::wsl::GuestAccount) -> Self {
        Self {
            config_folder: account.local.to_string_lossy().into_owned(),
            credential_store_folder: account.store.to_string_lossy().into_owned(),
        }
    }
}

impl From<&ProviderAccountFolders> for ClaudeAccountFolders {
    fn from(folders: &ProviderAccountFolders) -> Self {
        Self {
            config_folder: folders.configuration_folder.to_string_lossy().into_owned(),
            credential_store_folder: folders
                .credential_store_folder
                .to_string_lossy()
                .into_owned(),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use sidekicks_platforms::PathRules;
    use sidekicks_provider::scratch_folder::scratch_folder_key;
    use sidekicks_provider::spawn_environment::{ReservedEnvironmentNames, SessionEnvironment};

    use super::{
        CLAUDE_OAUTH_TOKEN_DESCRIPTOR_VARIABLE, ClaudeProcessEnvironmentRequest, ClaudeProcessHome,
        compose_claude_process_environment, compose_claude_scratch_folder,
    };
    use crate::account::credentials::{OAUTH_TOKEN_VARIABLE, SECURE_STORAGE_FOLDER_VARIABLE};
    use crate::descriptor::CLAUDE_EFFORT_LEVEL_VARIABLE;

    // Killed by either token variable left off the withheld names: a shell's own token would beat
    // the account's, and a shell's empty or stale descriptor would reach Claude Code, which only
    // the daemon's start sets. Also killed by a read on an account's store kept in the account's
    // own configuration home, and by a shell's effort level left in, which would outrank the
    // session's.
    #[test]
    fn a_read_on_an_account_s_store_takes_no_token_variable_from_the_shell() {
        let reserved_names = ReservedEnvironmentNames::of_providers(&[]);

        for inherited in ["", "7"] {
            let base = vec![
                (
                    CLAUDE_OAUTH_TOKEN_DESCRIPTOR_VARIABLE.to_owned(),
                    inherited.to_owned(),
                ),
                (
                    OAUTH_TOKEN_VARIABLE.to_owned(),
                    "sk-ant-oat01-shell-token".to_owned(),
                ),
                (CLAUDE_EFFORT_LEVEL_VARIABLE.to_owned(), "max".to_owned()),
            ];
            let request = ClaudeProcessEnvironmentRequest {
                session: SessionEnvironment {
                    base: &base,
                    every_project_rows: &[],
                    project_rows: &[],
                    reserved_names: &reserved_names,
                    rules: PathRules::Posix,
                },
                deny_env_vars: &[],
                home: ClaudeProcessHome::AccountStore {
                    folder: Path::new("/data/read"),
                    credential_store_folder: "/accounts/one/store",
                },
                provider_scratch_folder: Path::new("/scratch"),
            };
            let environment =
                compose_claude_process_environment(request, &[]).expect("the environment builds");

            let value = |name| PathRules::Posix.environment_value(&environment, name);
            assert_eq!(value(CLAUDE_OAUTH_TOKEN_DESCRIPTOR_VARIABLE), None);
            assert_eq!(value(OAUTH_TOKEN_VARIABLE), None);
            assert_eq!(value(CLAUDE_EFFORT_LEVEL_VARIABLE), None);
            assert_eq!(value("CLAUDE_CONFIG_DIR"), Some("/data/read"));
            assert_eq!(
                value(SECURE_STORAGE_FOLDER_VARIABLE),
                Some("/accounts/one/store")
            );
            assert_eq!(value("CLAUDE_CODE_TMPDIR"), Some("/data/read"));
        }
    }

    // Claude Code hands its commands its shared `/tmp/claude-<uid>` in place of the home's own
    // once `<CLAUDE_CODE_TMPDIR>/claude-<uid>` passes 44 bytes, its bound for the sockets it binds
    // there. The daemon's folder is `sk` and its data folder's short key in the session's runtime
    // folder, as `provider_scratch_folder` makes it. Killed by a longer key, or a scratch folder
    // named by the home's path. The data folder's own fallback, used where no runtime folder is
    // kept, is not covered: it does not fit.
    #[test]
    fn a_home_s_scratch_folder_in_the_runtime_folder_fits_claude_code_s_socket_bound() {
        let provider_scratch_folder = Path::new("/run/user/1000").join(format!(
            "sk{}",
            scratch_folder_key(Path::new("/home/person/.ai-sidekicks"))
        ));
        let scratch_folder = compose_claude_scratch_folder(
            &provider_scratch_folder,
            Path::new("/home/person/.ai-sidekicks/accounts/0f3c9a2e/claude"),
        );
        let per_user_folder = scratch_folder.join("claude-1000");

        assert!(
            per_user_folder.as_os_str().len() <= 44,
            "{}",
            per_user_folder.display()
        );
    }
}
