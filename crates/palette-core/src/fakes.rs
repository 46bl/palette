//! Configurable fake providers used by broker tests and by the app shell
//! during early milestones (before real providers exist). Kept in the library
//! (not `#[cfg(test)]`) intentionally: palette-app wires them until M5.

use std::time::Duration;

use async_trait::async_trait;
use tokio_util::sync::CancellationToken;

use crate::provider::Provider;
use crate::types::{
    Action, ExecOutcome, ExecuteRequest, Prefix, ProviderError, QueryContext, ResultItem,
};

#[derive(Clone, Debug)]
pub enum FakeBehavior {
    /// Return the configured items, filtered by naive substring match.
    Ok,
    /// Fail every query with this message.
    Fail(String),
    /// Panic inside `query` (broker must isolate this).
    Panic,
    /// Ignore cancellation and never return (broker timeout must fire).
    Hang,
}

pub struct FakeProvider {
    id: &'static str,
    delay: Duration,
    behavior: FakeBehavior,
    titles: Vec<(&'static str, Option<&'static str>)>,
    prefixes: &'static [Prefix],
    runs_unprefixed: bool,
}

impl FakeProvider {
    pub fn new(id: &'static str, titles: &[(&'static str, Option<&'static str>)]) -> Self {
        Self {
            id,
            delay: Duration::ZERO,
            behavior: FakeBehavior::Ok,
            titles: titles.to_vec(),
            prefixes: &[],
            runs_unprefixed: true,
        }
    }

    /// Restrict this fake to specific prefixes (broker routing tests).
    pub fn with_prefixes(mut self, prefixes: &'static [Prefix], runs_unprefixed: bool) -> Self {
        self.prefixes = prefixes;
        self.runs_unprefixed = runs_unprefixed;
        self
    }

    /// A provider that waits `delay` (observing cancellation) before answering.
    pub fn with_delay(mut self, delay: Duration) -> Self {
        self.delay = delay;
        self
    }

    pub fn with_behavior(mut self, behavior: FakeBehavior) -> Self {
        self.behavior = behavior;
        self
    }

    /// Canned demo set used by the app shell before real providers land.
    pub fn demo_set() -> Vec<std::sync::Arc<dyn Provider>> {
        use std::sync::Arc;
        vec![
            Arc::new(FakeProvider::new(
                "fake-apps",
                &[
                    ("Firefox", Some("Launch application")),
                    ("Spotify", Some("Launch application")),
                    ("Files", Some("Launch application")),
                ],
            )),
            Arc::new(
                FakeProvider::new(
                    "fake-windows",
                    &[
                        ("Spotify", Some("Focus existing window")),
                        ("Konsole", Some("Focus existing window")),
                    ],
                )
                .with_delay(Duration::from_millis(40)),
            ),
        ]
    }
}

#[async_trait]
impl Provider for FakeProvider {
    fn id(&self) -> &'static str {
        self.id
    }

    fn prefixes(&self) -> &'static [Prefix] {
        self.prefixes
    }

    fn runs_unprefixed(&self) -> bool {
        self.runs_unprefixed
    }

    async fn query(
        &self,
        ctx: &QueryContext,
        cancel: CancellationToken,
    ) -> Result<Vec<ResultItem>, ProviderError> {
        match &self.behavior {
            FakeBehavior::Panic => panic!("FakeProvider({}) panicking as configured", self.id),
            FakeBehavior::Hang => {
                // Deliberately ignores `cancel`: simulates a stuck backend.
                std::future::pending::<()>().await;
                unreachable!()
            }
            FakeBehavior::Fail(msg) => return Err(ProviderError::Exec(msg.clone())),
            FakeBehavior::Ok => {}
        }

        if !self.delay.is_zero() {
            tokio::select! {
                _ = cancel.cancelled() => return Err(ProviderError::Cancelled),
                _ = tokio::time::sleep(self.delay) => {}
            }
        }

        let needle = ctx.term.to_lowercase();
        let items = self
            .titles
            .iter()
            .filter(|(title, _)| needle.is_empty() || title.to_lowercase().contains(&needle))
            .map(|(title, subtitle)| ResultItem {
                id: format!("{}:{}", self.id, title.to_lowercase()),
                title: (*title).to_string(),
                subtitle: subtitle.map(str::to_string),
                score: 1.0,
                provider_id: self.id.to_string(),
                icon: None,
                actions: vec![Action::new("activate", "Activate")],
            })
            .collect();
        Ok(items)
    }

    async fn execute(&self, req: &ExecuteRequest) -> Result<ExecOutcome, ProviderError> {
        tracing::info!(item = %req.item_id, action = %req.action_id, "fake execute");
        Ok(ExecOutcome::HideWindow)
    }
}
