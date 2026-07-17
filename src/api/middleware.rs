//! Authentication middleware for the Clairity API.
//!
//! Gates `/api/analyze` and `/api/search` behind a bearer token (issued via
//! `POST /api/token`) and enforces a per-token request quota. Also checks
//! the `Origin` header against `ALLOWED_ORIGIN` when the header is present.
//! Entirely inert unless `API_AUTH_ENABLED=true`.

use axum::{
    body::Body,
    extract::{Request, State},
    http::{header, StatusCode},
    middleware::Next,
    response::{IntoResponse, Response},
    Json,
};
use base64::{engine::general_purpose::STANDARD, Engine as _};

use crate::api::SharedState;
use crate::auth::TokenError;
use crate::models::AnalysisError;

fn error_response(status: StatusCode, message: impl Into<String>) -> Response {
    (status, Json(AnalysisError::new(message, None))).into_response()
}

/// Reject the request if it carries an `Origin` header that doesn't match
/// `allowed_origin`. Requests without an `Origin` header (non-browser
/// clients) are unaffected - this check only guards against other
/// websites' browser JS calling the API on a visitor's behalf.
fn check_origin(request: &Request, allowed_origin: &Option<String>) -> Option<Response> {
    let Some(allowed_origin) = allowed_origin else {
        return None;
    };

    match request.headers().get(header::ORIGIN) {
        None => None,
        Some(origin) => match origin.to_str() {
            Ok(origin_str) if origin_str == allowed_origin => None,
            _ => Some(error_response(StatusCode::FORBIDDEN, "Origin not allowed")),
        },
    }
}

/// Require a valid bearer token and charge it against its request quota.
pub async fn require_api_auth(
    State(state): State<SharedState>,
    request: Request,
    next: Next,
) -> Response {
    if !state.config.auth.enabled {
        return next.run(request).await;
    }

    if let Some(rejection) = check_origin(&request, &state.config.auth.allowed_origin) {
        return rejection;
    }

    let token = request
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .map(|s| s.to_string());

    let Some(token) = token else {
        return error_response(
            StatusCode::UNAUTHORIZED,
            "Missing bearer token. Obtain one from POST /api/token.",
        );
    };

    let charge_result = state.auth.check_and_charge(
        &token,
        state.config.auth.max_requests_per_token,
        state.config.auth.quota_window_secs,
    );

    match charge_result {
        Ok(()) => next.run(request).await,
        Err(TokenError::Invalid) => {
            error_response(StatusCode::UNAUTHORIZED, "Invalid or unknown access token")
        }
        Err(TokenError::Expired) => error_response(
            StatusCode::UNAUTHORIZED,
            "Access token expired. Obtain a new one from POST /api/token.",
        ),
        Err(TokenError::QuotaExceeded) => error_response(
            StatusCode::TOO_MANY_REQUESTS,
            "Request quota exceeded for this token",
        ),
    }
}

/// Require HTTP Basic Auth matching `ADMIN_EMAIL`/`ADMIN_TOKEN` for the
/// admin UI (`/admin/*`) and the admin actions it submits to (`/api/admin/*`).
///
/// Returns 404 (not 401) if the admin area isn't configured at all, so its
/// existence isn't revealed to unauthenticated probing. When it IS
/// configured, a missing/wrong credential gets a real 401 with
/// `WWW-Authenticate: Basic`, which makes browsers show their native
/// login prompt - no custom login form needed.
pub async fn require_admin_auth(
    State(state): State<SharedState>,
    request: Request,
    next: Next,
) -> Response {
    let Some(admin) = &state.config.admin else {
        return (StatusCode::NOT_FOUND, "Not found").into_response();
    };

    let authorized = request
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Basic "))
        .and_then(|encoded| STANDARD.decode(encoded).ok())
        .and_then(|bytes| String::from_utf8(bytes).ok())
        .and_then(|decoded| {
            let (email, token) = decoded.split_once(':')?;
            Some(email == admin.email && token == admin.token)
        })
        .unwrap_or(false);

    if !authorized {
        return Response::builder()
            .status(StatusCode::UNAUTHORIZED)
            .header(header::WWW_AUTHENTICATE, "Basic realm=\"Clairity Admin\"")
            .header(header::CONTENT_TYPE, "text/plain")
            .body(Body::from("Unauthorized"))
            .unwrap();
    }

    next.run(request).await
}
