//! Passkey sign-in for `/admin`: sessions, the signed-in-admin extractor, and the auth routes.
//!
//! Layout (see `prompts/passkey_auth.prompt.md` section 5.1):
//!   - `store`    database functions for the `admin_*` tables
//!   - `session`  the `admin_session` cookie and step-up check
//!   - `ceremony` the only file that calls the WebAuthn library
//!   - `sign_in`, `invite`, `account`  route handlers, one file per area
//!
//! The page shell (`ADMIN_STYLE`, `page`, `private_page`, `html_escape`, `foreign_origin`) lives
//! in `admin.rs` and is `pub(crate)`.
//!
//! Handlers outside this module only need `AdminSession` (an extractor), `routes()` and
//! `reissue_session_cookie`.

pub mod account;
pub mod ceremony;
pub mod invite;
pub mod session;
pub mod sign_in;
pub mod store;

use crate::AppState;
use axum::{
    Router,
    extract::{FromRequestParts, OptionalFromRequestParts, Request},
    http::{HeaderValue, StatusCode, header, request::Parts},
    middleware::Next,
    response::{IntoResponse, Redirect, Response},
};
use axum_extra::extract::cookie::Cookie;
use chrono::{DateTime, Utc};
use std::sync::{Arc, Mutex};

pub fn routes() -> Router<AppState> {
    Router::new().merge(sign_in::routes()).merge(invite::routes()).merge(account::routes())
}

/// The signed-in admin. As a handler argument it redirects to `/admin` unless the request
/// carries a session that is not revoked and belongs to an admin who is not disabled; use
/// `Option<AdminSession>` for pages that also render signed out.
#[derive(Debug, Clone)]
pub struct AdminSession {
    pub user_id: i64,
    /// Lowercased; goes into logs and the `*_by` audit columns.
    pub email: String,
    pub display_name: String,
    pub session_id: i64,
    /// Last passkey or recovery-code check on this session (see `session::require_recent_verification`).
    pub last_verified_at: DateTime<Utc>,
}

/// Where the extractor leaves a refreshed cookie for `reissue_session_cookie` to attach, since
/// an extractor cannot touch the response itself.
#[derive(Clone, Default)]
struct CookieSlot(Arc<Mutex<Option<Cookie<'static>>>>);

async fn load_session(parts: &Parts, st: &AppState) -> Result<Option<AdminSession>, Response> {
    let Some(token) = session::token_from_headers(&parts.headers) else {
        return Ok(None);
    };
    let (hash, now) = (store::hash_token(&token), (st.now)());
    let active = match st.db.call(move |c| store::lookup_session(c, &hash, now)).await {
        Ok(a) => a,
        Err(e) => {
            tracing::error!("admin session lookup failed: {e:#}");
            return Err((StatusCode::INTERNAL_SERVER_ERROR, "Something went wrong. Please try again.").into_response());
        }
    };
    let Some(a) = active else { return Ok(None) };
    if a.touched
        && let Some(slot) = parts.extensions.get::<CookieSlot>()
    {
        *slot.0.lock().unwrap_or_else(|p| p.into_inner()) = Some(session::session_cookie(&st.base_url, &token));
    }
    let last_verified_at = DateTime::parse_from_rfc3339(&a.last_verified_at)
        .map(|t| t.with_timezone(&Utc))
        // Unparseable means "never verified", which forces a step-up rather than skipping one.
        .unwrap_or(DateTime::UNIX_EPOCH);
    Ok(Some(AdminSession {
        user_id: a.user_id,
        email: a.email,
        display_name: a.display_name,
        session_id: a.session_id,
        last_verified_at,
    }))
}

impl FromRequestParts<AppState> for AdminSession {
    type Rejection = Response;

    async fn from_request_parts(parts: &mut Parts, st: &AppState) -> Result<Self, Self::Rejection> {
        load_session(parts, st).await?.ok_or_else(|| Redirect::to("/admin").into_response())
    }
}

impl OptionalFromRequestParts<AppState> for AdminSession {
    type Rejection = Response;

    async fn from_request_parts(parts: &mut Parts, st: &AppState) -> Result<Option<Self>, Self::Rejection> {
        load_session(parts, st).await
    }
}

/// Middleware for the admin routes: when the extractor rewrote `last_seen_at`, the response
/// carries a refreshed `admin_session` cookie so the 400-day lifetime restarts. A handler that
/// sets the cookie itself (login, logout) wins.
pub async fn reissue_session_cookie(mut req: Request, next: Next) -> Response {
    let slot = CookieSlot::default();
    req.extensions_mut().insert(slot.clone());
    let mut resp = next.run(req).await;
    let cookie = slot.0.lock().unwrap_or_else(|p| p.into_inner()).take();
    if let Some(cookie) = cookie {
        let sets_session = resp
            .headers()
            .get_all(header::SET_COOKIE)
            .iter()
            .any(|v| v.as_bytes().starts_with(session::COOKIE_NAME.as_bytes()));
        if !sets_session && let Ok(v) = HeaderValue::from_str(&cookie.to_string()) {
            resp.headers_mut().append(header::SET_COOKIE, v);
        }
    }
    resp
}
