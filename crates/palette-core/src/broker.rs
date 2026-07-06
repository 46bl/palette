//! The query broker: fans one query out to all participating providers on
//! the tokio runtime, isolates their failures, enforces per-provider
//! timeouts, and streams per-provider results toward the UI.
//!
//! ## The staleness invariant
//!
//! Every `submit` mints a monotonically increasing `query_id` and cancels
//! the previous generation's token. Provider tasks tag everything they emit
//! with their generation. **The single point of stale-result rejection is
//! the UI pump**: it drops any [`UiMsg`] whose `query_id` is not the latest
//! generation it submitted. The broker never re-orders or filters late
//! messages itself — it only guarantees the tags are right and that
//! cancelled work stops promptly.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use tokio_util::sync::CancellationToken;

use crate::events::UiMsg;
use crate::prefix::parse_query;
use crate::provider::Provider;
use crate::types::{ExecuteRequest, ProviderError, QueryContext};

pub struct BrokerConfig {
    /// Per-provider soft deadline. Providers that blow it get a
    /// [`UiMsg::ProviderFailed`] and their task is aborted.
    pub provider_timeout: Duration,
    /// Soft cap on results per provider per query.
    pub max_results: usize,
    /// Config-file weight overrides by provider id. When present, the
    /// override replaces `Provider::weight(prefix)` for every query.
    pub weight_overrides: std::collections::HashMap<String, f32>,
}

impl Default for BrokerConfig {
    fn default() -> Self {
        Self {
            provider_timeout: Duration::from_millis(150),
            max_results: 64,
            weight_overrides: Default::default(),
        }
    }
}

pub struct QueryBroker {
    providers: Vec<Arc<dyn Provider>>,
    generation: AtomicU64,
    current_cancel: std::sync::Mutex<CancellationToken>,
    tx: async_channel::Sender<UiMsg>,
    rt: tokio::runtime::Handle,
    config: BrokerConfig,
}

impl QueryBroker {
    pub fn new(
        providers: Vec<Arc<dyn Provider>>,
        tx: async_channel::Sender<UiMsg>,
        rt: tokio::runtime::Handle,
        config: BrokerConfig,
    ) -> Self {
        Self {
            providers,
            generation: AtomicU64::new(0),
            current_cancel: std::sync::Mutex::new(CancellationToken::new()),
            tx,
            rt,
            config,
        }
    }

    /// Submit a new query. Cheap and non-blocking — safe to call from the
    /// GTK main thread on every keystroke. Returns the new generation id;
    /// the caller must remember it and drop any incoming [`UiMsg`] tagged
    /// with an older one.
    pub fn submit(&self, raw: &str) -> u64 {
        let query_id = self.generation.fetch_add(1, Ordering::SeqCst) + 1;

        // Cancel the previous generation and install a fresh token.
        let cancel = CancellationToken::new();
        {
            let mut guard = self
                .current_cancel
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            std::mem::replace(&mut *guard, cancel.clone()).cancel();
        }

        let parsed = parse_query(raw);
        let ctx = QueryContext {
            query_id,
            raw: raw.to_string(),
            term: parsed.term,
            prefix: parsed.prefix,
            max_results: self.config.max_results,
        };

        let selected: Vec<Arc<dyn Provider>> = self
            .providers
            .iter()
            .filter(|p| match ctx.prefix {
                Some(prefix) => p.prefixes().contains(&prefix),
                None => p.runs_unprefixed(),
            })
            .cloned()
            .collect();

        tracing::debug!(
            query_id,
            raw = %ctx.raw,
            prefix = ?ctx.prefix,
            providers = selected.len(),
            "query submitted"
        );

        let mut tasks = Vec::with_capacity(selected.len());
        for provider in selected {
            let weight = self
                .config
                .weight_overrides
                .get(provider.id())
                .copied()
                .unwrap_or_else(|| provider.weight(ctx.prefix));
            tasks.push(self.rt.spawn(run_provider_query(
                provider,
                ctx.clone(),
                cancel.clone(),
                self.tx.clone(),
                self.config.provider_timeout,
                weight,
            )));
        }

        // Supervisor: after every provider task settles, close the generation.
        let tx = self.tx.clone();
        self.rt.spawn(async move {
            for task in tasks {
                let _ = task.await;
            }
            let _ = tx.send(UiMsg::QueryDone { query_id }).await;
        });

        query_id
    }

    /// Dispatch an action. The outcome comes back through the channel as
    /// [`UiMsg::ExecDone`]; the UI decides what to do with it.
    pub fn execute(&self, request: ExecuteRequest) {
        let provider = self
            .providers
            .iter()
            .find(|p| p.id() == request.provider_id)
            .cloned();
        let tx = self.tx.clone();
        self.rt.spawn(async move {
            let outcome = match provider {
                Some(provider) => {
                    let started = std::time::Instant::now();
                    let result = provider.execute(&request).await;
                    tracing::info!(
                        provider = provider.id(),
                        item = %request.item_id,
                        action = %request.action_id,
                        elapsed_ms = started.elapsed().as_millis() as u64,
                        ok = result.is_ok(),
                        "action executed"
                    );
                    result.map_err(|e| e.to_string())
                }
                None => Err(format!("unknown provider {:?}", request.provider_id)),
            };
            let _ = tx.send(UiMsg::ExecDone { request, outcome }).await;
        });
    }
}

/// One provider, one generation: run with cancellation + timeout + panic
/// isolation, then report through the channel.
async fn run_provider_query(
    provider: Arc<dyn Provider>,
    ctx: QueryContext,
    cancel: CancellationToken,
    tx: async_channel::Sender<UiMsg>,
    timeout: Duration,
    weight: f32,
) {
    let provider_id = provider.id();
    let query_id = ctx.query_id;
    let started = std::time::Instant::now();

    // The provider runs in its own task so a panic is contained there and
    // surfaces here as a JoinError instead of unwinding through the broker.
    let max_results = ctx.max_results;
    let inner_cancel = cancel.clone();
    let mut work = tokio::spawn(async move { provider.query(&ctx, inner_cancel).await });

    let result = tokio::select! {
        _ = cancel.cancelled() => {
            work.abort();
            Err(ProviderError::Cancelled)
        }
        joined = tokio::time::timeout(timeout, &mut work) => match joined {
            Err(_elapsed) => {
                work.abort();
                Err(ProviderError::Timeout)
            }
            Ok(Err(join_err)) if join_err.is_panic() => {
                Err(ProviderError::Exec("provider panicked".into()))
            }
            Ok(Err(_cancelled)) => Err(ProviderError::Cancelled),
            Ok(Ok(inner)) => inner,
        },
    };

    let elapsed_ms = started.elapsed().as_millis() as u64;
    match result {
        Ok(mut items) => {
            items.truncate(max_results);
            tracing::debug!(
                query_id,
                provider_id,
                n = items.len(),
                elapsed_ms,
                "results"
            );
            let _ = tx
                .send(UiMsg::Results {
                    query_id,
                    provider_id,
                    weight,
                    items,
                })
                .await;
        }
        Err(ProviderError::Cancelled) => {
            // Normal churn while typing — log only.
            tracing::debug!(query_id, provider_id, elapsed_ms, "query cancelled");
        }
        Err(err) => {
            tracing::warn!(query_id, provider_id, elapsed_ms, %err, "provider failed");
            let _ = tx
                .send(UiMsg::ProviderFailed {
                    query_id,
                    provider_id,
                    error: err.to_string(),
                })
                .await;
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;
    use crate::fakes::{FakeBehavior, FakeProvider};
    use crate::types::Prefix;

    fn broker_with(
        providers: Vec<Arc<dyn Provider>>,
        timeout_ms: u64,
    ) -> (QueryBroker, async_channel::Receiver<UiMsg>) {
        let (tx, rx) = async_channel::unbounded();
        let broker = QueryBroker::new(
            providers,
            tx,
            tokio::runtime::Handle::current(),
            BrokerConfig {
                provider_timeout: Duration::from_millis(timeout_ms),
                max_results: 64,
                weight_overrides: Default::default(),
            },
        );
        (broker, rx)
    }

    /// Collect messages until `QueryDone` for the given generation.
    async fn drain_until_done(rx: &async_channel::Receiver<UiMsg>, query_id: u64) -> Vec<UiMsg> {
        let mut out = Vec::new();
        loop {
            let msg = tokio::time::timeout(Duration::from_secs(2), rx.recv())
                .await
                .expect("broker went silent")
                .expect("channel closed");
            let done = matches!(&msg, UiMsg::QueryDone { query_id: q } if *q == query_id);
            out.push(msg);
            if done {
                return out;
            }
        }
    }

    #[tokio::test]
    async fn cancelled_generation_produces_no_results() {
        let slow: Arc<dyn Provider> = Arc::new(
            FakeProvider::new("slow", &[("Slowpoke", None)]).with_delay(Duration::from_millis(100)),
        );
        let fast: Arc<dyn Provider> = Arc::new(FakeProvider::new("fast", &[("Snappy", None)]));
        let (broker, rx) = broker_with(vec![slow, fast], 500);

        let gen1 = broker.submit("s");
        tokio::time::sleep(Duration::from_millis(10)).await;
        let gen2 = broker.submit("sn");
        assert!(gen2 > gen1);

        // Drain both generations to completion.
        let mut msgs = drain_until_done(&rx, gen1).await;
        msgs.extend(drain_until_done(&rx, gen2).await);

        // The slow provider was cancelled mid-flight for gen1: no results.
        let slow_gen1 = msgs.iter().any(|m| matches!(m,
            UiMsg::Results { query_id, provider_id, .. } if *query_id == gen1 && *provider_id == "slow"));
        assert!(
            !slow_gen1,
            "cancelled slow provider must not deliver gen1 results"
        );

        // Gen2 delivered from both providers.
        for wanted in ["slow", "fast"] {
            assert!(
                msgs.iter().any(|m| matches!(m,
                    UiMsg::Results { query_id, provider_id, .. } if *query_id == gen2 && *provider_id == wanted)),
                "missing gen2 results from {wanted}"
            );
        }
    }

    #[tokio::test]
    async fn timeout_isolates_hanging_provider() {
        let hang: Arc<dyn Provider> =
            Arc::new(FakeProvider::new("hang", &[]).with_behavior(FakeBehavior::Hang));
        let fast: Arc<dyn Provider> = Arc::new(FakeProvider::new("fast", &[("Snappy", None)]));
        let (broker, rx) = broker_with(vec![hang, fast], 50);

        let generation = broker.submit("s");
        let msgs = drain_until_done(&rx, generation).await;

        assert!(
            msgs.iter().any(|m| matches!(m,
                UiMsg::ProviderFailed { provider_id: "hang", error, .. } if error.contains("timed out"))),
            "hanging provider must be reported as timed out"
        );
        assert!(
            msgs.iter().any(|m| matches!(
                m,
                UiMsg::Results {
                    provider_id: "fast",
                    ..
                }
            )),
            "fast provider must still deliver despite the hang"
        );
    }

    #[tokio::test]
    async fn panicking_provider_is_contained() {
        let bomb: Arc<dyn Provider> =
            Arc::new(FakeProvider::new("bomb", &[]).with_behavior(FakeBehavior::Panic));
        let fast: Arc<dyn Provider> = Arc::new(FakeProvider::new("fast", &[("Snappy", None)]));
        let (broker, rx) = broker_with(vec![bomb, fast], 200);

        let generation = broker.submit("s");
        let msgs = drain_until_done(&rx, generation).await;

        assert!(
            msgs.iter().any(|m| matches!(m,
                UiMsg::ProviderFailed { provider_id: "bomb", error, .. } if error.contains("panicked"))),
            "panic must surface as ProviderFailed"
        );
        assert!(msgs.iter().any(|m| matches!(
            m,
            UiMsg::Results {
                provider_id: "fast",
                ..
            }
        )));
    }

    #[tokio::test]
    async fn failing_provider_reports_error() {
        let broken: Arc<dyn Provider> = Arc::new(
            FakeProvider::new("broken", &[])
                .with_behavior(FakeBehavior::Fail("backend gone".into())),
        );
        let (broker, rx) = broker_with(vec![broken], 200);

        let generation = broker.submit("x");
        let msgs = drain_until_done(&rx, generation).await;
        assert!(msgs.iter().any(|m| matches!(m,
            UiMsg::ProviderFailed { provider_id: "broken", error, .. } if error.contains("backend gone"))));
    }

    #[tokio::test]
    async fn prefix_routing_selects_providers() {
        let killer: Arc<dyn Provider> = Arc::new(
            FakeProvider::new("killer", &[("Victim", None)]).with_prefixes(&[Prefix::Kill], false),
        );
        let general: Arc<dyn Provider> = Arc::new(FakeProvider::new("general", &[("Thing", None)]));
        let (broker, rx) = broker_with(vec![killer, general], 200);

        // Unprefixed: only the general provider runs.
        let gen1 = broker.submit("vic");
        let msgs = drain_until_done(&rx, gen1).await;
        assert!(!msgs.iter().any(|m| matches!(
            m,
            UiMsg::Results {
                provider_id: "killer",
                ..
            }
        )));
        assert!(msgs.iter().any(|m| matches!(
            m,
            UiMsg::Results {
                provider_id: "general",
                ..
            }
        )));

        // Kill prefix: only the killer runs.
        let gen2 = broker.submit("kill vic");
        let msgs = drain_until_done(&rx, gen2).await;
        assert!(msgs.iter().any(|m| matches!(m,
            UiMsg::Results { provider_id: "killer", items, .. } if !items.is_empty())));
        assert!(!msgs.iter().any(|m| matches!(
            m,
            UiMsg::Results {
                provider_id: "general",
                ..
            }
        )));
    }

    #[tokio::test]
    async fn execute_routes_to_owning_provider_and_reports() {
        let fake: Arc<dyn Provider> = Arc::new(FakeProvider::new("fake", &[("Thing", None)]));
        let (broker, rx) = broker_with(vec![fake], 200);

        broker.execute(ExecuteRequest {
            item_id: "fake:thing".into(),
            action_id: "activate".into(),
            provider_id: "fake".into(),
            query_id: 1,
        });
        let msg = tokio::time::timeout(Duration::from_secs(2), rx.recv())
            .await
            .unwrap()
            .unwrap();
        match msg {
            UiMsg::ExecDone { outcome, .. } => assert!(outcome.is_ok()),
            other => panic!("expected ExecDone, got {other:?}"),
        }

        broker.execute(ExecuteRequest {
            item_id: "x".into(),
            action_id: "y".into(),
            provider_id: "nope".into(),
            query_id: 1,
        });
        let msg = rx.recv().await.unwrap();
        match msg {
            UiMsg::ExecDone { outcome, .. } => {
                assert!(outcome.unwrap_err().contains("unknown provider"));
            }
            other => panic!("expected ExecDone, got {other:?}"),
        }
    }
}
