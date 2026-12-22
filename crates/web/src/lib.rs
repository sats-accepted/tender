//! Spec 01, The web bridge: `tender web`. Its pure core admits each request, holds the
//! credentials of a run and signs the bridge's answers; its shell, `bridge`, does the IO.

pub mod admit;
pub mod bridge;
pub mod credential;
mod hex;
pub mod mac;
