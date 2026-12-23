//! The test message the person asks for: one signed `POST` through the same path every moment's
//! message takes, with no retry and no row written. While the switch reads off before the post, the
//! client it built goes after it.

use std::error::Error;

use bytes::Bytes;
use sidekicks_contracts::attention::{AttentionDeliveryOutcome, AttentionDeliveryTestResponse};
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_store::machine::local::read_local_machine;
use uuid::Uuid;

use super::secrets::{WebAddressCallError, address_not_configured};
use super::{SecretsReadError, TryEnd, WebAddressSender, end_of_post, end_of_unread_secrets};
use crate::attention::delivery::store_unavailable;
use crate::attention::delivery::web_address::message::test_message_body;
use crate::attention::delivery::web_address::post::WebAddressPost;

impl WebAddressSender {
    /// Sends one test message, `Test message from <machine>`, to the saved address and reports how
    /// it ended, with the messages given up on since the last delivery. Refuses with no address
    /// saved `attention.delivery.notConfigured`, and a keychain that could not be used
    /// `attention.delivery.storeUnavailable` with its cause; a signing secret that is missing or
    /// damaged answers as the outcome `storeUnavailable` with its cause, nothing posted.
    pub async fn test_web_address(
        &self,
    ) -> Result<AttentionDeliveryTestResponse, WebAddressCallError> {
        let held = self.lock_secrets().await;
        let secrets = self.read_secrets().await;
        drop(held);
        let (address, signing_secret) = match secrets {
            Ok(Some(secrets)) => secrets,
            Ok(None) => return Err(address_not_configured().into()),
            Err(SecretsReadError::Refused(refusal)) => {
                return Err(store_unavailable(refusal).into());
            }
            Err(unread @ SecretsReadError::SigningSecretMissing) => {
                return self
                    .answer_test(self.now().1, end_of_unread_secrets(&unread))
                    .await;
            }
        };
        let machine = read_local_machine(&self.pool)
            .await?
            .ok_or(WebAddressCallError::MachineUnrecorded)?
            .name;
        let (attempted_at, at) = self.now();
        let body = Bytes::from(test_message_body(&machine, &at));
        #[expect(
            clippy::disallowed_methods,
            reason = "a test message's id names one post and is kept in no row"
        )]
        let message_id = Uuid::now_v7().to_string();
        // Read before the post, so the post's outcome is the answer whatever the read does.
        let is_switched_on = self.is_switched_on().await;
        let end = end_of_post(
            self.poster
                .post(WebAddressPost {
                    address: &address,
                    signing_secret: &signing_secret,
                    message_id: &message_id,
                    body: &body,
                    attempted_at,
                })
                .await,
        );
        match is_switched_on {
            Ok(true) => {}
            // No pass releases the client while the switch stays off.
            Ok(false) => self.poster.client.release(),
            Err(error) => {
                tracing::warn!(
                    error = &error as &(dyn Error + 'static),
                    "the machine's settings did not read for a test message, so its client goes"
                );
                self.poster.client.release();
            }
        }
        self.answer_test(at, end).await
    }

    // The test's answer: how it ended, with the channel's current undelivered count.
    async fn answer_test(
        &self,
        at: WireInstant,
        end: TryEnd,
    ) -> Result<AttentionDeliveryTestResponse, WebAddressCallError> {
        let undelivered = self.read_outcomes().await?.web_address.undelivered;
        Ok(AttentionDeliveryTestResponse {
            outcome: AttentionDeliveryOutcome {
                at,
                result: end.outcome.result,
                cause: end.cause,
                stage: None,
                http_status: end.outcome.http_status,
                undelivered,
            },
        })
    }
}
