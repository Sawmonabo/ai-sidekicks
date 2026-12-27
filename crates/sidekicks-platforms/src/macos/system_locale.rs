//! Read Region and clock preferences afresh when the environment names no locale.
//! Synchronizing preferences may wait for cfprefsd, so the daemon calls these
//! readers on its blocking pool.

use std::io;

use icu_locale_core::Locale;
use icu_locale_core::extensions::unicode::{Value, key};
use icu_locale_core::preferences::extensions::unicode::keywords::NumberingSystem;
use icu_locale_core::subtags::Region;
use objc2_core_foundation::{
    CFBoolean, CFDateFormatter, CFLocale, CFPreferencesAppSynchronize, CFPreferencesCopyAppValue,
    CFRetained, CFString, kCFPreferencesCurrentApplication,
};

use crate::posix::system_locale::locale_from_name;
use crate::system_locale::{HourField, hour_field_in_pattern};

/// The person's language and script in their selected region, with their chosen digits.
/// Returns no locale when preferences cannot be read or ICU cannot read the identifier.
pub(crate) fn region_locale() -> Option<Locale> {
    let (_, identifier) = read_region().ok()?;
    locale_in_region(&identifier.to_string())
}

// CFLocaleCopyCurrent can keep the same object for the life of the daemon. Use its
// identifier only where the person has no AppleLocale preference.
fn read_region() -> io::Result<(&'static CFString, CFRetained<CFString>)> {
    // SAFETY: Core Foundation provides this constant for the life of the process.
    let app = unsafe { kCFPreferencesCurrentApplication };
    if !CFPreferencesAppSynchronize(app) {
        return Err(io::Error::other(
            "Core Foundation could not refresh the region settings",
        ));
    }
    let identifier = match CFPreferencesCopyAppValue(&CFString::from_static_str("AppleLocale"), app)
    {
        Some(value) => value.downcast::<CFString>().map_err(|_value| {
            io::Error::new(io::ErrorKind::InvalidData, "AppleLocale is not text")
        })?,
        None => CFLocale::current()
            .and_then(|locale| locale.identifier())
            .ok_or_else(|| io::Error::other("Core Foundation names no current locale"))?,
    };
    Ok((app, identifier))
}

// Parse the keywords separately because the POSIX reader discards everything after @.
// For example, en_US@rg=dkzzzz;numbers=arab names en-DK-u-nu-arab.
fn locale_in_region(identifier: &str) -> Option<Locale> {
    let mut locale = locale_from_name(identifier)?;
    let Some((_, keywords)) = identifier.split_once('@') else {
        return Some(locale);
    };
    for keyword in keywords.split(';') {
        if let Some(value) = keyword.strip_prefix("rg=")
            && let Some(country) = value.to_ascii_lowercase().strip_suffix("zzzz")
            && let Ok(region) = Region::try_from_str(country)
        {
            locale.id.region = Some(region);
        }
        if let Some(numbers) = keyword.strip_prefix("numbers=")
            && let Ok(value) = Value::try_from_str(numbers)
            && let Ok(system) = NumberingSystem::try_from(&value)
        {
            locale
                .extensions
                .unicode
                .keywords
                .set(key!("nu"), system.into());
        }
    }
    Some(locale)
}

/// The person's preferred hour field. Fails when the preferences, locale or hour
/// pattern cannot be read.
pub(crate) fn region_hour_field() -> io::Result<HourField> {
    let (app, identifier) = read_region()?;
    let locale = CFLocale::new(None, Some(&identifier))
        .ok_or_else(|| io::Error::other("Core Foundation could not read the region"))?;
    // A locale built from its identifier lacks the two clock preferences. Apply Core
    // Foundation's substitution for the preferred-hour template before generating the
    // pattern, so the region still determines padding. Force24 wins if both are on.
    let enabled = |key| {
        CFPreferencesCopyAppValue(&CFString::from_static_str(key), app)
            .and_then(|value| value.downcast::<CFBoolean>().ok())
            .is_some_and(|value| value.value())
    };
    let template = CFString::from_static_str(if enabled("AppleICUForce24HourTime") {
        "H"
    } else if enabled("AppleICUForce12HourTime") {
        "h"
    } else {
        "j"
    });
    // SAFETY: None selects the default allocator. The template and locale outlive the call.
    let pattern = unsafe {
        CFDateFormatter::new_date_format_from_template(None, Some(&template), 0, Some(&locale))
    }
    .ok_or_else(|| io::Error::other("Core Foundation returned no hour pattern"))?
    .to_string();
    hour_field_in_pattern(&pattern).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("the Region setting's time pattern {pattern:?} names no hour"),
        )
    })
}
