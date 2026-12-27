//! A pasted token's limits read by a turn: a token minted for inference alone cannot read its
//! account's limits, but every answer to it carries them, so on a provider that offers such a
//! read the observer's read of such an account sends the window-start turn in place of the limits
//! read, under the same single flight and home lock, and the turn's answer is the reading. The
//! turn reserves any expired ordinary meter on the original credential before dispatch.
//! Only its confirmed requests are written as usage rows.

use std::borrow::Cow;
use std::ops::ControlFlow;
use std::sync::Arc;

use sidekicks_contracts::provider::account::record::ProviderAuthMode;
use sidekicks_store::database::statement::{StatementBindings, WriteStatement, text_binding};

use crate::account::observer::window_start::TurnPurpose;
use crate::account::observer::{
    AccountReading, ObserverShared, ProviderAccountObserverError, ladder, log_read_failure,
};
use crate::account::registry::{RegisteredAccount, refusal_or_failure};
use crate::account::token_custody::TokenCustodyError;
use crate::account::usage_turns::credential_generation_binding;
use crate::driver::ProviderAccountFolders;
use crate::driver::contract::account::{ProviderObservation, ProviderTokenLimitsLegs};

impl ObserverShared {
    /// The provider's read of `account`'s limits by a turn where it is a pasted token on a
    /// provider whose token cannot read them itself; `None` where its limits read is its own.
    pub(super) fn token_limits_legs_of(
        &self,
        account: &RegisteredAccount,
    ) -> Option<Arc<dyn ProviderTokenLimitsLegs>> {
        if account.observed_auth_mode != Some(ProviderAuthMode::OauthToken) {
            return None;
        }
        self.token_limits_legs.get(&account.provider).cloned()
    }

    /// Reads `account`'s limits by `legs`' turn in `folders` on its sealed token, bounded, and
    /// writes the turn's spend and health. A withdrawn turn produces no reading.
    /// Fails when the token cannot be read or either write fails.
    pub(super) async fn read_token_limits(
        self: &Arc<Self>,
        account: &RegisteredAccount,
        legs: Arc<dyn ProviderTokenLimitsLegs>,
        folders: ProviderAccountFolders,
        purpose: TurnPurpose,
    ) -> Result<Option<AccountReading>, ProviderAccountObserverError> {
        let writer = purpose.writer();
        let mut spend_failure = None;
        let mut sent = false;
        let observation = match self.token_custody.read_token(&account.account_id).await {
            Ok(token) => {
                let answer = self
                    .read_window_turn(account, purpose, |receipt| {
                        legs.read_token_limits(&account.account_id, &folders, &token, receipt)
                    })
                    .await?;
                let ControlFlow::Continue((observation, receipt)) = answer else {
                    return Ok(None);
                };
                sent = receipt.sent_at().is_some();
                let spend = self.record_window_turn(account, &receipt).await;
                // The driver can lose its ordinary return during exit, folder verification
                // or cleanup. Its terminal refusal still belongs to this home's token.
                if receipt.token_refused() {
                    spend_failure = spend.err();
                    Some(ProviderObservation::SignInGone { reason: None })
                } else {
                    spend?;
                    observation
                }
            }
            Err(TokenCustodyError::ReplacementPending) => Some(ProviderObservation::OutOfScope),
            Err(TokenCustodyError::NotSealed) => {
                Some(ProviderObservation::SignInGone { reason: None })
            }
            Err(error) => return Err(error.into()),
        };
        let reading = AccountReading {
            observation,
            read_at: ladder::wire_instant(self.wall_clock.now()),
        };
        // A failed usage write cannot leave a refused token enabled. Attempt both
        // writes under the original home and report both errors if necessary.
        let health = self.store(account, &reading, writer).await;
        if let Some(error) = spend_failure {
            if let Err(failure) = health {
                log_read_failure(&failure);
            }
            return Err(error);
        }
        health?;
        if sent && !matches!(reading.observation, Some(ProviderObservation::Figures(_))) {
            // An unanswered turn still spent its interval. Replace the crash
            // bound with the actual completion time without claiming success.
            self.database_writer
                .write(vec![WriteStatement {
                    sql: Cow::Borrowed(
                        "UPDATE provider_accounts SET token_check_pending_at = @at
                         WHERE account_id = @id AND credential_generation = @generation
                           AND token_check_pending_at IS NOT NULL",
                    ),
                    bindings: StatementBindings::Named(vec![
                        text_binding("@id", account.account_id.as_str()),
                        credential_generation_binding("@generation", account.credential_generation),
                        text_binding("@at", reading.read_at.as_str()),
                    ]),
                    expected_row_count: None,
                }])
                .await
                .map_err(refusal_or_failure)?;
        }
        Ok(Some(reading))
    }
}

#[cfg(test)]
mod tests {
    use secrecy::SecretString;
    use sidekicks_contracts::provider::account::record::ProviderAuthMode;
    use sidekicks_store::database::writer::test_file::TestDatabase;

    use crate::account::observer::ReadAsker;
    use crate::account::observer::test_fixture::{
        Fixture, ScriptedLegs, figures, new_clock, read_reading, usage_rows,
    };
    use crate::driver::contract::account::ProviderObservation;
    use crate::driver::schema::schema_parts;
    use crate::driver::test_registry::first_provider;

    // The five-minute read of a pasted token sends a turn on the sealed token in place of
    // the limits read, takes its answer as the reading, records its windows as a partial set, and
    // writes its spend as one row with no session. Killed by the limits read run on the token (a
    // read counted, no token handed), by the turn's windows recorded as the whole set (which
    // removes every window the turn did not name), and by the turn's spend dropped (no row).
    #[tokio::test(start_paused = true)]
    async fn a_pasted_token_is_read_by_a_turn_that_writes_a_sessionless_row() {
        let database = TestDatabase::new(schema_parts());
        let data_folder = tempfile::tempdir().expect("a data folder");
        let fixture = Fixture::open(
            &database,
            data_folder.path(),
            new_clock(),
            ScriptedLegs::default(),
        )
        .await;
        let account = fixture
            .register_on(first_provider(), Some(ProviderAuthMode::OauthToken))
            .await;
        fixture
            .keychain
            .write(
                account.account_id.as_str(),
                &SecretString::from("pasted-token"),
            )
            .await
            .expect("the token is sealed");

        let reading = read_reading(fixture.read(&account, ReadAsker::Cadence).await);

        assert_eq!(
            reading.observation,
            Some(ProviderObservation::Figures(figures()))
        );
        assert_eq!(fixture.legs.reads(), 0);
        assert_eq!(
            fixture.usage.partial_sets(),
            [(account.account_id.clone(), figures().windows)]
        );
        assert_eq!(fixture.usage.whole_sets(), Vec::new());
        assert_eq!(
            fixture.turns[&first_provider()].tokens_read(),
            ["pasted-token"]
        );
        assert_eq!(usage_rows(&database, &account), [(None::<String>, 1_i64)]);
    }
}
