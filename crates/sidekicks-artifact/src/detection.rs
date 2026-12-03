//! A payload's format read from its leading bytes: a pure function over at most
//! [`DETECTION_PREFIX_BYTES`], so its time is bounded by the slice it reads and it needs no
//! thread, queue or time limit of its own. Its answer decides only what a manifest records and
//! whether a file offered as a picture goes to a provider as one; nothing is refused on it.

use file_format::FileFormat;

/// How many leading bytes the detection reads: most signatures sit within them, and nothing past
/// them is read, so no archive's interior ever is.
pub(crate) const DETECTION_PREFIX_BYTES: usize = 4100;

/// The format `leading_bytes` names, or `None` when they are empty or name none, so the caller
/// reads them as text or as an unknown binary. Reads only the first [`DETECTION_PREFIX_BYTES`].
pub(crate) fn detect_media_type(leading_bytes: &[u8]) -> Option<FileFormat> {
    let prefix = leading_bytes
        .get(..DETECTION_PREFIX_BYTES)
        .unwrap_or(leading_bytes);
    let format = FileFormat::from_bytes(prefix);
    if format == FileFormat::Empty || format == FileFormat::ArbitraryBinaryData {
        None
    } else if format == FileFormat::Id3v2 {
        // An ID3 tag fronts MPEG audio, as the sniffing standard reads it; an ID3-tagged FLAC
        // reads as MPEG audio too, by the same rule.
        Some(FileFormat::Mpeg12AudioLayer3)
    } else {
        Some(format)
    }
}

#[cfg(test)]
mod tests {
    use std::{fs, path::Path};

    use file_format::FileFormat;

    use super::{DETECTION_PREFIX_BYTES, detect_media_type};

    #[test]
    fn detection_uses_only_the_prefix_and_maps_id3_to_mpeg_audio() {
        let mut bytes = vec![0; 32_774];
        bytes[32_769..].copy_from_slice(b"CD001");
        assert_eq!(FileFormat::from_bytes(&bytes), FileFormat::Iso9660);
        assert_eq!(detect_media_type(&bytes), None);
        assert_eq!(detect_media_type(&[]), None);

        bytes[..10].copy_from_slice(b"ID3\x03\0\0\0\0\x40\0");
        assert_eq!(
            FileFormat::from_bytes(&bytes[..DETECTION_PREFIX_BYTES]),
            FileFormat::Id3v2
        );
        assert_eq!(
            detect_media_type(&bytes),
            Some(FileFormat::Mpeg12AudioLayer3)
        );
    }

    /// Every input of the fuzz target's committed corpus, its minimized crashers included, goes
    /// through `detect_media_type` and is answered without a panic.
    #[test]
    fn every_fuzz_corpus_input_is_answered() {
        let mut folders =
            vec![Path::new(env!("CARGO_MANIFEST_DIR")).join("fuzz/corpus/media_type")];
        let mut answered = 0_usize;
        while let Some(folder) = folders.pop() {
            for entry in fs::read_dir(&folder).expect("the corpus folder reads") {
                let path = entry.expect("a corpus entry reads").path();
                if path.is_dir() {
                    folders.push(path);
                } else {
                    let leading_bytes = fs::read(&path).expect("a corpus input reads");
                    let _format = detect_media_type(&leading_bytes);
                    answered += 1;
                }
            }
        }
        assert!(answered > 0, "the corpus holds inputs");
    }
}
