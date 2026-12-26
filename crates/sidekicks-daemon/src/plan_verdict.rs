//! A plan's verdict: what the daemon does when the person keeps planning, builds the plan, or hands
//! it to a fresh session. The hand-off runs the steps after the verdict's pivot under the plan's
//! lock and seeds the fresh session; the seed composes the opening message that carries the plan
//! into it; the resolution passes every verdict through one entry and settles it, and the build
//! builds the plan in its planning session.

mod build;
pub(crate) mod hand_off;
mod owner;
pub(crate) mod resolve;
pub(crate) mod seed;
