//! The names of the folders and branches the daemon makes beside a real one while it works: the
//! real name with a word saying what the leftover is and 32 random hex digits, so a crash or a stop
//! partway never leaves anything under the real name, and a later pass knows what it may remove.

use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};

use sidekicks_std::random_hex::random_hex;

// The random bytes a leftover's name ends in, written as twice as many hex digits.
const LEFTOVER_SUFFIX_BYTES: usize = 16;

/// What a leftover folder is, by the word its name carries before its random suffix.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum LeftoverKind {
    /// A folder's copy in flight, or a folder renamed aside to be removed.
    Copying,
    /// Git's record of a kept tree renamed aside to be removed.
    Removing,
    /// A deleted tree being made again beside its folder before it moves in.
    Rebuilding,
}

impl LeftoverKind {
    fn infix(self) -> &'static str {
        match self {
            Self::Copying => ".copying-",
            Self::Removing => ".removing-",
            Self::Rebuilding => ".rebuilding-",
        }
    }
}

/// The leftover name beside `folder` for `kind`: its name with the kind's word and a random suffix
/// added. Fails when the system gives no random bytes.
pub(crate) fn leftover_name(
    folder: &Path,
    kind: LeftoverKind,
) -> Result<PathBuf, getrandom::Error> {
    let mut name = OsString::from(folder.as_os_str());
    name.push(kind.infix());
    name.push(random_suffix()?);
    Ok(PathBuf::from(name))
}

/// Whether `name` is a leftover of `kind` made beside a folder named `base`; with no `base`, beside
/// any folder. A name that is not UTF-8 is none.
pub(crate) fn is_leftover_name(name: &OsStr, base: Option<&str>, kind: LeftoverKind) -> bool {
    let Some(name) = name.to_str() else {
        return false;
    };
    let Some((before, suffix)) = name.rsplit_once(kind.infix()) else {
        return false;
    };
    base.is_none_or(|base| before == base) && is_random_suffix(suffix)
}

/// A leftover's random suffix: 32 lowercase hex digits. Fails when the system gives no random
/// bytes.
pub(crate) fn random_suffix() -> Result<String, getrandom::Error> {
    random_hex(LEFTOVER_SUFFIX_BYTES)
}

/// Whether `text` is exactly a suffix [`random_suffix`] writes.
pub(crate) fn is_random_suffix(text: &str) -> bool {
    text.len() == LEFTOVER_SUFFIX_BYTES * 2
        && text
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}
