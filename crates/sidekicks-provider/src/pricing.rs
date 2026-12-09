//! What a provider's requests cost, kept apart from any one provider: the price list's rates and
//! everything that prices a request from them, the repricing of requests held until a copy or a
//! sign-in kind prices them, the receiver of the providers' telemetry exports, each process's
//! export status, and the read of a provider's own usage files while its export is absent.

use std::error::Error;

pub mod decimal;
pub mod export_status;
mod fetch;
pub mod held;
pub mod list;
pub mod live;
pub mod quote;
pub mod receiver;
pub mod rule;
pub mod store;
#[cfg(any(test, feature = "test-support"))]
pub mod test_fixture;
pub mod usage_files;

/// A failure a pricing port or store answers, boxed so each port keeps its own error type.
pub type BoxedError = Box<dyn Error + Send + Sync>;
