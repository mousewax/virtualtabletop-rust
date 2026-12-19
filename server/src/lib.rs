pub mod app;
pub mod asset_type;
pub mod bundle;
pub mod color;
pub mod config;
pub mod crawlers;
pub mod emoji_variants;
pub mod error;
pub mod file_writer;
pub mod http;
pub mod importers;
pub mod layout;
pub mod logging;
pub mod public_library;
pub mod room;
pub mod shares;
pub mod statistics;
pub mod updater;
pub mod ws;
pub mod zip_util;

use std::sync::Arc;

use axum::Router;

use crate::app::AppState;

/// Construct the Axum application router for serving or testing.
pub fn create_app(state: Arc<AppState>) -> Router {
    http::build_router(state)
}
