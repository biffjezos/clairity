// Clairity: Core library for semantic document analysis
//
// This module exports all public interfaces for the Clairity service.

// Several admin-settings `serde_json::json!` object literals (src/api/admin.rs)
// and the `doc! { "$set": {...} }` literal in `Store::save_settings`
// (src/db/mod.rs) have grown past the default macro recursion limit as
// settings were added.
#![recursion_limit = "512"]

pub mod admin;
pub mod api;
pub mod auth;
pub mod config;
pub mod crawler;
pub mod db;
pub mod llm;
pub mod models;
pub mod pipeline;
pub mod preprocessing;
pub mod prompt;
pub mod semantic;
pub mod ui;
