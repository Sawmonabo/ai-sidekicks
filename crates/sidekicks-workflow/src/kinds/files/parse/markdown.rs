//! `CommonMark` events identify real headings. The body slices keep the author's Markdown,
//! including fenced examples that happen to contain heading markers.

use satteri_pulldown_cmark::{Event, Options, Parser, Tag, TagEnd};
use serde_json::{Value, json};
use sidekicks_std::yaml::parse_strict_data;

use super::{Rows, StepFailure, failed};

/// Splits on headings, keeping the ancestor headings and any opening YAML block on each item.
pub(super) fn parse(source: &str, rows: &mut Rows) -> Result<(), StepFailure> {
    let mut sections = Sections::default();
    let mut metadata = None;
    let mut heading = None;
    let mut start = 0;
    let events = Parser::new_ext(source, Options::ENABLE_YAML_STYLE_METADATA_BLOCKS);
    for (event, range) in events.into_offset_iter() {
        match event {
            Event::Start(Tag::MetadataBlock(_)) => {
                metadata = Some(String::new());
            }
            Event::End(TagEnd::MetadataBlock(_)) => {
                let yaml = metadata.take().expect("the metadata block opened");
                if !yaml.trim().is_empty() {
                    sections.front_matter = Some(parse_strict_data(&yaml).map_err(failed)?);
                }
                start = range.end;
            }
            Event::Start(Tag::Heading { .. }) => {
                sections.finish(&source[start..range.start], rows)?;
                heading = Some(String::new());
            }
            Event::End(TagEnd::Heading(level)) => {
                let level = level as u8;
                let title = heading.take().expect("the heading opened");
                sections.headings.retain(|(ancestor, _)| *ancestor < level);
                sections.headings.push((level, title.trim().to_owned()));
                start = range.end;
            }
            Event::Text(piece) | Event::Code(piece) | Event::InlineHtml(piece) => {
                if let Some(text) = metadata.as_mut().or(heading.as_mut()) {
                    text.push_str(&piece);
                }
            }
            Event::SoftBreak | Event::HardBreak => {
                if let Some(title) = &mut heading {
                    title.push(' ');
                }
            }
            Event::Start(_)
            | Event::End(_)
            | Event::InlineMath(_)
            | Event::DisplayMath(_)
            | Event::Html(_)
            | Event::FootnoteReference(_)
            | Event::Rule
            | Event::TaskListMarker(_) => {}
        }
    }
    sections.finish(&source[start..], rows)
}

#[derive(Default)]
struct Sections {
    headings: Vec<(u8, String)>,
    front_matter: Option<Value>,
}

impl Sections {
    fn finish(&self, body: &str, rows: &mut Rows) -> Result<(), StepFailure> {
        let (level, heading, ancestors) = match self.headings.split_last() {
            Some(((level, title), ancestors)) => (*level, title.as_str(), ancestors),
            None if body.trim().is_empty() => return Ok(()),
            None => (0, "", &[][..]),
        };
        let path = ancestors
            .iter()
            .map(|(_, title)| title.as_str())
            .collect::<Vec<_>>();
        let mut value = json!({
            "heading": heading, "level": level, "path": path,
            "text": body.trim_matches(['\r','\n']),
        });
        if let Some(metadata) = &self.front_matter {
            value["frontMatter"] = metadata.clone();
        }
        rows.push(value).map_err(failed)
    }
}
