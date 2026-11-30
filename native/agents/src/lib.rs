//! Billable's agent engine.

pub mod attachments;
pub mod breaker;
pub mod claude;
pub mod codex;
pub mod commands;
pub mod computer;
pub mod discovery;
pub mod driver;
pub mod engine;
pub mod git;
pub mod guard;
pub mod handoff;
pub mod http;
pub mod keeper;
pub mod limits;
pub mod live;
pub mod oauth;
pub mod orchestrator;
pub mod process;
pub mod protocol;
pub mod relay;
pub mod remote;
pub mod rtc;
pub mod secrets;
pub mod servers;
pub mod shot;
pub mod store;
pub mod takeover;
pub mod texting;
pub mod tools;
pub mod util;
pub mod vault;

pub use engine::{AgentsStatus, Engine, EngineConfig, FolderAnswer, FolderPicker, PickKind};
pub use oauth::{CLIENT_ID, REDIRECT_URI};
pub use remote::{RemoteEngine, RemoteLink, RemoteState};
pub use secrets::{MemorySecrets, SecretStore, KEYCHAIN_SERVICE};
