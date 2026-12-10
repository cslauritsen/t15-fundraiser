//! `/admin/account` (passkeys, recovery codes, sessions) and `/admin/users` (list, invite form,
//! disable and enable admins), including the step-up checks.
//!
//! Sensitive actions (adding or removing a passkey, regenerating codes, inviting, disabling)
//! need a passkey check within the last ten minutes. The pages mark those forms `data-step-up`
//! so `/admin/webauthn.js` can run the check and retry; the handlers enforce it regardless.

use super::ceremony::RegistrationUser;
use super::store::{self, InvitationStatus, RemovePasskey};
use super::roles::{Role, Roles};
use super::{AdminSession, session};
use crate::AppState;
use crate::admin::{admin_shell, foreign_origin, html_escape, local_date};
use axum::{
    Json, Router,
    extract::{Form, Path, Query, State},
    http::{HeaderMap, HeaderValue, StatusCode, header},
    response::{Html, IntoResponse, Redirect, Response},
    routing::{get, post},
};
use chrono::FixedOffset;
use serde::Deserialize;
use serde_json::{Value, json};

const MAX_NICKNAME_CHARS: usize = 60;
const DEFAULT_NICKNAME: &str = "Passkey";

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/admin/account", get(account_page))
        .route("/admin/account/passkeys/start", post(passkey_start))
        .route("/admin/account/passkeys/finish", post(passkey_finish))
        .route("/admin/account/passkeys/{id}/rename", post(passkey_rename))
        .route("/admin/account/passkeys/{id}/remove", post(passkey_remove))
        .route("/admin/account/sessions/revoke-others", post(sessions_revoke_others))
        .route("/admin/account/sessions/{id}/revoke", post(session_revoke))
        .route("/admin/users", get(users_page))
        .route("/admin/users/{id}/disable", post(user_disable))
        .route("/admin/users/{id}/enable", post(user_enable))
        .route("/admin/users/{id}/roles", post(user_roles))
}

/// The JSON ceremony endpoints' version of the step-up refusal; the page's script reads
/// `step_up`, runs a passkey check, and retries. Plain form posts get `sign_in`'s page instead.
fn step_up_required_json() -> Response {
    (StatusCode::FORBIDDEN, Json(json!({"error": "Please verify with your passkey first.", "step_up": true}))).into_response()
}

fn refused() -> Response {
    (StatusCode::FORBIDDEN, "Request refused.").into_response()
}

fn json_error(status: StatusCode, msg: &str) -> Response {
    (status, Json(json!({"error": msg}))).into_response()
}

fn server_error(what: &str, e: anyhow::Error) -> Response {
    tracing::error!("{what}: {e:#}");
    (StatusCode::INTERNAL_SERVER_ERROR, "Something went wrong. Please try again.").into_response()
}

/// A signed-in account page (with the navigation column): private (`no-store`) and without a referrer, since the URL may carry a notice.
fn auth_page(title: &str, body: &str) -> Response {
    let mut resp = Html(admin_shell(title, body)).into_response();
    let h = resp.headers_mut();
    h.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    h.insert(header::REFERRER_POLICY, HeaderValue::from_static("same-origin"));
    resp
}

fn auth_page_with_status(status: StatusCode, title: &str, body: &str) -> Response {
    let mut resp = auth_page(title, body);
    *resp.status_mut() = status;
    resp
}

// ---------------------------------------------------------------------------------------------
// Notices
// ---------------------------------------------------------------------------------------------

#[derive(Deserialize)]
struct NoticeQuery {
    notice: Option<String>,
}

/// The banner for a `?notice=` code: (is_error, text). Only these fixed codes render; anything
/// else in the query string is ignored, never echoed.
fn notice_for(code: &str, remaining_codes: i64) -> Option<(bool, String)> {
    Some(match code {
        "recovered" => (
            false,
            format!(
                "You signed in with a recovery code. Add a new passkey now, because you have {remaining_codes} recovery code{} left.",
                if remaining_codes == 1 { "" } else { "s" }
            ),
        ),
        "passkey-added" => (false, "Passkey added.".into()),
        "passkey-renamed" => (false, "Passkey renamed.".into()),
        "passkey-removed" => (false, "Passkey removed.".into()),
        "last-passkey" => (true, "That is your only passkey, so it cannot be removed. Add another one first.".into()),
        "passkey-missing" => (true, "That passkey no longer exists.".into()),
        "session-revoked" => (false, "Session signed out.".into()),
        "sessions-revoked" => (false, "Signed out everywhere else.".into()),
        "session-current" => (true, "That is the session you are using. Use Log out on the admin home page instead.".into()),
        "session-missing" => (true, "That session is already gone.".into()),
        "user-disabled" => (false, "Admin disabled and signed out everywhere.".into()),
        "user-enabled" => (false, "Admin re-enabled.".into()),
        "self-disable" => (true, "You cannot disable yourself.".into()),
        "roles-saved" => (false, "Roles saved. They apply from the admin's next page.".into()),
        "user-missing" => (true, "No such admin, or nothing to change.".into()),
        _ => return None,
    })
}

fn notice_html(code: Option<&str>, remaining_codes: i64) -> String {
    match code.and_then(|c| notice_for(c, remaining_codes)) {
        Some((true, text)) => format!("<p class=\"alert\" role=\"alert\">{}</p>", html_escape(&text)),
        Some((false, text)) => format!("<p class=\"notice\" role=\"status\"><strong>{}</strong></p>", html_escape(&text)),
        None => String::new(),
    }
}

fn account_redirect(code: &str) -> Response {
    Redirect::to(&format!("/admin/account?notice={code}")).into_response()
}

fn users_redirect(code: &str) -> Response {
    Redirect::to(&format!("/admin/users?notice={code}")).into_response()
}

// ---------------------------------------------------------------------------------------------
// Display helpers
// ---------------------------------------------------------------------------------------------

fn offset(st: &AppState) -> FixedOffset {
    *st.catalog().closes_at.offset()
}

/// A short, safe description of a stored user agent such as "Firefox on Linux". The raw text
/// is attacker-influenced, so a string we cannot classify is truncated; the result is escaped
/// by the caller either way.
fn describe_user_agent(ua: &str) -> String {
    if ua.trim().is_empty() {
        return "Unknown browser".into();
    }
    let browser = [("Edg/", "Edge"), ("OPR/", "Opera"), ("Firefox/", "Firefox"), ("Chrome/", "Chrome"), ("Safari/", "Safari")]
        .iter()
        .find(|(needle, _)| ua.contains(needle))
        .map(|(_, name)| *name);
    let os = [("iPhone", "iPhone"), ("iPad", "iPad"), ("Android", "Android"), ("Windows", "Windows"), ("Mac OS X", "macOS"), ("Linux", "Linux")]
        .iter()
        .find(|(needle, _)| ua.contains(needle))
        .map(|(_, name)| *name);
    match (browser, os) {
        (Some(b), Some(o)) => format!("{b} on {o}"),
        (Some(b), None) => b.to_string(),
        (None, Some(o)) => format!("Browser on {o}"),
        (None, None) => {
            let short: String = ua.chars().take(40).collect();
            if ua.chars().count() > 40 { format!("{short}...") } else { short }
        }
    }
}

fn how_signed_in(method: &str) -> &'static str {
    match method {
        "passkey" => "Passkey",
        "recovery_code" => "Recovery code",
        "invitation" => "Invitation",
        _ => "Unknown",
    }
}

fn clean_nickname(raw: &str) -> String {
    let n: String = raw.trim().chars().filter(|c| !c.is_control()).take(MAX_NICKNAME_CHARS).collect();
    let n = n.trim().to_string();
    if n.is_empty() { DEFAULT_NICKNAME.to_string() } else { n }
}

// ---------------------------------------------------------------------------------------------
// /admin/account
// ---------------------------------------------------------------------------------------------

async fn account_page(State(st): State<AppState>, me: AdminSession, Query(q): Query<NoticeQuery>) -> Response {
    let uid = me.user_id;
    let data = st
        .db
        .call(move |c| Ok((store::list_passkeys(c, uid)?, store::list_sessions(c, uid)?, store::count_unused_recovery_codes(c, uid)?)))
        .await;
    let (passkeys, sessions, codes) = match data {
        Ok(d) => d,
        Err(e) => return server_error("account page", e),
    };
    let off = offset(&st);

    let only_one = passkeys.len() <= 1;
    let mut rows = String::new();
    for p in &passkeys {
        let remove = if only_one {
            "<em>Only passkey</em>".to_string()
        } else {
            format!(
                "<form method=\"post\" action=\"/admin/account/passkeys/{}/remove\" data-step-up>\
                 <button class=\"btn-danger\" type=\"submit\">Remove</button></form>",
                p.id
            )
        };
        rows.push_str(&format!(
            "<tr><td>{nick}</td><td>{created}</td><td>{used}</td>\
             <td><form method=\"post\" action=\"/admin/account/passkeys/{id}/rename\">\
             <input name=\"nickname\" value=\"{nick}\" maxlength=\"{MAX_NICKNAME_CHARS}\" aria-label=\"Passkey name\"> \
             <button type=\"submit\">Rename</button></form></td><td>{remove}</td></tr>",
            nick = html_escape(&p.nickname),
            created = local_date(&p.created_at, off),
            used = p.last_used_at.as_deref().map(|t| local_date(t, off)).unwrap_or_else(|| "never".into()),
            id = p.id,
        ));
    }

    let codes_warning = if codes <= 2 {
        "<p class=\"alert\">You are running low on recovery codes. Regenerate them below.</p>"
    } else {
        ""
    };

    let mut srows = String::new();
    let mut others = 0;
    for s in &sessions {
        let action = if s.id == me.session_id {
            "<strong>This session</strong>".to_string()
        } else {
            others += 1;
            format!(
                "<form method=\"post\" action=\"/admin/account/sessions/{}/revoke\"><button type=\"submit\">Sign out</button></form>",
                s.id
            )
        };
        srows.push_str(&format!(
            "<tr><td>{created}</td><td>{seen}</td><td>{browser}</td><td>{how}</td><td>{action}</td></tr>",
            created = local_date(&s.created_at, off),
            seen = local_date(&s.last_seen_at, off),
            browser = html_escape(&describe_user_agent(&s.user_agent)),
            how = how_signed_in(&s.signed_in_with),
        ));
    }
    let revoke_others = if others > 0 {
        "<form method=\"post\" action=\"/admin/account/sessions/revoke-others\">\
         <button class=\"btn-danger\" type=\"submit\">Sign out everywhere else</button></form>"
    } else {
        ""
    };

    let body = format!(
        "<p><a href=\"/admin\">Back to admin</a></p><h1>Passkeys &amp; sessions</h1>\
         <p>Signed in as {name} ({email}).</p>{notice}\
         <h2>Passkeys</h2><div class=\"scroll\"><table><tr><th>Name</th><th>Added</th><th>Last used</th><th>Rename</th><th></th></tr>{rows}</table></div>\
         <h3>Add a passkey</h3>\
         <form method=\"post\" data-passkey-register data-start-url=\"/admin/account/passkeys/start\" data-finish-url=\"/admin/account/passkeys/finish\">\
         <label>Name <input name=\"nickname\" maxlength=\"{MAX_NICKNAME_CHARS}\" placeholder=\"e.g. Work laptop\"></label> \
         <button class=\"btn-primary\" type=\"submit\">Add a passkey</button> <span class=\"alert\" data-passkey-error role=\"alert\"></span></form>\
         <h2>Recovery codes</h2><p>You have {codes} unused recovery code{plural}.</p>{codes_warning}\
         <form method=\"post\" action=\"/admin/account/recovery-codes\" data-step-up>\
         <p>Regenerating makes a new set. The old codes stop working.</p>\
         <button type=\"submit\">Regenerate recovery codes</button></form>\
         <h2>Sessions</h2><div class=\"scroll\"><table><tr><th>Started</th><th>Last seen</th><th>Browser</th><th>Signed in with</th><th></th></tr>{srows}</table></div>\
         {revoke_others}\
         <script src=\"/admin/webauthn.js\" defer></script>",
        name = html_escape(&me.display_name),
        email = html_escape(&me.email),
        notice = notice_html(q.notice.as_deref(), codes),
        plural = if codes == 1 { "" } else { "s" },
    );
    auth_page("Passkeys & sessions", &body)
}

// ---------------------------------------------------------------------------------------------
// Passkey ceremony (JSON)
// ---------------------------------------------------------------------------------------------

/// Starts registering another passkey for the signed-in admin. Step-up required: a stolen
/// session must not be able to attach its own authenticator.
async fn passkey_start(State(st): State<AppState>, me: AdminSession, headers: HeaderMap, Json(_body): Json<Value>) -> Response {
    if foreign_origin(&st, &headers) {
        tracing::warn!(email = me.email, "passkey start rejected: foreign origin");
        return refused();
    }
    let now = (st.now)();
    if !session::require_recent_verification(&me, now) {
        return step_up_required_json();
    }
    let uid = me.user_id;
    let loaded = st.db.call(move |c| Ok((store::find_user(c, uid)?, store::list_passkeys(c, uid)?))).await;
    let (user, existing) = match loaded {
        Ok((Some(u), p)) => (u, p),
        Ok((None, _)) => return json_error(StatusCode::NOT_FOUND, "Unknown admin."),
        Err(e) => return server_error("passkey start", e),
    };
    let Ok(webauthn_id) = webauthn_rs::prelude::Uuid::parse_str(&user.webauthn_id) else {
        tracing::error!(email = me.email, "stored webauthn_id is not a UUID");
        return json_error(StatusCode::INTERNAL_SERVER_ERROR, "Something went wrong. Please try again.");
    };
    let ids: Vec<String> = existing.into_iter().map(|p| p.credential_id).collect();
    let started = match st.ceremony.start_registration(&RegistrationUser { webauthn_id, email: &user.email, display_name: &user.display_name }, &ids) {
        Ok(s) => s,
        Err(e) => {
            tracing::error!("passkey start: {e:#}");
            return json_error(StatusCode::INTERNAL_SERVER_ERROR, "Something went wrong. Please try again.");
        }
    };
    let state_json = started.state_json;
    let id = match st.db.call(move |c| store::create_challenge(c, "register", Some(uid), None, &state_json, now)).await {
        Ok(id) => id,
        Err(e) => return server_error("passkey start", e),
    };
    let options: Value = serde_json::from_str(&started.options_json).unwrap_or(Value::Null);
    Json(json!({"challenge_id": id, "options": options})).into_response()
}

#[derive(Deserialize)]
struct FinishBody {
    challenge_id: String,
    response: Value,
    nickname: Option<String>,
}

async fn passkey_finish(State(st): State<AppState>, me: AdminSession, headers: HeaderMap, Json(body): Json<FinishBody>) -> Response {
    if foreign_origin(&st, &headers) {
        tracing::warn!(email = me.email, "passkey finish rejected: foreign origin");
        return refused();
    }
    let now = (st.now)();
    let cid = body.challenge_id.clone();
    let challenge = match st.db.call(move |c| store::take_challenge(c, &cid, now)).await {
        Ok(c) => c,
        Err(e) => return server_error("passkey finish", e),
    };
    // Kind and user are checked so a challenge minted for sign-in or for another admin is useless here.
    let Some(ch) = challenge.filter(|c| c.kind == "register" && c.user_id == Some(me.user_id)) else {
        return json_error(StatusCode::BAD_REQUEST, "That request expired. Please try again.");
    };
    let new = match st.ceremony.finish_registration(&body.response.to_string(), &ch.state_json) {
        Ok(n) => n,
        Err(e) => {
            tracing::warn!(email = me.email, "passkey registration failed: {e:#}");
            return json_error(StatusCode::BAD_REQUEST, "Could not add that passkey. Please try again.");
        }
    };
    let nickname = clean_nickname(body.nickname.as_deref().unwrap_or(""));
    let uid = me.user_id;
    let stored = st
        .db
        .call(move |c| match store::add_passkey(c, uid, &new.credential_id, &new.passkey_json, &nickname, now) {
            Ok(_) => Ok(true),
            // Unique credential_id: this authenticator is already registered.
            Err(rusqlite::Error::SqliteFailure(f, _)) if f.code == rusqlite::ErrorCode::ConstraintViolation => Ok(false),
            Err(e) => Err(e),
        })
        .await;
    match stored {
        Ok(true) => {
            tracing::info!(email = me.email, "passkey added");
            Json(json!({"redirect": "/admin/account?notice=passkey-added"})).into_response()
        }
        Ok(false) => json_error(StatusCode::CONFLICT, "That passkey is already registered."),
        Err(e) => server_error("passkey finish", e),
    }
}

#[derive(Deserialize)]
struct RenameForm {
    nickname: String,
}

async fn passkey_rename(State(st): State<AppState>, me: AdminSession, headers: HeaderMap, Path(id): Path<i64>, Form(f): Form<RenameForm>) -> Response {
    if foreign_origin(&st, &headers) {
        return refused();
    }
    let (uid, nick) = (me.user_id, clean_nickname(&f.nickname));
    match st.db.call(move |c| store::rename_passkey(c, uid, id, &nick)).await {
        Ok(true) => {
            tracing::info!(email = me.email, passkey_id = id, "passkey renamed");
            account_redirect("passkey-renamed")
        }
        Ok(false) => account_redirect("passkey-missing"),
        Err(e) => server_error("passkey rename", e),
    }
}

async fn passkey_remove(State(st): State<AppState>, me: AdminSession, headers: HeaderMap, Path(id): Path<i64>) -> Response {
    if foreign_origin(&st, &headers) {
        return refused();
    }
    if !session::require_recent_verification(&me, (st.now)()) {
        return super::sign_in::step_up_required_response();
    }
    let uid = me.user_id;
    match st.db.call(move |c| store::remove_passkey(c, uid, id)).await {
        Ok(RemovePasskey::Removed) => {
            tracing::info!(email = me.email, passkey_id = id, "passkey removed");
            account_redirect("passkey-removed")
        }
        Ok(RemovePasskey::LastPasskey) => account_redirect("last-passkey"),
        Ok(RemovePasskey::NotFound) => account_redirect("passkey-missing"),
        Err(e) => server_error("passkey remove", e),
    }
}

// ---------------------------------------------------------------------------------------------
// Sessions
// ---------------------------------------------------------------------------------------------

async fn session_revoke(State(st): State<AppState>, me: AdminSession, headers: HeaderMap, Path(id): Path<i64>) -> Response {
    if foreign_origin(&st, &headers) {
        return refused();
    }
    // Logging out of the current session has its own endpoint, which also clears the cookie.
    if id == me.session_id {
        return account_redirect("session-current");
    }
    let (uid, now) = (me.user_id, (st.now)());
    match st.db.call(move |c| store::revoke_session(c, uid, id, now)).await {
        Ok(true) => {
            tracing::info!(email = me.email, session_id = id, "session revoked");
            account_redirect("session-revoked")
        }
        Ok(false) => account_redirect("session-missing"),
        Err(e) => server_error("session revoke", e),
    }
}

async fn sessions_revoke_others(State(st): State<AppState>, me: AdminSession, headers: HeaderMap) -> Response {
    if foreign_origin(&st, &headers) {
        return refused();
    }
    let (uid, keep, now) = (me.user_id, me.session_id, (st.now)());
    match st.db.call(move |c| store::revoke_other_sessions(c, uid, keep, now)).await {
        Ok(n) => {
            tracing::info!(email = me.email, count = n, "other sessions revoked");
            account_redirect("sessions-revoked")
        }
        Err(e) => server_error("sessions revoke others", e),
    }
}

// ---------------------------------------------------------------------------------------------
// /admin/users
// ---------------------------------------------------------------------------------------------

async fn users_page(State(st): State<AppState>, me: AdminSession, Query(q): Query<NoticeQuery>) -> Response {
    let loaded = st.db.call(|c| Ok((store::list_users(c)?, store::list_invitations(c)?))).await;
    let (users, invitations) = match loaded {
        Ok(d) => d,
        Err(e) => return server_error("users page", e),
    };
    let (off, now) = (offset(&st), (st.now)());

    let mut rows = String::new();
    for s in &users {
        let u = &s.user;
        let status = if u.is_disabled() { "Disabled" } else { "Enabled" };
        let action = if u.id == me.user_id {
            "<em>You</em>".to_string()
        } else if u.is_disabled() {
            format!("<form method=\"post\" action=\"/admin/users/{}/enable\" data-step-up><button type=\"submit\">Re-enable</button></form>", u.id)
        } else {
            format!("<form method=\"post\" action=\"/admin/users/{}/disable\" data-step-up><button class=\"btn-danger\" type=\"submit\">Disable</button></form>", u.id)
        };
        let roles = format!(
            "<form method=\"post\" action=\"/admin/users/{}/roles\" data-step-up class=\"roles\">{}<button type=\"submit\">Save roles</button></form>",
            u.id,
            role_checkboxes(u.roles),
        );
        rows.push_str(&format!(
            "<tr><td>{}</td><td>{}</td><td>{roles}</td><td>{}</td><td class=\"n\">{}</td><td>{}</td><td>{status}</td><td>{action}</td></tr>",
            html_escape(&u.display_name),
            html_escape(&u.email),
            local_date(&u.created_at, off),
            s.passkey_count,
            s.last_sign_in.as_deref().map(|t| local_date(t, off)).unwrap_or_else(|| "never".into()),
        ));
    }

    let mut irows = String::new();
    for i in &invitations {
        let (label, action) = match i.status(now) {
            InvitationStatus::Pending => (
                "Pending",
                format!(
                    "<form method=\"post\" action=\"/admin/users/invitations/{}/revoke\" data-step-up><button class=\"btn-danger\" type=\"submit\">Revoke</button></form>",
                    i.id
                ),
            ),
            InvitationStatus::Used => ("Used", String::new()),
            InvitationStatus::Revoked => ("Revoked", String::new()),
            InvitationStatus::Expired => ("Expired", String::new()),
        };
        irows.push_str(&format!(
            "<tr><td>{}</td><td>{}</td><td>{}</td><td>{}</td><td>{}</td><td>{label}</td><td>{action}</td></tr>",
            html_escape(&i.email),
            html_escape(&i.roles.describe()),
            html_escape(&i.created_by),
            local_date(&i.created_at, off),
            local_date(&i.expires_at, off),
        ));
    }
    let invitations_html = if irows.is_empty() {
        "<p>No invitations.</p>".to_string()
    } else {
        format!("<div class=\"scroll\"><table><tr><th>Email</th><th>Roles</th><th>Invited by</th><th>Created</th><th>Expires</th><th>Status</th><th></th></tr>{irows}</table></div>")
    };

    let body = format!(
        "<p><a href=\"/admin\">Back to admin</a></p><h1>Admins</h1>{notice}\
         <div class=\"scroll\"><table><tr><th>Name</th><th>Email</th><th>Roles</th><th>Added</th><th>Passkeys</th><th>Last sign-in</th><th>Status</th><th></th></tr>{rows}</table></div>\
         <h2>Invite an admin</h2>\
         <form method=\"post\" action=\"/admin/users/invite\" data-step-up>\
         <p><label>Email <input type=\"email\" name=\"email\" required></label></p>\
         <p><label>Name <input name=\"display_name\" required maxlength=\"80\"></label></p>\
         <fieldset><legend>Roles (at least one)</legend>{invite_roles}</fieldset>\
         {role_help}\
         <p class=\"alert\">Inviting the email of an existing admin replaces their passkeys and recovery codes and signs them out everywhere.</p>\
         <button class=\"btn-primary\" type=\"submit\">Create invitation</button></form>\
         <h2>Invitations</h2>{invitations_html}\
         <script src=\"/admin/webauthn.js\" defer></script>",
        notice = notice_html(q.notice.as_deref(), 0),
        invite_roles = role_checkboxes(Roles::default()),
        role_help = ROLE_HELP,
    );
    auth_page("Admins", &body)
}

/// What each role may do, under the invitation form.
const ROLE_HELP: &str = "<p><small><strong>Superuser</strong>: everything, including this page. \
<strong>Treasurer</strong>: annual fees, invoicing, QuickBooks, TroopTrack, the fee and QuickBooks settings, order reports. \
<strong>Shop manager</strong>: catalog items and images, the shop settings, order reports.</small></p>";

/// One checkbox per role, `role_<key>`, ticked for the roles in `current`.
fn role_checkboxes(current: Roles) -> String {
    Role::ALL
        .iter()
        .map(|r| {
            format!(
                "<label><input type=\"checkbox\" name=\"role_{}\" value=\"1\"{}> {}</label> ",
                r.key(),
                if current.contains(*r) { " checked" } else { "" },
                r.label()
            )
        })
        .collect()
}

/// Replaces another admin's roles (or adds to your own). Superuser-only by `require_role`;
/// needs a recent passkey check like the other changes on this page. A superuser cannot drop
/// their own superuser role, so there is always someone left who can manage admins.
async fn user_roles(
    State(st): State<AppState>,
    me: AdminSession,
    headers: HeaderMap,
    Path(id): Path<i64>,
    Form(form): Form<Vec<(String, String)>>,
) -> Response {
    if foreign_origin(&st, &headers) {
        return refused();
    }
    if !session::require_recent_verification(&me, (st.now)()) {
        return super::sign_in::step_up_required_response();
    }
    let roles = Roles::from_form(&form);
    if id == me.user_id && !roles.contains(Role::Superuser) {
        return auth_page_with_status(
            StatusCode::CONFLICT,
            "Roles not changed",
            "<h1>Roles not changed</h1><p class=\"alert\">You cannot remove your own superuser role. \
             Ask another superuser, so that someone can always manage admins.</p><p><a href=\"/admin/users\">Back to admins</a></p>",
        );
    }
    let result = st
        .db
        .call(move |c| {
            let target = store::find_user(c, id)?;
            if target.is_some() {
                store::set_roles(c, id, roles)?;
            }
            Ok(target)
        })
        .await;
    match result {
        Ok(Some(t)) => {
            tracing::info!(email = me.email, target = t.email, from = t.roles.as_db_str(), to = roles.as_db_str(), "admin roles changed");
            users_redirect("roles-saved")
        }
        Ok(None) => {
            auth_page_with_status(StatusCode::NOT_FOUND, "No such admin", "<h1>No such admin</h1><p><a href=\"/admin/users\">Back to admins</a></p>")
        }
        Err(e) => server_error("change admin roles", e),
    }
}

async fn user_disable(State(st): State<AppState>, me: AdminSession, headers: HeaderMap, Path(id): Path<i64>) -> Response {
    if foreign_origin(&st, &headers) {
        return refused();
    }
    let now = (st.now)();
    if !session::require_recent_verification(&me, now) {
        return super::sign_in::step_up_required_response();
    }
    // Disabling yourself would be the way to lock everyone out; refuse it here, not only in the UI.
    if id == me.user_id {
        return users_redirect("self-disable");
    }
    let by = me.email.clone();
    let result = st
        .db
        .call(move |c| {
            let target = store::find_user(c, id)?;
            let changed = store::disable_user(c, id, &by, now)?;
            Ok((target, changed))
        })
        .await;
    match result {
        Ok((Some(t), true)) => {
            tracing::info!(email = me.email, target = t.email, "admin disabled");
            users_redirect("user-disabled")
        }
        Ok(_) => users_redirect("user-missing"),
        Err(e) => server_error("disable admin", e),
    }
}

async fn user_enable(State(st): State<AppState>, me: AdminSession, headers: HeaderMap, Path(id): Path<i64>) -> Response {
    if foreign_origin(&st, &headers) {
        return refused();
    }
    if !session::require_recent_verification(&me, (st.now)()) {
        return super::sign_in::step_up_required_response();
    }
    let result = st
        .db
        .call(move |c| {
            let target = store::find_user(c, id)?;
            let changed = store::enable_user(c, id)?;
            Ok((target, changed))
        })
        .await;
    match result {
        Ok((Some(t), true)) => {
            tracing::info!(email = me.email, target = t.email, "admin re-enabled");
            users_redirect("user-enabled")
        }
        Ok(_) => users_redirect("user-missing"),
        Err(e) => server_error("enable admin", e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn user_agents_are_shortened() {
        assert_eq!(describe_user_agent("Mozilla/5.0 (X11; Linux x86_64; rv:120.0) Gecko/20100101 Firefox/120.0"), "Firefox on Linux");
        assert_eq!(describe_user_agent(""), "Unknown browser");
        assert_eq!(describe_user_agent(&"<script>".repeat(20)).chars().count(), 43);
    }

    #[test]
    fn nicknames_are_trimmed_and_capped() {
        assert_eq!(clean_nickname("   "), "Passkey");
        assert_eq!(clean_nickname(&"x".repeat(200)).chars().count(), MAX_NICKNAME_CHARS);
        assert_eq!(clean_nickname(" a\nb "), "ab");
    }

    #[test]
    fn only_whitelisted_notices_render() {
        assert_eq!(notice_html(Some("<script>alert(1)</script>"), 3), "");
        assert!(notice_html(Some("recovered"), 3).contains("3 recovery codes"));
    }
}
