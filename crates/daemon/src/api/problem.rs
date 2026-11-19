//! Spec 01, The API: an error as RFC 9457 Problem Details.

use std::error::Error;

use axum::Json;
use axum::http::StatusCode;
use axum::http::header::CONTENT_TYPE;
use axum::response::{IntoResponse, Response};
use serde::Serialize;
use utoipa::ToSchema;
use wallet_core::report::chain;
use wallet_node::{BalanceError, NodeError};

/// Each failure mode the API answers, with its status and wording.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ProblemType {
    ChainSyncFailed,
    MethodNotAllowed,
    NotFound,
    Stopping,
}

impl ProblemType {
    fn status(self) -> StatusCode {
        match self {
            Self::ChainSyncFailed | Self::Stopping => StatusCode::SERVICE_UNAVAILABLE,
            Self::MethodNotAllowed => StatusCode::METHOD_NOT_ALLOWED,
            Self::NotFound => StatusCode::NOT_FOUND,
        }
    }

    fn slug(self) -> &'static str {
        match self {
            Self::ChainSyncFailed => "chain-sync-failed",
            Self::MethodNotAllowed => "method-not-allowed",
            Self::NotFound => "not-found",
            Self::Stopping => "stopping",
        }
    }

    fn title(self) -> &'static str {
        match self {
            Self::ChainSyncFailed => "Syncing with the chain failed",
            Self::MethodNotAllowed => "Method not allowed",
            Self::NotFound => "No such resource",
            Self::Stopping => "The wallet is stopping",
        }
    }

    fn detail(self) -> &'static str {
        match self {
            Self::ChainSyncFailed => {
                "The wallet could not sync with its chain source; ask again once it answers."
            }
            Self::MethodNotAllowed => {
                "This resource takes only the methods its Allow header lists."
            }
            Self::NotFound => "Nothing is at this path; /openapi.json lists the paths there are.",
            Self::Stopping => "The wallet is stopping; ask again once it has started.",
        }
    }
}

/// An error the API answers with: its type, and the error with every cause it carries.
pub struct Problem {
    kind: ProblemType,
    causes: Vec<String>,
}

/// The Problem Details object an error is written as.
#[derive(Debug, Eq, PartialEq, Serialize, ToSchema)]
pub struct ProblemDetails {
    /// The problem's type: a path under `/problems/`.
    #[serde(rename = "type")]
    kind: String,
    title: &'static str,
    status: u16,
    /// What happened, and what would let the request through.
    detail: &'static str,
    /// The error with every cause it carries, outermost first.
    causes: Vec<String>,
}

impl Problem {
    fn new(kind: ProblemType, error: Option<&(dyn Error + 'static)>) -> Self {
        Self {
            kind,
            causes: error.map(chain).unwrap_or_default(),
        }
    }

    pub fn of(kind: ProblemType) -> Self {
        Self::new(kind, None)
    }

    fn details(self) -> ProblemDetails {
        ProblemDetails {
            kind: format!("/problems/{}", self.kind.slug()),
            title: self.kind.title(),
            status: self.kind.status().as_u16(),
            detail: self.kind.detail(),
            causes: self.causes,
        }
    }
}

impl IntoResponse for Problem {
    fn into_response(self) -> Response {
        let status = self.kind.status();
        (
            status,
            [(CONTENT_TYPE, "application/problem+json")],
            Json(self.details()),
        )
            .into_response()
    }
}

impl From<BalanceError> for Problem {
    fn from(error: BalanceError) -> Self {
        let kind = match &error {
            BalanceError::Shutdown(_) | BalanceError::Sync(NodeError::NotRunning) => {
                ProblemType::Stopping
            }
            BalanceError::Sync(_) => ProblemType::ChainSyncFailed,
        };
        Self::new(kind, Some(&error))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_failed_sync_is_a_temporary_problem_with_its_causes() {
        let problem = Problem::from(BalanceError::Sync(NodeError::WalletOperationFailed));
        assert_eq!(
            problem.details(),
            ProblemDetails {
                kind: "/problems/chain-sync-failed".to_string(),
                title: "Syncing with the chain failed",
                status: 503,
                detail: ProblemType::ChainSyncFailed.detail(),
                causes: vec![
                    "syncing the node with the chain before reading its balance".to_string(),
                    NodeError::WalletOperationFailed.to_string(),
                ],
            }
        );
    }

    #[test]
    fn a_sync_refused_by_a_stopped_node_is_the_wallet_stopping() {
        let problem = Problem::from(BalanceError::Sync(NodeError::NotRunning));
        assert_eq!(problem.details().kind, "/problems/stopping");
    }

    #[test]
    fn a_balance_cut_short_by_the_runtime_is_the_wallet_stopping() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let cancelled = runtime.block_on(async {
            let task = tokio::spawn(std::future::pending::<()>());
            task.abort();
            task.await.unwrap_err()
        });
        let problem = Problem::from(BalanceError::Shutdown(cancelled));
        assert_eq!(problem.details().kind, "/problems/stopping");
    }
}
