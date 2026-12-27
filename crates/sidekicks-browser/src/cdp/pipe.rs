//! The browser pipe reads NUL-delimited messages and drains oversized replies.

use sidekicks_platforms::PipeChildReader;
use sidekicks_std::mutex_lock::lock;
use tokio::io::{AsyncBufReadExt, BufReader};

use super::{PIPE_MESSAGE_LIMIT, Result, Routing};

pub(super) async fn read(reader: PipeChildReader, routing: &Routing) -> Result<()> {
    let mut reader = BufReader::new(reader);
    let mut message = Vec::new();
    let mut oversized = false;
    loop {
        let input = reader.fill_buf().await?;
        if input.is_empty() {
            return Ok(());
        }
        let end = input.iter().position(|byte| *byte == 0);
        let length = end.unwrap_or(input.len());
        if message.len() + length > PIPE_MESSAGE_LIMIT {
            oversized = true;
        }
        if !oversized {
            message.extend_from_slice(&input[..length]);
        }
        reader.consume(length + usize::from(end.is_some()));
        if end.is_some() {
            if oversized {
                routing.oversized(&message);
            } else if !message.is_empty()
                && let Err(error) = routing.receive(&message)
            {
                tracing::warn!(
                    error = error.as_ref(),
                    "Chromium sent an unreadable message"
                );
            }
            message.clear();
            if message.capacity() > 1024 * 1024 {
                message.shrink_to(8192);
            }
            oversized = false;
        }
    }
}

impl Routing {
    fn oversized(&self, prefix: &[u8]) {
        // Read the id before the incomplete result. The parser will reject the missing tail.
        struct Capture<'a>(&'a mut Option<u64>);
        impl<'de> serde::de::Visitor<'de> for Capture<'_> {
            type Value = ();
            fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("a DevTools reply")
            }
            fn visit_map<A: serde::de::MapAccess<'de>>(
                self,
                mut map: A,
            ) -> std::result::Result<(), A::Error> {
                while let Some(key) = map.next_key::<&str>()? {
                    if key == "id" {
                        *self.0 = Some(map.next_value()?);
                        break;
                    }
                    map.next_value::<serde::de::IgnoredAny>()?;
                }
                Ok(())
            }
        }
        let mut id = None;
        drop(serde::Deserializer::deserialize_map(
            &mut serde_json::Deserializer::from_slice(prefix),
            Capture(&mut id),
        ));
        if let Some(id) = id
            && let Some(reply) = lock(&self.replies).remove(&id)
        {
            drop(reply.send(Err("The browser reply was too large.".to_owned())));
        } else {
            tracing::warn!("Chromium sent a message larger than the pipe limit");
        }
    }
}
