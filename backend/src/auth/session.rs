//! The `admin_session` cookie and step-up verification.
//!
//! The cookie holds a random 256-bit token; only its SHA-256 digest is in `admin_sessions`.
//! Sessions have no server-side expiry: they end by sign-out, revocation, or the admin being
//! disabled. Browsers cap cookie lifetime at about 400 days, so the cookie gets that `Max-Age`
//! and is reissued whenever `last_seen_at` is rewritten (at most hourly).

use super::store;
use crate::AppState;
use anyhow::Result;
use axum::http::{HeaderMap, header};
use axum_extra::extract::cookie::{Cookie, CookieJar, SameSite};
use chrono::{DateTime, Duration, Utc};

pub const COOKIE_NAME: &str = "admin_session";
/// Sensitive account actions need a passkey check this recent.
pub const STEP_UP_WINDOW: Duration = Duration::minutes(10);
const COOKIE_MAX_AGE_DAYS: i64 = 400;
const MAX_USER_AGENT_LEN: usize = 200;

/// How a session was started; stored in `signed_in_with`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SignInMethod {
    Passkey,
    RecoveryCode,
    Invitation,
}

impl SignInMethod {
    pub fn as_str(self) -> &'static str {
        match self {
            SignInMethod::Passkey => "passkey",
            SignInMethod::RecoveryCode => "recovery_code",
            SignInMethod::Invitation => "invitation",
        }
    }
}

fn base_cookie(base_url: &str, value: String) -> Cookie<'static> {
    let mut c = Cookie::new(COOKIE_NAME, value);
    c.set_path("/admin");
    c.set_http_only(true);
    c.set_same_site(SameSite::Lax);
    c.set_secure(base_url.starts_with("https://"));
    c
}

/// The session cookie carrying `token` (the raw token, not its hash).
pub fn session_cookie(base_url: &str, token: &str) -> Cookie<'static> {
    let mut c = base_cookie(base_url, token.to_string());
    c.set_max_age(time::Duration::days(COOKIE_MAX_AGE_DAYS));
    c
}

/// A cookie that tells the browser to drop the session cookie.
pub fn clearing_cookie(base_url: &str) -> Cookie<'static> {
    let mut c = base_cookie(base_url, String::new());
    c.set_max_age(time::Duration::ZERO);
    c
}

/// The raw session token the request carries, if any.
pub fn token_from_headers(headers: &HeaderMap) -> Option<String> {
    CookieJar::from_headers(headers).get(COOKIE_NAME).map(|c| c.value().to_string()).filter(|v| !v.is_empty())
}

pub(crate) fn user_agent(headers: &HeaderMap) -> String {
    headers
        .get(header::USER_AGENT)
        .and_then(|v| v.to_str().ok())
        .map(|ua| ua.chars().take(MAX_USER_AGENT_LEN).collect())
        .unwrap_or_default()
}

/// Starts a session for `user_id` and returns the cookie to set on the response. The caller
/// has already verified the admin (passkey, recovery code or invitation), so the new session
/// counts as freshly verified for step-up.
pub async fn create_session(st: &AppState, user_id: i64, method: SignInMethod, headers: &HeaderMap) -> Result<Cookie<'static>> {
    let token = store::new_token();
    let (hash, ua, now) = (store::hash_token(&token), user_agent(headers), (st.now)());
    st.db.call(move |c| store::create_session(c, &hash, user_id, method.as_str(), &ua, now)).await?;
    Ok(session_cookie(&st.base_url, &token))
}

/// Logout: revokes the session the request's cookie names (if any) and returns the cookie that
/// clears it. Safe to call without a valid session.
pub async fn revoke_current(st: &AppState, headers: &HeaderMap) -> Result<Cookie<'static>> {
    if let Some(token) = token_from_headers(headers) {
        let (hash, now) = (store::hash_token(&token), (st.now)());
        st.db.call(move |c| store::revoke_session_by_hash(c, &hash, now)).await?;
    }
    Ok(clearing_cookie(&st.base_url))
}

/// Records a fresh passkey check on the session (after a successful step-up ceremony).
pub async fn mark_verified(st: &AppState, session_id: i64) -> Result<()> {
    let now = (st.now)();
    st.db.call(move |c| store::set_last_verified(c, session_id, now)).await
}

/// True if the admin proved themselves (passkey or recovery code) within `STEP_UP_WINDOW`.
/// Handlers for sensitive actions answer "verification needed" when this is false.
pub fn require_recent_verification(session: &super::AdminSession, now: DateTime<Utc>) -> bool {
    let age = now - session.last_verified_at;
    // A clock step backwards counts as fresh rather than locking everyone out.
    age < STEP_UP_WINDOW
}

#[cfg(test)]
mod tests {
    use super::*;

    fn session(verified: DateTime<Utc>) -> super::super::AdminSession {
        super::super::AdminSession {
            user_id: 1,
            email: "a@x".into(),
            display_name: "A".into(),
            session_id: 1,
            last_verified_at: verified,
            roles: Default::default(),
        }
    }

    #[test]
    fn step_up_window_is_ten_minutes() {
        let now = Utc::now();
        assert!(require_recent_verification(&session(now), now));
        assert!(require_recent_verification(&session(now - Duration::minutes(9)), now));
        assert!(!require_recent_verification(&session(now - Duration::minutes(10)), now));
        assert!(!require_recent_verification(&session(now - Duration::hours(2)), now));
    }

    #[test]
    fn cookie_attributes() {
        let c = session_cookie("https://x.test", "tok");
        let s = c.to_string();
        for want in ["admin_session=tok", "Path=/admin", "HttpOnly", "SameSite=Lax", "Secure", "Max-Age=34560000"] {
            assert!(s.contains(want), "{want} in {s}");
        }
        assert!(!session_cookie("http://localhost:3000", "t").to_string().contains("Secure"));
        assert!(clearing_cookie("https://x.test").to_string().contains("Max-Age=0"));
    }

    #[test]
    fn token_is_read_from_the_cookie_header() {
        let mut h = HeaderMap::new();
        assert_eq!(token_from_headers(&h), None);
        h.insert(header::COOKIE, "other=1; admin_session=abc".parse().unwrap());
        assert_eq!(token_from_headers(&h).as_deref(), Some("abc"));
    }
}
