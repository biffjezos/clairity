//! Middleware for the Clairity API.
//!
//! This module will contain authentication and other middleware.
//! Currently a placeholder for future implementation.

use axum::{
    extract::Request,
    middleware::Next,
    response::Response,
};

/// Placeholder middleware for future authentication.
pub async fn auth_middleware(request: Request, next: Next) -> Result<Response, Response> {
    // TODO: Implement authentication
    // For now, just pass through
    Ok(next.run(request).await)
}
