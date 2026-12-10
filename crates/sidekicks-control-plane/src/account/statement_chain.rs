//! The account's statement chain as a signed-in machine reads it: its statements after a given
//! one in chain order, so a service signing in reads the chain and verifies the keys it names.

use axum::Json;
use axum::extract::{Extension, State};
use sidekicks_contracts::device::{DeviceStatementListRequest, DeviceStatementListResponse};

use crate::account::AccountRoutes;
use crate::account_store::{SharedAccountStore, list_chain, list_statements_after};
use crate::server::received_json::ReceivedJson;
use crate::server::router::{ControlPlaneRefusal, RequestId, SignedInUser};

/// Answers the signed-in caller's statements after `after`, from the chain's opening when `after`
/// is `null`. An `after` that is no statement of the caller's chain is refused
/// `device.statement.notFound`.
pub(crate) async fn list_statements<S, V, L>(
    State(routes): State<AccountRoutes<S, V, L>>,
    request_id: Option<Extension<RequestId>>,
    caller: SignedInUser,
    ReceivedJson(DeviceStatementListRequest { after }): ReceivedJson<DeviceStatementListRequest>,
) -> Result<Json<DeviceStatementListResponse>, ControlPlaneRefusal>
where
    S: SharedAccountStore,
{
    let request_id = request_id.map(|Extension(request_id)| request_id);
    let SignedInUser { user_id } = caller;
    let listed = routes
        .store
        .run_step(move |store| match after {
            None => list_chain(store, &user_id).map(Some),
            Some(after) => list_statements_after(store, &user_id, &after),
        })
        .await
        .map_err(|error| {
            ControlPlaneRefusal::refuse_internal_failure(request_id.as_ref(), &error)
        })?;
    let Some(statements) = listed else {
        return Err(ControlPlaneRefusal::refuse_unknown_statement());
    };
    Ok(Json(DeviceStatementListResponse { statements }))
}
