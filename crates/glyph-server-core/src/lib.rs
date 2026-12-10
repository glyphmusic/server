//! Platform-neutral core of glyph-server.
//!
//! Everything that touches the outside world (HTTP, cache, rate limiting, time)
//! sits behind the traits in [`traits`], so the same routing and resolver logic
//! runs on Cloudflare Workers (wasm32, `?Send` futures) and on a native
//! tokio/axum binary (`Send` futures).
//!
//! Provider keys stay on the server. Host adapters may proxy/cache the resolved
//! audio; the Worker returns relative media references to clients.

pub mod access;
mod admission;
pub mod accounts;
pub mod admin;
pub mod artist;
pub mod availability;
pub mod bans;
pub mod cache;
pub mod campaigns;
pub mod chunks;
pub mod community;
pub mod companion_auth;
pub mod config;
pub mod cover_img;
pub mod error;
pub mod hints;
pub mod import;
pub mod match_feedback;
pub mod merge;
pub mod media;
pub mod params;
pub mod providers;
pub mod ratelimit;
pub mod rating;
pub mod resolver;
pub mod search;
pub mod server;
pub mod share;
pub mod site;
pub mod spatial;
pub mod taste;
pub mod traits;
pub mod trust;
pub mod versions;

#[cfg(test)]
pub(crate) mod testutil;

pub use config::{Config, Secrets};
pub use error::ApiErr;
pub use server::{Body, Request, Response, Server};
pub use traits::{
    Cache, CommandError, CommandRunner, HttpClient, HttpError, HttpRequest, HttpResponse, LyricsLookup,
    Deferred, LyricsQuery, Method, NoCommands, RateDecision, RateLimiter, Runtime, Services,
};

/// Version reported by `/v1/health` when the host does not override it.
pub const SERVER_VERSION: &str = env!("CARGO_PKG_VERSION");
