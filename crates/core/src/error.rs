//! Spec 01, The API: what kind of failure a wallet error is, so every surface classifies it
//! the same way.

/// What kind of failure a wallet operation hit.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ErrorKind {
    /// The wallet's own fault: a corrupt store, an unexpected node failure or a bad clock.
    Internal,
    /// A rule the caller or request broke (an amount, a fee limit, an expiry, a send refusal).
    Rule,
    /// The wallet's current state refuses the operation (no channel yet, a duplicate payment).
    State,
    /// Something that may pass (the channel reestablishing, the LSP unreachable, stopping).
    Transient,
}
