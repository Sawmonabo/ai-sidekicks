//! A sign-in remains attached to the exact declaration that authorized it, even on
//! machines where the selected account cannot use the server.

use std::sync::Arc;

use futures::future::BoxFuture;
use secrecy::SecretString;
use serde::{Deserialize, Serialize};
use sidekicks_contracts::canonical_json::digest_canonical_json;
use sidekicks_contracts::mcp::governance::McpServerSignInUnsupportedReason;
use sidekicks_contracts::mcp::server::McpServerBindingRef;
use sidekicks_contracts::mcp::server::config::{McpServerAddress, McpServerConfigView};
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::release_manifest::Sha256Hex;
use sidekicks_ipc::registry::HandlerError;
use sidekicks_provider::driver::contract::ProviderDriver;
use sidekicks_provider::driver::contract::sign_in::{
    McpNativeSignIn, McpServerAddressRead, McpSignInPurpose, McpSignInSelection,
};
use sidekicks_provider::driver::mcp_server::address::McpSignInEndpoint;
use sidekicks_provider::driver::mcp_server::read::{
    McpAccountSignIn, McpServerDeclaration, McpServerSignInSettings,
};

use super::{EnvironmentRowReads, SignInTargetReads};
use crate::binding::{check_policy, declared_root, root_folder};
use crate::errors::McpRefusal;
use crate::sign_in::address_digest::ServerAddressDigest;

/// The source of the original sign-in. Only an owner-issued client needs this saved
/// beside the grant, to resolve the current secret again without changing accounts.
#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SignInSource {
    /// The original provider, project, place and name.
    pub(crate) binding: McpServerBindingRef,
    /// The account permitted to read this entry, if the provider has any.
    pub(crate) account: Option<ProviderAccountId>,
    /// The selected account when the person started the flow.
    pub(crate) selected: Option<ProviderAccountId>,
    /// Whether the provider keeps this sign-in.
    pub(crate) native: bool,
    /// The profile and declaration comparison for an entry reached at an address.
    pub(crate) profile: Option<Sha256Hex>,
}

/// Checks the source before consent, exchange and settlement. Only renewal or revocation
/// of an owner-issued client can request a fresh secret.
pub trait OwnerClientSecretReads: Send + Sync {
    /// Refuses an unreadable, changed or disallowed source. A user switch invalidates
    /// a pending consent, while a saved grant stays with its original permitted account.
    fn review<'a>(
        &'a self,
        source: &'a SignInSource,
        address: &'a McpServerAddress,
        owner_client: Option<&'a str>,
    ) -> BoxFuture<'a, Result<Option<SecretString>, HandlerError>>;
}

pub(super) fn metadata_address(
    settings: Option<&McpServerSignInSettings>,
) -> Result<Option<reqwest::Url>, McpServerSignInUnsupportedReason> {
    let Some(text) = settings.and_then(|entry| entry.authorization_server_metadata_url.as_deref())
    else {
        return Ok(None);
    };
    let url = reqwest::Url::parse(text)
        .map_err(|_| McpServerSignInUnsupportedReason::MetadataAddressUnreadable)?;
    if url.scheme() != "https" {
        return Err(McpServerSignInUnsupportedReason::MetadataAddressNotHttps);
    }
    Ok(Some(url))
}

/// A sign-out follows the exact held grant, including when a later policy change
/// prevents resolving its address. A sign-in follows the best available declaration.
pub(in crate::sign_in) enum ObservedTarget<'a> {
    /// A provider decision or the displayed declaration before address expansion.
    Declaration,
    /// The inventory already resolved this endpoint during its credential lookup.
    Reached(McpSignInEndpoint),
    /// The exact revocable shared grant.
    SharedGrant(&'a ServerAddressDigest),
}

fn changed(binding: &McpServerBindingRef) -> HandlerError {
    McpRefusal::ServerConfigUnreadable {
        binding: Box::new(binding.clone()),
    }
    .into()
}

/// Shared grants can use another permitted account. A native grant never can.
pub(super) fn observed_sign_in(
    declaration: &McpServerDeclaration,
    target: ObservedTarget<'_>,
) -> Sha256Hex {
    let (native, endpoint) = match &declaration.account_sign_in {
        Some(McpAccountSignIn::Reported {
            selected,
            endpoint,
            native,
        }) => (native.and(selected.as_ref()), Some(*endpoint)),
        _ => (None, None),
    };
    let (grant, endpoint) = match target {
        ObservedTarget::SharedGrant(digest) => (Some(digest.as_str()), None),
        ObservedTarget::Reached(address) => (None, Some(address)),
        ObservedTarget::Declaration => (None, endpoint),
    };
    // With no held credentials, inventory need not expand a private address.
    let declared = match &declaration.config {
        McpServerConfigView::Http { url, .. } | McpServerConfigView::Sse { url, .. }
            if endpoint.is_none() && grant.is_none() =>
        {
            Some(url)
        }
        _ => None,
    };
    digest_canonical_json(&serde_json::json!({
        "binding": declaration.binding,
        "native": declaration.native_sign_in().is_some(),
        "account": native,
        "endpoint": endpoint,
        "declared": declared,
        "grant": grant,
    }))
    .expect("sign-in comparisons have bounded JSON depth")
}

/// Refuse a stale displayed action. Direct commands resolve their target afresh.
pub(in crate::sign_in) fn check_target(
    declaration: &McpServerDeclaration,
    observed: Option<&Sha256Hex>,
    target: ObservedTarget<'_>,
) -> Result<(), HandlerError> {
    if observed.is_some_and(|value| *value != observed_sign_in(declaration, target)) {
        return Err(changed(&declaration.binding));
    }
    Ok(())
}

/// Verify the provider's report against the actual entry used to start authorization.
pub(super) fn check_launch(
    declaration: &McpServerDeclaration,
    observed: Option<&Sha256Hex>,
    address: &McpServerAddress,
) -> Result<(), HandlerError> {
    if let Some(McpAccountSignIn::Reported { endpoint, .. }) = &declaration.account_sign_in {
        if McpSignInEndpoint::of(address.as_str())? != *endpoint {
            return Err(changed(&declaration.binding));
        }
        return Ok(());
    }
    // Some shared entries were already expanded by the inventory's custody lookup.
    // Compare that evidence to the actual address read for launch.
    if observed
        .is_some_and(|value| *value != observed_sign_in(declaration, ObservedTarget::Declaration))
    {
        check_target(
            declaration,
            observed,
            ObservedTarget::Reached(McpSignInEndpoint::of(address.as_str())?),
        )?;
    }
    Ok(())
}

/// A missing selected report has no authority, including over shared grants.
pub(super) fn check_route(
    declaration: &McpServerDeclaration,
    selected: Option<&ProviderAccountId>,
) -> Result<(), HandlerError> {
    match &declaration.account_sign_in {
        None => Ok(()),
        Some(McpAccountSignIn::Reported {
            selected: account, ..
        }) if account.as_ref() == selected => Ok(()),
        Some(_) => Err(changed(&declaration.binding)),
    }
}

fn native_account<'a>(
    binding: &McpServerBindingRef,
    accounts: &[ProviderAccountId],
    selected: Option<&'a ProviderAccountId>,
) -> Result<Option<&'a ProviderAccountId>, HandlerError> {
    if selected.is_some_and(|id| !accounts.contains(id)) {
        return Err(changed(binding));
    }
    Ok(selected)
}

/// The selected account and its native route must still be available.
/// A keep-out can prevent a new sign-in but cannot prevent revocation.
pub(in crate::sign_in) fn native_flow(
    driver: &Arc<dyn ProviderDriver>,
    binding: &McpServerBindingRef,
    accounts: &[ProviderAccountId],
    selected: Option<&ProviderAccountId>,
) -> Result<(ProviderAccountId, Arc<dyn McpNativeSignIn>), HandlerError> {
    let unsupported = || {
        HandlerError::Refused(
            McpRefusal::ServerSignInUnsupported {
                binding: Box::new(binding.clone()),
                reason: McpServerSignInUnsupportedReason::NoProviderFlow,
            }
            .into(),
        )
    };
    let account = native_account(binding, accounts, selected)?.ok_or_else(unsupported)?;
    let route = Arc::clone(driver)
        .native_mcp_sign_in(binding)
        .ok_or_else(unsupported)?;
    Ok((account.clone(), route))
}

pub(super) fn permitted_account(
    declaration: &McpServerDeclaration,
    accounts: &[ProviderAccountId],
    selected: Option<&ProviderAccountId>,
) -> Result<Option<ProviderAccountId>, HandlerError> {
    check_route(declaration, selected)?;
    let binding = &declaration.binding;
    let root = declared_root(binding);
    let check = |account| check_policy(binding, &declaration.kept_out_by, root.as_ref(), account);
    if declaration.native_sign_in().is_some() {
        let selected = native_account(binding, accounts, selected)?;
        check(selected).map_err(|reason| HandlerError::Refused(reason.into()))?;
        return Ok(selected.cloned());
    }
    if accounts.is_empty() {
        check(None).map_err(|reason| HandlerError::Refused(reason.into()))?;
        return Ok(None);
    }
    let mut denied = None;
    for account in selected
        .filter(|id| accounts.contains(id))
        .into_iter()
        .chain(accounts)
    {
        match check(Some(account)) {
            Ok(()) => return Ok(Some(account.clone())),
            Err(reason) => denied = Some(reason),
        }
    }
    Err(HandlerError::Refused(
        denied.expect("a nonempty account list").into(),
    ))
}

impl OwnerClientSecretReads for SignInTargetReads {
    fn review<'a>(
        &'a self,
        source: &'a SignInSource,
        address: &'a McpServerAddress,
        owner_client: Option<&'a str>,
    ) -> BoxFuture<'a, Result<Option<SecretString>, HandlerError>> {
        Box::pin(async move {
            let binding = &source.binding;
            let refused = || {
                HandlerError::Refused(
                    McpRefusal::ServerConfigUnreadable {
                        binding: Box::new(binding.clone()),
                    }
                    .into(),
                )
            };
            let (declaration, accounts, selected) = self
                .find_declaration(binding, super::SignInRead::Review)
                .await?;
            let native = declaration.native_sign_in().is_some();
            let settings = declaration.sign_in_settings;
            if source.native != native
                || (owner_client.is_none()
                    && selected.get(binding.provider()) != source.selected.as_ref())
                || source
                    .account
                    .as_ref()
                    .map_or(!accounts.is_empty(), |id| !accounts.contains(id))
                || owner_client.is_some_and(|id| {
                    Some(id)
                        != settings
                            .as_ref()
                            .and_then(|settings| settings.client_id.as_deref())
                })
                || metadata_address(settings.as_ref()).is_err()
            {
                return Err(refused());
            }
            let root = declared_root(binding);
            check_policy(
                binding,
                &declaration.kept_out_by,
                root.as_ref(),
                source.account.as_ref(),
            )
            .map_err(|reason| HandlerError::Refused(reason.into()))?;
            let driver = self.providers.lookup(binding.provider())?;
            let (every_project_rows, project_rows) = EnvironmentRowReads::read(self)
                .await?
                .rows_of(&self.projects, binding)
                .await?;
            let request = McpServerAddressRead {
                binding: binding.clone(),
                provider_account_id: source.account.clone(),
                root_folder: root.as_ref().map(root_folder),
                every_project_rows,
                project_rows,
            };
            let profile = source.profile.clone().ok_or_else(refused)?;
            let purpose = McpSignInPurpose::Review {
                profile,
                address: address.clone(),
                needs_secret: owner_client.is_some(),
            };
            let entry = driver
                .read_mcp_sign_in_entry(request, McpSignInSelection { settings, purpose })
                .await?;
            Ok(entry.owner_client_secret)
        })
    }
}

/// A pending consent. This handle never enters persistent storage.
#[derive(Clone)]
pub(in crate::sign_in) struct SignInReview {
    pub(in crate::sign_in) source: SignInSource,
    pub(in crate::sign_in) address: McpServerAddress,
    pub(in crate::sign_in) reads: std::sync::Arc<dyn OwnerClientSecretReads>,
}

/// A change to the entry or its permissions invalidated a pending sign-in.
#[derive(Debug, thiserror::Error)]
#[error("the MCP sign-in no longer has its original server or account")]
pub(in crate::sign_in) struct SignInChanged;

impl SignInReview {
    pub(in crate::sign_in) async fn check(&self) -> Result<(), SignInChanged> {
        self.reads
            .review(&self.source, &self.address, None)
            .await
            .map(|_| ())
            .map_err(|_| SignInChanged)
    }
}
