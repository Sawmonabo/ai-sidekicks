//! The deployed Worker: its fetch entry, and the account object, the Durable Object that keeps the
//! account's data in its SQLite storage and serves the account's routes over it, counting the
//! sign-in routes' requests there. A panic answers 500 and resets the WebAssembly instance, so no
//! path here panics.

use std::cell::OnceCell;

use ::worker::{
    Context, DurableObject, Env, HttpRequest, Request, Response, Result, State, durable_object,
    event,
};
use axum::Router;
use axum::body::Body;
use axum::http::Response as HttpResponse;
use axum::response::IntoResponse;
use tower_service::Service;

use crate::account::settings::AccountSettings;
use crate::account::webauthn::authenticator_list::WorkerAuthenticatorList;
use crate::account::webauthn::verifier::WorkerPasskeyVerifier;
use crate::account::{AccountRoutes, build_account_router};
use crate::account_store::{AccountObjectStore, AccountStoreError, apply_schema};
use crate::rate_limit::enforcement_pipeline::{AccountObjectAdmission, CleanupError, clean_up};
use crate::rate_limit::limiter::{Clock, read_wall_clock};
use crate::relay::worker::{self as relay, Retirements};
use crate::server::host::{self, CLIENT_ADDRESS_HEADER, REQUEST_ID_HEADER, read_setting};
use crate::server::log_internal_failure;
use crate::server::router::{ControlPlaneRefusal, RequestId, SourceAddress, add_refusal_fallbacks};

/// The deployed account's existing writer and authenticator.
pub(crate) type WorkerRoutes =
    AccountRoutes<AccountObjectStore, WorkerPasskeyVerifier, WorkerAuthenticatorList>;

/// The account object: one per account, named `account`, the one writer of the account's data.
#[durable_object]
pub struct AccountObject {
    state: State,
    env: Env,
    // The account router, built over this instance's store on its first request with the schema
    // built; a failed build is logged and tried again on the next request.
    router: OnceCell<(Router, WorkerRoutes, AccountObjectStore)>,
    // A forwarding object can outlive this instance. Join concurrent cold requests
    // until its socket attachments have been read, before the first account mutation.
    attached: futures::lock::Mutex<bool>,
    retired: Retirements,
    // The one clock the routes, their admission and the alarm read.
    clock: Clock,
}

/// An alarm the account object could not finish; the cause is kept.
#[derive(Debug, thiserror::Error)]
enum AlarmError {
    /// The store could not be opened.
    #[error("the account object's store could not be opened")]
    Store(#[from] AccountStoreError),
    /// The rate limit's cleanup failed.
    #[error("the rate limit's cleanup failed")]
    Cleanup(#[from] CleanupError),
}

#[event(fetch)]
async fn fetch(request: HttpRequest, env: Env, _context: Context) -> Result<HttpResponse<Body>> {
    Ok(host::serve(request, env).await)
}

impl DurableObject for AccountObject {
    fn new(state: State, env: Env) -> Self {
        Self {
            state,
            env,
            router: OnceCell::new(),
            attached: futures::lock::Mutex::new(false),
            retired: Retirements::default(),
            clock: read_wall_clock,
        }
    }

    async fn fetch(&self, request: Request) -> Result<Response> {
        let request_id = request.headers().get(REQUEST_ID_HEADER)?.map(RequestId);
        let source_address = request.headers().get(CLIENT_ADDRESS_HEADER)?;
        let (router, routes, store) = match self.open_router() {
            Ok(router) => router,
            Err(error) => {
                let refusal =
                    ControlPlaneRefusal::refuse_internal_failure(request_id.as_ref(), &error);
                return Response::try_from(refusal.into_response());
            }
        };
        {
            let mut attached = self.attached.lock().await;
            if !*attached {
                relay::restore(&self.env, routes, store, &self.retired).await?;
                *attached = true;
            }
        }
        let response = if relay::internal(&request.path()) {
            relay::account(routes, store, &self.retired, request).await
        } else {
            self.dispatch(router.clone(), request, source_address, request_id)
                .await
        };
        self.retired.flush(&self.env).await?;
        response
    }

    // Drops the counted requests whose window has passed and re-arms for the next address whose
    // window empties; a failure is logged and returned, so Cloudflare retries the alarm.
    async fn alarm(&self) -> Result<Response> {
        match self.clean_up().await {
            Ok(()) => Response::empty(),
            Err(error) => {
                log_internal_failure(None, &error);
                Err(::worker::Error::RustError(error.to_string()))
            }
        }
    }
}

impl AccountObject {
    async fn dispatch(
        &self,
        mut router: Router,
        request: Request,
        source_address: Option<String>,
        request_id: Option<RequestId>,
    ) -> Result<Response> {
        let mut request = HttpRequest::try_from(request)?.map(Body::new);
        request
            .extensions_mut()
            .insert(::worker::send::SendWrapper::new(self.env.clone()));
        if let Some(source_address) = source_address {
            request
                .extensions_mut()
                .insert(SourceAddress(source_address));
        }
        if let Some(request_id) = request_id {
            request.extensions_mut().insert(request_id);
        }
        match router.call(request).await {
            Ok(response) => Response::try_from(response),
            Err(infallible) => match infallible {},
        }
    }

    async fn clean_up(&self) -> std::result::Result<(), AlarmError> {
        let store = self.open_store()?;
        clean_up(&self.state.storage(), &store, self.clock).await?;
        Ok(())
    }

    // The object's store with the account's schema built, which an object holding none gets on
    // its first request or alarm.
    fn open_store(&self) -> std::result::Result<AccountObjectStore, AccountStoreError> {
        let store = AccountObjectStore::new(&self.state.storage());
        apply_schema(&store)?;
        Ok(store)
    }

    fn open_router(
        &self,
    ) -> std::result::Result<&(Router, WorkerRoutes, AccountObjectStore), AccountStoreError> {
        if let Some(router) = self.router.get() {
            return Ok(router);
        }
        let store = self.open_store()?;
        let settings = AccountSettings::read(|name| read_setting(&self.env, name));
        let routes = AccountRoutes::new(
            store.clone(),
            WorkerPasskeyVerifier,
            WorkerAuthenticatorList,
            settings,
            self.clock,
        );
        let admission =
            AccountObjectAdmission::new(store.clone(), self.state.storage(), self.clock);
        let router = add_refusal_fallbacks(build_account_router(routes.clone(), admission));
        Ok(self.router.get_or_init(|| (router, routes, store)))
    }
}
