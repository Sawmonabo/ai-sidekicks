//! `daemon.status.read`: the service's own facts in one reply, the WSL 2 distributions it works in
//! among them, and `daemon.crashReport.list`: the crash reports this machine keeps. Processor and
//! memory figures are read when called and stamped with the time taken; nothing samples them on a
//! timer.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use strum::{IntoStaticStr, VariantArray};

use crate::account::sign_in::AccountSignOutCause;
use crate::channel::direct_path::ChannelPath;
use crate::daemon::recovery::DaemonRecoveryStatus;
use crate::free_form_string::FilesystemPath;
use crate::jsonrpc::page::{PAGE_MAX_BYTES, fits_one_page};
use crate::method::methods;
use crate::method_descriptor::EmptyPayload;
use crate::place::{DistroName, PlacedPath};
use crate::process_identity::ProcessIdentity;
use crate::provider::account::methods::ProviderWakeHelperState;
use crate::release_manifest::ReleaseVersion;
use crate::session::id::UserId;
use crate::typescript::{Definition, TypeScriptModule, ts_constants};
use crate::wire::instant::WireInstant;
use crate::wire::integer::SafeInt;
use crate::wire::list::{BoundedVec, ListKey, UniqueList};
use crate::wire::number::Percent;
use crate::wire::text::{BoundedText, pattern_text};

ts_constants! {
    /// The longest free-form text the status carries, in code points.
    pub const DAEMON_STATUS_TEXT_MAX_LEN: usize = 4_096;

    /// The most frames a report keeps of the crashing thread's stack.
    pub const CRASH_REPORT_STACK_MAX_FRAMES: usize = 256;

    /// The Windows service's connection belongs to another program.
    pub const DAEMON_CONNECTION_NAME_TAKEN: &str =
        "The background service cannot start because another program on this computer is \
         using its connection. Restarting Windows usually clears it.";

    /// The login agent has been disabled.
    pub const DAEMON_LOGIN_ITEMS_DISABLED: &str =
        "The background service cannot start because it is turned off in Login Items. Turn \
         it on in System Settings, then it starts on its own.";

    /// The start could not repair the saved sessions.
    pub const DAEMON_REPAIR_FAILED: &str = "Saved sessions could not be repaired";

    /// How to resume after a failed repair.
    pub const DAEMON_REPAIR_ACTION: &str = "Nothing was changed; restore a backup to go on.";

    /// The service never published its token.
    pub const DAEMON_TOKEN_MISSING: &str =
        "The background service cannot start because it wrote no token file to let the app \
         in. Restart it with `sidekicks daemon restart`.";

    /// Why the service would not stop, following the subject of the sentence.
    pub const DAEMON_STOP_INTENT_FAILED: &str =
        "couldn't save that you stopped it, so it may resume your \
         sessions when it starts";

    /// The Windows scheduler could no longer sign in.
    pub const DAEMON_PASSWORD_OUT_OF_DATE: &str =
        "The background service no longer runs while you are signed out, because the Windows \
         password changed. Run sidekicks daemon install --while-signed-out again.";

    /// Sessions in distributions require a Windows login.
    pub const DAEMON_WSL_SESSIONS_WAIT: &str =
        "Sessions in WSL wait while you are signed out of Windows.";

    /// The service can open its sealed secrets.
    pub const DAEMON_SECRETS_SEALED: &str = "Secrets sealed to this computer";

    /// Protection by the security chip.
    pub const DAEMON_SECRETS_CHIP: &str =
        "Encrypted with the security chip. A disk copy cannot read them.";

    /// Protection by the computer's own key.
    pub const DAEMON_SECRETS_SYSTEM_KEY: &str =
        "Encrypted with a system key. A full disk copy could read them.";

    /// The secrets have only file permissions.
    pub const DAEMON_SECRETS_PLAIN: &str = "Secrets stored without encryption";

    /// Who can read the plain file.
    pub const DAEMON_SECRETS_ACCESS: &str = "Only this account can read them.";

    /// The service cannot read its sealed secrets.
    pub const DAEMON_SECRETS_UNOPENED: &str = "Secrets cannot be opened";

    /// The action for each reason a sealed file cannot be opened.
    DAEMON_SECRETS_ACTIONS = DaemonSecretsFileUnopened::VARIANTS.iter()
        .map(|reason| (<&str>::from(*reason), reason.action()))
        .collect::<std::collections::BTreeMap<_,_>>();

    /// Where each machine key state stands, with its default action.
    DAEMON_MACHINE_KEY_STATES = DaemonMachineKeyState::VARIANTS.iter()
        .map(|&state| (<&str>::from(state), serde_json::json!({
            "description": state.description(),
            "action": DaemonMachineKey {state, cause: None}.action(),
        })))
        .collect::<std::collections::BTreeMap<_,_>>();

    /// The action by cause where the service could not read or create the keys.
    DAEMON_MACHINE_KEY_ACTIONS = DaemonMachineKeyCause::VARIANTS.iter()
        .map(|&cause| (<&str>::from(cause), DaemonMachineKey {
            state: DaemonMachineKeyState::NotMinted, cause: Some(cause),
        }.action()))
        .collect::<std::collections::BTreeMap<_,_>>();
}

/// A text the status carries.
type StatusText = BoundedText<1, DAEMON_STATUS_TEXT_MAX_LEN>;

/// Where the service is in its own life.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum DaemonProcessState {
    /// It serves.
    Running,
    /// It is starting.
    Starting,
    /// It is stopping.
    Stopping,
    /// It serves with a fault.
    Degraded,
}

/// How much of the machine's processor the service and every process it started use.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct DaemonProcessorReading {
    /// A share of the whole machine's processor, from 0 to 100.
    pub percent: Percent,
    /// When it was read.
    #[garde(dive)]
    pub read_at: WireInstant,
}

/// How much memory the service and every process it started hold.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct DaemonMemoryReading {
    /// The resident bytes.
    pub resident_bytes: SafeInt<0>,
    /// When it was read.
    #[garde(dive)]
    pub read_at: WireInstant,
}

/// One linked device as the relay last saw it, counted since the service started.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct DaemonRelayDevice {
    /// The device's name.
    pub name: StatusText,
    /// Whether the device is connected to the relay.
    pub connected: bool,
    /// The active channel's path, absent only when the device holds no channel.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "ChannelPath")]
    pub path: Option<ChannelPath>,
    /// How long ago the last frame went out; absent when none has.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "SafeInt<0>")]
    pub last_frame_out_age_ms: Option<SafeInt<0>>,
    /// How long ago the last frame came in; absent when none has.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "SafeInt<0>")]
    pub last_frame_in_age_ms: Option<SafeInt<0>>,
    /// How many times it reconnected.
    pub reconnect_count: SafeInt<0>,
    /// How many of its frames were refused.
    pub rejected_frame_count: SafeInt<0>,
}

/// The relay block, present only while a relay is configured.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct DaemonRelayStatus {
    /// The linked devices.
    pub devices: Vec<DaemonRelayDevice>,
    /// The pinned relay presented a key other than the one pinned when it was linked.
    pub pin_refused: bool,
    /// This signed-in computer's active connection is waiting for an explicit reconnect.
    pub displaced: bool,
}

/// Where one WSL 2 distribution stands: running, stopped, or not answering since the time WSL
/// stopped answering.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(
    tag = "state",
    rename_all = "camelCase",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
#[garde(allow_unvalidated)]
pub enum DaemonWslDistributionStatus {
    /// The distribution runs.
    Running {},
    /// The distribution is stopped.
    Stopped {},
    /// WSL does not answer for it.
    NotAnswering {
        /// When WSL stopped answering.
        #[garde(dive)]
        since: WireInstant,
    },
}

/// A distribution that went back to its previous runtime after an upgrade failed.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct DaemonWslRollback {
    /// The release that failed to start.
    pub attempted: ReleaseVersion,
    /// The release that started instead.
    pub restored: ReleaseVersion,
    /// Why the upgrade did not start.
    pub reason: StatusText,
}

/// One line of the WSL block: a WSL 2 distribution with a WSL server running or a session in it,
/// where it stands and how many sessions run in it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct DaemonWslDistribution {
    /// The distribution.
    pub distro: DistroName,
    /// Where it stands.
    #[garde(dive)]
    pub status: DaemonWslDistributionStatus,
    /// How many sessions run in it.
    pub session_count: SafeInt<0>,
    /// The last upgrade that fell back, until the intended version starts.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "DaemonWslRollback")]
    pub rollback: Option<DaemonWslRollback>,
}

impl ListKey for DaemonWslDistribution {
    type Key = DistroName;
    const KEY_MEMBER: Option<&'static str> = Some("distro");

    fn list_key(&self) -> DistroName {
        self.distro.clone()
    }

    fn validate_item(&self, parent: &mut dyn FnMut() -> garde::Path, report: &mut garde::Report) {
        garde::Validate::validate_into(self, &(), parent, report);
    }
}

/// Distinct workspace folders held by the service, in place and path order.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct DaemonWorkspaceStatus {
    /// Each live checkout or root on an attached mount, once per place.
    #[garde(dive, custom(fits_one_page))]
    #[schemars(extend("maxJsonBytes" = PAGE_MAX_BYTES))]
    pub folders: UniqueList<PlacedPath, 0, { usize::MAX }>,
    /// Additional distinct folders beyond the space in this reply.
    pub omitted_count: SafeInt<0>,
}

/// Everything a status reader prints, in one reply.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct DaemonStatusReadResponse {
    /// Where the service is in its own life.
    pub process_state: DaemonProcessState,
    /// The service's own process as the system knows it, by which a client that found it running
    /// ends it and never a process that took over its id.
    pub process_identity: ProcessIdentity,
    /// The mapped executable's file identity on systems where containment prevents
    /// the client from inspecting it. Absent when unavailable.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "StatusText")]
    pub process_image: Option<StatusText>,
    /// The service's own version.
    pub version: ReleaseVersion,
    /// The protocol version it speaks.
    pub protocol_version: StatusText,
    /// Where it listens.
    pub transport_endpoint: StatusText,
    /// When it started.
    #[garde(dive)]
    pub started_at: WireInstant,
    /// How long it has run, in milliseconds.
    pub uptime_ms: SafeInt<0>,
    /// The data directory this service holds; a second service cannot hold it.
    pub data_directory: FilesystemPath,
    /// The service's workspace reading, empty when it holds none and `null` when unavailable.
    #[serde(deserialize_with = "crate::wire::nullable")]
    #[schemars(with = "crate::wire::NullableSchema<DaemonWorkspaceStatus>")]
    #[garde(dive)]
    pub workspaces: Option<DaemonWorkspaceStatus>,
    /// The processor reading, or `null` when it could not be taken at this call.
    #[serde(deserialize_with = "crate::wire::nullable")]
    #[schemars(with = "crate::wire::NullableSchema<DaemonProcessorReading>")]
    #[garde(dive)]
    pub processor: Option<DaemonProcessorReading>,
    /// The memory reading, or `null` when it could not be taken at this call.
    #[serde(deserialize_with = "crate::wire::nullable")]
    #[schemars(with = "crate::wire::NullableSchema<DaemonMemoryReading>")]
    #[garde(dive)]
    pub memory: Option<DaemonMemoryReading>,
    /// Where the service stands in its recovery from the last restart; writes wait for `healthy`.
    #[garde(dive)]
    pub recovery: DaemonRecoveryStatus,
    /// The relay, while one is configured.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "DaemonRelayStatus")]
    pub relay: Option<DaemonRelayStatus>,
    /// One line per WSL 2 distribution with a WSL server running or a session in it; absent where
    /// there is none.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "UniqueList<DaemonWslDistribution, 1, { usize::MAX }>")]
    #[garde(dive)]
    pub wsl: Option<UniqueList<DaemonWslDistribution, 1, { usize::MAX }>>,
    /// The file the service keeps its secrets in, how they are protected and, while they cannot be
    /// opened, why: present while it holds an item or cannot be opened. That is on Linux, and on a
    /// Mac from the logged-out service's takeover until uninstall moves them back, including after
    /// it is turned off in Login Items & Extensions.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "DaemonSecretsFile")]
    pub secrets_file: Option<DaemonSecretsFile>,
    /// Where this computer's keys for other devices stand while the service does not hold them:
    /// `reading` while the start's read of them still runs once this read waited its bound for it,
    /// else why a key is not held; absent while both are held.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "DaemonMachineKey")]
    pub machine_key: Option<DaemonMachineKey>,
    /// Why the app's tools could not start. Absent when all routes are ready.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "StatusText")]
    pub app_tools_failure: Option<StatusText>,
    /// The machine's one wake helper, `installed`, `turnedOff` or `missing`: present on a system
    /// that uses the helper while the wake switch is on, and absent on one with no
    /// helper.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "ProviderWakeHelperState")]
    pub wake_helper: Option<ProviderWakeHelperState>,
    /// Whom this machine is signed in to the hosted account as, or that it is signed out and,
    /// where the relay signed it out, why.
    pub hosted_account: DaemonHostedAccount,
}

/// This machine's sign-in to the hosted account, as the status reports it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(
    tag = "state",
    rename_all = "camelCase",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub enum DaemonHostedAccount {
    /// Signed in.
    SignedIn {
        /// The account.
        user_id: UserId,
    },
    /// Signed out.
    SignedOut {
        /// Why the relay signed this machine out; absent where the person signed out or never
        /// signed in.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "AccountSignOutCause")]
        cause: Option<AccountSignOutCause>,
    },
}

/// Where the service stands with its keys for other devices while it does not hold them, and
/// what reaches them.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct DaemonMachineKey {
    /// Whether the keys are still being read, no key could be read or made, or the one made was
    /// lost or changed.
    pub state: DaemonMachineKeyState,
    /// What stopped the service; absent where the state says it all.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "DaemonMachineKeyCause")]
    pub cause: Option<DaemonMachineKeyCause>,
}

impl DaemonMachineKey {
    /// What the person does to give this computer its keys again, in the words the status line and
    /// the service log both print; `None` while the keys are still being read.
    pub const fn action(self) -> Option<&'static str> {
        const LINK_AGAIN: &str = "Remove this computer on Devices and link it again.";
        const RESTART: &str = "Restart the background service.";
        Some(match self.state {
            DaemonMachineKeyState::Reading => return None,
            DaemonMachineKeyState::Lost | DaemonMachineKeyState::Changed => LINK_AGAIN,
            DaemonMachineKeyState::NotMinted => match self.cause {
                Some(DaemonMachineKeyCause::Locked) => {
                    "Unlock this computer's keychain, then try again."
                }
                Some(DaemonMachineKeyCause::SecretsFile) => {
                    "The secrets file can't be opened. See its cause."
                }
                Some(DaemonMachineKeyCause::Unavailable) | None => {
                    "The keychain can't be opened. Restart the background service."
                }
                Some(DaemonMachineKeyCause::Random | DaemonMachineKeyCause::Database) => RESTART,
                Some(DaemonMachineKeyCause::StoredPin) => LINK_AGAIN,
            },
        })
    }
}

/// Where the service stands with its keys for other devices.
#[derive(
    Clone,
    Copy,
    Debug,
    PartialEq,
    Eq,
    Serialize,
    Deserialize,
    JsonSchema,
    IntoStaticStr,
    VariantArray,
)]
#[serde(rename_all = "camelCase")]
#[strum(serialize_all = "camelCase")]
pub enum DaemonMachineKeyState {
    /// The start's read of the keys still runs once the status read waited its bound for it; a
    /// later read answers the outcome recorded before it.
    Reading,
    /// No key could be read or made: the store or the service refused.
    NotMinted,
    /// The key this computer made is gone from the store.
    Lost,
    /// The store holds another key than the one this computer made.
    Changed,
}

impl DaemonMachineKeyState {
    /// Describes the keys without exposing their contents.
    pub const fn description(self) -> &'static str {
        match self {
            Self::Reading => "Still being read",
            Self::NotMinted => "None could be read or made",
            Self::Lost => "The key this computer made is gone",
            Self::Changed => "A different key replaced the one this computer made",
        }
    }
}

/// What stopped the service from reading or making its keys.
#[derive(
    Clone,
    Copy,
    Debug,
    PartialEq,
    Eq,
    Serialize,
    Deserialize,
    JsonSchema,
    IntoStaticStr,
    VariantArray,
)]
#[serde(rename_all = "camelCase")]
#[strum(serialize_all = "camelCase")]
pub enum DaemonMachineKeyCause {
    /// The keychain is locked.
    Locked,
    /// The system's credential store cannot be used now.
    Unavailable,
    /// The secrets file cannot be opened; `secretsFile` says why.
    SecretsFile,
    /// The system gave no random bytes to make the key from.
    Random,
    /// The service's database could not be read or written.
    Database,
    /// The service's record of its key is not a key.
    StoredPin,
}

/// Declares the secrets file: each protection's arm repeats the file's path, then adds its own
/// member.
macro_rules! secrets_file {
    (
        $(#[doc = $doc:literal])+
        pub enum $name:ident {
            $($(#[doc = $arm_doc:literal])+ $arm:ident { $($extra:tt)* },)+
        }
    ) => {
        $(#[doc = $doc])+
        #[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
        #[serde(
            tag = "protection",
            rename_all = "camelCase",
            rename_all_fields = "camelCase",
            deny_unknown_fields
        )]
        pub enum $name {$(
            $(#[doc = $arm_doc])+
            $arm {
                /// The file's path; only this account can read it.
                path: FilesystemPath,
                $($extra)*
            },
        )+}
    };
}

secrets_file! {
    /// The file the service keeps its secrets in, tagged by how they are protected: a sealed file
    /// by the weakest key any of them is sealed with, carrying why it cannot be opened while it
    /// cannot, and a plain file carrying why it is plain on Linux.
    pub enum DaemonSecretsFile {
        /// Each sealed by systemd's credential service with the security chip and the system key.
        SealedWithChip {
            /// Why the file cannot be opened; absent while it opens.
            #[serde(
                default,
                skip_serializing_if = "Option::is_none",
                deserialize_with = "crate::wire::present"
            )]
            #[schemars(with = "DaemonSecretsFileUnopened")]
            cannot_open: Option<DaemonSecretsFileUnopened>,
        },
        /// Each sealed by systemd's credential service with the system key alone.
        SealedWithSystemKey {
            /// Why the file cannot be opened; absent while it opens.
            #[serde(
                default,
                skip_serializing_if = "Option::is_none",
                deserialize_with = "crate::wire::present"
            )]
            #[schemars(with = "DaemonSecretsFileUnopened")]
            cannot_open: Option<DaemonSecretsFileUnopened>,
        },
        /// Kept as given.
        Plain {
            /// Why the file on Linux is plain; absent on a Mac and where the plain file is the store
            /// the daemon was given.
            #[serde(
                default,
                skip_serializing_if = "Option::is_none",
                deserialize_with = "crate::wire::present"
            )]
            #[schemars(with = "DaemonSecretsPlainReason")]
            reason: Option<DaemonSecretsPlainReason>,
        },
    }
}

/// Why the file on Linux keeps its secrets plain.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum DaemonSecretsPlainReason {
    /// systemd's credential service is absent: systemd older than 256, or no systemd.
    NoSealService,
    /// The service refused to seal at the first start, as in most containers.
    SealFailed,
    /// The service would bind each seal to the boot state, which a Secure Boot update changes.
    BootBound,
}

/// Why the sealed file cannot be opened.
#[derive(
    Clone,
    Copy,
    Debug,
    PartialEq,
    Eq,
    Serialize,
    Deserialize,
    JsonSchema,
    IntoStaticStr,
    VariantArray,
)]
#[serde(rename_all = "camelCase")]
#[strum(serialize_all = "camelCase")]
pub enum DaemonSecretsFileUnopened {
    /// systemd's credential service is not running, or cannot open the key form that sealed an
    /// item.
    SealServiceMissing,
    /// The service does not answer, or answers with a failure, or the items file cannot be read.
    SealServiceFailing,
    /// The security chip the secrets were sealed with cannot be used now.
    ChipUnavailable,
    /// The key the secrets were sealed with is gone: the chip cleared or replaced, the Secure
    /// Boot settings, the account or the machine id changed.
    KeyChanged,
}

impl DaemonSecretsFileUnopened {
    /// The next step the person can take to recover access.
    pub const fn action(self) -> &'static str {
        match self {
            Self::KeyChanged => "From another device, remove this computer, then link it again.",
            Self::ChipUnavailable => {
                "The security chip is off. Turn it on in the firmware settings."
            }
            Self::SealServiceMissing => {
                "Update the system, or relink this computer from another device."
            }
            Self::SealServiceFailing => "Secrets cannot be read right now. Restart this computer.",
        }
    }
}

pattern_text! {
    /// A stack frame's module: its file name, never its path, so no user folder leaks; it holds no
    /// `/` or `\`.
    pub struct CrashModuleFileName("^[^\\\\/]+$", max = DAEMON_STATUS_TEXT_MAX_LEN);
}

/// One frame of the crashing thread's stack: the module's file name, never its path, and the
/// offset into it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CrashStackFrame {
    /// The module's file name.
    pub module: CrashModuleFileName,
    /// The offset into it.
    pub offset: SafeInt<0>,
}

/// What a panic said: its message and the place in the source it was raised at, each stripped as
/// the rest of the report is.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CrashPanic {
    /// The panic's message, with file paths cut to their names and session ids replaced by
    /// stable hashes.
    pub message: StatusText,
    /// The source file's name and the line and column the panic was raised at.
    pub location: StatusText,
}

/// A report the service built on this machine from a crash's dump, with personal data stripped:
/// file paths cut to their names and session ids replaced by stable hashes. The dump itself never
/// leaves the machine.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct CrashReport {
    /// When it crashed.
    #[garde(dive)]
    pub crashed_at: WireInstant,
    /// The crashed process's type as the crash dump records it, such as `renderer`.
    pub process_type: StatusText,
    /// The app's version.
    pub app_version: StatusText,
    /// The service's version.
    pub service_version: StatusText,
    /// The platform.
    pub platform: StatusText,
    /// The crashing thread's stack, at most [`CRASH_REPORT_STACK_MAX_FRAMES`] frames.
    pub stack: BoundedVec<CrashStackFrame, 0, CRASH_REPORT_STACK_MAX_FRAMES>,
    /// What the panic said, on a crash the service's own panic ended.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "CrashPanic")]
    pub panic: Option<CrashPanic>,
}

/// The reports this machine keeps, newest first; kept as long as its diagnostic logs.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct DaemonCrashReportListResponse {
    /// The reports, newest first.
    #[garde(dive)]
    pub reports: Vec<CrashReport>,
}

methods! {
    /// The status read and the crash list.
    pub const DAEMON_STATUS_METHOD_DESCRIPTORS = [
        /// Reads the service's own facts.
        DaemonStatusRead = query "daemon.status.read" {
            mutating: false,
            params: EmptyPayload,
            result: DaemonStatusReadResponse,
            refusals: [],
        },
        /// Lists the crash reports this machine keeps.
        DaemonCrashReportList = query "daemon.crashReport.list" {
            mutating: false,
            params: EmptyPayload,
            result: DaemonCrashReportListResponse,
            refusals: [],
        },
    ];
}

/// The module's TypeScript face.
pub(crate) const TYPESCRIPT_MODULE: TypeScriptModule = TypeScriptModule {
    path: "daemon/status",
    doc: "`daemon.status.read`: the service's own facts in one reply, and \
          `daemon.crashReport.list`: the crash reports this machine keeps.",
    definitions: &[
        Definition::read::<DaemonProcessState>(),
        Definition::read::<DaemonProcessorReading>(),
        Definition::read::<DaemonMemoryReading>(),
        Definition::read::<DaemonRelayDevice>(),
        Definition::read::<DaemonRelayStatus>(),
        Definition::read::<DaemonWslDistributionStatus>(),
        Definition::read::<DaemonWslRollback>(),
        Definition::read::<DaemonWslDistribution>(),
        Definition::read::<DaemonSecretsPlainReason>(),
        Definition::read::<DaemonSecretsFileUnopened>(),
        Definition::read::<DaemonSecretsFile>(),
        Definition::read::<DaemonMachineKeyState>(),
        Definition::read::<DaemonMachineKeyCause>(),
        Definition::read::<DaemonMachineKey>(),
        Definition::read::<DaemonHostedAccount>(),
        Definition::read::<DaemonWorkspaceStatus>(),
        Definition::read::<DaemonStatusReadResponse>(),
        Definition::read::<CrashModuleFileName>(),
        Definition::read::<CrashStackFrame>(),
        Definition::read::<CrashPanic>(),
        Definition::read::<CrashReport>(),
        Definition::read::<DaemonCrashReportListResponse>(),
    ],
    constants: TS_CONSTANTS,
    method_tables: &[&DAEMON_STATUS_METHOD_DESCRIPTORS],
};

#[cfg(test)]
mod tests {
    use rstest::rstest;

    use super::{CrashStackFrame, DAEMON_STATUS_TEXT_MAX_LEN};

    #[rstest]
    #[case::file_name("libsidekicks.dylib".to_owned(), true)]
    #[case::posix_path("/Users/someone/app/libsidekicks.dylib".to_owned(), false)]
    #[case::windows_path("C:\\Users\\someone\\sidekicks.dll".to_owned(), false)]
    #[case::past_the_bound("a".repeat(DAEMON_STATUS_TEXT_MAX_LEN + 1), false)]
    fn a_stack_frame_names_its_module_file_never_a_path(
        #[case] module: String,
        #[case] is_accepted: bool,
    ) {
        let frame = serde_json::json!({ "module": module, "offset": 16 });
        let parsed = serde_json::from_value::<CrashStackFrame>(frame);
        assert_eq!(parsed.is_ok(), is_accepted);
    }
}
