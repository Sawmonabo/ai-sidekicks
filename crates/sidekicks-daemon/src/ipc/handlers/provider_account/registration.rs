//! `provider.account.register`, `provider.account.update` and `provider.account.delete`: an
//! account added, its token re-supplied, its settings changed, and its removal.
//!
//! - The removal and its successor are published together at intent. After cleanup, even
//!   where it failed, the switch follows the current account unless a newer choice took over.
//! - A pasted token or key registered or re-supplied on the current account, which leaves it able
//!   to run, has the switch follow it too, unless the account was made current here.
//! - A new account's id and home are minted here, and none once the sign-in broker has stopped,
//!   as before an erase; a registration that does not end in a row has the home it minted signed
//!   out, where its provider ran there, and removed.
//! - A re-supply commits the token's generation, name and billing together before handoff.
//! - An account made current here goes through the same switch as the switch method, which moves
//!   the provider's running sessions onto it.
//! - The first account whose wake switch turns on installs the machine's wake helper, one that did
//!   not install leaving the switch off and its reason in the reply, and the last one turned off
//!   removes it.

use std::collections::HashMap;
use std::error::Error;
use std::sync::Arc;

use futures::FutureExt as _;
use secrecy::SecretString;
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::method::Method as _;
use sidekicks_contracts::provider::account::methods::{
    ProviderAccountDelete, ProviderAccountDeleteRequest, ProviderAccountDeleteResponse,
    ProviderAccountRegister, ProviderAccountUpdate, ProviderAccountUpdateRequest,
    ProviderAccountUpdateResponse, ProviderWakeHelperState,
};
use sidekicks_contracts::provider::account::record::{DisplayLabel, ProviderAccountId};
use sidekicks_contracts::provider::account::sign_in::{
    ProviderAccountRegisterRequest, ProviderAccountRegisterResponse, TokenResupply,
};
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::trust_statement::DeviceId;
use sidekicks_contracts::wire::True;
use sidekicks_contracts::wire::text::FreeFormText;
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_ipc::registry::{
    HandlerContext, HandlerError, MethodRegistryBuilder, RegistrationError,
};
use sidekicks_platforms::WakeHelperStatus;
use sidekicks_provider::account::errors::ProviderAccountRegistryError;
use sidekicks_provider::account::registry::{
    AccountAdmission, AccountSettingsChange, MintedAccount, RegisteredAccount,
};
use sidekicks_provider::account::sign_in::{ProviderSignInError, SignedInAccountWatcher};
use sidekicks_provider::account::token_custody::{TokenAccountRegistration, TokenCustodyError};
use sidekicks_provider::account::wake_helper::{MachineWakeHelper, wake_helper_not_installed};
use sidekicks_provider::driver::contract::account::ProviderAccountLegs;

use super::ProviderAccountMethodSources;
use crate::orchestration::account_switch::SwitchTarget;

/// Why the helper is not installed once the last account's wake switch turned off, in the words
/// the switch's own line uses for it.
pub(super) const WAKE_HELPER_REMOVED_REASON: &str =
    "Wake this computer for it is off on every account, so the wake helper was removed";

/// Registers the three verbs. `register` refuses an unknown provider `provider.notFound`, a
/// re-supply naming an account not registered under its provider `provider.account.notFound`, and
/// otherwise as the registry and the token custody refuse; `update` refuses a rename of an account
/// the person did not name `provider.account.renameRefused`. Removal refuses
/// `provider.account.signInInFlight` while another operation holds the account.
/// Fails the start when a verb is already registered.
pub(super) fn register_provider_account_registration(
    registry: &mut MethodRegistryBuilder,
    sources: &Arc<ProviderAccountMethodSources>,
) -> Result<(), RegistrationError> {
    let registering = Arc::clone(sources);
    registry.register::<ProviderAccountRegister, _>(
        move |request: ProviderAccountRegisterRequest, context: HandlerContext| {
            let sources = Arc::clone(&registering);
            async move {
                let method = ProviderAccountRegister::DESCRIPTOR.method;
                let device = context.calling_device(method)?;
                // Finish sealing and handing off a credential even if the caller disconnects.
                tokio::spawn(async move {
                    let _change = sources.sign_in.begin_account_change()?;
                    let account = register_account(&sources, request, device).await?;
                    Ok::<_, HandlerError>(ProviderAccountRegisterResponse {
                        account: account.to_provider_account(),
                    })
                })
                .await
                .map_err(|error| HandlerError::Internal(Box::new(error)))?
            }
            .boxed()
        },
    )?;
    let updating = Arc::clone(sources);
    registry.register::<ProviderAccountUpdate, _>(
        move |request: ProviderAccountUpdateRequest, context: HandlerContext| {
            let sources = Arc::clone(&updating);
            async move {
                let device = context.calling_device(ProviderAccountUpdate::DESCRIPTOR.method)?;
                let (account, wake_helper) = tokio::spawn(async move {
                    let _change = sources.sign_in.begin_account_change()?;
                    update_account(&sources, request, &device).await
                })
                .await
                .map_err(|error| HandlerError::Internal(Box::new(error)))??;
                Ok(ProviderAccountUpdateResponse {
                    account: account.to_provider_account(),
                    wake_helper,
                })
            }
            .boxed()
        },
    )?;
    let deleting = Arc::clone(sources);
    registry.register::<ProviderAccountDelete, _>(
        move |request: ProviderAccountDeleteRequest, context: HandlerContext| {
            let sources = Arc::clone(&deleting);
            async move {
                let method = ProviderAccountDelete::DESCRIPTOR.method;
                let device = context.calling_device(method)?;
                // The removal and its mark must finish even if the caller disconnects.
                tokio::spawn(async move {
                    let _change = sources.sign_in.begin_account_change()?;
                    let _in_flight = sources
                        .accounts_in_flight
                        .begin(request.account_id.clone())
                        .ok_or(ProviderSignInError::InFlight)?;
                    let mut follow = None;
                    let removal = sources
                        .accounts
                        .remove_account(
                            &request.account_id,
                            sources.live_turns.as_ref(),
                            &sources.token_custody,
                            &sources.providers,
                            &sources.home_lock,
                            |provider, successor, choice| {
                                sources.publisher.publish_removal(
                                    method,
                                    &device,
                                    &request.account_id,
                                );
                                if let Some(account) = successor {
                                    sources.publisher.publish_change(method, &device, account);
                                }
                                sources.observer.forget(&request.account_id);
                                follow = choice.map(|choice| (provider.clone(), choice));
                            },
                        )
                        .await;
                    if let Some((provider, choice)) = follow {
                        drop(
                            sources
                                .account_switch
                                .follow_current_account(provider, device, choice),
                        );
                    }
                    removal?;
                    Ok::<_, HandlerError>(ProviderAccountDeleteResponse {
                        account_id: request.account_id,
                        removed: True::default(),
                    })
                })
                .await
                .map_err(|error| HandlerError::Internal(Box::new(error)))?
            }
            .boxed()
        },
    )
}

// Registers, or re-supplies, the account `request` names, made current for `device` through the
// switch where it asks, and resumes observation. A pasted token or key on the current
// account not made current here has the switch follow it. The switch publishes any
// registration that requests a default, even if the mark already stood on it.
async fn register_account(
    sources: &ProviderAccountMethodSources,
    request: ProviderAccountRegisterRequest,
    device: DeviceId,
) -> Result<RegisteredAccount, HandlerError> {
    let (account_id, provider, make_default) = match request {
        ProviderAccountRegisterRequest::SignIn(registration) => {
            let minted = mint(sources, &registration.provider).await?;
            let admission = AccountAdmission {
                display_label: None,
                billing_mode: registration.billing_mode,
                health: None,
                observed_auth_mode: None,
            };
            let admitted = sources
                .accounts
                .admit_registration(&minted, &admission)
                .await;
            let account = keep_or_abandon(sources, minted, admitted, None).await?;
            (account, registration.provider, registration.make_default)
        }
        ProviderAccountRegisterRequest::Token(registration) => {
            let minted = mint(sources, &registration.provider).await?;
            let token = registration.non_interactive_token.into_secret();
            let admitted = sources
                .token_custody
                .register(
                    &minted,
                    TokenAccountRegistration {
                        display_label: registration.display_label,
                        billing_mode: registration.billing_mode,
                    },
                    &token,
                )
                .await;
            let legs = token_registration_legs(&admitted, &sources.account_legs);
            let account = keep_or_abandon(sources, minted, admitted, legs).await?;
            (account, registration.provider, registration.make_default)
        }
        ProviderAccountRegisterRequest::Resupply(resupply) => {
            let make_default = resupply.make_default;
            let (account_id, provider) = resupply_token(sources, resupply, &device).await?;
            (account_id, provider, make_default)
        }
    };
    if make_default != Some(true) {
        let publication = sources.accounts.publication().await;
        let account = publication
            .read(account_id.clone())
            .await
            .inspect_err(|error| {
                if !matches!(error, ProviderAccountRegistryError::NotFound) {
                    sources.observer.recover_watch(&account_id);
                }
            })?;
        sources.publisher.publish_change(
            ProviderAccountRegister::DESCRIPTOR.method,
            &device,
            &account,
        );
        let after = publication.automatic(&account.provider);
        sources.observer.watch_signed_in(&account);
        drop(publication);
        if account.has_pasted_credential()
            && account.is_default
            && let Some(after) = after
        {
            sources.account_switch.follow_login(
                account.provider.clone(),
                account.account_id.clone(),
                device,
                after,
            );
        }
        return Ok(account);
    }
    let made = sources
        .account_switch
        .make_current(
            SwitchTarget::Registration {
                account_id,
                provider,
            },
            device,
        )
        .await?;
    // The moves land on their own, after the answer.
    drop(made.settled);
    Ok(made.mark.account)
}

// A new home for a provider the service runs.
async fn mint(
    sources: &ProviderAccountMethodSources,
    provider: &ProviderId,
) -> Result<MintedAccount, HandlerError> {
    sources.providers.lookup(provider)?;
    Ok(sources.accounts.mint(provider.clone()).await?)
}

// The account legs a token registration's refused home is signed out through: none where the
// refusal came before the provider's status read, which then ran no provider in the home.
fn token_registration_legs<'legs>(
    admitted: &Result<(), TokenCustodyError>,
    legs: &'legs HashMap<ProviderId, Arc<dyn ProviderAccountLegs>>,
) -> Option<&'legs HashMap<ProviderId, Arc<dyn ProviderAccountLegs>>> {
    match admitted {
        Err(
            TokenCustodyError::NoStatusRead
            | TokenCustodyError::Home(_)
            | TokenCustodyError::Sealing(_),
        ) => None,
        Ok(()) | Err(_) => Some(legs),
    }
}

// A committed account owns its home even when the later read for the reply fails.
async fn keep_or_abandon<Failure: Into<HandlerError>>(
    sources: &ProviderAccountMethodSources,
    minted: MintedAccount,
    admitted: Result<(), Failure>,
    legs: Option<&HashMap<ProviderId, Arc<dyn ProviderAccountLegs>>>,
) -> Result<ProviderAccountId, HandlerError> {
    let account_id = minted.account_id().clone();
    let Err(failure) = admitted else {
        return Ok(account_id);
    };
    if let Err(error) = sources.accounts.abandon(minted, legs).await {
        tracing::warn!(
            account_id = account_id.as_str(),
            error = &error as &(dyn Error + 'static),
            "the home of a provider account that was not registered kept its mark; the next start \
             clears it"
        );
    }
    Err(failure.into())
}

// Check known name conflicts before asking the provider. The registry also enforces
// uniqueness at commit, while custody can still roll back the replacement.
async fn resupply_token(
    sources: &ProviderAccountMethodSources,
    resupply: TokenResupply,
    device: &DeviceId,
) -> Result<(ProviderAccountId, ProviderId), HandlerError> {
    let method = ProviderAccountRegister::DESCRIPTOR.method;
    // Wait for a sign-out to publish its new generation before replacing the credential.
    let _in_flight = sources
        .accounts_in_flight
        .take_when_free(|| {
            sources
                .accounts_in_flight
                .begin_or_wait(&resupply.account_id)
                .transpose()
        })
        .await?;
    let hold = sources.home_lock.hold(resupply.account_id).await;
    let account = sources.accounts.read(hold.key().clone()).await?;
    if account.provider != resupply.provider {
        return Err(DomainError::new(
            "The provider account is not registered",
            RefusalCode::ProviderAccountNotFound,
        )
        .into());
    }
    refuse_unnamed_rename(&account, resupply.display_label.as_ref())?;
    if let Some(display_label) = &resupply.display_label {
        sources
            .accounts
            .check_display_label_free(
                account.provider.clone(),
                account.account_id.clone(),
                display_label,
            )
            .await?;
    }
    let token: SecretString = resupply.non_interactive_token.into_secret();
    match sources
        .token_custody
        .replace(&hold, resupply.display_label, resupply.billing_mode, &token)
        .await
    {
        Ok(()) => {
            // A default switch can delay publication of this replacement. Withdraw the
            // old generation's resets while the account is still held.
            let _publication = sources.accounts.publication().await;
            sources.observer.invalidate_windows(&account.account_id);
            Ok((account.account_id, account.provider))
        }
        Err(
            error @ (TokenCustodyError::Sealing(_)
            | TokenCustodyError::Registry(_)
            | TokenCustodyError::Handing(_)),
        ) => {
            // Another window may have read the pending state. Publish the actual row
            // after a rollback, an unresolved write or a commit with a failed handoff.
            let publication = sources.accounts.publication().await;
            if matches!(error, TokenCustodyError::Handing(_)) {
                sources.observer.invalidate_windows(&account.account_id);
            }
            match publication.read(account.account_id.clone()).await {
                Ok(current) => {
                    sources.publisher.publish_change(method, device, &current);
                    if current.credential_generation != account.credential_generation {
                        sources.observer.watch_signed_in(&current);
                    }
                }
                Err(failure) => {
                    if matches!(error, TokenCustodyError::Handing(_))
                        && !matches!(failure, ProviderAccountRegistryError::NotFound)
                    {
                        sources.observer.recover_watch(&account.account_id);
                    }
                    tracing::warn!(
                        error = &failure as &(dyn Error + 'static),
                        "the account could not be read after a failed credential replacement"
                    );
                }
            }
            Err(error.into())
        }
        Err(error) => Err(error.into()),
    }
}

// Writes `request`'s settings, the wake switch on only once the helper is installed, and has the
// observer look at the account's windows again where a window switch changed; answers the helper's
// state after enabling the switch or turning it off on a machine with a helper.
async fn update_account(
    sources: &ProviderAccountMethodSources,
    request: ProviderAccountUpdateRequest,
    device: &DeviceId,
) -> Result<(RegisteredAccount, Option<ProviderWakeHelperState>), HandlerError> {
    let helper = sources
        .wake_helper
        .as_deref()
        .filter(|_| request.wake_for_window_start_enabled.is_some());
    // A last uninstall must finish before a later enable can trust the installation.
    // Only wake settings queue behind a prompt. Account publication is held separately.
    let _wake_change = match helper {
        Some(helper) => Some(helper.settings().write().await),
        None => None,
    };
    let account = sources.accounts.read(request.account_id).await?;
    let turns_wake_off = account.wake_for_window_start_enabled
        && request.wake_for_window_start_enabled == Some(false);
    let mut wake_for_window_start_enabled = request.wake_for_window_start_enabled;
    let mut wake_helper = None;
    if let Some(helper) = helper
        && request.wake_for_window_start_enabled == Some(true)
    {
        let installed = install_wake_helper(helper).await;
        if matches!(installed, ProviderWakeHelperState::NotInstalled { .. }) {
            wake_for_window_start_enabled = Some(false);
        }
        wake_helper = Some(installed);
    }
    let is_window_change = request.window_start_enabled.is_some()
        || turns_wake_off
        || request.wake_for_window_start_enabled == Some(true);
    let publication = sources.accounts.publication().await;
    let account = change_settings(
        sources,
        &account,
        AccountSettingsChange {
            display_label: request.display_label,
            billing_mode: request.billing_mode,
            probe_enabled: request.probe_enabled,
            window_start_enabled: request.window_start_enabled,
            wake_for_window_start_enabled,
        },
    )
    .await?;
    // A later switch can change the mark while the machine's helper is being removed.
    sources
        .publisher
        .publish_change(ProviderAccountUpdate::DESCRIPTOR.method, device, &account);
    // Keep the schedule in the same order as the committed settings. Helper cleanup can
    // outlast a newer edit, and still runs if arming this schedule failed.
    let observed = if request.probe_enabled.is_some() {
        sources.observer.watch(&account)
    } else {
        if is_window_change {
            sources.observer.look_at_windows(&account);
        }
        Ok(())
    };
    drop(publication);
    if let Some(helper) = helper
        && turns_wake_off
    {
        wake_helper = Some(remove_unused_wake_helper(sources, helper).await?);
    }
    observed?;
    Ok((account, wake_helper))
}

// The helper installed where it is not already, behind one administrator prompt; a failed install
// answers its reason.
async fn install_wake_helper(helper: &dyn MachineWakeHelper) -> ProviderWakeHelperState {
    // An installed helper disabled in system settings is still installed. The machine's
    // status reports that choice separately.
    if matches!(
        helper.status().await,
        Ok(WakeHelperStatus::Installed | WakeHelperStatus::TurnedOff)
    ) {
        return ProviderWakeHelperState::Installed {};
    }
    match helper.install().await {
        Ok(()) => ProviderWakeHelperState::Installed {},
        Err(error) => wake_helper_not_installed(&error),
    }
}

// Remove a present helper only after the last switch turns off. An already absent helper
// needs no prompt. A failed removal is logged and leaves the helper installed.
async fn remove_unused_wake_helper(
    sources: &ProviderAccountMethodSources,
    helper: &dyn MachineWakeHelper,
) -> Result<ProviderWakeHelperState, HandlerError> {
    if matches!(helper.status().await, Ok(WakeHelperStatus::Missing)) {
        return Ok(ProviderWakeHelperState::NotInstalled {
            reason: FreeFormText::new("The wake helper is missing".to_owned())
                .expect("the missing helper's reason is text"),
        });
    }
    if sources.accounts.uses_wake_helper().await? || !sources.observer.release_wakes().await {
        return Ok(ProviderWakeHelperState::Installed {});
    }
    match helper.uninstall().await {
        Ok(()) => Ok(ProviderWakeHelperState::NotInstalled {
            reason: FreeFormText::new(WAKE_HELPER_REMOVED_REASON.to_owned())
                .expect("the removal's reason is text"),
        }),
        Err(error) => {
            tracing::warn!(
                error = &error as &(dyn Error + 'static),
                "the wake helper no account uses could not be removed"
            );
            Ok(ProviderWakeHelperState::Installed {})
        }
    }
}

// Writes `change` on `account`, a rename refused on an account the person did not name.
async fn change_settings(
    sources: &ProviderAccountMethodSources,
    account: &RegisteredAccount,
    change: AccountSettingsChange,
) -> Result<RegisteredAccount, HandlerError> {
    refuse_unnamed_rename(account, change.display_label.as_ref())?;
    sources
        .observer
        .withdraw_before_settings(&account.account_id, &change);
    Ok(sources
        .accounts
        .change_settings(account.account_id.clone(), change)
        .await?)
}

// Only pasted credentials have a name the person can change.
fn refuse_unnamed_rename(
    account: &RegisteredAccount,
    display_label: Option<&DisplayLabel>,
) -> Result<(), HandlerError> {
    if display_label.is_some() && account.display_label.is_none() {
        return Err(DomainError::new(
            "Only an account added from a pasted token or API key can be renamed",
            RefusalCode::ProviderAccountRenameRefused,
        )
        .into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::sync::Arc;

    use rstest::rstest;
    use sidekicks_contracts::keychain::KeychainRefusalCause;
    use sidekicks_provider::account::credential_home::test_legs::RecordedSignOuts;
    use sidekicks_provider::account::errors::ProviderAccountRegistryError;
    use sidekicks_provider::account::registry::open_test_registry;
    use sidekicks_provider::account::token_custody::TokenCustodyError;
    use sidekicks_provider::driver::contract::account::ProviderAccountLegs;
    use sidekicks_provider::driver::contract::error::DriverError;
    use sidekicks_provider::driver::stand_in_providers::stand_in_descriptor_of;
    use sidekicks_provider::driver::test_registry::first_provider;
    use sidekicks_store::credential_store::KeychainRefusal;
    use sidekicks_store::database::writer::test_file::TestDatabase;

    use super::token_registration_legs;
    use crate::daemon::schema::schema_parts;

    // A token registration the custody refused has its minted home signed out only where the
    // refusal came after the provider's status read ran in it. Killed by no legs for every refusal
    // (a token the provider read is left signed in) and by legs for a refusal before the read (a
    // sign-out where no provider ran).
    #[rstest]
    #[case::no_status_read(TokenCustodyError::NoStatusRead, 0)]
    #[case::sealing(
        TokenCustodyError::Sealing(KeychainRefusal::of_test_keychain(
            KeychainRefusalCause::Unavailable
        )),
        0
    )]
    #[case::not_accepted(TokenCustodyError::NotAccepted, 1)]
    #[case::status_read(TokenCustodyError::StatusRead(DriverError::Internal("unread".into())), 1)]
    #[case::registry(
        TokenCustodyError::Registry(ProviderAccountRegistryError::DisplayLabelTaken),
        1
    )]
    #[tokio::test]
    async fn a_refused_token_registration_signs_out_only_a_home_a_provider_read(
        #[case] refusal: TokenCustodyError,
        #[case] sign_outs: usize,
    ) {
        let database = TestDatabase::new(schema_parts());
        let data_folder = tempfile::tempdir().expect("a data folder");
        let (registry, _writer) = open_test_registry(
            &database,
            data_folder.path(),
            Arc::new(stand_in_descriptor_of),
        )
        .await;
        let provider = first_provider();
        let recorded = Arc::new(RecordedSignOuts::default());
        let legs = HashMap::from([(
            provider.clone(),
            Arc::clone(&recorded) as Arc<dyn ProviderAccountLegs>,
        )]);
        let minted = registry
            .mint(provider)
            .await
            .expect("a new account is minted");
        let home = minted.home().path().to_path_buf();
        let admitted: Result<(), TokenCustodyError> = Err(refusal);

        registry
            .abandon(minted, token_registration_legs(&admitted, &legs))
            .await
            .expect("the minted home's mark is cleared");

        assert_eq!(recorded.signed_out().len(), sign_outs);
        assert!(!home.exists(), "the refused registration's home is removed");
    }
}
