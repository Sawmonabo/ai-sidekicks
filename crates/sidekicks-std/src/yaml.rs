//! YAML: two named readings on `serde-saphyr`, a strict data parse and a permissive front-matter
//! parse that accepts what common front-matter loaders accept, the one split of a Markdown file
//! into its front matter and its body, and the in-place edit of front matter that keeps every key
//! and comment it does not touch.

use std::ops::Range;
use std::str::FromStr;

use serde::de::DeserializeOwned;
use serde_saphyr::{Budget, DuplicateKeyPolicy, MergeKeyPolicy, NonFiniteFloatPolicy, Options};
use yaml_edit::{ScalarValue, YamlFile, YamlValue};

/// The line that opens and closes a Markdown file's front matter.
const FENCE: &str = "---";

/// The shared read budget for one document, in bytes.
pub const YAML_INPUT_BYTES: usize = 4 * 1024 * 1024;

/// Why a YAML text did not read into the asked-for shape.
#[derive(Debug, thiserror::Error)]
#[error("the YAML does not read: {failure}")]
pub struct YamlReadError {
    /// The parser's own account of the failure, with its line and column.
    #[source]
    pub failure: serde_saphyr::Error,
}

/// Why a Markdown file's front matter could not be split from its body.
#[derive(Debug, thiserror::Error)]
pub enum FrontMatterError {
    /// The file opens a front matter with `---` and never closes it.
    #[error("the front matter has no closing `---` line")]
    Unclosed,
}

/// Why a front matter could not be edited in place.
#[derive(Debug, thiserror::Error)]
pub enum FrontMatterEditError {
    /// The file's front matter could not be split from its body.
    #[error(transparent)]
    Split(#[from] FrontMatterError),
    /// The file has no front matter to edit.
    #[error("the file has no front matter")]
    Missing,
    /// The front matter is not YAML the editor can read.
    #[error("the front matter does not read: {failure}")]
    Parse {
        /// The editor's own account of the failure.
        #[source]
        failure: yaml_edit::YamlError,
    },
    /// The front matter is a list or a scalar, where a key cannot be set.
    #[error("the front matter is not a mapping")]
    NotMapping,
}

/// A Markdown file's front matter and its body, both borrowed from the file's text.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FrontMatter<'text> {
    /// The YAML between the two `---` lines.
    pub yaml: &'text str,
    /// Everything after the closing `---` line.
    pub body: &'text str,
}

/// One change to a front matter's top-level keys.
#[derive(Clone, Debug, PartialEq)]
pub enum FrontMatterEdit<'key> {
    /// Sets `key` to `value`, in place where the key is already there, else at the end.
    Set {
        /// The key.
        key: &'key str,
        /// Its new value.
        value: serde_json::Value,
    },
    /// Takes `key` out, if it is there.
    Remove {
        /// The key.
        key: &'key str,
    },
}

/// Reads `text` as data the product owns: YAML 1.2 core booleans, unknown and language-native tags
/// refused, `<<` an ordinary key and a repeated key refused, inside the shared budget.
pub fn parse_strict_data<T: DeserializeOwned>(text: &str) -> Result<T, YamlReadError> {
    read_with(text, strict_options(yaml_budget()))
}

/// Reads a stream of data documents under a shared byte limit. Empty and null documents
/// contribute no values.
pub fn parse_yaml_documents(
    text: &str,
    limit: usize,
) -> Result<Vec<serde_json::Value>, YamlReadError> {
    let mut budget = yaml_budget();
    // Bulk data can hold many more short keys than a hand-written configuration. Keep the
    // anchor and depth limits shared, and put a separate ceiling on the number of documents.
    budget.max_documents = budget.max_nodes;
    budget.max_nodes = budget.max_nodes.max(limit / 64);
    budget.max_events = budget.max_nodes * 4;
    budget.max_reader_input_bytes = Some(limit);
    budget.max_total_scalar_bytes = limit;
    serde_saphyr::from_multiple_with_options(text, strict_options(budget))
        .map_err(|failure| YamlReadError { failure })
}

fn strict_options(budget: Budget) -> Options {
    serde_saphyr::options! {
        budget: Some(budget),
        duplicate_keys: DuplicateKeyPolicy::Error,
        merge_keys: MergeKeyPolicy::AsOrdinary,
        strict_booleans: true,
        reject_unsupported_tags: true,
        non_finite_float_policy: NonFiniteFloatPolicy::AsString,
        with_snippet: false,
    }
}

/// Reads a front matter's YAML permissively, accepting what common front-matter loaders accept:
/// YAML 1.2 core booleans, merge keys expanded, a tag it does not know kept and a repeated key's
/// last value kept, inside the shared budget.
pub fn read_front_matter<T: DeserializeOwned>(yaml: &str) -> Result<T, YamlReadError> {
    let options = serde_saphyr::options! {
        budget: Some(yaml_budget()),
        duplicate_keys: DuplicateKeyPolicy::LastWins,
        merge_keys: MergeKeyPolicy::Merge,
        strict_booleans: true,
        reject_unsupported_tags: false,
        with_snippet: false,
    };
    read_with(yaml, options)
}

/// Reads typed front matter with tags left on scalars and no merge-key expansion. Duplicate
/// fields belonging to the requested structure stay errors even if unrelated keys repeat.
pub fn read_typed_front_matter<T: DeserializeOwned>(
    yaml: &str,
    fields: &[&str],
) -> Result<T, YamlReadError> {
    let parse = |duplicate_keys| {
        read_with(
            yaml,
            serde_saphyr::options! {
                budget: Some(yaml_budget()),
                duplicate_keys: duplicate_keys,
                merge_keys: MergeKeyPolicy::AsOrdinary,
                strict_booleans: true,
                reject_unsupported_tags: false,
                ignore_binary_tag_for_string: true,
                with_snippet: false,
            },
        )
    };
    let result = parse(DuplicateKeyPolicy::Error);
    if let Err(YamlReadError {
        failure: serde_saphyr::Error::DuplicateMappingKey { key: Some(key), .. },
    }) = &result
        && !fields.contains(&key.as_str())
    {
        return parse(DuplicateKeyPolicy::FirstWins);
    }
    result
}

/// Splits a Markdown file into its front matter and its body: `None` when its first line, past
/// any byte-order mark, is not `---`. Fails when that line opens a front matter no `---` closes.
pub fn split_front_matter(text: &str) -> Result<Option<FrontMatter<'_>>, FrontMatterError> {
    Ok(locate_front_matter(text, false)?.map(|located| located.parts(text)))
}

/// Splits a provider's Markdown that also accepts whitespace around the two fence lines.
pub fn split_trimmed_front_matter(text: &str) -> Result<Option<FrontMatter<'_>>, FrontMatterError> {
    Ok(locate_front_matter(text, true)?.map(|located| located.parts(text)))
}

/// Applies `edits` to a Markdown file's front matter and returns the whole file, every key,
/// comment and line the edits do not touch kept as written, and the body replaced by `body` where
/// one is given, else kept byte for byte.
pub fn edit_front_matter(
    text: &str,
    edits: &[FrontMatterEdit<'_>],
    body: Option<&str>,
) -> Result<String, FrontMatterEditError> {
    let located = match locate_front_matter(text, false) {
        Ok(Some(located)) => located,
        _ => locate_front_matter(text, true)?.ok_or(FrontMatterEditError::Missing)?,
    };
    let file = YamlFile::from_str(&text[located.yaml.clone()])
        .map_err(|failure| FrontMatterEditError::Parse { failure })?;
    let document = file.ensure_document();
    for edit in edits {
        match edit {
            FrontMatterEdit::Set { key, value } => {
                if !document.set(*key, yaml_value(value)) {
                    return Err(FrontMatterEditError::NotMapping);
                }
            }
            FrontMatterEdit::Remove { key } => {
                document.remove(*key);
            }
        }
    }
    let mut edited_yaml = file.to_string();
    if !edited_yaml.is_empty() && !edited_yaml.ends_with('\n') {
        let opening = &text[..located.yaml.start];
        edited_yaml.push_str(if opening.ends_with("\r\n") {
            "\r\n"
        } else {
            "\n"
        });
    }
    let kept_body = &text[located.body_start..];
    Ok(format!(
        "{}{edited_yaml}{}{}",
        &text[..located.yaml.start],
        &text[located.yaml.end..located.body_start],
        body.unwrap_or(kept_body)
    ))
}

// The budget both readings hold a text to: one document, a front matter's or a data file's depth,
// and caps on nodes, anchors and scalar bytes far past any hand-written file.
fn yaml_budget() -> Budget {
    let mut budget = Budget::default();
    budget.max_reader_input_bytes = Some(YAML_INPUT_BYTES);
    budget.max_documents = 1;
    budget.max_depth = 64;
    budget.max_nodes = 100_000;
    budget.max_events = 400_000;
    budget.max_aliases = 1_000;
    budget.max_anchors = 1_000;
    budget.max_merge_keys = 1_000;
    budget.max_total_scalar_bytes = YAML_INPUT_BYTES;
    budget
}

fn read_with<T: DeserializeOwned>(text: &str, options: Options) -> Result<T, YamlReadError> {
    serde_saphyr::from_str_with_options(text, options).map_err(|failure| YamlReadError { failure })
}

// Where a file's front matter sits: the YAML's byte range and where the body starts.
struct FrontMatterBounds {
    yaml: Range<usize>,
    body_start: usize,
}

impl FrontMatterBounds {
    fn parts(self, text: &str) -> FrontMatter<'_> {
        FrontMatter {
            yaml: &text[self.yaml],
            body: &text[self.body_start..],
        }
    }
}

fn locate_front_matter(
    text: &str,
    trim: bool,
) -> Result<Option<FrontMatterBounds>, FrontMatterError> {
    let is_fence = |line: &str| {
        if trim {
            line.trim() == FENCE
        } else {
            line.trim_end_matches(['\r', '\n']) == FENCE
        }
    };
    let unmarked = text.strip_prefix('\u{feff}').unwrap_or(text);
    let mark_length = text.len() - unmarked.len();
    let mut lines = unmarked.split_inclusive('\n');
    let Some(opening) = lines.next() else {
        return Ok(None);
    };
    if !is_fence(opening) {
        return Ok(None);
    }
    let yaml_start = mark_length + opening.len();
    let mut offset = yaml_start;
    for line in lines {
        if is_fence(line) {
            return Ok(Some(FrontMatterBounds {
                yaml: yaml_start..offset,
                body_start: offset + line.len(),
            }));
        }
        offset += line.len();
    }
    Err(FrontMatterError::Unclosed)
}

fn yaml_value(value: &serde_json::Value) -> YamlValue {
    match value {
        serde_json::Value::Null => YamlValue::Scalar(ScalarValue::null()),
        serde_json::Value::Bool(flag) => YamlValue::from(*flag),
        serde_json::Value::Number(number) => match number.as_i64() {
            Some(integer) => YamlValue::from(integer),
            None => YamlValue::from(number.as_f64().expect("a JSON number reads as a float")),
        },
        serde_json::Value::String(text) => YamlValue::from(text.as_str()),
        serde_json::Value::Array(items) => {
            YamlValue::Sequence(items.iter().map(yaml_value).collect())
        }
        // A mapping set here is written with its keys sorted.
        serde_json::Value::Object(members) => YamlValue::Mapping(
            members
                .iter()
                .map(|(key, member)| (key.clone(), yaml_value(member)))
                .collect(),
        ),
    }
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::{FrontMatterError, parse_strict_data, split_front_matter};

    #[test]
    fn strict_data_reads_yaml_core_and_refuses_what_it_does_not_know() {
        let read: Value = parse_strict_data(
            "no_word: no\non_word: on\noctal: 0o14\nbase: &base {size: 1}\nderived:\n  <<: *base\n",
        )
        .expect("YAML 1.2 core reads");
        assert_eq!(
            read,
            json!({
                "no_word": "no",
                "on_word": "on",
                "octal": 12,
                "base": { "size": 1 },
                "derived": { "<<": { "size": 1 } },
            }),
            "`no` and `on` stay words, `0o14` is twelve and `<<` is an ordinary key"
        );

        let tagged = parse_strict_data::<Value>("command: !!python/object/apply:os.system [ls]\n");
        assert!(
            tagged.is_err(),
            "a language-native tag is refused: {tagged:?}"
        );

        let repeated = parse_strict_data::<Value>("name: one\nname: two\n");
        assert!(repeated.is_err(), "a repeated key is refused: {repeated:?}");
    }

    #[test]
    fn strict_data_keeps_non_core_booleans_and_prefixed_underscores_as_strings() {
        let read: Value =
            parse_strict_data("flag: tRuE\ncount: 0o_10\n").expect("the two forms read");
        assert_eq!(
            read,
            json!({ "flag": "tRuE", "count": "0o_10" }),
            "neither spelling is a YAML core boolean or an octal"
        );
    }

    #[test]
    fn splits_front_matter_only_where_it_is_opened_and_closed() {
        let file = "---\nname: reviewer\n---\nReview the change.\n";
        let split = split_front_matter(file)
            .expect("a closed front matter splits")
            .expect("the file has a front matter");
        assert_eq!(split.yaml, "name: reviewer\n");
        assert_eq!(split.body, "Review the change.\n");

        assert!(
            matches!(
                split_front_matter("---\nname: reviewer\nReview the change.\n"),
                Err(FrontMatterError::Unclosed)
            ),
            "a front matter with no closing fence fails"
        );
        assert!(
            matches!(split_front_matter("Review the change.\n---\n"), Ok(None)),
            "a file that does not open with a fence has no front matter"
        );
    }
}
