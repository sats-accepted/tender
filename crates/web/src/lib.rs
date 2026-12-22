//! Spec 01, The web bridge: the pure core of `tender web`, with no IO. It admits each request,
//! holds the credentials of a run and signs the bridge's answers.

pub mod admit;
pub mod credential;
mod hex;
pub mod mac;
