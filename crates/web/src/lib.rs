//! Spec 01, The web bridge: `tender web`. Its pure core admits each request, holds the
//! credentials of a run and signs the bridge's answers; its shell, `bridge`, does the IO and
//! serves the page `build.rs` compiles.

pub mod admit;
pub mod bridge;
pub mod credential;
mod hex;
pub mod mac;
#[cfg(test)]
mod page_fixtures;

/// The page's files: its HTML at `/`, its stylesheet and its compiled scripts.
pub static ASSETS: &[admit::Asset] = include!(concat!(env!("OUT_DIR"), "/assets.rs"));
