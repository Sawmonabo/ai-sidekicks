//! The plan record a plan turn ends with, `plan.proposed`, built the same way from any provider's
//! plan: the plan's own text, its first heading as the title, and the daemon's reading of its
//! top-level steps and the files it names.

use std::collections::HashSet;

use satteri_pulldown_cmark::{Event, LinkType, Options, Parser, Tag, TagEnd};
use sidekicks_contracts::artifacts::id::ArtifactId;
use sidekicks_contracts::plan::PlanProposedPayload;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_contracts::wire::text::is_ecmascript_whitespace;
use sidekicks_provider::port::plan::ProviderPlan;

/// The `plan.proposed` payload for `plan`, kept by `artifact_id`, under the plan id its driver
/// minted. Its title holds no NUL: one is written U+FFFD, as markdown reads it, so the title can
/// always name a session.
pub(crate) fn compose_plan_proposed_payload(
    plan: ProviderPlan,
    artifact_id: ArtifactId,
) -> PlanProposedPayload {
    let reading = read_plan_markdown(&plan.text);
    let title = reading
        .title
        .unwrap_or_else(|| read_first_line(&plan.text).to_owned())
        .replace('\0', "\u{FFFD}");
    PlanProposedPayload {
        plan_id: plan.plan_id,
        session_id: plan.session_id,
        run_id: plan.run_id,
        title,
        text: plan.text,
        step_count: SafeInt::from_usize(reading.step_count),
        file_count: SafeInt::from_usize(reading.file_count),
        plan_file_path: plan.plan_file_path,
        artifact_id,
        holds_request: plan.holds_request,
    }
}

/// What the daemon reads off a plan's markdown.
struct PlanMarkdownReading {
    /// The first top-level heading's text, trimmed; `None` when there is none or it is blank.
    title: Option<String>,
    /// The items of the plan's own lists, not those nested in one; numbered lists alone where it
    /// has any, since bullets beside numbered steps are notes.
    step_count: usize,
    /// The distinct paths the plan names in code spans and in inline links and autolinks.
    file_count: usize,
}

fn read_plan_markdown(text: &str) -> PlanMarkdownReading {
    let mut reader = PlanMarkdownReader::default();
    for event in Parser::new_ext(text, Options::empty()) {
        reader.read_event(&event);
    }
    reader.into_reading()
}

/// One pass over a plan's `CommonMark` events. Reference links are not counted, and neither is
/// anything inside an image's description, which is only the image's alternative text.
#[derive(Default)]
struct PlanMarkdownReader {
    /// How many elements enclose the next event; zero at the top level.
    depth: usize,
    /// How many images enclose the next event.
    image_depth: usize,
    /// The first top-level heading's text so far, once one has started.
    title_heading: Option<String>,
    /// Whether the next event is inside that heading.
    is_reading_title: bool,
    /// Each top-level list: whether it is numbered, and its item count.
    lists: Vec<(bool, usize)>,
    /// The distinct paths named so far.
    paths: HashSet<String>,
}

impl PlanMarkdownReader {
    fn read_event(&mut self, event: &Event<'_>) {
        match event {
            Event::Start(tag) => {
                self.read_start(tag);
                self.depth += 1;
            }
            Event::End(tag_end) => {
                self.depth -= 1;
                if let TagEnd::Heading(_) = tag_end
                    && self.depth == 0
                {
                    self.is_reading_title = false;
                } else if let TagEnd::Image = tag_end {
                    self.image_depth -= 1;
                }
            }
            Event::Text(piece) | Event::InlineHtml(piece) => self.read_title_piece(piece),
            Event::Code(code) => {
                self.read_title_piece(code);
                if self.image_depth == 0 {
                    insert_named_path(&mut self.paths, code);
                }
            }
            Event::SoftBreak => self.read_title_piece("\n"),
            Event::InlineMath(_)
            | Event::DisplayMath(_)
            | Event::Html(_)
            | Event::FootnoteReference(_)
            | Event::HardBreak
            | Event::Rule
            | Event::TaskListMarker(_) => {}
        }
    }

    fn read_start(&mut self, tag: &Tag<'_>) {
        if let Tag::Heading { .. } = tag
            && self.depth == 0
            && self.title_heading.is_none()
        {
            self.title_heading = Some(String::new());
            self.is_reading_title = true;
        } else if let Tag::List(first_number, _) = tag
            && self.depth == 0
        {
            self.lists.push((first_number.is_some(), 0));
        } else if let Tag::Item = tag
            && self.depth == 1
            && let Some((_, item_count)) = self.lists.last_mut()
        {
            *item_count += 1;
        } else if let Tag::Link {
            link_type,
            dest_url,
            ..
        } = tag
            && self.image_depth == 0
            && let Some(destination) = read_link_destination(*link_type, dest_url)
        {
            insert_named_path(&mut self.paths, &destination);
        } else if let Tag::Image { .. } = tag {
            self.image_depth += 1;
        }
    }

    // A heading's text is the text of everything in it, an image's alternative text included.
    fn read_title_piece(&mut self, piece: &str) {
        if self.is_reading_title
            && let Some(title_heading) = self.title_heading.as_mut()
        {
            title_heading.push_str(piece);
        }
    }

    fn into_reading(self) -> PlanMarkdownReading {
        let has_numbered_list = self.lists.iter().any(|(is_numbered, _)| *is_numbered);
        let step_count = self
            .lists
            .iter()
            .filter(|(is_numbered, _)| *is_numbered || !has_numbered_list)
            .map(|(_, item_count)| item_count)
            .sum();
        let title = self
            .title_heading
            .map(|heading| trim_ecmascript_whitespace(&heading).to_owned())
            .filter(|title| !title.is_empty());
        PlanMarkdownReading {
            title,
            step_count,
            file_count: self.paths.len(),
        }
    }
}

// A link's destination as the plan names it; an email autolink reads as its `mailto:` address,
// and a link whose destination is defined elsewhere is not read.
fn read_link_destination(link_type: LinkType, dest_url: &str) -> Option<String> {
    match link_type {
        LinkType::Inline | LinkType::Autolink => Some(dest_url.to_owned()),
        LinkType::Email => Some(format!("mailto:{dest_url}")),
        LinkType::Reference
        | LinkType::ReferenceUnknown
        | LinkType::Collapsed
        | LinkType::CollapsedUnknown
        | LinkType::Shortcut
        | LinkType::ShortcutUnknown
        | LinkType::WikiLink { .. } => None,
    }
}

fn insert_named_path(paths: &mut HashSet<String>, candidate: &str) {
    let candidate = trim_ecmascript_whitespace(candidate);
    if is_named_file_path(candidate) && !paths.contains(candidate) {
        paths.insert(candidate.to_owned());
    }
}

// A path a plan names: no whitespace and no `scheme://` prefix, with a folder or a file extension
// of one to eight ASCII letters and digits.
fn is_named_file_path(candidate: &str) -> bool {
    if has_url_scheme_prefix(candidate) || candidate.chars().any(is_ecmascript_whitespace) {
        return false;
    }
    candidate.contains('/')
        || candidate.rsplit_once('.').is_some_and(|(_, extension)| {
            (1..=8).contains(&extension.len())
                && extension.bytes().all(|byte| byte.is_ascii_alphanumeric())
        })
}

// A lowercase `scheme://` start: a letter, then letters, digits, `+`, `.` or `-`.
fn has_url_scheme_prefix(candidate: &str) -> bool {
    let mut characters = candidate.char_indices();
    if !matches!(characters.next(), Some((_, 'a'..='z'))) {
        return false;
    }
    let scheme_end = characters
        .find(|&(_, character)| !matches!(character, 'a'..='z' | '0'..='9' | '+' | '.' | '-'))
        .map_or(candidate.len(), |(index, _)| index);
    candidate[scheme_end..].starts_with("://")
}

// The plan's first line that is not blank, trimmed; empty when every line is.
fn read_first_line(text: &str) -> &str {
    text.split('\n')
        .map(trim_ecmascript_whitespace)
        .find(|line| !line.is_empty())
        .unwrap_or("")
}

fn trim_ecmascript_whitespace(text: &str) -> &str {
    text.trim_matches(is_ecmascript_whitespace)
}

#[cfg(test)]
mod tests {
    use sidekicks_contracts::plan::PlanProposedPayload;
    use sidekicks_contracts::run::id::RunId;
    use sidekicks_contracts::session::id::SessionId;
    use sidekicks_contracts::wire::id::mint_uuid_v7;
    use sidekicks_provider::port::plan::{ProviderPlan, mint_plan_id};

    use super::compose_plan_proposed_payload;
    use crate::id::mint_artifact_id;

    fn compose_payload_of(markdown: &str) -> PlanProposedPayload {
        compose_plan_proposed_payload(
            ProviderPlan {
                plan_id: mint_plan_id(),
                session_id: SessionId::try_from(mint_uuid_v7()).expect("a minted UUID"),
                run_id: RunId::try_from(mint_uuid_v7()).expect("a minted UUID"),
                text: markdown.to_owned(),
                plan_file_path: None,
                holds_request: true,
            },
            mint_artifact_id(),
        )
    }

    #[test]
    fn plan_markdown_counts_top_level_steps_and_distinct_local_paths() {
        let payload = compose_payload_of(
            "1. one\n   1. nested\n2. two\n\n- a note\n- another\n\n3) three\n\n\
             Edit `src/a.rs` twice (`src/a.rs`), [notes](docs/b.md), and [reference][notes].\n\
             <https://example.com/c.md> `not a path`\n\n[notes]: docs/notes.md\n",
        );
        assert_eq!(payload.step_count.get(), 3);
        assert_eq!(payload.file_count.get(), 2);
    }

    // A fresh session is named after the title, which a NUL would leave unnameable. Killed by the
    // replacement dropped (the first line's NUL is kept).
    #[test]
    fn a_plan_s_title_holds_no_nul() {
        assert_eq!(
            compose_payload_of("Add the\0 export\nBody.\n").title,
            "Add the\u{FFFD} export"
        );
    }
}
