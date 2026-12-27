//! Session tools display other computers beside local entries, but never make
//! another computer's row a writer or an alias for a local conversation.

use sidekicks_agent::tools::session::SessionReference;
use sidekicks_agent::tools::session::errors::{SharedNameHolder, shared_name};
use sidekicks_contracts::machine::id::MachineId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::session::peer::{PeerTarget, ReportedSession};

use super::identity::require_unique_reference;
use super::{NO_PROJECT, SessionDirectoryEntry, SessionDirectoryListing};

impl SessionDirectoryEntry {
    /// The owner may change between the terminal and desktop within one
    /// conversation, but an unverified or conflicting writer cannot be offered.
    pub(crate) fn peer_target(&self) -> Option<PeerTarget> {
        self.recipient()?;
        Some(PeerTarget {
            session_id: SessionId::new(&self.id).ok()?,
            conversation: self.reference(),
        })
    }
}

impl SessionDirectoryListing {
    /// A peer can only use a previously selected exact identity. Neither
    /// the machine's name nor a provider's bare session id is a fallback.
    pub(crate) fn selected(&self, target: PeerTarget) -> Option<&SessionDirectoryEntry> {
        let mut selected = self
            .entries
            .iter()
            .filter(|entry| entry.peer_target() == Some(target));
        let entry = selected.next()?;
        selected.next().is_none().then_some(entry)
    }

    /// Match local ids and aliases before names, exactly like the local resolver.
    /// On a collision print all eligible ids rather than preferring one computer.
    pub(crate) fn reported<'a, T: Copy>(
        &self,
        reference: &SessionReference,
        sessions: impl Iterator<Item = T> + Clone,
        report: impl Fn(T) -> &'a ReportedSession,
        complete: bool,
    ) -> Result<Option<T>, String> {
        let text = reference.as_str();
        let by_id = self.entries.iter().any(|entry| entry.matches_id(text))
            || sessions
                .clone()
                .any(|session| report(session).line.id == text);
        let mut matches = sessions
            .filter(|session| {
                let row = report(*session);
                if by_id {
                    row.line.id == text
                } else {
                    row.route_name.as_deref() == Some(text)
                }
            })
            .peekable();
        let choice = matches.peek().copied();
        let complete = complete && self.unread.is_empty();
        if choice.is_none() && complete {
            return Ok(None);
        }
        let mut holders: Vec<_> = self
            .entries
            .iter()
            .filter(|entry| {
                if by_id {
                    entry.matches_id(text)
                } else {
                    entry.matches_name(text)
                }
            })
            .map(|entry| SharedNameHolder {
                name: text,
                id: &entry.id,
                project: entry.project.as_deref().unwrap_or(NO_PROJECT),
            })
            .collect();
        holders.extend(matches.map(|entry| {
            let row = &report(entry).line;
            SharedNameHolder {
                name: text,
                id: &row.id,
                project: row.project.as_deref().unwrap_or(NO_PROJECT),
            }
        }));
        if holders.len() > 1 {
            return Err(shared_name(text, &holders));
        }
        require_unique_reference(complete, holders.first().is_some_and(|row| row.id == text))?;
        Ok(choice)
    }
}

/// The same session id on a different machine or after a key replacement is
/// a distinct reference. Keep provider-native ids private on the owning machine.
pub(crate) fn scoped_id(machine: &MachineId, key: [u8; 32], session: SessionId) -> SessionId {
    let mut hash = blake3::Hasher::new();
    hash.update(b"sidekicks.session.peer\0");
    hash.update(machine.as_str().as_bytes());
    hash.update(&key);
    hash.update(uuid::Uuid::from(session).as_bytes());
    let mut bytes = [0; 16];
    hash.finalize_xof().fill(&mut bytes);
    SessionId::try_from(uuid::Builder::from_custom_bytes(bytes).into_uuid())
        .expect("a custom UUID identifies a conversation")
}
