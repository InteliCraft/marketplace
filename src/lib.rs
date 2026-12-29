//! The Intelicraft plugin marketplace server, `plugins.intelicraft.dev`.
//!
//! It serves the signed plugin index, counts downloads, takes releases from
//! plugin CI (GitHub OIDC) and keeps the ratings of users signed in on the
//! Intelicraft website. `docs/marketplace-api.md` is the contract.
//!
//! - [`config`]: settings from the environment.
//! - [`db`]: the SQLite database.
//! - [`github`]: the GitHub API.
//! - [`oidc`]: CI tokens.
//! - [`session`]: who is signed in, as the website says.
//! - [`index`] and [`signing`]: `index.json` and its signature.
//! - [`registry`]: syncing with `InteliCraft/plugins`.
//! - [`publish`] and [`package`]: the checks a release goes through.
//! - [`installs`]: deduplicated install counts.
//! - [`routes`]: the HTTP API.
//! - [`admin`]: the operator's commands.

pub mod admin;
pub mod background;
pub mod config;
pub mod db;
pub mod error;
pub mod github;
pub mod index;
pub mod installs;
pub mod net;
pub mod oidc;
pub mod package;
pub mod publish;
pub mod registry;
pub mod routes;
pub mod session;
pub mod signing;
pub mod state;
pub mod util;

pub use config::Config;
pub use error::ApiError;
pub use state::AppState;

/// The `User-Agent` of the server's own requests.
pub const USER_AGENT: &str = concat!("intelicraft-marketplace/", env!("CARGO_PKG_VERSION"));
