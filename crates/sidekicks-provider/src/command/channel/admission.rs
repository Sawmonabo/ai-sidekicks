//! Admit a verified command helper under its own provider, even inside a PID namespace.

use std::io;

use sidekicks_platforms::{ParentProcess, PinnedProcess, ProcessClaim};
use sidekicks_std::mutex_lock::lock;
use zeroize::Zeroizing;

use super::{
    AdmittedParty, ChannelPublicKey, CommandChannel, DaemonRequest, Direction, PartyAncestry,
    PartyProgram, PartyRecord, REQUESTS_FOLDER, inspect_party, is_same_running_process,
    record_context, record_name, seal, write_record,
};

impl CommandChannel {
    /// Checks the key in the pinned helper's arguments and proves its provider ancestry.
    /// A key in a filename serves only as an address.
    pub(super) async fn admit(
        &self,
        claim: ProcessClaim,
        key: &ChannelPublicKey,
        first: &PartyRecord,
    ) -> io::Result<Option<AdmittedParty>> {
        let programs = [self.wrapper_program.clone(), self.askpass_program.clone()];
        let first_programs = programs.clone();
        let candidate = tokio::task::spawn_blocking(move || {
            let Some(process) = claim.pin()? else {
                return Ok(None);
            };
            inspect_party(&process, &first_programs)
                .map(|inspected| inspected.map(|inspected| (process, inspected)))
        })
        .await
        .map_err(io::Error::other)?;
        let Some((pinned, inspected)) = visible_process_read(candidate)? else {
            return Ok(None);
        };
        if inspected.public_key != *key {
            return Ok(None);
        }
        let provider = lock(&self.provider).clone();
        let ancestry = match provider {
            Some(provider) => visible_process_read(
                self.read_party_ancestry(pinned.clone(), provider, programs)
                    .await,
            )?,
            None => None,
        };
        let Some(PartyAncestry {
            wrapper,
            parent,
            is_nested,
        }) = ancestry
        else {
            if inspected.can_ask && matches!(first, PartyRecord::Asking {}) {
                self.answer_refused_askpass(key).await?;
            }
            return Ok(None);
        };
        Ok(Some(AdmittedParty {
            claim,
            inspected,
            last_sequence: 0,
            next_request: 0,
            is_wrapper: false,
            is_nested,
            is_asking: false,
            wrapper,
            parent,
            process: pinned,
        }))
    }

    async fn answer_refused_askpass(&self, key: &ChannelPublicKey) -> io::Result<()> {
        let answer = DaemonRequest::Answer {
            text: String::new(),
        };
        let plaintext = Zeroizing::new(serde_json::to_vec(&answer).map_err(io::Error::other)?);
        let context = record_context(Direction::ToParty, key, 1);
        let sealed = seal(&self.keys, key, &context, &plaintext)?;
        let folder = self.folder.join(REQUESTS_FOLDER);
        let name = record_name(key, 1);
        tokio::task::spawn_blocking(move || write_record(&folder, &name, &sealed))
            .await
            .map_err(io::Error::other)?
    }

    async fn read_party_ancestry(
        &self,
        mut process: PinnedProcess,
        provider: PinnedProcess,
        programs: [PartyProgram; 2],
    ) -> io::Result<Option<PartyAncestry>> {
        let mut ancestry = PartyAncestry::default();
        loop {
            let ParentProcess::Pinned(parent) = self.reader.read_parent_process(process).await?
            else {
                return Ok(None);
            };
            if parent.id() == provider.id() {
                return Ok(is_same_running_process(&parent, &provider)?.then_some(ancestry));
            }
            if parent.id() <= 1 {
                return Ok(None);
            }
            let admitted_ancestor = {
                let parties = lock(&self.parties);
                parties.by_process.get(&parent.id()).and_then(|id| {
                    let ancestor = parties.by_id.get(id)?;
                    Some((*id, ancestor.process.clone(), ancestor.is_wrapper))
                })
            };
            match admitted_ancestor {
                Some((id, ancestor, is_wrapper))
                    if is_same_running_process(&parent, &ancestor)? =>
                {
                    ancestry.is_nested = true;
                    ancestry.parent.get_or_insert(id);
                    if is_wrapper {
                        ancestry.wrapper.get_or_insert(id);
                    }
                }
                // An ancestor whose first record is not taken yet is a party all the same.
                Some(_) | None => {
                    let inspected_parent = parent.clone();
                    let parent_programs = programs.clone();
                    ancestry.is_nested |= tokio::task::spawn_blocking(move || {
                        inspect_party(&inspected_parent, &parent_programs)
                    })
                    .await
                    .map_err(io::Error::other)??
                    .is_some();
                }
            }
            process = parent;
        }
    }
}

// A process the system will not let us inspect cannot establish an admission fact.
fn visible_process_read<T>(read: io::Result<Option<T>>) -> io::Result<Option<T>> {
    match read {
        Err(error) if error.kind() == io::ErrorKind::PermissionDenied => Ok(None),
        result => result,
    }
}
