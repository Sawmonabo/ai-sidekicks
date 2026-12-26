//! The selected credential folder stays open through move and rollback. An occupied file
//! stays open until removal, so a replacement cannot inherit the original's identity.

use std::fs::File;
use std::io;
use std::path::{Path, PathBuf};
use std::time::Instant;

use secrecy::zeroize::Zeroizing;
use subtle::ConstantTimeEq as _;

use super::{MoveAccess, SignInPlace, file_refusal, unconfirmed};
use crate::held_file::TemporaryAccess;
use crate::macos::keychain_tool::INTERACTIVE_LINE_LIMIT;
use crate::posix::private_folder::verify_private_file;
use crate::{
    AtomicWriteError, CopyLeftCause, FileFacts, HeldFolder, RegularFileChange, SignInMoveError,
};

pub(super) struct SignInFile {
    path: PathBuf,
    selected: Option<(File, FileFacts)>,
}

impl SignInFile {
    pub(super) fn new(path: &Path) -> Self {
        Self {
            path: path.to_owned(),
            selected: None,
        }
    }

    fn write_failure(&self, error: &AtomicWriteError) -> SignInMoveError {
        let refusal = SignInMoveError::Write(error.failure.kind());
        if error.removal_failure.is_some() {
            return unconfirmed(self, refusal, CopyLeftCause::WriteUnconfirmed);
        }
        refusal
    }

    fn name(&self) -> &Path {
        Path::new(self.path.file_name().expect("a sign-in file has a name"))
    }

    pub(super) fn verify_copy(&self, parent: &HeldFolder, original: &[u8]) -> io::Result<()> {
        let (file, facts) = self.selected.as_ref().ok_or(io::ErrorKind::NotFound)?;
        let bytes = self.read_verified(parent, file, *facts)?;
        if !bool::from(bytes.ct_eq(original)) {
            return Err(io::ErrorKind::InvalidData.into());
        }
        Ok(())
    }

    fn read_verified(
        &self,
        parent: &HeldFolder,
        file: &File,
        facts: FileFacts,
    ) -> io::Result<Zeroizing<Vec<u8>>> {
        self.verify(parent, file, facts)?;
        // A file larger than the tool's whole input line cannot possibly move into it.
        if facts.size > INTERACTIVE_LINE_LIMIT as u64 {
            return Err(io::ErrorKind::FileTooLarge.into());
        }
        let length = usize::try_from(facts.size).expect("a keychain line fits in memory");
        let mut bytes = Zeroizing::new(vec![0; length]);
        crate::read_exact_at(file, &mut bytes, 0)?;
        self.verify(parent, file, facts)?;
        Ok(bytes)
    }

    fn verify(&self, parent: &HeldFolder, file: &File, facts: FileFacts) -> io::Result<()> {
        let folder = self.path.parent().expect("a sign-in file has a folder");
        parent.verify_record_target(folder, self.name(), Some(file))?;
        verify_private_file(file)?;
        if crate::file_mode_of(file)? != 0o600 || crate::file_facts_of(file)? != facts {
            return Err(io::ErrorKind::InvalidData.into());
        }
        Ok(())
    }
}

impl SignInPlace for SignInFile {
    fn read(
        &mut self,
        access: &MoveAccess<'_>,
    ) -> Result<Option<Zeroizing<Vec<u8>>>, SignInMoveError> {
        access.check()?;
        let Some((file, facts)) = access
            .parent
            .open_isolated_file(access.folder, self.name())
            .map_err(file_refusal)?
        else {
            return Ok(None);
        };
        if self
            .selected
            .as_ref()
            .is_some_and(|(_, expected)| facts != *expected)
        {
            return Err(file_refusal(io::ErrorKind::InvalidData.into()));
        }
        let bytes = self
            .read_verified(&access.parent, &file, facts)
            .map_err(file_refusal)?;
        self.selected = Some((file, facts));
        Ok(Some(bytes))
    }

    fn create(&mut self, sign_in: &[u8], access: &MoveAccess<'_>) -> Result<(), SignInMoveError> {
        access.check()?;
        let file = access
            .parent
            .publish_swept_while(&self.path, sign_in, TemporaryAccess::MixedPrivate, || {
                (access.verify)(access.folder)?;
                if Instant::now() >= access.deadline {
                    return Err(io::ErrorKind::TimedOut.into());
                }
                Ok(RegularFileChange::Create)
            })
            .map_err(|error| self.write_failure(&error))?
            .expect("the sign-in check never skips creation");
        let facts = crate::file_facts_of(&file).map_err(file_refusal)?;
        self.selected = Some((file, facts));
        access.parent.flush(access.folder).map_err(file_refusal)
    }

    fn delete(&mut self, access: &MoveAccess<'_>) -> Result<(), SignInMoveError> {
        access.check()?;
        let (file, facts) = self
            .selected
            .as_ref()
            .expect("the sign-in was read before deletion");
        let removed = access
            .parent
            .remove_swept_file_while(access.folder, self.name(), file, || {
                (access.verify)(access.folder)?;
                self.verify(&access.parent, file, *facts)?;
                Ok(Instant::now() < access.deadline)
            })
            .map_err(file_refusal)?;
        if !removed {
            return Err(SignInMoveError::Overran);
        }
        self.selected = None;
        access.parent.flush(access.folder).map_err(file_refusal)
    }

    fn describe(&self) -> String {
        String::from("the sign-in file")
    }
}
