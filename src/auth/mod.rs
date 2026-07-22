//! API authentication: short-lived bearer tokens with a per-token request
//! quota, plus a per-IP issuance throttle. Entirely in-memory - tokens and
//! quotas reset on restart, the same tradeoff already made for the crawl
//! queue (src/crawler/mod.rs).

use chrono::{DateTime, Duration, Utc};
use rand::RngCore;
use std::collections::HashMap;
use std::sync::Mutex;
use subtle::ConstantTimeEq;

/// Constant-time string equality - used anywhere a secret supplied by the
/// caller (an admin login token, a `SERVICE_API_KEY` bearer token) is
/// compared against the configured value, instead of `==`, which
/// short-circuits at the first mismatched byte. Left as plain `==`, an
/// attacker who can measure response timing precisely enough (a real,
/// repeatedly-demonstrated class of attack - the same idea behind the
/// timing side-channels historically found in HMAC-signature checks) could
/// recover the correct secret one byte at a time rather than needing to
/// guess it whole.
///
/// Slice *length* is allowed to short-circuit (`ConstantTimeEq`'s own doc
/// comment) - only the byte *values* need to be timing-safe here; the
/// length of a configured secret isn't itself worth hiding, and nothing
/// branches on it separately from the comparison itself.
///
/// Shared by `api::admin::admin_login_handler` (email/token) and
/// `api::middleware::require_api_auth` (the `SERVICE_API_KEY` bypass) so
/// this logic lives in exactly one place.
pub fn constant_time_eq(a: &str, b: &str) -> bool {
    a.as_bytes().ct_eq(b.as_bytes()).into()
}

/// A single issued token's expiry and current quota window.
struct TokenRecord {
    expires_at: DateTime<Utc>,
    window_start: DateTime<Utc>,
    request_count: u32,
}

/// Why a token failed to authenticate a request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TokenError {
    Invalid,
    Expired,
    QuotaExceeded,
}

/// Why a token could not be issued.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IssueError {
    RateLimited,
}

/// In-memory token issuance and quota store.
pub struct AuthStore {
    tokens: Mutex<HashMap<String, TokenRecord>>,
    /// Issuance throttle: client identifier (usually an IP) -> (window start, count).
    issuance: Mutex<HashMap<String, (DateTime<Utc>, u32)>>,
}

impl AuthStore {
    pub fn new() -> Self {
        Self {
            tokens: Mutex::new(HashMap::new()),
            issuance: Mutex::new(HashMap::new()),
        }
    }

    /// Issue a new token for `client_id`, throttling issuance per client.
    pub fn issue(
        &self,
        client_id: &str,
        ttl_secs: i64,
        max_per_client: u32,
        issuance_window_secs: i64,
    ) -> Result<(String, i64), IssueError> {
        let now = Utc::now();

        {
            let mut issuance = self.issuance.lock().unwrap();
            let entry = issuance
                .entry(client_id.to_string())
                .or_insert((now, 0));

            if now - entry.0 > Duration::seconds(issuance_window_secs) {
                *entry = (now, 0);
            }

            if entry.1 >= max_per_client {
                return Err(IssueError::RateLimited);
            }
            entry.1 += 1;
        }

        let token = generate_token();
        let expires_at = now + Duration::seconds(ttl_secs);
        self.tokens.lock().unwrap().insert(
            token.clone(),
            TokenRecord {
                expires_at,
                window_start: now,
                request_count: 0,
            },
        );

        Ok((token, ttl_secs))
    }

    /// Validate a token and charge one request against its quota.
    pub fn check_and_charge(
        &self,
        token: &str,
        max_requests: u32,
        window_secs: i64,
    ) -> Result<(), TokenError> {
        let now = Utc::now();
        let mut tokens = self.tokens.lock().unwrap();
        let record = tokens.get_mut(token).ok_or(TokenError::Invalid)?;

        if record.expires_at < now {
            tokens.remove(token);
            return Err(TokenError::Expired);
        }

        if now - record.window_start > Duration::seconds(window_secs) {
            record.window_start = now;
            record.request_count = 0;
        }

        if record.request_count >= max_requests {
            return Err(TokenError::QuotaExceeded);
        }

        record.request_count += 1;
        Ok(())
    }
}

impl Default for AuthStore {
    fn default() -> Self {
        Self::new()
    }
}

/// Generate a random 256-bit token, hex-encoded.
fn generate_token() -> String {
    let mut bytes = [0u8; 32];
    rand::thread_rng().fill_bytes(&mut bytes);
    bytes.iter().map(|b| format!("{:02x}", b)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn constant_time_eq_matches_equal_strings() {
        assert!(constant_time_eq("secret-token", "secret-token"));
    }

    #[test]
    fn constant_time_eq_rejects_different_strings() {
        assert!(!constant_time_eq("secret-token", "wrong-token"));
        assert!(!constant_time_eq("secret-token", "secret-tokeX"));
    }

    #[test]
    fn constant_time_eq_rejects_different_lengths() {
        assert!(!constant_time_eq("short", "much-longer-string"));
    }

    #[test]
    fn issued_token_is_valid_and_charges_quota() {
        let store = AuthStore::new();
        let (token, ttl) = store.issue("1.2.3.4", 3600, 5, 3600).unwrap();
        assert_eq!(ttl, 3600);
        assert_eq!(token.len(), 64); // 32 bytes hex-encoded

        assert!(store.check_and_charge(&token, 10, 3600).is_ok());
    }

    #[test]
    fn unknown_token_is_invalid() {
        let store = AuthStore::new();
        assert_eq!(
            store.check_and_charge("not-a-real-token", 10, 3600),
            Err(TokenError::Invalid)
        );
    }

    #[test]
    fn quota_exceeded_after_max_requests() {
        let store = AuthStore::new();
        let (token, _) = store.issue("1.2.3.4", 3600, 5, 3600).unwrap();

        for _ in 0..3 {
            assert!(store.check_and_charge(&token, 3, 3600).is_ok());
        }
        assert_eq!(
            store.check_and_charge(&token, 3, 3600),
            Err(TokenError::QuotaExceeded)
        );
    }

    #[test]
    fn issuance_is_rate_limited_per_client() {
        let store = AuthStore::new();
        for _ in 0..2 {
            assert!(store.issue("1.2.3.4", 3600, 2, 3600).is_ok());
        }
        assert_eq!(
            store.issue("1.2.3.4", 3600, 2, 3600).unwrap_err(),
            IssueError::RateLimited
        );

        // A different client is unaffected.
        assert!(store.issue("5.6.7.8", 3600, 2, 3600).is_ok());
    }

    #[test]
    fn expired_token_is_rejected_and_removed() {
        let store = AuthStore::new();
        // TTL of -1 second: already expired the moment it's issued.
        let (token, _) = store.issue("1.2.3.4", -1, 5, 3600).unwrap();
        assert_eq!(
            store.check_and_charge(&token, 10, 3600),
            Err(TokenError::Expired)
        );
        // Second check confirms it was actually removed, not just rejected once.
        assert_eq!(
            store.check_and_charge(&token, 10, 3600),
            Err(TokenError::Invalid)
        );
    }
}
