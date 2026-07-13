//! Built-in providers.

pub mod apps;
pub mod calc;
pub mod clip;
pub mod files;
pub mod indexer;
pub mod port;
pub mod procs;
pub mod search;
pub mod snippets;
pub mod ssh;
pub mod store;
pub mod system;
pub mod timers;
pub mod windows;

pub use calc::CalcProvider;
