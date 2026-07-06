use async_trait::async_trait;
use tokio_util::sync::CancellationToken;

use crate::types::{ExecOutcome, ExecuteRequest, Prefix, ProviderError, QueryContext, ResultItem};

/// A source of palette results.
///
/// Contract:
/// - `query` must be safe to call concurrently and must never block a thread
///   for meaningful time (do blocking work via `spawn_blocking`).
/// - `query` should observe `cancel` where practical; the broker also
///   enforces an outer timeout, so a provider that ignores cancellation is
///   isolated but wasteful.
/// - All exchanged types are serde-serializable so a provider can later be
///   hosted out of process behind a JSON-Lines shim implementing this trait.
#[async_trait]
pub trait Provider: Send + Sync {
    /// Stable identifier, e.g. `"apps"`. Must match `ResultItem::provider_id`
    /// on every item this provider returns.
    fn id(&self) -> &'static str;

    /// Prefixes this provider participates in. When the parsed query carries
    /// a prefix, only providers listing that prefix are asked.
    fn prefixes(&self) -> &'static [Prefix] {
        &[]
    }

    /// Whether this provider participates in unprefixed queries.
    /// Defaults to "yes iff it owns no prefixes" — general providers (apps)
    /// have no prefixes and run always; prefix-only providers (calc, ssh) run
    /// only under their prefix. Providers like processes override this to
    /// participate in both.
    fn runs_unprefixed(&self) -> bool {
        self.prefixes().is_empty()
    }

    /// Relative weight applied by the aggregator after per-provider score
    /// normalization. May depend on the active prefix (e.g. processes rank
    /// higher under `proc`/`kill`).
    fn weight(&self, prefix: Option<Prefix>) -> f32 {
        let _ = prefix;
        1.0
    }

    async fn query(
        &self,
        ctx: &QueryContext,
        cancel: CancellationToken,
    ) -> Result<Vec<ResultItem>, ProviderError>;

    async fn execute(&self, req: &ExecuteRequest) -> Result<ExecOutcome, ProviderError>;
}
