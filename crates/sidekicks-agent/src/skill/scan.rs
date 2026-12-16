//! Provider-specific tool and skill references in every text file of a folder.

use std::collections::BTreeSet;
use std::path::Path;

use aho_corasick::{AhoCorasick, MatchKind};
use sidekicks_contracts::free_form_string::FILE_PATH_MAX_LEN;
use sidekicks_contracts::skill::{
    SkillListEntry, SkillScanFinding, SkillScanRequest, SkillScanResponse, SkillScanTool,
};
use sidekicks_contracts::wire::text::{FreeFormText, compose_sentence_case_words};
use sidekicks_ipc::registry::HandlerError;
use sidekicks_provider::driver::ProviderDescriptor;

use super::SkillLibrary;
use super::folder::{checked_file, read_chunks};
use super::name::over_limit;
use super::refusal::internal;
use crate::wsl::{self, Descriptors, Work};

impl SkillLibrary {
    /// Computes the warnings for a widening. No result or choice is written.
    pub async fn scan(&self, request: SkillScanRequest) -> Result<SkillScanResponse, HandlerError> {
        self.providers.descriptor(&request.provider)?;
        let entry = self.entry(request.skill_id)?;
        let place = entry.place.clone();
        let listed=self.list().skills.iter()
            .filter(|skill| !skill.orphaned && (skill.place==place ||
                (skill.project_id.is_none() && skill.origin==sidekicks_contracts::agent::definition::AgentDefinitionOrigin::Ours))
                && (skill.project_id.is_none() || skill.project_id == entry.project_id))
            .map(|row|(row.name.clone(),row.call_forms.clone())).collect();
        wsl::execute(
            &self.spawner,
            place.as_ref(),
            self.descriptors.clone(),
            Scan {
                entry,
                listed,
                request,
            },
        )
        .await
    }
}

#[derive(serde::Serialize, serde::Deserialize)]
pub(crate) struct Scan {
    request: SkillScanRequest,
    entry: SkillListEntry,
    listed: Vec<(
        FreeFormText<FILE_PATH_MAX_LEN>,
        sidekicks_contracts::skill::SkillCallForms,
    )>,
}

impl Work for Scan {
    const KIND: wsl::Kind = wsl::Kind::Scan;
    type Output = SkillScanResponse;
    async fn run(self, providers: Descriptors) -> Result<Self::Output, HandlerError> {
        let Self {
            entry,
            listed,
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
            for (name, forms) in &listed {
                vocabulary.push((format!("{}{}", other.skill_call_sigil, name.as_str()), None));
                if let Some(form) = forms
                    .as_slice()
                    .iter()
                    .find(|form| form.provider == *provider)
                {
                    vocabulary.push((form.call_form.as_str().to_owned(), None));
                }
            }
        }
        tokio::task::spawn_blocking(move || {
            if !vocabulary.is_empty() {
                let matcher = AhoCorasick::builder()
                    .match_kind(MatchKind::LeftmostLongest)
                    .build(vocabulary.iter().map(|(word, _)| word))
                    .map_err(internal)?;
                scan_files(&entry, target, &vocabulary, &matcher, &mut findings);
            }
            Ok(SkillScanResponse { findings })
        })
        .await
        .map_err(internal)?
    }
}

fn scan_files(
    entry: &SkillListEntry,
    target: &ProviderDescriptor,
    vocabulary: &[(String, Option<&str>)],
    matcher: &AhoCorasick,
    findings: &mut Vec<SkillScanFinding>,
) {
    let folder = Path::new(entry.folder_path.as_str());
    for file in entry.files.iter().filter(|file| file.readable) {
        let mut scan = TextScan::default();
        let read = checked_file(folder, file.path.as_str()).and_then(|input| {
            read_chunks(input, |chunk| {
                scan.add(chunk, matcher, vocabulary, false);
            })
        });
        if let Err(error) = read {
            tracing::debug!(%error, path = file.path.as_str(), "Skipped a non-text or unavailable skill file");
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
            path: file.path.clone(),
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
