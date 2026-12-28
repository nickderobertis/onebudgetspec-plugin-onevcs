//! onebudgetspec's transport over onevcs: version control and its host are reached through
//! onevcs alone, and nothing here starts `git` or `gh` itself.
//!
//! Budget semantics stay in `onebudgetspec-core`, whose wire types these functions take
//! and return unchanged. This crate adds:
//!
//! - [`reporter`], which answers a `PublishRequest` with a `DeliveryResult`, keeping one
//!   standing comment per destination and key.
//! - [`history`], which reads a base branch's saved history, the newest checkpoint with the base
//!   pushes after it folded in or else the 20-commit `RollingHistory`, from its runs'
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
//! This crate requires `onebudgetspec-core` 0.4 and `onevcs` 0.78.1 through 0.80. Its public
//! API takes and returns both libraries' types, so a consumer must link the same `onevcs` as
//! this crate, and dropping a release from either range is a breaking change. Cargo picks the
//! newest `onevcs` in the range for a new lockfile: a consumer that pins an older one there
//! runs `cargo update -p onevcs@<newest> --precise <pinned>` once to link a single copy.

pub mod history;
pub mod provider;
pub mod reporter;

mod ancestry;
mod checkout;

pub use provider::OnevcsProvider;
