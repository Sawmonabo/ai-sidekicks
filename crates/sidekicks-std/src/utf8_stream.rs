//! Incremental UTF-8 validation and lossy decoding. Both keep split characters across chunks.

use std::mem;

/// Decodes a stream of bytes, fed chunk by chunk, into text: a UTF-8 sequence a chunk cuts off is
/// held until the next chunk completes it, and each invalid sequence reads as one U+FFFD, as
/// `String::from_utf8_lossy` reads it over the whole stream.
#[derive(Debug, Default)]
pub struct Utf8StreamDecoder {
    // The start of a sequence the last chunk cut off, at most three bytes.
    pending: Vec<u8>,
}

/// Whether a payload written in chunks is valid UTF-8, checked chunk by chunk: a character cut
/// across two chunks is carried, at most three bytes, into the next.
#[derive(Clone, Debug)]
pub struct Utf8Check {
    carry: [u8; 3],
    carry_len: usize,
    is_valid: bool,
}

impl Utf8StreamDecoder {
    /// Decodes `chunk` after any bytes held from the chunk before, handing `text` each decoded
    /// piece in order; a sequence the chunk cuts off is held for the next one.
    pub fn push(&mut self, chunk: &[u8], mut text: impl FnMut(&str)) {
        let mut bytes = mem::take(&mut self.pending);
        bytes.extend_from_slice(chunk);
        let mut rest = bytes.as_slice();
        loop {
            match std::str::from_utf8(rest) {
                Ok(whole) => {
                    text(whole);
                    return;
                }
                Err(error) => {
                    let (valid, after) = rest.split_at(error.valid_up_to());
                    text(std::str::from_utf8(valid).expect("the bytes before the error are UTF-8"));
                    let Some(invalid_len) = error.error_len() else {
                        // A sequence the chunk cut off waits for the next chunk.
                        self.pending = after.to_vec();
                        return;
                    };
                    text("\u{FFFD}");
                    rest = &after[invalid_len..];
                }
            }
        }
    }

    /// Ends the stream: a sequence still held, which no chunk completed, reads as one U+FFFD.
    pub fn finish(self, mut text: impl FnMut(&str)) {
        if !self.pending.is_empty() {
            text("\u{FFFD}");
        }
    }
}

impl Utf8Check {
    /// Checks the next chunk of the payload.
    pub fn feed(&mut self, mut chunk: &[u8]) {
        if !self.is_valid {
            return;
        }
        if self.carry_len > 0 {
            // The carried bytes start one character; at most three more bytes finish it.
            let taken = chunk.len().min(3);
            let mut joined = [0_u8; 6];
            joined[..self.carry_len].copy_from_slice(&self.carry[..self.carry_len]);
            joined[self.carry_len..self.carry_len + taken].copy_from_slice(&chunk[..taken]);
            let joined = &joined[..self.carry_len + taken];
            let finished_at = match std::str::from_utf8(joined) {
                Ok(_) => joined.len(),
                Err(error) if error.valid_up_to() >= self.carry_len => error.valid_up_to(),
                Err(error) if error.error_len().is_none() && taken == chunk.len() => {
                    // The chunk ended inside the carried character too.
                    self.carry[..joined.len()].copy_from_slice(joined);
                    self.carry_len = joined.len();
                    return;
                }
                Err(_) => {
                    self.is_valid = false;
                    return;
                }
            };
            chunk = &chunk[finished_at - self.carry_len..];
            self.carry_len = 0;
        }
        match std::str::from_utf8(chunk) {
            Ok(_) => {}
            Err(error) if error.error_len().is_none() => {
                let cut = &chunk[error.valid_up_to()..];
                self.carry[..cut.len()].copy_from_slice(cut);
                self.carry_len = cut.len();
            }
            Err(_) => self.is_valid = false,
        }
    }

    /// Whether the whole payload was valid UTF-8; a character still cut at its end is not.
    pub fn is_utf8(&self) -> bool {
        self.is_valid && self.carry_len == 0
    }
}

impl Default for Utf8Check {
    fn default() -> Self {
        Self {
            carry: [0; 3],
            carry_len: 0,
            is_valid: true,
        }
    }
}

#[cfg(test)]
mod tests {
    use rstest::rstest;

    use super::Utf8Check;

    #[rstest]
    #[case::four_byte_cut_in_three(&[b"\xF0".as_slice(), b"\x9F\x98", b"\x80"], true)]
    #[case::cut_at_the_end(&[b"ok\xE2\x82".as_slice()], false)]
    #[case::bad_continuation_across_chunks(&[b"\xE2".as_slice(), b"\x28\xA1"], false)]
    fn a_payload_is_utf8_only_when_every_character_is_whole(
        #[case] chunks: &[&[u8]],
        #[case] expected: bool,
    ) {
        let mut check = Utf8Check::default();
        for chunk in chunks {
            check.feed(chunk);
        }
        assert_eq!(check.is_utf8(), expected);
        // The same bytes cut at every place into two chunks.
        let whole: Vec<u8> = chunks.concat();
        for cut in 0..=whole.len() {
            let mut check = Utf8Check::default();
            check.feed(&whole[..cut]);
            check.feed(&whole[cut..]);
            assert_eq!(check.is_utf8(), expected, "cut at {cut}");
        }
    }
}
