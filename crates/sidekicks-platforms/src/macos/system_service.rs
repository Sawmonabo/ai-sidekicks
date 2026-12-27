//! The service's system service on macOS, which runs the daemon as its account while that account
//! is logged out: a property list in `/Library/LaunchDaemons` naming the account in `UserName`,
//! loaded into launchd's system domain. Writing and loading it needs root, which a run without it
//! gets from the administrator password prompt, and a run under `sudo` already has. The list
//! reaches root as text and root writes it into a folder of its own before installing it, so no
//! file the account can still change is what root installs.

use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::io::{self, Read as _};
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use sidekicks_contracts::app_identity::{APP_BUNDLE_IDENTIFIER, DAEMON_LAUNCHD_LABEL};
use sidekicks_contracts::daemon::lifecycle::SYSTEM_SERVICE_MODE;

use super::administrator_prompt::{AdministratorPromptError, SHELL_PROGRAM, run_root_step};
use super::service_registration::{
    EXIT_TIME_OUT_SECONDS, PRINT_NO_SERVICE_STATUS, SYSTEM_LIST_FOLDER, ServiceRegistration,
    is_list_turned_off, launchd_list_text, not_loaded_status, read_launchd_list, run_launchctl,
};
use crate::service_registration::{
    ServiceRegistrationError, SystemServiceInstallError, SystemServiceKickstart,
    SystemServiceOwner, SystemServiceState,
};
use crate::spawner::Spawner;
use crate::{HeldFolder, file_facts_of};

// Why this build refuses to install the system service, a cause the refusal names; `None` where
// the probes passed and the build installs it.
const SYSTEM_SERVICE_REFUSAL: Option<&str> = None;

const INSTALL_ACTION: &str = "install the system service";

// Keep the old list on its volume until launchd answers. Only a complete,
// successful step can attest to a restored selection. A signal, a lost answer
// or a changed selection leaves the caller unable to infer the result.
const SELECT_STEP: &str = r#"
list=$2
folder=${list%/*}
target=$3
not_loaded=$4
directory=$5
prior=$6
digest=$7
missing=$8
identity() {
    /usr/bin/stat -f '%d:%i:%u:%g:%Op' "$1"
}
selected_folder() {
    test ! -L "$folder" && test "$(identity "$folder")" = "$directory"
}
absent() {
    test ! -e "$list" && test ! -L "$list"
}
original() {
    selected_folder || return 1
    if test -z "$prior"; then absent; return; fi
    test ! -L "$1" && test -f "$1" && test "$(identity "$1")" = "$prior" &&
        test "$(/usr/bin/stat -f '%l' "$1")" = 1 &&
        /usr/bin/printf '%s  %s\n' "$digest" "$1" | /usr/bin/shasum -a 256 -c -s
}
unloaded() {
    /bin/launchctl print "$target" >/dev/null 2>&1
    test $? -eq "$missing"
}
ours() {
    selected_folder && test ! -L "$1" && test -f "$1" &&
        test "$(/usr/bin/stat -f '%l' "$1")" = 1 &&
        test "$(identity "$1")" = "$attempt" && /usr/bin/cmp -s "$source" "$1"
}
park() {
    selected_folder && "$2" "$list" || exit 1
    /bin/mv -n "$list" "$1" || return $?
    if ! "$2" "$1"; then
        selected_folder && absent && /bin/mv -n "$1" "$list"
        exit 1
    fi
}
unchanged() {
    original "$list" || exit 1
    /usr/bin/printf 'unchanged\t%d\t%s\tconfirmed' "$1" "$2"
    exit $?
}
original "$list" || exit 1
stage=$(/usr/bin/mktemp -d "$list.XXXXXXXX") || {
    status=$?
    test -n "$1" || exit "$status"
    unchanged "$status" "Could not prepare the system service folder."
}
source=$stage/source
previous=$stage/previous
next=$stage/next
retired=$stage/retired
stage_id=$(identity "$stage") || exit 1
cleanup() {
    selected_folder && test "$(identity "$stage")" = "$stage_id" || return 1
    /bin/rm -f "$source" "$next"
    if test ! -e "$previous" && test ! -e "$retired"; then /bin/rmdir "$stage"; fi
}
trap cleanup EXIT
"#;

const INSTALL_STEP: &str = r#"
/usr/bin/printf '%s' "$1" > "$source" &&
    /usr/bin/install -o root -g wheel -m 644 "$source" "$next" &&
    attempt=$(identity "$next") || unchanged $? "Could not prepare the system service file."
# The label can stay disabled without any list. Only an explicit disabled
# entry authorizes changing that override. Leave the default unset.
override() {
    settings=$(/bin/launchctl print-disabled system) || return 1
    test -n "$settings" || return 1
    state=default
    while read -r key arrow value extra; do
        test "$key" = "\"${target#system/}\"" || continue
        test "$state" = default && test "$arrow" = '=>' && test -z "$extra" || return 1
        case "$value" in
            disabled|true) state=disabled ;;
            enabled|false) state=enabled ;;
            *) return 1 ;;
        esac
    done <<END_SETTINGS
$settings
END_SETTINGS
    /usr/bin/printf '%s' "$state"
}
original "$list" || exit 1
prior_override=$(override) || unchanged $? "Could not check the service's launch setting."
/bin/launchctl print "$target" >/dev/null 2>&1
before=$?
test "$before" -eq 0 || test "$before" -eq "$missing" || exit 1
if test -z "$prior" && test "$before" -eq 0; then exit 1; fi
loaded=false
original "$list" || exit 1
if notice=$(/bin/launchctl bootout --wait "$target" 2>&1); then
    test -n "$prior" && test "$before" -eq 0 || exit 1
    loaded=true
else
    status=$?
    if test "$status" -ne "$not_loaded"; then
        /bin/launchctl print "$target" >/dev/null 2>&1
        test $? -eq "$before" && test "$status" -lt 126 || exit 1
        unchanged "$status" "$notice"
    fi
    test "$before" -eq "$missing" || exit 1
fi
restore() {
    test "$1" -lt 126 && unloaded && original "$list" || exit 1
    restored=true
    if "$loaded"; then
        /bin/launchctl bootstrap system "$list" >&2 || restored=false
    fi
    if test "$prior_override" = disabled; then
        original "$list" && /bin/launchctl disable "$target" >&2 || exit 1
    fi
    test "$(override)" = "$prior_override" || exit 1
    if "$loaded"; then
        "$restored" && /bin/launchctl print "$target" >/dev/null || exit 1
    else
        unloaded || exit 1
    fi
    if test -e "$retired"; then
        ours "$retired" && /bin/rm "$retired" || exit 1
    fi
    unchanged "$1" "$2"
}
original "$list" && unloaded && test "$(override)" = "$prior_override" || exit 1
if test "$prior_override" = disabled; then
    notice=$(/bin/launchctl enable "$target" 2>&1) || restore $? "$notice"
    original "$list" && unloaded || exit 1
fi
if test -n "$prior"; then
    park "$previous" original || restore $? "Could not keep the previous service file."
fi
restore_list() {
    absent && selected_folder || exit 1
    if test -n "$prior"; then
        original "$previous" && /bin/mv -n "$previous" "$list" || exit 1
    fi
    restore "$1" "$2"
}
selected_folder && absent || exit 1
if ! /bin/mv -n "$next" "$list"; then
    restore_list 1 "Could not put the system service file in place."
fi
ours "$list" && unloaded || exit 1
if notice=$(/bin/launchctl bootstrap system "$list" 2>&1); then
    ours "$list" && /bin/launchctl print "$target" >/dev/null || exit 1
    if test -n "$prior"; then
        original "$previous" && /bin/rm "$previous" || exit 1
    fi
    /usr/bin/printf 'installed\t%s' "$attempt"
else
    status=$?
    test "$status" -lt 126 && unloaded && park "$retired" ours || exit 1
    restore_list "$status" "$notice"
fi
"#;

// Recheck the original selection after the prompt, after launchd drains,
// and in the private staging directory before removing exactly that file.
const UNINSTALL_STEP: &str = r#"
test -n "$prior" && original "$list" || exit 1
/bin/launchctl bootout --wait "$target" >&2 || test $? -eq "$not_loaded" || exit 1
unloaded && park "$previous" original || exit 1
unloaded && absent && original "$previous" || exit 1
/bin/rm "$previous" && selected_folder && absent && unloaded || exit 1
/usr/bin/printf 'removed'
"#;

// The system service's property list, as this command line writes it.
#[derive(Debug, Serialize)]
#[serde(rename_all = "PascalCase")]
struct SystemServiceList {
    label: String,
    program_arguments: Vec<PathBuf>,
    user_name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    associated_bundle_identifiers: Option<Vec<String>>,
    run_at_load: bool,
    exit_time_out: u64,
}

// The keys an installed list is read for, whoever wrote it.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "PascalCase")]
struct InstalledSystemServiceList {
    label: Option<String>,
    user_name: Option<String>,
    program_arguments: Option<Vec<PathBuf>>,
    associated_bundle_identifiers: Option<Vec<String>>,
}

impl ServiceRegistration {
    /// Why this build refuses to install the system service, in plain words, because a check of
    /// what macOS withholds from it failed; `None` where this build installs it.
    pub fn system_service_refusal(&self) -> Option<&'static str> {
        SYSTEM_SERVICE_REFUSAL
    }

    /// Which account has the system service installed, read from the `UserName` of its list in
    /// `/Library/LaunchDaemons`, and for this account whether the list starts `daemon_program`,
    /// this account's service reading as [`SystemServiceOwner::ThisAccount`] when none is given;
    /// with root's rights, this account is the one that ran `sudo`. Fails when the list cannot be
    /// read or this run's account cannot be named.
    pub fn system_service_owner(
        &self,
        daemon_program: Option<&Path>,
    ) -> Result<SystemServiceOwner, ServiceRegistrationError> {
        let installed: Option<InstalledSystemServiceList> =
            read_launchd_list(&system_service_list_path())?;
        let Some(installed) = installed else {
            return Ok(SystemServiceOwner::NotInstalled);
        };
        if installed.label.as_deref() != Some(DAEMON_LAUNCHD_LABEL) {
            return Err(invalid_reply());
        }
        if installed.user_name != Some(self.account()?.name) {
            return Ok(SystemServiceOwner::OtherAccount);
        }
        let Some(daemon_program) = daemon_program else {
            return Ok(SystemServiceOwner::ThisAccount);
        };
        let installed_program = installed
            .program_arguments
            .as_ref()
            .and_then(|arguments| arguments.first());
        Ok(
            if installed_program.is_some_and(|program| program == daemon_program) {
                SystemServiceOwner::ThisAccount
            } else {
                SystemServiceOwner::ThisAccountOtherProgram
            },
        )
    }

    /// Whether the system service retained the app's attribution through takeover.
    pub(crate) fn uses_app_program(&self) -> Result<bool, ServiceRegistrationError> {
        let Some(list) =
            read_launchd_list::<InstalledSystemServiceList>(&system_service_list_path())?
        else {
            return Ok(false);
        };
        Ok(list.label.as_deref() == Some(DAEMON_LAUNCHD_LABEL)
            && list.user_name == Some(self.account()?.name)
            && list
                .associated_bundle_identifiers
                .is_some_and(|ids| ids.iter().any(|id| id == APP_BUNDLE_IDENTIFIER)))
    }

    /// The program the installed system service starts, read from its list; `None` with no list or
    /// no program named. Fails when the list cannot be read.
    pub fn system_service_program(&self) -> Result<Option<PathBuf>, ServiceRegistrationError> {
        let installed: Option<InstalledSystemServiceList> =
            read_launchd_list(&system_service_list_path())?;
        Ok(installed
            .and_then(|list| list.program_arguments)
            .and_then(|arguments| arguments.into_iter().next()))
    }

    /// Whether the person turned the system service off in Login Items, which launchd does not
    /// honor when asked to start it, so a start reads it first. Blocks on the system's answer.
    /// Fails as [`Self::is_turned_off`] fails.
    pub fn is_system_service_turned_off(&self) -> Result<bool, ServiceRegistrationError> {
        is_list_turned_off(system_service_list_path())
    }

    /// Whether launchd runs the system service, read from `launchctl print system/<label>`: running
    /// where the job's own `pid` line names its process, and not running where it names none or
    /// the job is not loaded. The printed text is no interface Apple keeps, so this is the one
    /// read of it, for a run under `sudo` that cannot reach the service itself. Fails when
    /// `launchctl` cannot start or does not confirm the job's presence or absence.
    pub fn read_system_service_state(
        &self,
    ) -> Result<SystemServiceState, ServiceRegistrationError> {
        let service_target = system_service_target();
        let answer = run_launchctl("print", [OsStr::new("print"), service_target.as_os_str()])?;
        let Some(printed) = answer.printed(&[PRINT_NO_SERVICE_STATUS])? else {
            return Ok(SystemServiceState::NotRunning);
        };
        Ok(printed_state(&String::from_utf8_lossy(&printed)))
    }

    /// Starts the system service in launchd's system domain, which needs root's rights; a running
    /// one is left running for [`SystemServiceKickstart::Start`] and ended first for
    /// [`SystemServiceKickstart::Restart`]. Fails with `launchctl kickstart`'s exit status when it
    /// refuses, as it does without root's rights or for a service that is not loaded.
    pub fn kickstart_system_service(
        &self,
        kickstart: SystemServiceKickstart,
    ) -> Result<(), ServiceRegistrationError> {
        let service_target = system_service_target();
        run_launchctl("kickstart", kickstart_arguments(kickstart, &service_target))?
            .succeeded("kickstart")
    }

    /// Installs the system service running `daemon_program` as this account while it is logged
    /// out, attributed to the app in System Settings when `is_attributed_to_app`: the list's text
    /// handed to root, which stages it privately under `/Library/LaunchDaemons`,
    /// unloads the previous service, enables a disabled label, publishes the new list and
    /// loads it into the system domain, behind the administrator password prompt unless this run
    /// has root's rights, the command started on `spawner`'s thread. A failure distinguishes
    /// a canceled or reversed attempt from one that might have installed the service.
    pub async fn install_system_service(
        &self,
        spawner: &Spawner,
        daemon_program: &Path,
        is_attributed_to_app: bool,
    ) -> Result<(), SystemServiceInstallError> {
        use SystemServiceInstallError::{Unchanged, Unresolved};

        let list = SystemServiceList {
            label: DAEMON_LAUNCHD_LABEL.to_owned(),
            program_arguments: vec![
                daemon_program.to_owned(),
                PathBuf::from(SYSTEM_SERVICE_MODE),
            ],
            user_name: self.account_name().await.map_err(Unchanged)?,
            associated_bundle_identifiers: is_attributed_to_app
                .then(|| vec![APP_BUNDLE_IDENTIFIER.to_owned()]),
            run_at_load: true,
            exit_time_out: EXIT_TIME_OUT_SECONDS,
        };
        let path = system_service_list_path();
        let list_text = OsString::from(launchd_list_text(&list).map_err(|source| {
            Unchanged(ServiceRegistrationError::Write {
                path: path.clone(),
                source,
            })
        })?);
        let original = OriginalList::read(*self, &list.user_name)
            .await
            .map_err(Unchanged)?;
        let answer = original
            .run(spawner, self.runs_as_root(), Some(&list_text))
            .await;
        let result = install_answer(answer)?;
        let current = OriginalList::read(*self, &list.user_name)
            .await
            .map_err(Unresolved)?;
        let confirmed = original.directory == current.directory
            && match &result {
                InstallReply::Unchanged(_) => {
                    original.identity == current.identity
                        && original.digest == current.digest
                        && original.turned_off_in_login_items == current.turned_off_in_login_items
                }
                InstallReply::Installed(identity) => {
                    !current.turned_off_in_login_items
                        && current.identity == *identity
                        && current.digest == list_digest(list_text.as_encoded_bytes())
                }
            };
        if !confirmed {
            return Err(Unresolved(invalid_reply()));
        }
        match result {
            InstallReply::Unchanged(failure) => Err(Unchanged(failure)),
            InstallReply::Installed(_) => Ok(()),
        }
    }

    /// Removes the system service: `launchctl bootout` of it in the system domain, which waits for
    /// the service to exit, then its list deleted, as root behind the administrator password
    /// prompt unless this run has root's rights, the command started on `spawner`'s thread. A
    /// service not loaded still has its list removed. Fail on a displaced list,
    /// uncertain reply, prompt refusal or failed removal.
    pub async fn uninstall_system_service(
        &self,
        spawner: &Spawner,
    ) -> Result<(), ServiceRegistrationError> {
        let account = self.account_name().await?;
        let original = OriginalList::read(*self, &account).await?;
        if original.identity.is_empty() {
            return Err(invalid_reply());
        }
        let answer = original.run(spawner, self.runs_as_root(), None).await?;
        if answer != "removed" {
            return Err(invalid_reply());
        }
        let current = OriginalList::read(*self, &account).await?;
        if original.directory != current.directory || !current.identity.is_empty() {
            return Err(invalid_reply());
        }
        Ok(())
    }

    async fn account_name(self) -> Result<String, ServiceRegistrationError> {
        tokio::task::spawn_blocking(move || self.account().map(|account| account.name))
            .await
            .map_err(|error| ServiceRegistrationError::Account {
                source: io::Error::other(error),
            })?
    }
}

enum InstallReply {
    Installed(OsString),
    Unchanged(ServiceRegistrationError),
}

// A successful transport may report a confirmed refusal. No other failure
// implies that root put the registration back.
fn install_answer(
    answer: Result<String, AdministratorPromptError>,
) -> Result<InstallReply, SystemServiceInstallError> {
    use SystemServiceInstallError::Unresolved;

    let answer = match answer {
        Ok(answer) => answer,
        Err(
            failure @ (AdministratorPromptError::Canceled | AdministratorPromptError::Start { .. }),
        ) => {
            return Ok(InstallReply::Unchanged(failure.into()));
        }
        Err(
            failure @ (AdministratorPromptError::Refused { .. }
            | AdministratorPromptError::AdministratorRefused { .. }),
        ) => {
            return Err(Unresolved(failure.into()));
        }
    };
    if let Some(identity) = answer.strip_prefix("installed\t") {
        return Ok(InstallReply::Installed(identity.into()));
    }
    let uncertain = || Unresolved(invalid_reply());
    let (status, message) = answer
        .strip_prefix("unchanged\t")
        .and_then(|body| body.strip_suffix("\tconfirmed"))
        .and_then(|failure| failure.split_once('\t'))
        .ok_or_else(uncertain)?;
    let number = status
        .parse::<u8>()
        .ok()
        .filter(|code| (1..126).contains(code) && status == code.to_string())
        .ok_or_else(uncertain)?;
    Ok(InstallReply::Unchanged(
        ServiceRegistrationError::AdministratorRefused {
            step: INSTALL_ACTION,
            number: number.into(),
            message: message.trim().to_owned(),
        },
    ))
}

fn invalid_reply() -> ServiceRegistrationError {
    ServiceRegistrationError::Read {
        path: system_service_list_path(),
        source: io::ErrorKind::InvalidData.into(),
    }
}

fn list_digest(contents: &[u8]) -> OsString {
    base16ct::lower::encode_string(&Sha256::digest(contents)).into()
}

// Keep both handles across the prompt so a displaced selection's inode cannot
// be reused. The root step compares both identity and contents before acting.
struct OriginalList {
    _folder: HeldFolder,
    _file: Option<File>,
    directory: OsString,
    identity: OsString,
    digest: OsString,
    turned_off_in_login_items: bool,
}

impl OriginalList {
    async fn run(
        &self,
        spawner: &Spawner,
        runs_as_root: bool,
        replacement: Option<&OsStr>,
    ) -> Result<String, AdministratorPromptError> {
        let (action, step) = match replacement {
            Some(_) => (INSTALL_ACTION, INSTALL_STEP),
            None => ("remove the system service", UNINSTALL_STEP),
        };
        let script = [SELECT_STEP, step].concat();
        let service_target = system_service_target();
        let not_loaded = not_loaded_status();
        let path = system_service_list_path();
        let missing = OsString::from(PRINT_NO_SERVICE_STATUS.to_string());
        let command = [
            OsStr::new(SHELL_PROGRAM),
            OsStr::new("-c"),
            OsStr::new(&script),
            OsStr::new("sh"),
            replacement.unwrap_or_else(|| OsStr::new("")),
            path.as_os_str(),
            &service_target,
            &not_loaded,
            &self.directory,
            &self.identity,
            &self.digest,
            &missing,
        ];
        run_root_step(spawner, action, &command, runs_as_root).await
    }

    async fn read(
        registration: ServiceRegistration,
        account: &str,
    ) -> Result<Self, ServiceRegistrationError> {
        let account = account.to_owned();
        let read_failure = |source| ServiceRegistrationError::Read {
            path: system_service_list_path(),
            source,
        };
        tokio::task::spawn_blocking(move || {
            // Login Items consent belongs to an installed list. The launchd override
            // for the label is a separate setting checked inside the root step.
            let turned_off_in_login_items = registration.is_system_service_turned_off()?;
            Self::select(
                &system_service_list_path(),
                &account,
                turned_off_in_login_items,
            )
            .map_err(read_failure)
        })
        .await
        .map_err(|error| read_failure(io::Error::other(error)))?
    }

    fn select(path: &Path, account: &str, turned_off_in_login_items: bool) -> io::Result<Self> {
        let folder = Path::new(SYSTEM_LIST_FOLDER);
        let held = HeldFolder::open_stored(Path::new("/Library"), folder)?;
        let directory = root_identity(&held.folder)?;
        let name = Path::new(path.file_name().ok_or(io::ErrorKind::InvalidInput)?);
        let Some((mut file, facts)) = held.open_isolated_file(folder, name)? else {
            return Ok(Self {
                _folder: held,
                _file: None,
                directory,
                identity: OsString::new(),
                digest: OsString::new(),
                turned_off_in_login_items,
            });
        };
        let identity = root_identity(&file)?;
        let mut contents = Vec::new();
        file.read_to_end(&mut contents)?;
        let installed: InstalledSystemServiceList = plist::from_bytes(&contents)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
        if installed.label.as_deref() != Some(DAEMON_LAUNCHD_LABEL)
            || installed.user_name.as_deref() != Some(account)
            || file_facts_of(&file)? != facts
        {
            return Err(io::ErrorKind::InvalidData.into());
        }
        held.require_named_entry(folder)?;
        crate::entry_identity::require_named_entry(path, &file)?;
        Ok(Self {
            _folder: held,
            _file: Some(file),
            directory,
            identity,
            digest: list_digest(&contents),
            turned_off_in_login_items,
        })
    }
}

fn root_identity(file: &File) -> io::Result<OsString> {
    let metadata = file.metadata()?;
    if metadata.uid() != 0 || metadata.mode() & 0o022 != 0 || !HeldFolder::has_no_file_acl(file)? {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    Ok(OsString::from(format!(
        "{}:{}:{}:{}:{:o}",
        metadata.dev(),
        metadata.ino(),
        metadata.uid(),
        metadata.gid(),
        metadata.mode()
    )))
}

// The system service's list: `/Library/LaunchDaemons/<label>.plist`.
fn system_service_list_path() -> PathBuf {
    Path::new(SYSTEM_LIST_FOLDER).join(format!("{DAEMON_LAUNCHD_LABEL}.plist"))
}

// `launchctl`'s arguments that kickstart `service_target` as `kickstart` asks: `-k` ends a running
// service first.
fn kickstart_arguments(kickstart: SystemServiceKickstart, service_target: &OsStr) -> Vec<&OsStr> {
    match kickstart {
        SystemServiceKickstart::Start => vec![OsStr::new("kickstart"), service_target],
        SystemServiceKickstart::Restart => {
            vec![OsStr::new("kickstart"), OsStr::new("-k"), service_target]
        }
    }
}

// The job's state from `launchctl print`'s text: running where the job's own `pid` line, one tab
// in, names a process, where a nested section's lines sit deeper.
fn printed_state(printed: &str) -> SystemServiceState {
    let has_process = printed.lines().any(|line| {
        line.strip_prefix("\tpid = ")
            .is_some_and(|process_id| process_id.trim().parse::<u32>().is_ok())
    });
    if has_process {
        SystemServiceState::Running
    } else {
        SystemServiceState::NotRunning
    }
}

// The system service in launchd's system domain, as `launchctl` names it.
fn system_service_target() -> OsString {
    OsString::from(format!("system/{DAEMON_LAUNCHD_LABEL}"))
}

#[cfg(test)]
mod tests {
    use std::ffi::OsStr;

    use rstest::rstest;

    use super::{kickstart_arguments, printed_state};
    use crate::service_registration::{SystemServiceKickstart, SystemServiceState};

    // Fails when a job with a process reads as not running (the start would then report a failed
    // start of a running service), or when a pid line inside a nested section, such as an
    // endpoint's, reads as the job's own process (a stopped job would read as started).
    #[rstest]
    #[case::running(
        "system/label = {\n\tactive count = 1\n\tstate = running\n\tpid = 4321\n}\n",
        SystemServiceState::Running
    )]
    #[case::stopped(
        "system/label = {\n\tstate = not running\n\tendpoints = {\n\t\tpid = 77\n\t}\n}\n",
        SystemServiceState::NotRunning
    )]
    fn only_the_job_s_own_pid_line_reads_as_running(
        #[case] printed: &str,
        #[case] expected: SystemServiceState,
    ) {
        assert_eq!(printed_state(printed), expected);
    }

    // Fails when a restart's kickstart leaves a service launchd still counts as running alone (no
    // `-k`), which the restart's stop half may leave it as, or when a start ends a running one.
    #[rstest]
    #[case::start(SystemServiceKickstart::Start, &["kickstart", "system/label"])]
    #[case::restart(SystemServiceKickstart::Restart, &["kickstart", "-k", "system/label"])]
    fn a_restart_alone_ends_a_running_service_first(
        #[case] kickstart: SystemServiceKickstart,
        #[case] expected: &[&str],
    ) {
        let arguments = kickstart_arguments(kickstart, OsStr::new("system/label"));

        assert_eq!(
            arguments,
            expected.iter().map(OsStr::new).collect::<Vec<_>>()
        );
    }
}
