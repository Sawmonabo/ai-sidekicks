//! The config warnings one Codex service sends, which name no conversation and belong to every
//! session it holds, and the reading of its settings they are of. A process reads its settings
//! once, so a redial of the same process keeps its reading whole and tells no session a warning
//! again, and the service sends its warnings again to a connection to a new process, a new reading,
//! whose warnings each session hears once more. Within one reading each warning is kept by its
//! content with the sessions already told it, so an attach tells a session only what it has not
//! heard.

use std::collections::{HashMap, HashSet};

use serde_json::value::RawValue;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_platforms::ProcessRecord;

/// One service's reading of its settings: the process it is of, its config warnings and the
/// sessions each was delivered to.
#[derive(Debug, Default)]
pub(crate) struct CodexConfigWarnings {
    /// The process the reading is of, `None` before the first connection or where the system could
    /// not read its record.
    reading_process: Option<ProcessRecord>,
    /// The current reading's warnings, keyed by their JSON text, in arrival order.
    current: Vec<(String, Box<RawValue>)>,
    /// The sessions told each warning on the current reading, by its JSON text.
    told_by_warning: HashMap<String, HashSet<SessionId>>,
}

impl CodexConfigWarnings {
    /// Starts a connection to `process`: a redial of the process the reading is of keeps it whole,
    /// and any other, an unread one included, begins a new reading, whose warnings the service
    /// sends again. Answers whether a new reading began.
    pub(crate) fn start_connection(&mut self, process: Option<ProcessRecord>) -> bool {
        if process.is_some() && process == self.reading_process {
            return false;
        }
        self.reading_process = process;
        self.current.clear();
        self.told_by_warning.clear();
        true
    }

    /// Records a warning the service just sent and answers the sessions among `session_ids` that
    /// have not been told it, marking them told.
    pub(crate) fn record_warning(
        &mut self,
        params: Box<RawValue>,
        session_ids: &[SessionId],
    ) -> Vec<SessionId> {
        let key = params.get().to_owned();
        let told = self.told_by_warning.entry(key.clone()).or_default();
        let owed: Vec<SessionId> = session_ids
            .iter()
            .filter(|session_id| !told.contains(*session_id))
            .copied()
            .collect();
        told.extend(owed.iter().copied());
        // A warning sent again keeps its place and takes the newest params, as a map entry does.
        match self
            .current
            .iter_mut()
            .find(|(current_key, _)| *current_key == key)
        {
            Some((_, current_params)) => *current_params = params,
            None => self.current.push((key, params)),
        }
        owed
    }

    /// The current warnings a session that attaches has not been told, in arrival order, marking
    /// it told of each.
    pub(crate) fn attach(&mut self, session_id: SessionId) -> Vec<Box<RawValue>> {
        let mut owed = Vec::new();
        for (key, params) in &self.current {
            let told = self.told_by_warning.entry(key.clone()).or_default();
            if told.insert(session_id) {
                owed.push(params.clone());
            }
        }
        owed
    }

    /// Forgets a closed session, so a later session under its id hears every warning again.
    pub(crate) fn forget_session(&mut self, session_id: &SessionId) {
        for told in self.told_by_warning.values_mut() {
            told.remove(session_id);
        }
    }
}
