//! Credentials are read after argument parsing and never appear in the command line.

use std::io::{self, BufRead as _, IsTerminal as _, Read, Write};

use secrecy::zeroize::Zeroizing;
use serde::de::DeserializeOwned;
use sidekicks_client::error::ClientError;
use sidekicks_platforms::HiddenInput;
use tokio_util::sync::CancellationToken;

use super::argument;
use crate::exit_codes::CommandFailure;
use crate::input::read_stdin;

/// Read one hidden answer or one line from a pipe. Fail without exposing the input.
pub(super) async fn read<T: DeserializeOwned>(
    field: &'static str,
    max_chars: usize,
    prompt: &mut impl Write,
    cancel: &CancellationToken,
) -> anyhow::Result<T> {
    if cancel.is_cancelled() {
        return Err(ClientError::Canceled.into());
    }
    // At most four UTF-8 bytes per character and CRLF. A partial answer must never
    // become a valid credential merely because the read reached the bound.
    let limit = max_chars * 4 + 2;
    let answer = if io::stdin().is_terminal() {
        let input = HiddenInput::open()
            .map_err(|error| CommandFailure::CredentialUnreadable(error.kind()))?;
        write!(prompt, "Enter {field} (hidden) ")?;
        prompt.flush()?;
        let answer = input.read(move |source| {
            let config = rpassword::ConfigBuilder::new()
                .input_reader(BoundedInput {
                    source,
                    remaining: limit,
                })
                .output_discard()
                .build();
            rpassword::read_password_with_config(config).map(Zeroizing::new)
        });
        let result = tokio::select! {
            biased;
            () = cancel.cancelled() => Err(io::Error::from(io::ErrorKind::Interrupted)),
            result = answer => result,
        };
        writeln!(prompt)?;
        prompt.flush()?;
        result
    } else {
        let line = read_stdin(move |input| {
            let mut text = Zeroizing::new(String::with_capacity(limit));
            let mut bounded = input.take(limit as u64);
            match bounded.read_line(&mut text) {
                Ok(_) => {
                    if text.ends_with('\n') {
                        text.pop();
                        if text.ends_with('\r') {
                            text.pop();
                        }
                    }
                    Ok(Ok(text))
                }
                Err(error) => Ok(Err(error)),
            }
        });
        tokio::select! {
            biased;
            () = cancel.cancelled() => return Err(ClientError::Canceled.into()),
            result = line => result?,
        }
    };
    let text = match answer {
        Ok(text) if !text.is_empty() => text,
        Err(error) if error.kind() == io::ErrorKind::Interrupted => {
            return Err(ClientError::Canceled.into());
        }
        Ok(_) => return Err(CommandFailure::SignInInputMissing(field).into()),
        Err(error) => return Err(CommandFailure::CredentialUnreadable(error.kind()).into()),
    };
    argument(&text).map_err(|source| CommandFailure::InvalidCredential { field, source }.into())
}

// The password editor accepts EOF as submission. Enforce its budget with an error.
struct BoundedInput {
    source: Box<dyn Read>,
    remaining: usize,
}

impl Read for BoundedInput {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        if self.remaining == 0 {
            return Err(io::ErrorKind::FileTooLarge.into());
        }
        let length = self.remaining.min(buffer.len());
        let count = self.source.read(&mut buffer[..length])?;
        self.remaining -= count;
        Ok(count)
    }
}
