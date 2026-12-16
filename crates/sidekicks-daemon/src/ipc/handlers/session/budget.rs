//! The inspector's reads of a session's spend and the receipt that adds up to it.

use std::sync::Arc;

use futures::FutureExt as _;
use sidekicks_contracts::orchestration::{SessionBudgetRead, SessionCostReceiptRead};
use sidekicks_ipc::registry::{HandlerContext, MethodRegistryBuilder, RegistrationError};

use crate::orchestration::budget_accountant::BudgetAccountant;

/// Registers the budget and cost receipt reads over one accountant.
pub(crate) fn register(
    registry: &mut MethodRegistryBuilder,
    accountant: Arc<BudgetAccountant>,
) -> Result<(), RegistrationError> {
    let budget = Arc::clone(&accountant);
    registry.register::<SessionBudgetRead, _>(move |request, _context: HandlerContext| {
        let budget = Arc::clone(&budget);
        async move { budget.budget(request.session_id).await }.boxed()
    })?;
    registry.register::<SessionCostReceiptRead, _>(move |request, _context: HandlerContext| {
        let accountant = Arc::clone(&accountant);
        async move { accountant.receipt(request.session_id).await }.boxed()
    })
}
