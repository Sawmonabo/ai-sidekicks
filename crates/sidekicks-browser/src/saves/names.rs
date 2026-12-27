//! Suggested and picked names have not passed through Chromium's download name checks.

use regex::Regex;
use sidekicks_platforms::PathRules;
use std::sync::LazyLock;

static UNSAFE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"["*/:<>?\\|\p{Cc}\p{Cf}\p{Noncharacter_Code_Point}]|^[\s.~]|[\s.~]$"#)
        .expect("invalid filename characters")
});
static RESERVED: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"(?i)^(?:con|prn|aux|nul|clock\$|conin\$|conout\$|(?:com|lpt)[0-9¹²³]) *(?:\.|$)",
        r"|^(?:desktop\.ini|thumbs\.db)$",
    ))
    .expect("reserved filenames")
});

/// A single leaf, including when the page supplied an absolute or relative path.
pub(crate) fn clean_name(name: &str) -> String {
    let windows = PathRules::NATIVE == PathRules::Windows;
    let stem = if windows {
        name.trim_end_matches([' ', '.']).trim_end()
    } else {
        name
    };
    let padded = format!("{}{}", stem, "_".repeat(name[stem.len()..].chars().count()));
    let mut leaf = UNSAFE
        .replace_all(padded.trim_matches('.'), "_")
        .into_owned();
    if leaf.chars().all(|c| matches!(c, '-' | '_')) {
        return "download".to_owned();
    }
    if windows {
        if let Some((base, extension)) = leaf.rsplit_once('.')
            && (matches!(
                extension.to_ascii_lowercase().as_str(),
                "local" | "lnk" | "scf" | "url"
            ) || extension.starts_with('{') && extension.ends_with('}'))
        {
            leaf = format!("{base}.download");
        }
        if RESERVED.is_match(&leaf) {
            leaf.insert(0, '_');
        }
    }
    leaf
}
