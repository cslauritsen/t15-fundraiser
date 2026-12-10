//! Invitations and recovery codes: `/admin/invite/{token}` (display, start, finish), the
//! invitation form's handlers under `/admin/users/invite*`, and (in `recovery`) recovery-code
//! sign-in and regeneration. Plan: `prompts/passkey_auth.prompt.md` sections 6.2 to 6.4.
//!
//! Browser ceremonies use the JSON protocol shared with the sign-in and account pages: `start`
//! returns `{"challenge_id", "options"}`, `finish` takes `{"challenge_id", "response",
//! "nickname"}` and answers `{"html"}` (the recovery-codes page) or `{"error"}`.

mod recovery;

use super::sign_in::step_up_required_response;
use super::roles::Roles;
use super::{AdminSession, session, store};
use crate::AppState;
use crate::admin::{ADMIN_STYLE, foreign_origin, html_escape};
use anyhow::Result;
use axum::{
    Form, Json, Router,
    body::Bytes,
    extract::{ConnectInfo, Path, State},
    http::{Extensions, HeaderMap, StatusCode, header},
    response::{Html, IntoResponse, Redirect, Response},
    routing::{get, post},
};
use chrono::{DateTime, Duration, Utc};
use rusqlite::Connection;
use serde::Deserialize;
use serde_json::json;
use std::net::SocketAddr;
use std::time::Instant;

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/admin/invite/{token}", get(invite_page))
        .route("/admin/invite/{token}/start", post(invite_start))
        .route("/admin/invite/{token}/finish", post(invite_finish))
        .route("/admin/users/invite", post(create_invite_handler))
        .route("/admin/users/invitations/{id}/revoke", post(revoke_invite_handler))
        .merge(recovery::routes())
}

// ---------------------------------------------------------------------------------------------
// Creating an invitation (shared by the web form and the CLI)
// ---------------------------------------------------------------------------------------------

/// Everything `create_invite` needs. The web handler and the `invite-admin` command both build
/// one, so the two paths cannot drift apart.
pub struct NewInvite<'a> {
    pub base_url: &'a str,
    pub ttl: Duration,
    pub now: DateTime<Utc>,
    pub email: &'a str,
    /// `None` defaults to the email's local part (the CLI); the web form always supplies one.
    pub display_name: Option<&'a str>,
    /// The inviter's email, or `cli`.
    pub created_by: &'a str,
    /// The CLI is the break-glass path, so it re-enables a disabled admin instead of refusing.
    pub reenable_disabled: bool,
    /// What the admin may do once they accept; at least one.
    pub roles: Roles,
}

/// A freshly created invitation. `token` and `link` exist only here: the database keeps the
/// token's hash, so this is the one chance to show the link.
#[derive(Debug, Clone)]
pub struct CreatedInvitation {
    pub id: i64,
    pub email: String,
    pub display_name: String,
    pub roles: Roles,
    pub token: String,
    pub link: String,
    pub expires_at: DateTime<Utc>,
    /// True when `reenable_disabled` brought a disabled admin back.
    pub reenabled: bool,
}

#[derive(Debug, PartialEq, Eq)]
pub enum InviteError {
    /// Bad email or name; the text is safe to show.
    Invalid(String),
    /// The email belongs to a disabled admin and the caller may not re-enable them.
    DisabledAdmin,
}

impl InviteError {
    pub fn message(&self) -> String {
        match self {
            InviteError::Invalid(m) => m.clone(),
            InviteError::DisabledAdmin => "That email belongs to a disabled admin. Re-enable this admin first.".into(),
        }
    }
}

const NO_ROLE: &str = "Choose at least one role.";

const MAX_DISPLAY_NAME_CHARS: usize = 80;

fn clean_display_name(raw: &str) -> Result<String, String> {
    let name = raw.trim();
    if name.is_empty() {
        return Err("Enter a display name.".into());
    }
    if name.chars().count() > MAX_DISPLAY_NAME_CHARS {
        return Err(format!("The display name can be at most {MAX_DISPLAY_NAME_CHARS} characters."));
    }
    if name.chars().any(char::is_control) {
        return Err("The display name contains characters that are not allowed.".into());
    }
    Ok(name.to_string())
}

/// Validates, creates the invitation (revoking earlier pending ones for the email) and builds
/// the link. Inviting an active admin is allowed: accepting it replaces their credentials, which
/// is how a locked-out admin recovers. Never logs the token.
pub fn create_invite(conn: &mut Connection, req: NewInvite<'_>) -> rusqlite::Result<Result<CreatedInvitation, InviteError>> {
    let email = match shared::validate::normalize_email(req.email) {
        Ok(e) => e,
        Err(m) => return Ok(Err(InviteError::Invalid(m.to_string()))),
    };
    let display_name = match req.display_name {
        Some(n) => clean_display_name(n),
        None => clean_display_name(email.split('@').next().unwrap_or_default()),
    };
    let display_name = match display_name {
        Ok(n) => n,
        Err(m) => return Ok(Err(InviteError::Invalid(m))),
    };
    if req.roles.is_empty() {
        return Ok(Err(InviteError::Invalid(NO_ROLE.into())));
    }
    let existing = store::find_user_by_email(conn, &email)?;
    let disabled = existing.as_ref().filter(|u| u.is_disabled());
    if disabled.is_some() && !req.reenable_disabled {
        return Ok(Err(InviteError::DisabledAdmin));
    }
    let token = store::new_token();
    let id = store::create_invitation(conn, &store::hash_token(&token), &email, &display_name, req.created_by, req.now, req.ttl, req.roles)?;
    let mut reenabled = false;
    if let Some(u) = disabled {
        reenabled = store::enable_user(conn, u.id)?;
    }
    Ok(Ok(CreatedInvitation {
        id,
        link: format!("{}/admin/invite/{token}", req.base_url.trim_end_matches('/')),
        token,
        email,
        display_name,
        roles: req.roles,
        expires_at: req.now + req.ttl,
        reenabled,
    }))
}

/// The `invite-admin` command's logic, separate from argument parsing and printing so it can be
/// tested. Opens no database itself.
pub fn invite_admin_cli(
    conn: &mut Connection,
    base_url: &str,
    ttl: Duration,
    now: DateTime<Utc>,
    email: &str,
    name: Option<&str>,
    roles: Roles,
) -> Result<CreatedInvitation> {
    let made = create_invite(
        conn,
        NewInvite { base_url, ttl, now, email, display_name: name, created_by: "cli", reenable_disabled: true, roles },
    )?;
    let created = made.map_err(|e| anyhow::anyhow!("{}", e.message()))?;
    tracing::info!(
        "admin invitation created by cli for {}{}",
        created.email,
        if created.reenabled { " (admin re-enabled)" } else { "" }
    );
    Ok(created)
}

/// The `set-roles` command: gives an existing admin exactly `roles` (the bootstrap path for
/// admins who predate roles). Errors for an unknown email or an empty set.
pub fn set_roles_cli(conn: &mut Connection, email: &str, roles: Roles) -> Result<store::AdminUser> {
    if roles.is_empty() {
        anyhow::bail!("Give at least one role (superuser, treasurer, shop_manager).");
    }
    let email = email.trim().to_lowercase();
    let Some(mut user) = store::find_user_by_email(conn, &email)? else {
        anyhow::bail!("No admin has the email {email}. Use invite-admin to invite them.");
    };
    store::set_roles(conn, user.id, roles)?;
    user.roles = roles;
    tracing::info!("admin roles for {email} set by cli to {}", roles.as_db_str());
    Ok(user)
}

// ---------------------------------------------------------------------------------------------
// Shared response helpers
// ---------------------------------------------------------------------------------------------

/// A full HTML document in the admin style.
fn document(title: &str, body: &str) -> String {
    format!("<!doctype html><title>{}</title>{ADMIN_STYLE}{body}", html_escape(title))
}

/// Auth pages are never cached and never leak their URL (it can hold a token) as a referrer.
fn private_response(status: StatusCode, html: String) -> Response {
    (status, [(header::CACHE_CONTROL, "no-store"), (header::REFERRER_POLICY, "same-origin")], Html(html)).into_response()
}

fn json_response(status: StatusCode, body: serde_json::Value) -> Response {
    (status, [(header::CACHE_CONTROL, "no-store"), (header::REFERRER_POLICY, "same-origin")], Json(body)).into_response()
}

fn json_error(status: StatusCode, msg: &str) -> Response {
    json_response(status, json!({ "error": msg }))
}

fn refused_page() -> Response {
    private_response(StatusCode::FORBIDDEN, document("Refused", "<p>Request refused.</p>"))
}

fn server_error(what: &str, e: &anyhow::Error) -> Response {
    tracing::error!("{what}: {e:#}");
    json_error(StatusCode::INTERNAL_SERVER_ERROR, "Something went wrong. Please try again.")
}

/// Best-effort per-address limit for the unauthenticated auth endpoints.
fn rate_limited(st: &AppState, headers: &HeaderMap, ext: &Extensions) -> bool {
    let key = crate::client_key_for(st, headers, ext.get::<ConnectInfo<SocketAddr>>().map(|c| c.0.ip()));
    !st.auth_limiter.allow(&key, Instant::now())
}

fn is_json(headers: &HeaderMap) -> bool {
    headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.trim_start().to_ascii_lowercase().starts_with("application/json"))
}

/// Checks shared by the two ceremony POSTs: origin, content type, rate limit.
fn ceremony_guard(st: &AppState, headers: &HeaderMap, ext: &Extensions) -> Option<Response> {
    if foreign_origin(st, headers) {
        return Some(json_error(StatusCode::FORBIDDEN, "Request refused."));
    }
    if !is_json(headers) {
        return Some(json_error(StatusCode::UNSUPPORTED_MEDIA_TYPE, "Expected a JSON request."));
    }
    if rate_limited(st, headers, ext) {
        return Some(json_error(StatusCode::TOO_MANY_REQUESTS, "Too many attempts. Please wait a minute and try again."));
    }
    None
}

const INVALID_MESSAGE: &str = "This invitation is no longer valid.";

/// One page for unknown, used, expired and revoked links, so the link reveals nothing.
fn invalid_invitation_page() -> Response {
    private_response(
        StatusCode::GONE,
        document(
            "Invitation",
            "<h1>This invitation is no longer valid</h1>\
             <p>Ask an admin to send you a new invitation link.</p>",
        ),
    )
}

// ---------------------------------------------------------------------------------------------
// Web: create and revoke (step-up required; the /admin/users forms post here)
// ---------------------------------------------------------------------------------------------

async fn create_invite_handler(
    State(st): State<AppState>,
    session: AdminSession,
    headers: HeaderMap,
    Form(form): Form<Vec<(String, String)>>,
) -> Response {
    if foreign_origin(&st, &headers) {
        return refused_page();
    }
    let now = (st.now)();
    if !session::require_recent_verification(&session, now) {
        return step_up_required_response();
    }
    let field = |k: &str| form.iter().find(|(n, _)| n == k).map(|(_, v)| v.clone()).unwrap_or_default();
    let (email, display_name, roles) = (field("email"), field("display_name"), Roles::from_form(&form));
    let (base_url, ttl, by) = (st.base_url.clone(), st.invite_ttl, session.email.clone());
    let made = st
        .db
        .call(move |c| {
            create_invite(
                c,
                NewInvite {
                    base_url: &base_url,
                    ttl,
                    now,
                    email: &email,
                    display_name: Some(&display_name),
                    created_by: &by,
                    reenable_disabled: false,
                    roles,
                },
            )
        })
        .await;
    match made {
        Err(e) => server_error("creating admin invitation failed", &e),
        Ok(Err(e)) => {
            let status = if e == InviteError::DisabledAdmin { StatusCode::CONFLICT } else { StatusCode::BAD_REQUEST };
            private_response(
                status,
                document(
                    "Invitation not created",
                    &format!(
                        "<h1>Invitation not created</h1><p class=\"alert\">{}</p><p><a href=\"/admin/users\">Back to admins</a></p>",
                        html_escape(&e.message())
                    ),
                ),
            )
        }
        Ok(Ok(created)) => {
            // Who invited whom; never the token or link.
            tracing::info!(
                "admin invitation created by {} for {} ({})",
                session.email,
                created.email,
                created.roles.as_db_str()
            );
            private_response(StatusCode::OK, document("Invitation link", &invitation_link_body(&created)))
        }
    }
}

/// The only place the link is ever shown.
fn invitation_link_body(c: &CreatedInvitation) -> String {
    format!(
        "<h1>Invitation for {email}</h1>\
         <p>Roles: <strong>{roles}</strong>.</p>\
         <p>Send this link to {name} ({email}). It works once and expires {expires}. \
         It is shown only on this page, so copy it now; if you lose it, create a new invitation.</p>\
         <p><input id=\"link\" readonly size=\"60\" value=\"{link}\"> \
         <button type=\"button\" id=\"copy\">Copy link</button> <span id=\"copied\" hidden>Copied.</span></p>\
         <p><a href=\"/admin/users\">Back to admins</a></p>\
         <script>document.getElementById('copy').addEventListener('click',function(){{\
         var i=document.getElementById('link');i.select();\
         var done=function(){{document.getElementById('copied').hidden=false;}};\
         if(navigator.clipboard){{navigator.clipboard.writeText(i.value).then(done,function(){{document.execCommand('copy');done();}});}}\
         else{{document.execCommand('copy');done();}}}});</script>",
        email = html_escape(&c.email),
        name = html_escape(&c.display_name),
        roles = html_escape(&c.roles.describe()),
        expires = html_escape(&c.expires_at.format("%Y-%m-%d %H:%M UTC").to_string()),
        link = html_escape(&c.link),
    )
}

async fn revoke_invite_handler(State(st): State<AppState>, session: AdminSession, headers: HeaderMap, Path(id): Path<i64>) -> Response {
    if foreign_origin(&st, &headers) {
        return refused_page();
    }
    let now = (st.now)();
    if !session::require_recent_verification(&session, now) {
        return step_up_required_response();
    }
    let by = session.email.clone();
    match st.db.call(move |c| store::revoke_invitation(c, id, &by, now)).await {
        Ok(revoked) => {
            if revoked {
                tracing::info!("admin invitation {id} revoked by {}", session.email);
            }
            // Not pending any more (already used or revoked) lands in the same place.
            Redirect::to("/admin/users").into_response()
        }
        Err(e) => server_error("revoking admin invitation failed", &e),
    }
}

// ---------------------------------------------------------------------------------------------
// Accepting an invitation
// ---------------------------------------------------------------------------------------------

async fn pending_invitation(st: &AppState, token: &str) -> Result<Option<store::Invitation>> {
    let (hash, now) = (store::hash_token(token), (st.now)());
    st.db.call(move |c| store::find_pending_invitation(c, &hash, now)).await
}

/// Display only. It must not consume the invitation: link scanners and chat previews fetch URLs.
async fn invite_page(State(st): State<AppState>, Path(token): Path<String>) -> Response {
    let inv = match pending_invitation(&st, &token).await {
        Ok(i) => i,
        Err(e) => {
            tracing::error!("loading admin invitation failed: {e:#}");
            return private_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                document("Invitation", "<p>Something went wrong. Please try again.</p>"),
            );
        }
    };
    let Some(inv) = inv else { return invalid_invitation_page() };
    let t = html_escape(&token);
    private_response(
        StatusCode::OK,
        document(
            "Create your passkey",
            &format!(
                "<h1>Create your passkey</h1>\
                 <p>You have been invited to administer the Troop 15 fundraiser as <strong>{email}</strong>. \
                 A passkey lets you sign in with your fingerprint, face, screen lock or security key; there is no password.</p>\
                 <form data-passkey-register data-start-url=\"/admin/invite/{t}/start\" data-finish-url=\"/admin/invite/{t}/finish\">\
                 <p><label>Name this passkey <input name=\"nickname\" value=\"Passkey\" maxlength=\"40\"></label></p>\
                 <p><button class=\"btn-primary\" type=\"submit\">Create passkey</button></p>\
                 <p class=\"alert\" data-passkey-error></p></form>\
                 <p>After this you will get recovery codes. Keep them somewhere safe.</p>\
                 <script src=\"/admin/webauthn.js\" defer></script>",
                email = html_escape(&inv.email),
            ),
        ),
    )
}

fn invalid_json() -> Response {
    json_error(StatusCode::GONE, INVALID_MESSAGE)
}

async fn invite_start(
    State(st): State<AppState>,
    Path(token): Path<String>,
    headers: HeaderMap,
    ext: Extensions,
    _body: Bytes,
) -> Response {
    if let Some(r) = ceremony_guard(&st, &headers, &ext) {
        return r;
    }
    let inv = match pending_invitation(&st, &token).await {
        Ok(Some(i)) => i,
        Ok(None) => return invalid_json(),
        Err(e) => return server_error("loading admin invitation failed", &e),
    };
    let email = inv.email.clone();
    let existing = match st.db.call(move |c| store::find_user_by_email(c, &email)).await {
        Ok(u) => u,
        Err(e) => return server_error("loading admin for invitation failed", &e),
    };
    if existing.as_ref().is_some_and(|u| u.is_disabled()) {
        return invalid_json();
    }
    // A re-invited admin keeps their user handle; their old credentials are being replaced
    // anyway, so none are excluded (the point may be to re-enroll the same device).
    let (webauthn_id, display_name, user_id) = match &existing {
        Some(u) => match u.webauthn_id.parse::<uuid::Uuid>() {
            Ok(id) => (id, u.display_name.clone(), Some(u.id)),
            Err(_) => return server_error("stored webauthn_id is not a UUID", &anyhow::anyhow!("admin {}", u.id)),
        },
        None => (uuid::Uuid::new_v4(), inv.display_name.clone(), None),
    };
    let started = match st
        .ceremony
        .start_registration(&super::ceremony::RegistrationUser { webauthn_id, email: &inv.email, display_name: &display_name }, &[])
    {
        Ok(s) => s,
        Err(e) => return server_error("starting passkey registration failed", &e),
    };
    let options: serde_json::Value = match serde_json::from_str(&started.options_json) {
        Ok(o) => o,
        Err(e) => return server_error("registration options are not JSON", &e.into()),
    };
    // The user handle must outlive the request for a brand-new admin (no row exists yet), so it
    // travels with the ceremony state.
    let state = json!({ "webauthn_id": webauthn_id.to_string(), "ceremony": started.state_json }).to_string();
    let (inv_id, now) = (inv.id, (st.now)());
    match st.db.call(move |c| store::create_challenge(c, "register", user_id, Some(inv_id), &state, now)).await {
        Ok(id) => json_response(StatusCode::OK, json!({ "challenge_id": id, "options": options })),
        Err(e) => server_error("storing registration challenge failed", &e),
    }
}

#[derive(Deserialize)]
struct FinishBody {
    challenge_id: String,
    response: serde_json::Value,
    nickname: Option<String>,
}

enum Accepted {
    Done { codes: Vec<String>, session_token: String },
    /// Unknown, used, expired or revoked invitation, or one lost in a race.
    Invalid,
    /// The ceremony (or the challenge) failed; the invitation is untouched and the link works again.
    Failed(&'static str),
}

fn clean_nickname(raw: Option<&str>) -> String {
    let n: String = raw.unwrap_or_default().chars().filter(|c| !c.is_control()).collect();
    let n: String = n.trim().chars().take(40).collect();
    if n.is_empty() { "Passkey".into() } else { n }
}

fn is_constraint(e: &rusqlite::Error) -> bool {
    matches!(e, rusqlite::Error::SqliteFailure(f, _) if f.code == rusqlite::ErrorCode::ConstraintViolation)
}

const EXPIRED_ATTEMPT: &str = "This sign-up attempt expired. Please try again.";

async fn invite_finish(
    State(st): State<AppState>,
    Path(token): Path<String>,
    headers: HeaderMap,
    ext: Extensions,
    body: Bytes,
) -> Response {
    if let Some(r) = ceremony_guard(&st, &headers, &ext) {
        return r;
    }
    let Ok(FinishBody { challenge_id, response, nickname }) = serde_json::from_slice(&body) else {
        return json_error(StatusCode::BAD_REQUEST, "That request was not understood.");
    };
    let (token_hash, now) = (store::hash_token(&token), (st.now)());
    let nickname = clean_nickname(nickname.as_deref());
    let response_json = response.to_string();
    let ceremony = st.ceremony.clone();
    let codes = recovery::new_codes();
    let hashes: Vec<String> = codes.iter().map(|c| store::hash_recovery_code(c)).collect();
    let session_token = store::new_token();
    let session_hash = store::hash_token(&session_token);
    let ua = session::user_agent(&headers);

    let outcome = st
        .db
        .call(move |conn| {
            // The challenge is single use whatever happens next, so it is taken (and committed)
            // before the transaction: a failed attempt costs a fresh `start`, never a replay.
            let challenge = store::take_challenge(conn, &challenge_id, now)?;
            let Some(inv) = store::find_pending_invitation(conn, &token_hash, now)? else {
                return Ok(Accepted::Invalid);
            };
            let Some(challenge) = challenge.filter(|c| c.kind == "register" && c.invitation_id == Some(inv.id)) else {
                return Ok(Accepted::Failed(EXPIRED_ATTEMPT));
            };
            let wrapped: serde_json::Value = serde_json::from_str(&challenge.state_json).unwrap_or_default();
            let (Some(webauthn_id), Some(ceremony_state)) = (wrapped["webauthn_id"].as_str(), wrapped["ceremony"].as_str()) else {
                return Ok(Accepted::Failed(EXPIRED_ATTEMPT));
            };

            let tx = conn.transaction()?;
            let existing = store::find_user_by_email(&tx, &inv.email)?;
            if let Some(u) = &existing {
                // Disabled since the link was made, or the handle moved on: do not enroll.
                if u.is_disabled() {
                    return Ok(Accepted::Invalid);
                }
                if u.webauthn_id != webauthn_id {
                    return Ok(Accepted::Failed(EXPIRED_ATTEMPT));
                }
            }
            // Verify the browser's answer BEFORE consuming the invitation, so a cancelled or
            // failed prompt leaves the link usable.
            let passkey = match ceremony.finish_registration(&response_json, ceremony_state) {
                Ok(p) => p,
                Err(e) => {
                    tracing::warn!("admin passkey registration for {} failed: {e:#}", inv.email);
                    return Ok(Accepted::Failed("Your passkey could not be verified. Please try again."));
                }
            };
            // Of two tabs racing on one link, exactly one gets `true`.
            if !store::consume_invitation(&tx, inv.id, now)? {
                return Ok(Accepted::Invalid);
            }
            let written = (|| -> rusqlite::Result<()> {
                let user_id = match &existing {
                    Some(u) => {
                        // Recovery by invitation: everything the old account held is replaced.
                        store::reset_user_credentials(&tx, u.id, now)?;
                        u.id
                    }
                    None => store::create_user(&tx, webauthn_id, &inv.email, &inv.display_name, now)?,
                };
                // The invitation decides what they may do, for a recovery invitation too.
                store::set_roles(&tx, user_id, inv.roles)?;
                store::add_passkey(&tx, user_id, &passkey.credential_id, &passkey.passkey_json, &nickname, now)?;
                store::replace_recovery_codes_in(&tx, user_id, &hashes, now)?;
                store::create_session(&tx, &session_hash, user_id, session::SignInMethod::Invitation.as_str(), &ua, now)?;
                Ok(())
            })();
            match written {
                Ok(()) => {}
                // The authenticator is already attached to an admin, or the email got an
                // account since `start`: nothing is written, the invitation stays usable.
                Err(e) if is_constraint(&e) => {
                    return Ok(Accepted::Failed("This passkey is already registered. Use a different authenticator."));
                }
                Err(e) => return Err(e),
            }
            tx.commit()?;
            tracing::info!("admin invitation accepted by {}", inv.email);
            Ok(Accepted::Done { codes, session_token })
        })
        .await;

    match outcome {
        Err(e) => server_error("accepting admin invitation failed", &e),
        Ok(Accepted::Invalid) => invalid_json(),
        Ok(Accepted::Failed(m)) => json_error(StatusCode::BAD_REQUEST, m),
        Ok(Accepted::Done { codes, session_token }) => {
            let cookie = session::session_cookie(&st.base_url, &session_token);
            let html = recovery::codes_document(&codes, "Your passkey is ready");
            let mut resp = json_response(StatusCode::OK, json!({ "html": html }));
            if let Ok(v) = header::HeaderValue::from_str(&cookie.to_string()) {
                resp.headers_mut().append(header::SET_COOKIE, v);
            }
            resp
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::roles::{Role, Roles};
    use crate::db::Db;

    const BASE: &str = "https://fundraiser.test";

    fn now() -> DateTime<Utc> {
        DateTime::parse_from_rfc3339("2026-10-01T12:00:00Z").unwrap().with_timezone(&Utc)
    }

    fn run(db: &Db, email: &str, name: Option<&str>) -> Result<CreatedInvitation> {
        db.call_blocking(|c| Ok(invite_admin_cli(c, BASE, Duration::hours(72), now(), email, name, Roles::from_slice(&[Role::Superuser]))))?
    }

    #[test]
    fn cli_creates_a_link_with_defaults_and_stores_only_the_hash() {
        let db = Db::open_in_memory().unwrap();
        let c = run(&db, " Pat.Smith@Example.org ", None).unwrap();
        assert_eq!((c.email.as_str(), c.display_name.as_str()), ("pat.smith@example.org", "pat.smith"));
        assert_eq!(c.link, format!("{BASE}/admin/invite/{}", c.token));
        assert_eq!(c.expires_at, now() + Duration::hours(72));
        let rows = db.call_blocking(|c| store::list_invitations(c)).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].created_by, "cli");
        let raw: String = db.call_blocking(|c| c.query_row("SELECT token_hash FROM admin_invitations", [], |r| r.get(0))).unwrap();
        assert_ne!(raw, c.token);
        assert_eq!(raw, store::hash_token(&c.token));
        assert!(!c.reenabled);
    }

    #[test]
    fn cli_honours_the_name_and_rejects_bad_input() {
        let db = Db::open_in_memory().unwrap();
        assert_eq!(run(&db, "a@example.org", Some("  Alex Doe ")).unwrap().display_name, "Alex Doe");
        assert!(run(&db, "not-an-email", None).is_err());
        assert!(run(&db, "b@example.org", Some("   ")).is_err());
        assert!(run(&db, "b@example.org", Some(&"x".repeat(81))).is_err());
        assert!(run(&db, "b@example.org", Some(&"x".repeat(80))).is_ok());
    }

    #[test]
    fn cli_reenables_a_disabled_admin_but_the_web_path_refuses() {
        let db = Db::open_in_memory().unwrap();
        let id = db
            .call_blocking(|c| store::create_user(c, "00000000-0000-4000-8000-000000000009", "gone@example.org", "Gone", now()))
            .unwrap();
        db.call_blocking(|c| store::disable_user(c, id, "someone", now())).unwrap();

        let web = db
            .call_blocking(|c| {
                create_invite(
                    c,
                    NewInvite {
                        base_url: BASE,
                        ttl: Duration::hours(1),
                        now: now(),
                        email: "gone@example.org",
                        display_name: Some("Gone"),
                        created_by: "x@example.org",
                        reenable_disabled: false,
                        roles: Roles::from_slice(&[Role::Treasurer]),
                    },
                )
            })
            .unwrap();
        assert_eq!(web.unwrap_err(), InviteError::DisabledAdmin);
        assert!(db.call_blocking(|c| store::find_user(c, id)).unwrap().unwrap().is_disabled());

        let c = run(&db, "gone@example.org", None).unwrap();
        assert!(c.reenabled);
        assert!(!db.call_blocking(|c| store::find_user(c, id)).unwrap().unwrap().is_disabled());
    }

    #[test]
    fn a_new_invitation_revokes_the_previous_one_for_the_same_email() {
        let db = Db::open_in_memory().unwrap();
        let first = run(&db, "a@example.org", None).unwrap();
        let second = run(&db, "a@example.org", None).unwrap();
        let (h1, h2) = (store::hash_token(&first.token), store::hash_token(&second.token));
        assert!(db.call_blocking(|c| store::find_pending_invitation(c, &h1, now())).unwrap().is_none());
        assert!(db.call_blocking(|c| store::find_pending_invitation(c, &h2, now())).unwrap().is_some());
    }

    #[test]
    fn the_invitation_carries_its_roles_and_needs_at_least_one() {
        let db = Db::open_in_memory().unwrap();
        let c = db
            .call_blocking(|c| Ok(invite_admin_cli(c, BASE, Duration::hours(1), now(), "t@example.org", None, Roles::from_slice(&[Role::Treasurer]))))
            .unwrap()
            .unwrap();
        assert_eq!(db.call_blocking(|conn| store::invitation_roles(conn, c.id)).unwrap(), Roles::from_slice(&[Role::Treasurer]));
        let none = db.call_blocking(|c| Ok(invite_admin_cli(c, BASE, Duration::hours(1), now(), "n@example.org", None, Roles::default()))).unwrap();
        assert!(none.unwrap_err().to_string().contains("at least one role"));
    }

    #[test]
    fn set_roles_cli_gives_an_existing_admin_their_roles() {
        let db = Db::open_in_memory().unwrap();
        let id = db
            .call_blocking(|c| store::create_user(c, "00000000-0000-4000-8000-000000000009", "old@example.org", "Old", now()))
            .unwrap();
        // Admins who predate roles have none.
        assert!(db.call_blocking(|c| store::user_roles(c, id)).unwrap().is_empty());
        let sup = Roles::from_slice(&[Role::Superuser]);
        let u = db.call_blocking(|c| Ok(set_roles_cli(c, " OLD@example.org ", sup))).unwrap().unwrap();
        assert_eq!((u.id, u.roles), (id, sup));
        assert_eq!(db.call_blocking(|c| store::user_roles(c, id)).unwrap(), sup);
        assert!(db.call_blocking(|c| Ok(set_roles_cli(c, "nobody@example.org", sup))).unwrap().is_err());
        assert!(db.call_blocking(|c| Ok(set_roles_cli(c, "old@example.org", Roles::default()))).unwrap().is_err());
    }
}
