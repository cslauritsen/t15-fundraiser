//! Sign-in routes: the signed-out `/admin` page, `POST /admin/login/start` and `/finish`
//! (discoverable passkey ceremony), `POST /admin/verify/start` and `/finish` (step-up for a
//! signed-in admin), and `GET /admin/webauthn.js`.
//!
//! Every ceremony endpoint speaks JSON (see `webauthn.js`): `start` answers
//! `{"challenge_id", "options"}`, `finish` takes `{"challenge_id", "response"}`. The challenge
//! id travels in the body, not a cookie; the state behind it is a single-use row bound to its
//! kind and user (spec sections 6.1 and 7).
//!
//! Every sign-in failure answers the same `{"error":"Sign-in failed"}` so a caller learns
//! nothing about which admins or credentials exist; the real reason goes to the log.

use super::{AdminSession, session, session::SignInMethod, store};
use crate::AppState;
use crate::admin::plain_page;
use axum::{
    Json, Router,
    extract::{Request, State},
    http::{HeaderMap, HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use axum_extra::extract::cookie::CookieJar;
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

const WEBAUTHN_JS: &str = include_str!("webauthn.js");
/// Ceremony bodies are a few KB (attestations are the largest); refuse anything bigger.
const MAX_BODY_BYTES: usize = 64 * 1024;
const SIGN_IN_FAILED: &str = "Sign-in failed";
const TRY_AGAIN: &str = "Something went wrong. Please try again.";

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/admin/webauthn.js", get(webauthn_js))
        .route("/admin/login/start", post(login_start))
        .route("/admin/login/finish", post(login_finish))
        .route("/admin/verify/start", post(verify_start))
        .route("/admin/verify/finish", post(verify_finish))
}

/// The signed-out `/admin` page.
pub(crate) fn sign_in_page() -> Response {
    let mut resp = plain_page(
        "Admin sign-in",
        "<h1>Admin sign-in</h1>\
         <p><button class=\"btn-primary\" type=\"button\" data-passkey-login>Sign in with passkey</button></p>\
         <p class=\"alert\" data-passkey-error role=\"alert\"></p>\
         <p><a href=\"/admin/recover\">Use a recovery code</a></p>\
         <script src=\"/admin/webauthn.js\" defer></script>",
    );
    no_referrer(&mut resp);
    resp
}

/// What other handlers answer when `session::require_recent_verification` is false: a page
/// asking the admin to confirm with their passkey. The form runs the step-up ceremony (so the
/// session is fresh) and then lands on `/admin`, from where the admin repeats the action.
pub(crate) fn step_up_required_response() -> Response {
    let mut resp = plain_page(
        "Confirm it's you",
        "<h1>Confirm it's you</h1>\
         <p>Please confirm it's you with your passkey, then try again.</p>\
         <form method=\"get\" action=\"/admin\" data-step-up>\
         <button class=\"btn-primary\" type=\"submit\">Confirm with passkey</button></form>\
         <p class=\"alert\" data-passkey-error role=\"alert\"></p>\
         <p><a href=\"/admin\">Back to admin</a></p>\
         <script src=\"/admin/webauthn.js\" defer></script>",
    );
    *resp.status_mut() = StatusCode::FORBIDDEN;
    no_referrer(&mut resp);
    resp
}

fn no_referrer(resp: &mut Response) {
    // `same-origin`, not `no-referrer`: with no-referrer Chromium sends `Origin: null` on same-site form
    // posts, which `foreign_origin` rightly refuses. Cross-site requests still get no Referer.
    resp.headers_mut().insert(header::REFERRER_POLICY, HeaderValue::from_static("same-origin"));
}

fn json_error(status: StatusCode, message: &str) -> Response {
    let mut resp = (status, Json(json!({ "error": message }))).into_response();
    resp.headers_mut().insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    resp
}

fn json_ok(body: Value) -> Response {
    let mut resp = Json(body).into_response();
    resp.headers_mut().insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    resp
}

async fn webauthn_js(headers: HeaderMap) -> Response {
    let etag = format!("\"{}\"", &hex::encode(Sha256::digest(WEBAUTHN_JS))[..16]);
    let mut resp = if headers.get(header::IF_NONE_MATCH).and_then(|v| v.to_str().ok()) == Some(etag.as_str()) {
        StatusCode::NOT_MODIFIED.into_response()
    } else {
        ([(header::CONTENT_TYPE, "text/javascript; charset=utf-8")], WEBAUTHN_JS).into_response()
    };
    // Cacheable, but the browser revalidates every time so a deploy takes effect at once.
    resp.headers_mut().insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    if let Ok(v) = HeaderValue::from_str(&etag) {
        resp.headers_mut().insert(header::ETAG, v);
    }
    resp
}

/// A request that passed the origin, rate-limit and content-type checks, with its body.
struct Checked {
    headers: HeaderMap,
    body: axum::body::Bytes,
}

/// Checks shared by all four ceremony endpoints. `limited` applies the per-address limiter
/// (the unauthenticated login endpoints); the step-up endpoints already require a session.
async fn check(st: &AppState, req: Request, limited: bool) -> Result<Checked, Response> {
    let headers = req.headers().clone();
    if crate::admin::foreign_origin(st, &headers) {
        return Err(json_error(StatusCode::FORBIDDEN, "Request refused"));
    }
    if limited && !st.auth_limiter.allow(&crate::client_key(st, &req), std::time::Instant::now()) {
        tracing::warn!("admin sign-in rate limited");
        return Err(json_error(StatusCode::TOO_MANY_REQUESTS, "Too many attempts. Please wait a minute and try again."));
    }
    let is_json = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.split(';').next().is_some_and(|m| m.trim().eq_ignore_ascii_case("application/json")));
    if !is_json {
        return Err(json_error(StatusCode::UNSUPPORTED_MEDIA_TYPE, "Expected a JSON request"));
    }
    let body = axum::body::to_bytes(req.into_body(), MAX_BODY_BYTES)
        .await
        .map_err(|_| json_error(StatusCode::PAYLOAD_TOO_LARGE, "Request too large"))?;
    Ok(Checked { headers, body })
}

#[derive(Deserialize)]
struct FinishBody {
    challenge_id: String,
    response: Value,
}

/// Starts a discoverable authentication and stores its state as an `authenticate` challenge,
/// bound to `user_id` for step-up.
async fn start(st: &AppState, user_id: Option<i64>) -> Result<Value, Response> {
    let fail = |what: &str, e: &dyn std::fmt::Display| {
        tracing::error!("admin: {what}: {e}");
        json_error(StatusCode::INTERNAL_SERVER_ERROR, TRY_AGAIN)
    };
    let started = st.ceremony.start_authentication().map_err(|e| fail("starting authentication failed", &format!("{e:#}")))?;
    let mut options: Value =
        serde_json::from_str(&started.options_json).map_err(|e| fail("authentication options are not JSON", &e))?;
    // The library forces `mediation: "conditional"` (autofill-style UI that needs an input
    // field to attach to). Ours is a button click; `parseRequestOptionsFromJSON` only reads
    // `publicKey` so the field would be ignored anyway, but drop it so no client inherits it.
    if let Some(o) = options.as_object_mut() {
        o.remove("mediation");
    }
    let (state_json, now) = (started.state_json, (st.now)());
    let id = st
        .db
        .call(move |c| store::create_challenge(c, "authenticate", user_id, None, &state_json, now))
        .await
        .map_err(|e| fail("storing challenge failed", &format!("{e:#}")))?;
    Ok(json!({ "challenge_id": id, "options": options }))
}

/// Verifies an assertion against its challenge and returns the admin it proves. `expect_user`
/// is `Some` for step-up, where the challenge must be bound to, and the assertion must belong
/// to, the signed-in admin. The `Err` is the reason, for the log only.
async fn verify_assertion(st: &AppState, body: &Checked, expect_user: Option<i64>) -> Result<store::AdminUser, String> {
    let fin: FinishBody = serde_json::from_slice(&body.body).map_err(|e| format!("malformed body: {e}"))?;
    let (id, now) = (fin.challenge_id.clone(), (st.now)());
    let challenge = st
        .db
        .call(move |c| store::take_challenge(c, &id, now))
        .await
        .map_err(|e| format!("loading challenge failed: {e:#}"))?
        .ok_or("unknown, used or expired challenge")?;
    if challenge.kind != "authenticate" || challenge.user_id != expect_user {
        return Err(format!("challenge does not fit this request (kind {})", challenge.kind));
    }
    let response_json = fin.response.to_string();
    let who = st.ceremony.identify(&response_json).map_err(|e| format!("{e:#}"))?;
    let handle = who.user_handle;
    let (user, passkeys) = st
        .db
        .call(move |c| match store::find_user_by_webauthn_id(c, &handle)? {
            Some(u) => {
                let keys = store::list_passkeys(c, u.id)?;
                Ok(Some((u, keys)))
            }
            None => Ok(None),
        })
        .await
        .map_err(|e| format!("loading admin failed: {e:#}"))?
        .ok_or("no admin has that user handle")?;
    if user.is_disabled() {
        return Err(format!("admin {} is disabled", user.email));
    }
    if expect_user.is_some_and(|u| u != user.id) {
        return Err(format!("assertion belongs to {}, not the signed-in admin", user.email));
    }
    if passkeys.is_empty() {
        return Err(format!("admin {} has no passkeys", user.email));
    }
    let jsons: Vec<String> = passkeys.into_iter().map(|p| p.passkey_json).collect();
    let done = st
        .ceremony
        .finish_authentication(&response_json, &challenge.state_json, &jsons)
        .map_err(|e| format!("{}: {e:#}", user.email))?;
    let (cred, updated, now) = (done.credential_id, done.updated_passkey_json, (st.now)());
    st.db
        .call(move |c| store::update_passkey(c, &cred, updated.as_deref(), now))
        .await
        .map_err(|e| format!("updating passkey failed: {e:#}"))?;
    Ok(user)
}

async fn login_start(State(st): State<AppState>, req: Request) -> Response {
    if let Err(r) = check(&st, req, true).await {
        return r;
    }
    match start(&st, None).await {
        Ok(v) => json_ok(v),
        Err(r) => r,
    }
}

async fn login_finish(State(st): State<AppState>, req: Request) -> Response {
    let body = match check(&st, req, true).await {
        Ok(b) => b,
        Err(r) => return r,
    };
    let user = match verify_assertion(&st, &body, None).await {
        Ok(u) => u,
        Err(reason) => {
            tracing::warn!("admin passkey sign-in failed: {reason}");
            return json_error(StatusCode::UNAUTHORIZED, SIGN_IN_FAILED);
        }
    };
    let cookie = match session::create_session(&st, user.id, SignInMethod::Passkey, &body.headers).await {
        Ok(c) => c,
        Err(e) => {
            tracing::error!("admin sign-in: creating session for {} failed: {e:#}", user.email);
            return json_error(StatusCode::INTERNAL_SERVER_ERROR, TRY_AGAIN);
        }
    };
    tracing::info!("admin {} signed in with a passkey", user.email);
    (CookieJar::new().add(cookie), json_ok(json!({ "redirect": "/admin" }))).into_response()
}

async fn verify_start(State(st): State<AppState>, admin: AdminSession, req: Request) -> Response {
    if let Err(r) = check(&st, req, false).await {
        return r;
    }
    match start(&st, Some(admin.user_id)).await {
        Ok(v) => json_ok(v),
        Err(r) => r,
    }
}

async fn verify_finish(State(st): State<AppState>, admin: AdminSession, req: Request) -> Response {
    let body = match check(&st, req, false).await {
        Ok(b) => b,
        Err(r) => return r,
    };
    if let Err(reason) = verify_assertion(&st, &body, Some(admin.user_id)).await {
        tracing::warn!("admin {} step-up failed: {reason}", admin.email);
        return json_error(StatusCode::UNAUTHORIZED, "Verification failed");
    }
    if let Err(e) = session::mark_verified(&st, admin.session_id).await {
        tracing::error!("admin {} step-up: recording verification failed: {e:#}", admin.email);
        return json_error(StatusCode::INTERNAL_SERVER_ERROR, TRY_AGAIN);
    }
    tracing::info!("admin {} confirmed with a passkey", admin.email);
    json_ok(json!({ "redirect": "/admin" }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn script_is_embedded_and_names_the_hooks() {
        for hook in ["data-passkey-login", "data-passkey-register", "data-step-up", "data-passkey-error"] {
            assert!(WEBAUTHN_JS.contains(hook), "{hook}");
        }
    }

    #[test]
    fn step_up_response_is_a_403_page_that_is_not_cached() {
        let r = step_up_required_response();
        assert_eq!(r.status(), StatusCode::FORBIDDEN);
        assert_eq!(r.headers().get(header::CACHE_CONTROL).unwrap(), "no-store");
        assert_eq!(r.headers().get(header::REFERRER_POLICY).unwrap(), "same-origin");
    }
}
