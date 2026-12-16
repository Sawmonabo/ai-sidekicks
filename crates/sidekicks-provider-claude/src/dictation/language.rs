//! Claude Code accepts a language name. Its recognizer takes a two-letter code.

use sidekicks_contracts::voice::VOICE_DICTATION_LANGUAGES;
use sidekicks_contracts::wire::text::is_ecmascript_whitespace;

pub(super) fn code(name: Option<&str>) -> &'static str {
    let name = name
        .unwrap_or_default()
        .trim_matches(is_ecmascript_whitespace)
        .to_lowercase();
    let short = match name.as_str() {
        "english" => "en",
        "spanish" | "español" => "es",
        "french" | "français" => "fr",
        "japanese" | "日本語" => "ja",
        "german" | "deutsch" => "de",
        "portuguese" | "português" => "pt",
        "italian" | "italiano" => "it",
        "korean" | "한국어" => "ko",
        "hindi" | "हिन्दी" | "हिंदी" => "hi",
        "indonesian" | "bahasa indonesia" => "id",
        "russian" | "русский" => "ru",
        "polish" | "polski" => "pl",
        "turkish" | "türkçe" => "tr",
        "dutch" | "nederlands" => "nl",
        "ukrainian" | "українська" => "uk",
        "greek" | "ελληνικά" => "el",
        "czech" | "čeština" => "cs",
        "danish" | "dansk" => "da",
        "swedish" | "svenska" => "sv",
        "norwegian" | "norsk" => "no",
        other => other.split_once('-').map_or(other, |(code, _)| code),
    };
    VOICE_DICTATION_LANGUAGES
        .iter()
        .copied()
        .find(|code| *code == short)
        .unwrap_or("en")
}
