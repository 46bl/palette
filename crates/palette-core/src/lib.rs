//! Palette core: provider abstraction, query brokering, ranking, and the
//! deterministic command grammar.
//!
//! This crate has no OS, GTK, or DBus dependencies. Everything a provider
//! exchanges with the broker is serde-serializable so providers can later be
//! moved out of process (JSON Lines over stdio) without changing the trait.

pub mod aggregate;
pub mod broker;
pub mod config;
pub mod events;
pub mod fakes;
pub mod frecency;
pub mod fuzzy;
pub mod prefix;
pub mod provider;
pub mod types;

pub use aggregate::{ProviderGroup, aggregate};
pub use broker::{BrokerConfig, QueryBroker};
pub use config::{ConfigStatus, PaletteConfig};
pub use events::{ToggleSource, UiMsg};
pub use fuzzy::{fuzzy_indices, fuzzy_score};
pub use prefix::{ParsedQuery, parse_query};
pub use provider::Provider;
pub use types::{
    Action, EnterModifier, ExecOutcome, ExecuteRequest, IconHint, Prefix, ProviderError,
    QueryContext, ResultItem,
};
