//! A dump and its panic record stay locked until both are in place. The
//! monitor keeps the creating handle even if the dump library drops its copy.

use std::fs::File;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;

use minidumper::{LoopAction, MinidumpBinary, ServerHandler};
use sidekicks_contracts::wire::id::mint_uuid_v7;
use sidekicks_platforms::{AtomicWriteError, HeldFolder, HeldTemporary, open_file_identity};
use sidekicks_std::cleanup_failures::CleanupFailures;
use sidekicks_std::error_description::describe_error;
use sidekicks_std::mutex_lock::lock;
use sidekicks_std::standard_error::write_error_line;

use super::{
    DumpWriter, PANIC_MESSAGE_KIND, SERVICE_CONNECTED_MESSAGE_KIND, panic_record_path,
    partial_dump_name,
};

impl DumpWriter {
    fn ready(&self) -> io::Result<&HeldFolder> {
        let folder = self.dumps_folder.held()?;
        if self.is_ended.load(Ordering::Relaxed) {
            return Err(io::ErrorKind::Interrupted.into());
        }
        Ok(folder)
    }

    fn create_dump(&self) -> Result<(File, PathBuf), AtomicWriteError> {
        let mut writing = lock(&self.writing);
        if writing.is_some() {
            return Err(io::Error::from(io::ErrorKind::WouldBlock).into());
        }
        let partial =
            HeldTemporary::create_private(self.ready()?, self.dumps_folder.path(), || {
                PathBuf::from(partial_dump_name(&mint_uuid_v7().to_string()))
            })?;
        let file = match self.ready().and_then(|_| partial.file().try_clone()) {
            Ok(file) => file,
            Err(failure) => {
                return Err(AtomicWriteError {
                    failure,
                    removal_failure: self.discard(partial).err(),
                });
            }
        };
        let path = partial.path().to_owned();
        *writing = Some(partial);
        Ok((file, path))
    }

    // Only the original pair can be retired. If an ancestor moved, leave
    // the entries to the sweep after the original tree becomes reachable.
    fn discard(&self, file: HeldTemporary) -> io::Result<()> {
        if let Err(error) = self.dumps_folder.verify() {
            file.keep();
            return Err(error);
        }
        file.discard()
    }

    fn finish_dump(
        &self,
        mut partial: HeldTemporary,
        dump: MinidumpBinary,
    ) -> Result<(), CleanupFailures<io::Error>> {
        let mut record = None;
        let result = (|| {
            if dump.path != partial.path()
                || open_file_identity(&dump.file)? != open_file_identity(partial.file())?
            {
                return Err(io::Error::from(io::ErrorKind::InvalidData));
            }
            dump.file.sync_all()?;
            drop(dump);
            let finished = partial.path().with_extension("");
            partial.verify()?;
            let panic = lock(&self.panic).take();
            if let Some(contents) = panic {
                let path = panic_record_path(&finished);
                let staged = self
                    .ready()?
                    .stage_private_record(&path, &contents)
                    .map_err(io::Error::other)?;
                let staged = record.insert(staged);
                staged.publish_new_while(child_name(&path), || {
                    partial.verify()?;
                    self.ready().map(|_| ())
                })?;
            }
            partial.publish_new_while(child_name(&finished), || {
                if let Some(record) = &record {
                    record.verify()?;
                }
                self.ready().map(|_| ())
            })
        })();
        if let Err(failure) = result {
            let failures = record
                .into_iter()
                .chain([partial])
                .filter_map(|file| self.discard(file).err())
                .collect();
            return Err(CleanupFailures::new(
                failure,
                failures,
                "the crash dump's finish",
            ));
        }
        // The report pass may read the record as soon as it can lock the dump.
        if let Some(record) = record {
            record.keep();
        }
        partial.keep();
        Ok(())
    }
}

impl Drop for DumpWriter {
    fn drop(&mut self) {
        let writing = lock(&self.writing).take();
        if let Some(file) = writing
            && let Err(error) = self.discard(file)
        {
            write_error_line(&format!(
                "the interrupted crash dump could not be removed: {}",
                describe_error(&error)
            ));
        }
    }
}

impl ServerHandler for DumpWriter {
    fn create_minidump_file(&self) -> io::Result<(File, PathBuf)> {
        self.create_dump().map_err(|failure| {
            // The monitor has no log for the library's own error report.
            write_error_line(&format!(
                "the crash dump's file could not be made: {}",
                describe_error(&failure)
            ));
            io::Error::new(failure.failure.kind(), failure)
        })
    }

    fn on_minidump_created(&self, result: Result<MinidumpBinary, minidumper::Error>) -> LoopAction {
        let writing = lock(&self.writing).take();
        match result {
            Ok(dump) => {
                let Some(partial) = writing else {
                    write_error_line("the crash monitor lost the dump's creating handle");
                    return LoopAction::Exit;
                };
                if let Err(failure) = self.finish_dump(partial, dump) {
                    write_error_line(&format!(
                        "the crash dump could not be finished: {}",
                        describe_error(&failure)
                    ));
                }
            }
            Err(failure) => {
                let failures = writing
                    .into_iter()
                    .filter_map(|file| self.discard(file).err())
                    .collect();
                let failure = CleanupFailures::new(failure, failures, "the crash dump's write");
                write_error_line(&format!(
                    "the crash dump could not be written: {}",
                    describe_error(&failure)
                ));
            }
        }
        LoopAction::Exit
    }

    fn on_message(&self, kind: u32, buffer: Vec<u8>) {
        if kind == PANIC_MESSAGE_KIND {
            *lock(&self.panic) = Some(buffer);
        } else if kind == SERVICE_CONNECTED_MESSAGE_KIND {
            self.is_service_connected.store(true, Ordering::Relaxed);
        }
    }

    fn on_client_disconnected(&self, num_clients: usize) -> LoopAction {
        if num_clients == 0 && self.is_service_connected.load(Ordering::Relaxed) {
            LoopAction::Exit
        } else {
            LoopAction::Continue
        }
    }
}

fn child_name(path: &Path) -> &Path {
    Path::new(
        path.file_name()
            .expect("a generated dump or record has a name"),
    )
}
