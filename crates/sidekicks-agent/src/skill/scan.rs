//! Provider-specific tool and skill references in every text file of a folder.

use std::collections::{BTreeMap, BTreeSet};
use std::io::{Seek, SeekFrom};

use aho_corasick::{AhoCorasick, MatchKind};
use sidekicks_contracts::agent::definition::AgentDefinitionOrigin;
use sidekicks_contracts::free_form_string::FilesystemPath;
use sidekicks_contracts::skill::{
    SkillFileChange, SkillListEntry, SkillScanFinding, SkillScanRequest, SkillScanResponse,
    SkillScanTool, SkillWriteRefusedReason,
};
use sidekicks_contracts::wire::text::{FreeFormText, compose_sentence_case_words};
use sidekicks_ipc::registry::HandlerError;
use sidekicks_provider::driver::ProviderDescriptor;
use tokio::sync::Semaphore;

use super::SkillLibrary;
use super::folder::{CHUNK_BYTES, ENTRY, checked_file, read_chunks};
use super::name::over_limit;
use super::refusal::{internal, missing, unreadable, write_refused};
use super::save::edited_entry;
use crate::wsl::{self, Descriptors, Work};

impl SkillLibrary {
    /// Computes the warnings for a widening. No result or choice is written.
    pub async fn scan(&self, request: SkillScanRequest) -> Result<SkillScanResponse, HandlerError> {
        self.providers.descriptor(&request.provider)?;
        let snapshot = self.list();
        let entry = snapshot
            .skills
            .iter()
            .find(|skill| skill.skill_id == request.skill_id && !skill.orphaned)
            .ok_or_else(missing)?;
        if entry.folder_revision != request.expected_revision {
            return Err(write_refused(SkillWriteRefusedReason::FolderChanged));
        }
        let mut calls = BTreeSet::new();
        for other in &self.descriptors {
            let provider = other.provider_id();
            if provider == request.provider {
                continue;
            }
            for skill in snapshot.skills.iter().filter(|skill| {
                !skill.orphaned
                    && (skill.place == entry.place
                        || (skill.project_id.is_none()
                            && skill.origin == AgentDefinitionOrigin::Ours))
                    && (skill.project_id.is_none() || skill.project_id == entry.project_id)
            }) {
                calls.insert(format!("{}{}", other.skill_call_sigil, skill.name.as_str()));
                if let Some(form) = skill
                    .call_forms
                    .as_slice()
                    .iter()
                    .find(|form| form.provider == provider)
                {
                    calls.insert(form.call_form.as_str().to_owned());
                }
            }
        }
        wsl::execute(
            &self.spawner,
            entry.place.as_ref(),
            self.descriptors.clone(),
            Scan {
                entry: entry.clone(),
                calls,
                request,
            },
        )
        .await
    }
}

/// The selected skill, draft edits and call forms to check against a target provider.
#[derive(serde::Serialize, serde::Deserialize)]
pub(crate) struct Scan {
    request: SkillScanRequest,
    entry: SkillListEntry,
    calls: BTreeSet<String>,
}

impl Work for Scan {
    const KIND: wsl::Kind = wsl::Kind::Scan;
    type Output = SkillScanResponse;
    async fn run(self, providers: Descriptors) -> Result<Self::Output, HandlerError> {
        // Bound concurrent matchers and whole-folder streaming buffers on the owning disk.
        // A canceled request may leave a blocking read finishing its current folder.
        static SCANS: Semaphore = Semaphore::const_new(2);
        let Self {
            entry,
            calls,
            request,
        } = self;
        let target = providers
            .iter()
            .copied()
            .find(|p| p.provider_id() == request.provider)
            .ok_or_else(|| internal("Missing provider for skill scan"))?;
        let mut vocabulary = Vec::new();
        let mut findings = Vec::new();
        if let Some(details) = over_limit(entry.name.as_str(), &request.provider, target) {
            findings.push(SkillScanFinding::NameTooLong(details));
        }
        for other in providers {
            let provider = &other.provider_id();
            if provider == &request.provider {
                continue;
            }

            for &(tool, word) in other.built_in_tools {
                if !target.built_in_tools.iter().any(|(own, _)| *own == tool) {
                    vocabulary.push((tool.to_owned(), Some(word)));
                }
            }
        }
        vocabulary.extend(calls.into_iter().map(|call| (call, None)));
        let permit = SCANS.acquire().await.map_err(internal)?;
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            if !vocabulary.is_empty() {
                let matcher = AhoCorasick::builder()
                    .match_kind(MatchKind::LeftmostLongest)
                    .build(vocabulary.iter().map(|(word, _)| word))
                    .map_err(internal)?;
                scan_files(
                    &entry,
                    &request,
                    target,
                    &vocabulary,
                    &matcher,
                    &mut findings,
                );
            }
            Ok(SkillScanResponse { findings })
        })
        .await
        .map_err(internal)?
    }
}

enum Source<'a> {
    Listed(&'a FilesystemPath),
    Edited(&'a str),
}

impl Source<'_> {
    fn read(
        &self,
        entry: &SkillListEntry,
        request: &SkillScanRequest,
        mut consume: impl FnMut(&str),
    ) -> Result<(), HandlerError> {
        let mut text = |mut bytes: &str| {
            while bytes.len() > CHUNK_BYTES {
                let (chunk, rest) = bytes.split_at(bytes.floor_char_boundary(CHUNK_BYTES));
                consume(chunk);
                bytes = rest;
            }
            consume(bytes);
        };
        match self {
            Self::Edited(content) => {
                text(content);
                Ok(())
            }
            Self::Listed(path) => {
                let mut input = checked_file(SkillLibrary::folder(entry), path.as_str())?;
                if path.as_str() == ENTRY
                    && (request.description.is_some() || request.body.is_some())
                {
                    let (prefix, keep_body_at) = edited_entry(
                        &mut input,
                        None,
                        request.description.as_deref(),
                        request.body.as_deref(),
                    )?;
                    text(&prefix);
                    let Some(offset) = keep_body_at else {
                        return Ok(());
                    };
                    input.seek(SeekFrom::Start(offset)).map_err(|error| {
                        tracing::debug!(
                            error = &error as &(dyn std::error::Error + 'static),
                            "Could not seek to the retained skill body"
                        );
                        unreadable()
                    })?;
                }
                read_chunks(input, consume)
            }
        }
    }
}

fn scan_files(
    entry: &SkillListEntry,
    request: &SkillScanRequest,
    target: &ProviderDescriptor,
    vocabulary: &[(String, Option<&str>)],
    matcher: &AhoCorasick,
    findings: &mut Vec<SkillScanFinding>,
) {
    // Draft paths label findings. Only an original, listed path may select bytes on disk.
    let mut files = BTreeMap::new();
    for file in entry.files.iter().filter(|file| file.readable) {
        files.insert(&file.path, Source::Listed(&file.path));
    }
    for path in &request.removed_paths {
        files.remove(path);
    }
    for change in &request.files {
        match change {
            SkillFileChange::Write(write) => {
                files.insert(&write.path, Source::Edited(&write.content));
            }
            SkillFileChange::Rename(rename) => {
                let original = files.remove(&rename.renamed_from);
                if let Some(source) = rename.content.as_deref().map(Source::Edited).or(original) {
                    files.insert(&rename.path, source);
                }
            }
        }
    }
    for (path, source) in files {
        let mut scan = TextScan::default();
        let read = source.read(entry, request, |chunk| {
            scan.add(chunk, matcher, vocabulary, false);
        });
        if let Err(error) = read {
            tracing::debug!(
                error = &error as &(dyn std::error::Error + 'static),
                path = path.as_str(),
                "Skipped a non-text or unavailable skill file"
            );
            continue;
        }
        scan.add("", matcher, vocabulary, true);
        if scan.words.is_empty() && !scan.call_sigil {
            continue;
        }
        let tools = scan
            .words
            .into_iter()
            .map(|word| {
                let instead = replacement(target, word);
                SkillScanTool {
                    name: FreeFormText::new(tool_words(word)).expect("a tool word is short"),
                    what_happens_instead: FreeFormText::new(instead)
                        .expect("a tool explanation is short"),
                }
            })
            .collect();
        findings.push(SkillScanFinding::File {
            path: path.clone(),
            tools,
            call_sigil: scan.call_sigil,
        });
    }
}

fn tool_words(identifier: &str) -> String {
    // Shared tool names use capitals between words. The display uses sentence case.
    let mut words = String::new();
    for character in identifier.chars() {
        if character.is_ascii_uppercase() && !words.is_empty() {
            words.push(' ');
        }
        words.push(character.to_ascii_lowercase());
    }
    compose_sentence_case_words(&words)
}

fn replacement(target: &ProviderDescriptor, word: &str) -> String {
    let tool = |name: &str| {
        target
            .built_in_tools
            .iter()
            .find(|(_, shared)| *shared == name)
    };
    let replacement = tool(word).or_else(|| {
        target
            .tool_stand_ins
            .iter()
            .find(|(source, _)| *source == word)
            .and_then(|(_, mapped)| tool(mapped))
    });
    match replacement {
        Some((_, shared)) => format!("{} uses {}", target.name, tool_words(shared)),
        None => format!("{} has no matching tool", target.name),
    }
}

#[derive(Default)]
struct TextScan<'tools> {
    pending: String,
    words: BTreeSet<&'tools str>,
    call_sigil: bool,
    code: bool,
    header: Header,
    last: Option<char>,
}

#[derive(Default)]
struct Header {
    line: String,
    line_number: usize,
    is_open: bool,
    in_list: bool,
}

impl Header {
    fn advance(&mut self, character: char) {
        if self.line_number > 0 && !self.is_open {
            return;
        }
        if character == '\n' {
            if self.line.trim() == "---" {
                self.is_open = self.line_number == 0;
            }
            self.line.clear();
            self.line_number += 1;
        } else {
            if self.line.is_empty() && !character.is_whitespace() && character != '-' {
                self.in_list = false;
            }
            if self.line.len() < 64 {
                self.line.push(character);
            }
            if matches!(self.line.trim(), "tools:" | "allowed-tools:") {
                self.in_list = true;
            }
        }
    }
}

impl<'tools> TextScan<'tools> {
    // Leave the longest possible match plus the following " tool" until the next chunk arrives.
    fn add(
        &mut self,
        chunk: &str,
        matcher: &AhoCorasick,
        vocabulary: &[(String, Option<&'tools str>)],
        last: bool,
    ) {
        self.pending.push_str(chunk);
        let end = if last {
            self.pending.len()
        } else {
            self.pending.floor_char_boundary(
                self.pending
                    .len()
                    .saturating_sub(matcher.max_pattern_len() + 8),
            )
        };
        let text = &self.pending;
        let mut matches = matcher.find_iter(text).peekable();
        let mut previous = self.last;
        for (offset, character) in text[..end].char_indices() {
            while let Some(found) = matches
                .peek()
                .copied()
                .filter(|found| found.start() <= offset)
            {
                matches.next();
                let (token, word) = &vocabulary[found.pattern().as_usize()];
                let before = if found.start() == 0 {
                    self.last
                } else {
                    text[..found.start()].chars().next_back()
                };
                let after = &text[found.end()..];
                if before.is_some_and(is_word) || after.starts_with(is_word) {
                    continue;
                }
                if let Some(word) = word {
                    if self.code
                        || (self.header.is_open && self.header.in_list)
                        || token.contains('_')
                        || token
                            .chars()
                            .filter(char::is_ascii_uppercase)
                            .take(2)
                            .count()
                            == 2
                        || after.trim_start().starts_with('(')
                        || after
                            .trim_start()
                            .strip_prefix("tool")
                            .is_some_and(|rest| !rest.starts_with(is_word))
                    {
                        self.words.insert(*word);
                    }
                } else {
                    self.call_sigil = true;
                }
            }
            if character == '`' && previous != Some('\\') {
                self.code = !self.code;
            }
            self.header.advance(character);
            previous = Some(character);
        }
        self.last = previous;
        self.pending.drain(..end);
    }
}

fn is_word(character: char) -> bool {
    character.is_alphanumeric() || character == '_'
}
