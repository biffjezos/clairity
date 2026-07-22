//! Authentication middleware for the Clairity API.
//!
//! Gates `/api/analyze` and `/api/search` behind a bearer token (issued via
//! `POST /api/token`) and enforces a per-token request quota. Also checks
//! the `Origin` header against `ALLOWED_ORIGIN` when the header is present.
//! Entirely inert unless `API_AUTH_ENABLED=true`.

use axum::{
    extract::{Request, State},
    http::{header, HeaderMap, StatusCode},
    middleware::Next,
    response::{IntoResponse, Redirect, Response},
    Json,
};

use crate::api::SharedState;
use crate::auth::TokenError;
use crate::models::AnalysisError;

fn error_response(status: StatusCode, message: impl Into<String>) -> Response {
    (status, Json(AnalysisError::new(message, None))).into_response()
}

/// Check whether a request's `Origin` header (if any) is compatible with
/// `allowed_origin`.
///
/// Requests without an `Origin` header (non-browser clients) always pass -
/// this check only guards against other websites' browser JS calling the
/// API on a visitor's behalf. When `allowed_origin` is `None` (unset), every
/// request passes regardless of its `Origin` header, since there's nothing
/// to compare against.
///
/// Shared by `require_api_auth` (via `check_origin` below) and
/// `token_handler` (`/api/token`, which is public and so isn't behind
/// `require_api_auth`, but still wants the same Origin check) so the
/// comparison logic lives in exactly one place.
pub(crate) fn origin_allowed(headers: &HeaderMap, allowed_origin: &Option<String>) -> bool {
    let Some(allowed_origin) = allowed_origin else {
        return true;
    };

    match headers.get(header::ORIGIN) {
        None => true,
        Some(origin) => matches!(origin.to_str(), Ok(origin_str) if origin_str == allowed_origin),
    }
}

/// Reject the request if it carries an `Origin` header that doesn't match
/// `allowed_origin`. Requests without an `Origin` header (non-browser
/// clients) are unaffected - this check only guards against other
/// websites' browser JS calling the API on a visitor's behalf.
fn check_origin(request: &Request, allowed_origin: &Option<String>) -> Option<Response> {
    if origin_allowed(request.headers(), allowed_origin) {
        None
    } else {
        Some(error_response(StatusCode::FORBIDDEN, "Origin not allowed"))
    }
}

/// Require a valid bearer token and charge it against its request quota.
///
/// Before the normal `AuthStore` lookup, a presented token is checked
/// against `AuthConfig.service_api_key` (`SERVICE_API_KEY`), when
/// configured - a constant-time comparison, same as the admin login check
/// (see `auth::constant_time_eq`). A match is the trusted sibling UI-mode
/// service calling on behalf of many searchers, not a single external
/// caller, so it bypasses the per-token quota entirely rather than sharing
/// (and quickly exhausting) one. Checked first so a matching service key
/// never even touches `AuthStore` - it isn't a token that was ever issued
/// via `POST /api/token`, so a lookup there would just fail.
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

    if let Some(service_key) = &state.config.auth.service_api_key {
        if crate::auth::constant_time_eq(&token, service_key) {
            return next.run(request).await;
        }
    }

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

/// Require a valid admin session cookie (see `/admin/login`) for the admin
/// UI (`/admin/*`) and the admin actions it submits to (`/api/admin/*`).
///
/// Returns 404 (not 401/redirect) if the admin area isn't configured at
/// all, so its existence isn't revealed to unauthenticated probing. When it
/// IS configured, a missing/invalid session redirects to `/admin/login`
/// rather than returning a bare 401 - this used to be HTTP Basic Auth, but
/// that has a well-known bad UX (browsers often won't re-prompt after a
/// failed attempt, or keep silently resending cached wrong credentials),
/// which is exactly what a real login form + session cookie avoids.
pub async fn require_admin_auth(
    State(state): State<SharedState>,
    request: Request,
    next: Next,
) -> Response {
    if state.config.admin.is_none() {
        return (StatusCode::NOT_FOUND, "Not found").into_response();
    }

    let authorized = crate::admin::session_token_from_cookie(request.headers())
        .map(|token| state.admin_sessions.is_valid(&token))
        .unwrap_or(false);

    if !authorized {
        return Redirect::to("/admin/login").into_response();
    }

    next.run(request).await
}

#[cfg(test)]
mod tests {
    use crate::api::{build_state, create_router};
    use crate::config::AppConfig;
    use axum::body::Body;
    use axum::http::StatusCode;
    use http::Request;
    use tower::ServiceExt;

    fn config_with_service_key(key: &str) -> AppConfig {
        AppConfig {
            auth: crate::config::AuthConfig {
                enabled: true,
                service_api_key: Some(key.to_string()),
                ..AppConfig::default().auth
            },
            ..AppConfig::default()
        }
    }

    /// A `SERVICE_API_KEY` match is checked before the `AuthStore` lookup
    /// and bypasses it entirely - `/api/crawler/status` (an `api_protected`
    /// route) succeeds even though no token was ever issued via
    /// `POST /api/token`.
    #[tokio::test]
    async fn matching_service_key_bypasses_normal_token_auth() {
        let state = build_state(config_with_service_key("sibling-secret"), None, None, None);
        let app = create_router(state);

        let request = Request::builder()
            .uri("/api/crawler/status")
            .header("authorization", "Bearer sibling-secret")
            .body(Body::empty())
            .unwrap();

        let response = app.oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
    }

    /// A non-matching bearer token falls through to the normal `AuthStore`
    /// lookup instead - and since it was never issued, that fails with the
    /// usual "invalid token" response, not treated as a service key.
    #[tokio::test]
    async fn non_matching_service_key_falls_through_to_normal_token_validation() {
        let state = build_state(config_with_service_key("sibling-secret"), None, None, None);
        let app = create_router(state);

        let request = Request::builder()
            .uri("/api/crawler/status")
            .header("authorization", "Bearer some-other-token")
            .body(Body::empty())
            .unwrap();

        let response = app.oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    }
}
