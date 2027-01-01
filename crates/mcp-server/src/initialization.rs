use std::time::{Duration, SystemTime, UNIX_EPOCH};

use rmcp::model::{InitializeRequestParams, InitializeResult};
use rmcp::service::{RequestContext, ServerInitializeError};
use rmcp::{ErrorData, RoleServer, ServerHandler, ServiceExt};
use tokio_util::sync::CancellationToken;

pub(crate) const INITIALIZE_BUDGET: Duration = Duration::from_secs(5);

/// The workspace preparation phase that prevented an MCP session from starting.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InitializationFailure {
    /// The owner did not become ready within its preparation budget.
    TimedOut,
    /// The owner failed before the MCP service could start.
    Failed,
    /// Nothing of the project may be read before `until`, its settings included.
    Paused { until: SystemTime },
}

impl InitializationFailure {
    fn error(self) -> ErrorData {
        let (message, state, code) = match self {
            Self::TimedOut => (
                "MCP workspace preparation timed out before initialize; retry after preparation",
                "loading",
                "owner_initialization_timeout",
            ),
            Self::Failed => (
                "MCP workspace preparation failed before initialize",
                "failed",
                "owner_initialization_failed",
            ),
            Self::Paused { until } => return paused(until),
        };
        ErrorData::internal_error(
            message,
            Some(serde_json::json!({
                "phase": "owner_initialization", "state": state,
                "reason_code": code, "retryable": self == Self::TimedOut,
            })),
        )
    }
}

fn paused(until: SystemTime) -> ErrorData {
    let remaining = until.duration_since(SystemTime::now()).map_or(0, |left| left.as_secs());
    let signal = format!("{}/{}", stdx::read_gate::SIGNAL_DIR, stdx::read_gate::SIGNAL_FILE);
    ErrorData::internal_error(
        format!(
            "MCP workspace preparation is held back: reading of the project sources is paused \
             by {signal} for another {remaining} s; connect again when the pause ends"
        ),
        Some(serde_json::json!({
            "phase": "owner_initialization", "state": "paused",
            "reason_code": "owner_initialization_paused", "retryable": true,
            "until_epoch_secs": until.duration_since(UNIX_EPOCH).map_or(0, |since| since.as_secs()),
            "remaining_seconds": remaining,
        })),
    )
}

struct RefusedInitialization(InitializationFailure);

impl ServerHandler for RefusedInitialization {
    async fn initialize(
        &self,
        _request: InitializeRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<InitializeResult, ErrorData> {
        Err(self.0.error())
    }
}

/// Answer a buffered initialize with its JSON-RPC error and request ID, then close it.
/// The SDK owns framing and negotiation, including malformed and silent clients.
pub async fn refuse_initialization<T, A>(
    transport: T,
    shutdown: CancellationToken,
    failure: InitializationFailure,
) -> anyhow::Result<()>
where
    T: rmcp::transport::IntoTransport<RoleServer, std::io::Error, A>,
{
    let result = tokio::time::timeout(
        INITIALIZE_BUDGET,
        RefusedInitialization(failure).serve_with_ct(transport, shutdown.child_token()),
    )
    .await
    .map_err(|_| anyhow::anyhow!("MCP initialize timed out while reporting workspace refusal"))?;
    match result {
        Err(ServerInitializeError::InitializeFailed(_) | ServerInitializeError::Cancelled) => {
            Ok(())
        }
        Err(error) => Err(anyhow::anyhow!("MCP initialization refusal: {error}")),
        Ok(session) => {
            session.cancel().await?;
            anyhow::bail!("MCP initialization refusal unexpectedly accepted a session")
        }
    }
}

/// [`refuse_initialization`] for a client on the standard streams of this process.
pub async fn refuse_stdio(failure: InitializationFailure) -> anyhow::Result<()> {
    refuse_initialization(rmcp::transport::stdio(), CancellationToken::new(), failure).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn workspace_refusal_preserves_the_json_rpc_error_instead_of_a_silent_eof() {
        let until = SystemTime::now() + Duration::from_secs(600);
        for failure in [
            InitializationFailure::TimedOut,
            InitializationFailure::Failed,
            InitializationFailure::Paused { until },
        ] {
            let (client, server) = tokio::io::duplex(4096);
            let refusal =
                tokio::spawn(refuse_initialization(server, CancellationToken::new(), failure));
            let error = match ().serve(client).await {
                Ok(_) => panic!("an unavailable workspace must not accept the client"),
                Err(error) => error,
            };
            let text = error.to_string();
            assert!(text.contains("MCP workspace preparation"), "{text}");
            assert!(refusal.await.unwrap().is_ok());
        }
    }
}
