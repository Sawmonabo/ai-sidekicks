//! Where the daemon keeps each session's inbox, and its own, so Claude Code answers them: a socket
//! in Claude Code's default socket folder of each place, or a named pipe on native Windows. Claude
//! Code sends receipts, idle notices and artifact replies only to a socket in one of its default
//! folders whose name is shaped like its own, or to a pipe named `cc-msg-<32 hex>`. The driver
//! answers them over the places the daemon's start registers.

use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock, Weak};

use futures::stream::BoxStream;
use sha2::{Digest as _, Sha256};
use sidekicks_contracts::free_form_string::FilesystemPath;
use sidekicks_contracts::place::Place;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_platforms::create_missing_private_folders;
use sidekicks_provider::driver::ports::SessionPlace;
use sidekicks_provider::port::session_inbox_address::{BoundInboxes, SessionInboxAddresser};
use sidekicks_std::port_registration::PortRegistration;
use sidekicks_workspace::wsl::native_place;

use super::binding::AddressChanges;
use super::distribution::DistributionInboxes;
use super::listener::ClaudeSessionInboxes;

/// The variable Claude Code puts its socket folder under when it is set and not empty.
const RUNTIME_FOLDER_VARIABLE: &str = "XDG_RUNTIME_DIR";

/// The folder Claude Code puts its socket folder under where no runtime folder is set.
const TEMPORARY_FOLDER: &str = "/tmp";

/// Claude Code's socket folder, under the runtime folder or `/tmp`.
const SOCKET_FOLDER_NAME: &str = "cc-socks";

/// Claude Code's socket folder where the place's environment names no runtime folder, which is
/// also the answer for a place the daemon's start did not list.
const DEFAULT_SOCKET_FOLDER: &str = "/tmp/cc-socks";

/// The default socket folder macOS shows `/tmp` as, which Claude Code also answers into.
const PRIVATE_TEMPORARY_SOCKET_FOLDER: &str = "/private/tmp/cc-socks";

/// The named-pipe namespace and the name prefix Claude Code accepts a sender pipe under.
const WINDOWS_PIPE_PREFIX: &str = r"\\.\pipe\cc-msg-";

/// Bytes written as hex after a pipe name's prefix.
const PIPE_NAME_BYTES: usize = 16;

/// What a session inbox's name is derived from, before the session id.
const SESSION_INBOX_PURPOSE: &str = "session-inbox:";

/// What the daemon's own inbox name is derived from, before the place.
const DAEMON_INBOX_PURPOSE: &str = "daemon-inbox:";

/// The letters an inbox name starts with.
const NAME_FIRST_LETTERS: [char; 6] = ['a', 'b', 'c', 'd', 'e', 'f'];

/// The digits that follow a socket name's first letter: lowercase hex.
const NAME_DIGITS: &[u8; 16] = b"0123456789abcdef";

/// How many characters a socket name holds before its suffix: its letter and fifteen digits.
const NAME_STEM_LENGTH: usize = 16;

/// The suffix of every socket name the daemon mints.
const SOCKET_SUFFIX: &str = ".sock";

/// Paths for binding a listener or recognizing a reserved destination. Only a bound
/// listener can supply an address to a sender.
pub(crate) trait InboxPaths: Send + Sync {
    /// Listener changes observed by readers of these paths.
    fn changes(&self) -> &AddressChanges;

    /// The socket name to attempt in the local system.
    fn native_path(&self, session: Option<&SessionId>) -> FilesystemPath;
}

/// Claude Code's inbox addresses use its socket folder for POSIX places and pipes on Windows.
pub(crate) struct ClaudeRegisteredPlacesAddresser {
    places: Arc<PortRegistration<Arc<[SessionPlace]>>>,
    changes: AddressChanges,
    native: OnceLock<Weak<ClaudeSessionInboxes>>,
    /// The running distributions that have bound session inboxes.
    pub(crate) distributions: Option<Arc<DistributionInboxes>>,
}

impl ClaudeRegisteredPlacesAddresser {
    /// Each address uses the current login environment for the registered place.
    pub(crate) fn new(
        places: Arc<PortRegistration<Arc<[SessionPlace]>>>,
        distributions: Option<Arc<DistributionInboxes>>,
    ) -> Self {
        Self {
            places,
            changes: AddressChanges::default(),
            native: OnceLock::new(),
            distributions,
        }
    }

    /// Publish only the root driver's listeners, without keeping that driver alive.
    pub(super) fn follow(&self, inboxes: &Arc<ClaudeSessionInboxes>) {
        self.native.get_or_init(|| Arc::downgrade(inboxes));
    }
}

impl InboxPaths for ClaudeRegisteredPlacesAddresser {
    fn changes(&self) -> &AddressChanges {
        &self.changes
    }

    fn native_path(&self, session: Option<&SessionId>) -> FilesystemPath {
        let native = native_place();
        let place = native.as_ref();
        let address = match place {
            Some(Place::Windows(_)) => pipe_name(&address_digest(session, place)),
            None | Some(Place::Wsl(_)) => {
                let folder = self
                    .places
                    .port()
                    .and_then(|places| places.iter().find(|listed| listed.place.as_ref() == place))
                    .and_then(|listed| {
                        listed
                            .user_id
                            .map(|id| socket_folder(&listed.login_shell.snapshot(), id))
                    })
                    .unwrap_or_else(|| DEFAULT_SOCKET_FOLDER.to_owned());
                format!("{folder}/{}", socket_name(session, place))
            }
        };
        FilesystemPath::new(address).expect("an inbox address is short and holds no NUL")
    }
}

impl SessionInboxAddresser for ClaudeRegisteredPlacesAddresser {
    fn bound_inboxes(&self, session_id: &SessionId) -> BoundInboxes {
        let mut bound = BoundInboxes {
            native: self
                .native
                .get()
                .and_then(Weak::upgrade)
                .and_then(|host| host.native_inbox(session_id)),
            ..BoundInboxes::default()
        };
        if let Some(distributions) = &self.distributions {
            distributions.read_inboxes(session_id, &mut bound);
        }
        bound
    }

    fn address_changes(&self, session_id: SessionId) -> BoxStream<'static, ()> {
        self.changes.follow(session_id)
    }
}

fn address_digest(session: Option<&SessionId>, place: Option<&Place>) -> [u8; 32] {
    let purpose = match session {
        Some(id) => format!("{SESSION_INBOX_PURPOSE}{}", id.text().as_str()),
        None => {
            let key = serde_json::to_string(&place).expect("a place serializes");
            format!("{DAEMON_INBOX_PURPOSE}{key}")
        }
    };
    Sha256::digest(purpose).into()
}

/// The stable filename for this session, or for the daemon in the given place.
pub(super) fn socket_name(session: Option<&SessionId>, place: Option<&Place>) -> String {
    name_from_bytes(&address_digest(session, place))
}

/// Mints a process inbox beside the session's or in the local pipe namespace. Fails if the
/// random source or the socket folder is unavailable.
pub(super) fn fresh_process_socket(folder: &Path) -> io::Result<PathBuf> {
    let mut seed = [0_u8; PIPE_NAME_BYTES];
    getrandom::fill(&mut seed).map_err(io::Error::other)?;
    if matches!(native_place(), Some(Place::Windows(_))) {
        return Ok(PathBuf::from(pipe_name(&seed)));
    }
    create_missing_private_folders(folder)?;
    Ok(folder.join(name_from_bytes(&seed)))
}

fn pipe_name(digest: &[u8]) -> String {
    format!(
        "{WINDOWS_PIPE_PREFIX}{}",
        base16ct::lower::encode_string(&digest[..PIPE_NAME_BYTES])
    )
}

/// A peer can receive replies on a Claude Code inbox, never on an unrelated local pipe.
pub(super) fn is_inbox_pipe(pipe: &Path) -> bool {
    pipe.to_str()
        .and_then(|path| path.strip_prefix(WINDOWS_PIPE_PREFIX))
        .is_some_and(|name| {
            name.len() == 2 * PIPE_NAME_BYTES && name.bytes().all(|byte| byte.is_ascii_hexdigit())
        })
}

/// Whether `name` is shaped as the daemon names an inbox or a process's socket: a letter `a`–`f`,
/// fifteen lowercase hex digits and `.sock`.
pub(crate) fn is_inbox_socket_name(name: &str) -> bool {
    name.strip_suffix(SOCKET_SUFFIX).is_some_and(|stem| {
        stem.len() == NAME_STEM_LENGTH
            && stem.starts_with(NAME_FIRST_LETTERS)
            && stem.bytes().all(|byte| NAME_DIGITS.contains(&byte))
    })
}

/// `<16 lowercase hex>.sock` from `digest`: a letter `a`–`f` from its first byte, then the hex of
/// the next eight bytes less its last digit.
fn name_from_bytes(digest: &[u8]) -> String {
    let first = NAME_FIRST_LETTERS[usize::from(digest[0]) % NAME_FIRST_LETTERS.len()];
    let mut rest = base16ct::lower::encode_string(&digest[1..9]);
    rest.truncate(NAME_STEM_LENGTH - 1);
    format!("{first}{rest}{SOCKET_SUFFIX}")
}

/// Claude Code's default socket folder in one place: its runtime folder (else `/tmp`) plus
/// `/cc-socks`, kept only where Claude Code answers into it, else `/tmp/cc-socks-<user id>`. The
/// folder is compared as text and never resolved through links, as Claude Code compares it.
pub(super) fn socket_folder(environment: &[(String, String)], user_id: u32) -> String {
    let base = environment
        .iter()
        .find(|(name, value)| name == RUNTIME_FOLDER_VARIABLE && !value.is_empty())
        .map_or(TEMPORARY_FOLDER, |(_, value)| value.as_str());
    let base = match base.trim_end_matches('/') {
        "" => "/",
        trimmed => trimmed,
    };
    let candidate = format!("{base}/{SOCKET_FOLDER_NAME}");
    if is_socket_folder(&candidate, user_id) {
        return candidate;
    }
    format!("{DEFAULT_SOCKET_FOLDER}-{user_id}")
}

fn is_socket_folder(folder: &str, user: u32) -> bool {
    folder == DEFAULT_SOCKET_FOLDER
        || folder == PRIVATE_TEMPORARY_SOCKET_FOLDER
        || folder == format!("/run/user/{user}/{SOCKET_FOLDER_NAME}")
}

/// A socket the distribution may open on behalf of a peer, within its own inbox folders.
pub(super) fn is_peer_socket(path: &Path) -> bool {
    let Some(user) = sidekicks_platforms::current_user_id() else {
        return false;
    };
    let Some(folder) = path.parent().and_then(Path::to_str) else {
        return false;
    };
    path.file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.ends_with(SOCKET_SUFFIX))
        && (is_socket_folder(folder, user) || folder == format!("{DEFAULT_SOCKET_FOLDER}-{user}"))
}
