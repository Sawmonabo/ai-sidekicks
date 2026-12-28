//! Session tools and the send hook resolve names against the same live directory.
//! A provider id joins two listings only inside the original home and execution place.

use std::collections::HashMap;
use std::path::PathBuf;

use sidekicks_agent::tools::session::SessionReference;
use sidekicks_agent::tools::session::errors::{SharedNameHolder, shared_name};
use sidekicks_contracts::place::WslPlace;
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_provider::driver::registry::ProviderRegistry;
use sidekicks_provider::driver::session_messages::{
    conversation_reference, no_session_named, target_unread_reason,
};
use sidekicks_provider::runtime_binding::store::RuntimeBinding;

use super::{
    CallerReference, NO_PROJECT, SessionDirectoryEntry, THIS_SESSION, UnreadTerminalSessions,
    caller_unlisted,
};

/// Both prevent delivery. A conflict also prevents resolving the reference.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum OwnershipIssue {
    Unverified,
    Conflicting,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(super) struct ConversationHome {
    pub(super) provider: ProviderId,
    pub(super) place: Option<WslPlace>,
    pub(super) folder: PathBuf,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Conversation {
    pub(super) reference: SessionId,
    native: String,
    terminal_name: Option<String>,
}

impl Conversation {
    pub(super) fn new(reference: SessionId, native: String) -> Self {
        Self {
            reference,
            native,
            terminal_name: None,
        }
    }

    pub(super) fn of_binding(
        providers: &ProviderRegistry,
        binding: &RuntimeBinding,
        place: Option<&WslPlace>,
    ) -> Option<(Self, ConversationHome)> {
        let native = binding.resume_handle.as_ref()?;
        let home = providers
            .lookup(&binding.provider_name)
            .ok()?
            .conversation_home(binding)?;
        let reference = conversation_reference(&binding.provider_name, place, &home, native);
        Some((
            Self::new(reference, native.clone()),
            ConversationHome {
                provider: binding.provider_name.clone(),
                place: place.cloned(),
                folder: home,
            },
        ))
    }
}

// Hosted rows precede the terminal listings. Keep the app's name, project, links and log.
// A duplicate claim of either kind cannot choose the live recipient.
pub(super) fn join_conversations(
    entries: Vec<SessionDirectoryEntry>,
) -> Vec<SessionDirectoryEntry> {
    let mut owners = HashMap::<SessionId, usize>::new();
    let mut joined: Vec<SessionDirectoryEntry> = Vec::with_capacity(entries.len());
    for entry in entries {
        if let Some(conversation) = &entry.conversation {
            if let Some(index) = owners.get(&conversation.reference) {
                let owner = &mut joined[*index];
                if owner.origin.is_typed_in_terminal() || entry.has_record {
                    owner.ownership_issue = Some(OwnershipIssue::Conflicting);
                    continue;
                }
                if owner.name.is_none() {
                    owner.name = entry.name;
                } else if let Some(identity) = &mut owner.conversation {
                    identity.terminal_name = entry.name;
                }
                owner.ownership_issue = owner.ownership_issue.or(entry.ownership_issue);
                owner.origin = entry.origin;
                owner.folder = entry.folder;
                continue;
            }
            owners.insert(conversation.reference, joined.len());
        }
        joined.push(entry);
    }
    joined
}

impl SessionDirectoryEntry {
    /// A stored caller or recipient must match a verified app or provider reference.
    pub(crate) fn identifies(&self, id: &SessionId) -> bool {
        (self.has_record && self.id == id.text().as_str())
            || self
                .conversation
                .as_ref()
                .is_some_and(|conversation| conversation.reference == *id)
    }

    /// Conversation selected before asynchronous operations such as file staging.
    pub(crate) fn reference(&self) -> Option<SessionId> {
        self.conversation
            .as_ref()
            .map(|conversation| conversation.reference)
    }

    /// Pair a verified route with the provider's id for a later read from its original home.
    pub(crate) fn native_id(&self) -> Option<&str> {
        self.recipient()?;
        self.conversation
            .as_ref()
            .map(|entry| entry.native.as_str())
    }

    /// Where a message can be sent now, which may differ from the app's saved session id.
    pub(crate) fn recipient(&self) -> Option<SessionId> {
        if self.ownership_issue.is_some() {
            return None;
        }
        if self.origin.is_typed_in_terminal() {
            return self.reference();
        }
        SessionId::new(&self.id).ok()
    }

    pub(super) fn matches_id(&self, reference: &str) -> bool {
        self.id == reference
            || self.conversation.as_ref().is_some_and(|conversation| {
                conversation.native == reference
                    || conversation.reference.text().as_str() == reference
            })
    }

    pub(super) fn matches_name(&self, reference: &str) -> bool {
        self.name.as_deref() == Some(reference)
            || self.conversation.as_ref().is_some_and(|conversation| {
                conversation.terminal_name.as_deref() == Some(reference)
            })
    }
}

impl CallerReference {
    /// Only tools that reserve "this" bypass ordinary directory matching.
    pub(crate) fn names_caller(self, reference: &str) -> bool {
        matches!(self, Self::ThisNamesCaller) && reference == THIS_SESSION
    }
}

/// A partial directory can prove a displayed id, but cannot establish that
/// a name, terminal alias or provider-native id is unique.
pub(super) fn require_unique_reference(
    complete: bool,
    displayed_id: bool,
) -> Result<(), &'static str> {
    if complete || displayed_id {
        Ok(())
    } else {
        Err("Some sessions could not be listed. Use the id from session_list.")
    }
}

/// Resolve a caller rule and both forms of id before considering a name. No choice
/// between multiple records can depend on the order in which providers answered.
pub(crate) fn resolve_session_reference<'directory>(
    entries: &'directory [SessionDirectoryEntry],
    unread: &[UnreadTerminalSessions],
    caller: &SessionId,
    reference: &SessionReference,
    policy: CallerReference,
) -> Result<&'directory SessionDirectoryEntry, String> {
    let reference = reference.as_str();
    if let CallerReference::Refused(refusal) = policy
        && reference == caller.text().as_str()
    {
        return Err(refusal(
            entries
                .iter()
                .find(|entry| entry.identifies(caller))
                .map_or(THIS_SESSION, SessionDirectoryEntry::label),
        ));
    }
    let this = policy.names_caller(reference);
    let mut matches: Vec<_> = entries
        .iter()
        .filter(|entry| {
            if this {
                entry.identifies(caller)
            } else {
                entry.matches_id(reference)
            }
        })
        .collect();
    if matches.is_empty() {
        if this {
            return Err(caller_unlisted());
        }
        matches.extend(entries.iter().filter(|entry| entry.matches_name(reference)));
    }
    match matches.as_slice() {
        [only] => {
            if !this {
                require_unique_reference(unread.is_empty(), only.id == reference)?;
            }
            if only.ownership_issue == Some(OwnershipIssue::Conflicting) {
                return Err("More than one process or session claims this conversation.".into());
            }
            if let CallerReference::Refused(refusal) = policy
                && only.identifies(caller)
            {
                return Err(refusal(only.label()));
            }
            Ok(only)
        }
        [] if unread.is_empty() && SessionId::new(reference).is_ok() => {
            Err("That session could not be found.".into())
        }
        [] if unread.is_empty() => Err(no_session_named(reference)),
        [] => {
            let causes: Vec<&str> = unread.iter().map(|unread| unread.cause.as_str()).collect();
            Err(target_unread_reason(&causes.join(", and ")))
        }
        several => {
            let holders: Vec<SharedNameHolder<'_>> = several
                .iter()
                .map(|entry| SharedNameHolder {
                    name: reference,
                    id: &entry.id,
                    project: entry.project.as_deref().unwrap_or(NO_PROJECT),
                })
                .collect();
            Err(shared_name(reference, &holders))
        }
    }
}
