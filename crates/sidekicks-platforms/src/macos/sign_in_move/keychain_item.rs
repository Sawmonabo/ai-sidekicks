//! A sign-in's keychain item, reached only through Apple's `security` tool: read with
//! `find-generic-password -g`, created with `add-generic-password` on the tool's standard input,
//! and deleted with `delete-generic-password`. The provider reaches the item the same way, so the
//! item keeps the access list the tool's writes give it, which trusts the tool, and neither side
//! meets a prompt. A sign-in too long for the tool's input line is never written: it is never sent
//! as arguments, which every process on the machine can read.

use std::ffi::{OsStr, OsString};
use std::io;
use std::path::{Path, PathBuf};
use std::time::Instant;

use secrecy::zeroize::Zeroizing;

use super::{MoveAccess, SignInPlace};
use crate::macos::keychain_tool::printed_form::password_from_errors;
use crate::macos::keychain_tool::{Capture, ToolAnswer, ToolEnd, add_line, run_tool, tool_answer};
use crate::spawner::Spawner;
use crate::{KeychainItemRefusal, SignInMoveError};

/// A sign-in's keychain item, each call one child of the keychain tool held to the step bound.
pub(super) struct KeychainItem {
    service: String,
    account: String,
    spawner: Spawner,
    security_program: PathBuf,
    deadline: Instant,
}

impl KeychainItem {
    /// The item filed under `service` and `account`, reached through `security_program` started
    /// on `spawner`, all calls sharing one deadline.
    pub(super) fn new(
        service: &str,
        account: &str,
        spawner: &Spawner,
        security_program: &Path,
        deadline: Instant,
    ) -> Self {
        Self {
            service: service.to_owned(),
            account: account.to_owned(),
            spawner: spawner.clone(),
            security_program: security_program.to_owned(),
            deadline,
        }
    }

    /// The item's value, `None` where there is no item. Fails with the keychain's refusal, and
    /// with [`KeychainItemRefusal::Unanswered`] past the step bound, the tool ended.
    pub(super) fn read_value(&self) -> Result<Option<Zeroizing<Vec<u8>>>, KeychainItemRefusal> {
        let ended = self.run(
            &self.named_arguments("find-generic-password", &["-g"]),
            None,
            Capture::Errors,
        )?;
        match tool_answer(ended.status)? {
            ToolAnswer::Done => password_from_errors(&ended.printed)
                .map(Some)
                .ok_or_else(|| {
                    KeychainItemRefusal::Unreachable(io::Error::other(
                        "the keychain tool printed no password line",
                    ))
                }),
            ToolAnswer::NoItem => Ok(None),
        }
    }

    /// Deletes the item, answering whether there was one. Fails as [`Self::read_value`] does.
    pub(super) fn delete_value(&self) -> Result<bool, KeychainItemRefusal> {
        let ended = self.run(
            &self.named_arguments("delete-generic-password", &[]),
            None,
            Capture::Output,
        )?;
        match tool_answer(ended.status)? {
            ToolAnswer::Done => Ok(true),
            ToolAnswer::NoItem => Ok(false),
        }
    }

    // Create only. An item appearing after the read must survive, even on a retry.
    fn creation_line(&self, value: &[u8]) -> Result<Zeroizing<Vec<u8>>, SignInMoveError> {
        let mut hex_buffer = Zeroizing::new(vec![0; value.len() * 2]);
        let hex = base16ct::lower::encode_str(value, &mut hex_buffer)
            .expect("the buffer holds twice the value's bytes");
        add_line(&[], &self.service, &self.account, hex)
            .map_err(|refusal| self.refused(refusal))?
            .ok_or_else(|| SignInMoveError::TooLongForTheKeychainTool {
                service: self.service.to_owned(),
                account: self.account.to_owned(),
            })
    }

    fn write_value(&self, value: &[u8]) -> Result<(), SignInMoveError> {
        let line = self.creation_line(value)?;
        let ended = self
            .run(&[OsString::from("-i")], Some(&line), Capture::Output)
            .map_err(|refusal| self.refused(refusal))?;
        match tool_answer(ended.status).map_err(|refusal| self.refused(refusal))? {
            ToolAnswer::Done => Ok(()),
            ToolAnswer::NoItem => Err(self.refused(KeychainItemRefusal::Ended(ended.status))),
        }
    }

    // `refusal` as the move's error: past the step bound the move stops there; any other refusal
    // names the item.
    fn refused(&self, refusal: KeychainItemRefusal) -> SignInMoveError {
        match refusal {
            KeychainItemRefusal::Unanswered => SignInMoveError::Overran,
            refusal @ (KeychainItemRefusal::Locked
            | KeychainItemRefusal::NoLoginKeychain
            | KeychainItemRefusal::Ended(_)
            | KeychainItemRefusal::Unreachable(_)
            | KeychainItemRefusal::UnwritableName) => SignInMoveError::Keychain {
                service: self.service.to_owned(),
                account: self.account.to_owned(),
                refusal,
            },
        }
    }

    // `command` with the item's names, then `rest`.
    fn named_arguments(&self, command: &str, rest: &[&str]) -> Vec<OsString> {
        [command, "-a", &self.account, "-s", &self.service]
            .iter()
            .chain(rest)
            .map(OsString::from)
            .collect()
    }

    // Runs the tool with `arguments` and `line` on its standard input, or none, started on the
    // spawner and waited for on a blocking thread within the step bound; past it the tool is
    // ended and reaped before the call answers.
    fn run(
        &self,
        arguments: &[OsString],
        line: Option<&[u8]>,
        capture: Capture,
    ) -> Result<ToolEnd, KeychainItemRefusal> {
        let arguments: Vec<&OsStr> = arguments.iter().map(OsString::as_os_str).collect();
        run_tool(
            Some(&self.spawner),
            &self.security_program,
            &arguments,
            line,
            capture,
            self.deadline,
        )
    }
}

impl SignInPlace for KeychainItem {
    fn read(
        &mut self,
        access: &MoveAccess<'_>,
    ) -> Result<Option<Zeroizing<Vec<u8>>>, SignInMoveError> {
        access.check()?;
        self.read_value().map_err(|refusal| self.refused(refusal))
    }

    fn read_source(
        &mut self,
        access: &MoveAccess<'_>,
    ) -> Result<Option<Zeroizing<Vec<u8>>>, SignInMoveError> {
        let sign_in = self.read(access)?;
        if let Some(value) = &sign_in {
            // A later refusal must be able to put this item back through the same tool.
            self.creation_line(value)?;
        }
        Ok(sign_in)
    }

    fn create(&mut self, sign_in: &[u8], access: &MoveAccess<'_>) -> Result<(), SignInMoveError> {
        access.check()?;
        self.write_value(sign_in)
    }

    fn delete(&mut self, access: &MoveAccess<'_>) -> Result<(), SignInMoveError> {
        access.check()?;
        self.delete_value()
            .map(drop)
            .map_err(|refusal| self.refused(refusal))
    }

    fn describe(&self) -> String {
        format!("the keychain item {} for {}", self.service, self.account)
    }
}
