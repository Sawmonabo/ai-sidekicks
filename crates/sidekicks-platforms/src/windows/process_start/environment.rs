//! The environment block supplied when starting a Windows process.

use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::io::{self, ErrorKind};
use std::process::Command;

use crate::path::rules::PathRules;
use crate::windows::wide_text::wide_text;

/// The environment key of a native variable name, compared without case.
fn environment_name_key(name: &OsStr) -> OsString {
    name.to_str().map_or_else(
        || name.to_owned(),
        |text| {
            PathRules::Windows
                .environment_name_key(text)
                .into_owned()
                .into()
        },
    )
}

/// Inherits the current environment and applies the explicit changes on `command`.
pub(crate) fn command_environment(command: &Command) -> Vec<(OsString, OsString)> {
    let mut environment: BTreeMap<_, _> = std::env::vars_os()
        .map(|(name, value)| (environment_name_key(&name), (name, value)))
        .collect();
    for (name, value) in command.get_envs() {
        let key = environment_name_key(name);
        if let Some(value) = value {
            environment.insert(key, (name.to_owned(), value.to_owned()));
        } else {
            environment.remove(&key);
        }
    }
    environment.into_values().collect()
}

/// Finds a variable by its case-insensitive Windows name.
pub(crate) fn find_environment_value<'a>(
    environment: &'a [(OsString, OsString)],
    name: &OsStr,
) -> Option<&'a OsStr> {
    let name = environment_name_key(name);
    environment
        .iter()
        .find_map(|(key, value)| (environment_name_key(key) == name).then_some(value.as_os_str()))
}

/// The environment block: each `NAME=value`, NUL-ended, sorted by name without case as Windows
/// keeps it, then one more NUL. Names that share their environment key are one variable, as std's
/// `Command` folds them: the first spelling with the last value. A leading `=` is retained for
/// Windows entries such as per-drive working directories. Other delimiters in names, empty names,
/// and NULs fail with `InvalidInput`.
pub(crate) fn compose_environment_block(
    environment: &[(OsString, OsString)],
) -> io::Result<Vec<u16>> {
    let mut variables: BTreeMap<OsString, (&OsStr, &OsStr)> = BTreeMap::new();
    for (name, value) in environment {
        // In the WTF-8 bytes Windows text is kept in, a `=` byte is only ever `=`.
        let encoded = name.as_encoded_bytes();
        let variable = encoded.strip_prefix(b"=").unwrap_or(encoded);
        if variable.is_empty() || variable.contains(&b'=') {
            return Err(io::Error::new(
                ErrorKind::InvalidInput,
                "an environment name is empty or holds an embedded `=`",
            ));
        }
        // A name that is not UTF-8 is keyed as it stands, as a path component is compared.
        let key = environment_name_key(name);
        variables
            .entry(key)
            .and_modify(|(_, kept_value)| *kept_value = value)
            .or_insert((name, value));
    }
    let mut block = Vec::new();
    for (name, value) in variables.into_values() {
        block.extend(wide_text(name)?);
        block.push(u16::from(b'='));
        block.extend(wide_text(value)?);
        block.push(0);
    }
    if block.is_empty() {
        block.push(0);
    }
    block.push(0);
    Ok(block)
}

#[cfg(test)]
mod tests {

    use super::compose_environment_block;

    // Fails when the block keeps both spellings, which lets the child read the first value, where
    // every other start reads the last.
    #[test]
    fn a_child_environment_keeps_one_variable_per_name_without_case() {
        let environment = [
            ("Path", "first"),
            ("ONE", "1"),
            ("PATH", "last"),
            ("=C:", r"C:\work"),
        ]
        .map(|(name, value)| (name.into(), value.into()));

        let block = compose_environment_block(&environment).expect("the block is composed");

        assert_eq!(
            String::from_utf16_lossy(&block),
            "=C:=C:\\work\0ONE=1\0Path=last\0\0"
        );
    }
}
