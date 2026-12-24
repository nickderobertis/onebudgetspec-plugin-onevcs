//! onebudgetspec's transport over onevcs: version control and its host are reached through
//! onevcs alone, and nothing here starts `git` or `gh` itself.
//!
//! Budget semantics stay in `onebudgetspec-core`, whose wire types these functions take
//! and return unchanged. This crate adds:
//!
//! - [`reporter`], which answers a `PublishRequest` with a `DeliveryResult`, keeping one
//!   standing comment per destination and key.
//! - [`history`], which reads a base branch's saved history, the newest compact file with the
//!   base pushes after it folded in or else the 20-commit `RollingHistory`, from its runs'
//!   artifacts, proving their provenance with host facts and the checkout's ancestry.
//! - [`provider`], the history provider: [`OnevcsProvider`] implements
//!   `onebudgetspec_core::history::provider::Provider`, and the `onebudgetspec-provider`
//!   binary speaks the same thing as the provider protocol.
//!
//! A transport failure is an answer rather than a change to a budget verdict: no module
//! reads or alters one.
//!
//! # Compatibility
//!
//! This crate requires `onebudgetspec-core` 0.4 and `onevcs` 0.77. Because its public API
//! takes and returns both libraries' types, adopting them is a breaking change: a consumer
//! moves to them together with this crate.

pub mod history;
pub mod provider;
pub mod reporter;

mod ancestry;
mod checkout;

pub use provider::OnevcsProvider;
