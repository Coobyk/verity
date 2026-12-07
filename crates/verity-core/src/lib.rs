//! Verity core: named teammate bots you chat with in 1:1 Telegram DMs.
//!
//! - [`botapi`]: thin Telegram Bot API client (rich messages, drafts)
//! - [`mtproto`]: user-side MTProto client via grammers (login, DM history)
//! - [`store`]: SQLite brain — bot records, memory, turn state
//! - [`harness`]: provider seam; agents run behind `Harness`
//! - [`bridge`]: the quiet-bot loop routing the owner's DMs to bots
//! - [`api`]: bearer-gated JSON API for the mobile app (`api_bind`/`api_token`)

pub mod api;
pub mod backup;
pub mod botapi;
pub mod bridge;
pub mod config;
pub mod deathwatch;
pub mod desktop;
pub mod error;
pub mod harness;
pub mod history;
pub mod liveness;
pub mod mcp;
pub mod mtproto;
pub mod pfp;
pub mod reminders;
pub mod reply;
pub mod rich;
pub mod selfupdate;
pub mod setupkey;
pub mod store;
pub mod supervisor;
pub mod turn_coord;
pub mod voice;
pub mod webhooks;

pub use error::{Error, Result};
