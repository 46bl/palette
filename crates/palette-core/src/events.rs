//! Messages crossing from the async runtime (broker, providers, hotkey, IPC)
//! into the UI thread. One channel, one consumer, applied in order.

use crate::types::{ExecOutcome, ExecuteRequest, ResultItem};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ToggleSource {
    Portal,
    Ipc,
    X11,
}

#[derive(Debug)]
pub enum UiMsg {
    /// Incremental results for one provider under one query generation.
    /// The UI MUST drop this message if `query_id` is not its current
    /// generation — that check is the single stale-rejection point.
    Results {
        query_id: u64,
        provider_id: &'static str,
        /// `Provider::weight(prefix)` for this query, applied by the
        /// aggregator after normalization.
        weight: f32,
        items: Vec<ResultItem>,
    },
    /// A provider failed or timed out for this generation. Logged and shown
    /// in diagnostics; never fatal to the query.
    ProviderFailed {
        query_id: u64,
        provider_id: &'static str,
        error: String,
    },
    /// All providers for this generation finished (or were discarded).
    QueryDone { query_id: u64 },
    /// Result of an action execution.
    ExecDone {
        request: ExecuteRequest,
        outcome: Result<ExecOutcome, String>,
    },
    /// Show/hide request from the hotkey or IPC.
    Toggle { source: ToggleSource },
    /// The effective global shortcut changed (portal rebind); the UI keeps
    /// its "Alt+Space" hint truthful.
    TriggerChanged(Option<String>),
}
