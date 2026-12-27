//! Suggested and picked names have not passed through Chromium's download name checks.

use sidekicks_platforms::PathRules;

/// A single leaf, including when the page supplied an absolute or relative path.
pub(crate) fn clean_name(name: &str) -> String {
    let mut leaf = PathRules::NATIVE.safe_file_name(name);
    if leaf.chars().all(|c| matches!(c, '-' | '_')) {
        return "download".to_owned();
    }
    if PathRules::NATIVE == PathRules::Windows
        && let Some((base, extension)) = leaf.rsplit_once('.')
        && (matches!(
            extension.to_ascii_lowercase().as_str(),
            "local" | "lnk" | "scf" | "url"
        ) || extension.starts_with('{') && extension.ends_with('}'))
    {
        leaf = format!("{base}.download");
    }
    leaf
}
