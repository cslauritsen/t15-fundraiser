//! `/admin` routes: Google OIDC login gated by the `admins` list in catalog.yaml, and a CSV
//! export of orders (the same data as `t15-fundraiser export`).
//!
//! Flow:
//!   GET /admin           -> if a valid admin session cookie is present, show the download
//!                           page; otherwise redirect into Google's OIDC login.
//!   GET /admin/callback  -> Google redirects here with `code` and `state`; on success, sets
//!                           the admin session cookie and redirects back to /admin.
//!   GET /admin/logout    -> clears the session cookie.
//!   GET /admin/export.csv -> streams the orders CSV; requires a valid session cookie.
//!   GET /admin/orders    -> orders report: paid and needs-review orders, oldest payment first.
//!   GET /admin/annual-fees     -> annual camping fee report for one scouting year (`?year=`).
//!   GET /admin/annual-fees.csv -> annual fees CSV (all years, or `?year=`).
//!   GET /admin/trooptrack      -> TroopTrack sync form, last sync, and the synced campouts.
//!   POST /admin/trooptrack     -> sign in to TroopTrack with the submitted credentials, fetch
//!                                 members, campouts and attendance, and store them.
//!   GET /admin/members         -> TroopTrack members with campout attendance and the local
//!                                 active flag; filter by youth/adult and active, sort.
//!   POST /admin/members        -> mark a member active or inactive.
//!   GET /admin/invoices        -> youth who attended campouts in a scouting year (`?year=`)
//!                                 without a paid, linked annual fee, with invoice numbers.
//!   POST /admin/invoices       -> record an invoice number for checked campouts, or clear one.
//!   GET /admin/invoices.csv    -> the same report as CSV.
//!   GET /admin/scout-matching  -> link each annual fee row (`?year=`) to a TroopTrack member.
//!   POST /admin/scout-matching -> one matching action (`action=`): link exact names, suggest
//!                                 likely matches, accept/reject a suggestion, link, unlink.
//!
//! Every page except the login flow requires the session cookie and redirects to /admin
//! without it. Pages with names or emails are sent with `Cache-Control: no-store`.
//!
//! Both the short-lived login flow state (CSRF token, nonce, PKCE verifier) and the admin
//! session are kept in encrypted, HttpOnly cookies (`axum-extra`'s `PrivateCookieJar`) rather
//! than server-side storage, so no session store is needed.

use crate::{AppState, db, export, name_match, trooptrack};
use chrono::{DateTime, Datelike, FixedOffset};
use axum::{
    Router,
    Form,
    extract::{Query, State},
    http::HeaderMap,
    response::{Html, IntoResponse, Redirect, Response},
    routing::get,
};
use secrecy::SecretString;
use axum_extra::extract::{
    PrivateCookieJar,
    cookie::{Cookie, SameSite},
};
use openidconnect::{
    AuthorizationCode, ClientId, ClientSecret, CsrfToken, EmptyAdditionalProviderMetadata, EndpointMaybeSet,
    EndpointNotSet, EndpointSet, IssuerUrl, JsonWebKeySetUrl, Nonce, PkceCodeChallenge, PkceCodeVerifier, RedirectUrl,
    Scope, TokenResponse,
    core::{
        CoreAuthenticationFlow, CoreClient, CoreJwsSigningAlgorithm, CoreProviderMetadata, CoreResponseType,
        CoreSubjectIdentifierType,
    },
};
use serde::{Deserialize, Serialize};

const FLOW_COOKIE: &str = "admin_oidc_flow";
const SESSION_COOKIE: &str = "admin_session";
const FLOW_TTL_SECS: i64 = 10 * 60;
const SESSION_TTL_SECS: i64 = 12 * 60 * 60;
const GOOGLE_ISSUER: &str = "https://accounts.google.com";

/// The concrete client type produced by `CoreClient::from_provider_metadata`: auth and issuer
/// endpoints are always present after discovery, while token/userinfo endpoints are checked at
/// request time (`EndpointMaybeSet`) since the trait bounds don't otherwise let us name this type.
type GoogleClient = CoreClient<EndpointSet, EndpointNotSet, EndpointNotSet, EndpointNotSet, EndpointMaybeSet, EndpointMaybeSet>;

/// Discovered Google OIDC settings, built once at startup. A fresh `CoreClient` is constructed
/// from these (cheaply, no network I/O) for each request that needs one.
pub struct AdminOidc {
    provider_metadata: CoreProviderMetadata,
    client_id: ClientId,
    client_secret: ClientSecret,
    redirect_uri: RedirectUrl,
    http_client: openidconnect::reqwest::Client,
}

impl AdminOidc {
    /// Fetches Google's OIDC discovery document. `base_url` is the site's public base URL
    /// (e.g. `https://troop15.org`); the callback is registered at `{base_url}/admin/callback`.
    pub async fn discover(client_id: String, client_secret: String, base_url: &str) -> anyhow::Result<Self> {
        let http_client = openidconnect::reqwest::ClientBuilder::new()
            .redirect(openidconnect::reqwest::redirect::Policy::none())
            .build()?;
        let provider_metadata =
            CoreProviderMetadata::discover_async(IssuerUrl::new(GOOGLE_ISSUER.to_string())?, &http_client).await?;
        Ok(AdminOidc {
            provider_metadata,
            client_id: ClientId::new(client_id),
            client_secret: ClientSecret::new(client_secret),
            redirect_uri: RedirectUrl::new(format!("{base_url}/admin/callback"))?,
            http_client,
        })
    }

    /// Builds a client without contacting Google. For tests only: the resulting client can't
    /// complete a real login (its endpoints are dummy URLs), but it lets `AppState` be built
    /// without network access.
    pub fn dummy_for_tests(base_url: &str) -> Self {
        let provider_metadata = CoreProviderMetadata::new(
            IssuerUrl::new(GOOGLE_ISSUER.to_string()).unwrap(),
            openidconnect::AuthUrl::new(format!("{GOOGLE_ISSUER}/o/oauth2/v2/auth")).unwrap(),
            JsonWebKeySetUrl::new(format!("{GOOGLE_ISSUER}/oauth2/v3/certs")).unwrap(),
            vec![openidconnect::ResponseTypes::new(vec![CoreResponseType::Code])],
            vec![CoreSubjectIdentifierType::Public],
            vec![CoreJwsSigningAlgorithm::RsaSsaPkcs1V15Sha256],
            EmptyAdditionalProviderMetadata {},
        )
        .set_token_endpoint(Some(openidconnect::TokenUrl::new(format!("{GOOGLE_ISSUER}/token")).unwrap()));
        AdminOidc {
            provider_metadata,
            client_id: ClientId::new("test-client-id".into()),
            client_secret: ClientSecret::new("test-client-secret".into()),
            redirect_uri: RedirectUrl::new(format!("{base_url}/admin/callback")).unwrap(),
            http_client: openidconnect::reqwest::Client::new(),
        }
    }

    fn client(&self) -> GoogleClient {
        CoreClient::from_provider_metadata(
            self.provider_metadata.clone(),
            self.client_id.clone(),
            Some(self.client_secret.clone()),
        )
        .set_redirect_uri(self.redirect_uri.clone())
    }
}

#[derive(Serialize, Deserialize)]
struct FlowData {
    csrf: String,
    nonce: String,
    pkce_verifier: String,
    expires_at: i64,
}

#[derive(Serialize, Deserialize)]
struct SessionData {
    email: String,
    expires_at: i64,
}

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/admin", get(admin_page))
        .route("/admin/callback", get(admin_callback))
        .route("/admin/logout", get(admin_logout))
        .route("/admin/export.csv", get(admin_export))
        .route("/admin/orders", get(orders_page))
        .route("/admin/annual-fees", get(annual_fees_page))
        .route("/admin/annual-fees.csv", get(annual_fees_csv))
        .route("/admin/trooptrack", get(trooptrack_page).post(trooptrack_sync))
        .route("/admin/members", get(members_page).post(members_action))
        .route("/admin/invoices", get(invoices_page).post(invoices_action))
        .route("/admin/invoices.csv", get(invoices_csv))
        .route("/admin/scout-matching", get(matching_page).post(matching_action))
}

/// True for a POST whose `Origin` is some other site. The session cookie is SameSite=Lax, which
/// already keeps it off cross-site POSTs; this refuses them outright as well.
fn foreign_origin(st: &AppState, headers: &HeaderMap) -> bool {
    headers
        .get(axum::http::header::ORIGIN)
        .and_then(|o| o.to_str().ok())
        .is_some_and(|origin| origin != st.base_url)
}

fn now_ts() -> i64 {
    chrono::Utc::now().timestamp()
}

fn cookie<'c>(st: &AppState, name: &'static str, value: String) -> Cookie<'c> {
    let mut c = Cookie::new(name, value);
    c.set_path("/admin");
    c.set_http_only(true);
    c.set_same_site(SameSite::Lax);
    c.set_secure(st.base_url.starts_with("https://"));
    c
}

fn expired_cookie<'c>(name: &'static str) -> Cookie<'c> {
    let mut c = Cookie::new(name, "");
    c.set_path("/admin");
    c.set_max_age(time::Duration::ZERO);
    c
}

/// The signed-in admin's email, if the session cookie is present, unexpired, and still in
/// catalog.yaml's `admins` list (so removing an admin from the catalog revokes access without
/// needing to wait for the cookie to expire).
fn current_admin(st: &AppState, jar: &PrivateCookieJar) -> Option<String> {
    let raw = jar.get(SESSION_COOKIE)?;
    let data: SessionData = serde_json::from_str(raw.value()).ok()?;
    if data.expires_at < now_ts() || !st.catalog.is_admin(&data.email) {
        return None;
    }
    Some(data.email)
}

fn html_escape(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;")
}

fn page(status: axum::http::StatusCode, body: impl Into<String>) -> Response {
    (status, Html(body.into())).into_response()
}

const ADMIN_STYLE: &str = "<meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">\
<style>body{font-family:system-ui,sans-serif;margin:1rem;line-height:1.4;color:#1d2521}\
.scroll{overflow-x:auto}table{border-collapse:collapse;margin:.5rem 0}\
th,td{border:1px solid #d6dbd4;padding:.3rem .6rem;text-align:left;vertical-align:top}\
td.n{text-align:right}th{background:#eef0ec}.alert{color:#b3261e;font-weight:700}\
.dup{color:#8a5a00;font-weight:600}a{color:#1f5c3a}</style>";

/// A signed-in page. `no-store` because these pages show names and emails.
fn private_page(title: &str, body: &str) -> Response {
    (
        [(axum::http::header::CACHE_CONTROL, "no-store")],
        Html(format!("<!doctype html><title>{}</title>{ADMIN_STYLE}{body}", html_escape(title))),
    )
        .into_response()
}

async fn admin_page(State(st): State<AppState>, jar: PrivateCookieJar) -> Response {
    if let Some(email) = current_admin(&st, &jar) {
        let fees = match &st.catalog.annual_fee {
            None => String::new(),
            Some(cfg) => {
                let year = cfg.scouting_year.clone();
                match st.db.call(move |c| db::annual_fee_summary(c, &year)).await {
                    Ok(summary) => fee_admin_section(cfg, &summary, cfg.is_open((st.now)())),
                    Err(e) => {
                        tracing::error!("admin: loading annual fee summary failed: {e:#}");
                        "<h2>Annual camping fees</h2><p class=\"alert\">Could not load the annual fee summary.</p>".into()
                    }
                }
            }
        };
        return private_page(
            "Admin",
            &format!(
                "<p>Signed in as {}.</p>\
                 <p><a href=\"/admin/orders\">View orders report</a></p>\
                 <p><a href=\"/admin/export.csv\">Download orders CSV</a></p>\
                 {fees}\
                 {tt}\
                 {matching}\
                 <p><a href=\"/admin/logout\">Log out</a></p>",
                html_escape(&email),
                tt = if st.trooptrack.is_some() {
                    "<h2>TroopTrack</h2><p><a href=\"/admin/trooptrack\">Sync campout attendance from TroopTrack</a></p>\
                     <p><a href=\"/admin/members\">Members (active or inactive)</a></p>"
                } else {
                    ""
                },
                matching = if st.catalog.annual_fee.is_some() {
                    "<p><a href=\"/admin/scout-matching\">Match annual fee payments to TroopTrack scouts</a></p>\
                     <p><a href=\"/admin/invoices\">Campout invoices for scouts who didn't pay the annual fee</a></p>"
                } else {
                    ""
                },
            ),
        );
    }

    let client = st.admin_oidc.client();
    let (pkce_challenge, pkce_verifier) = PkceCodeChallenge::new_random_sha256();
    let (auth_url, csrf_token, nonce) = client
        .authorize_url(CoreAuthenticationFlow::AuthorizationCode, CsrfToken::new_random, Nonce::new_random)
        .add_scope(Scope::new("email".to_string()))
        .add_scope(Scope::new("profile".to_string()))
        .set_pkce_challenge(pkce_challenge)
        .url();

    let flow = FlowData {
        csrf: csrf_token.secret().clone(),
        nonce: nonce.secret().clone(),
        pkce_verifier: pkce_verifier.secret().clone(),
        expires_at: now_ts() + FLOW_TTL_SECS,
    };
    let Ok(flow_json) = serde_json::to_string(&flow) else {
        return page(axum::http::StatusCode::INTERNAL_SERVER_ERROR, "Could not start login.");
    };
    let jar = jar.add(cookie(&st, FLOW_COOKIE, flow_json));
    (jar, Redirect::to(auth_url.as_str())).into_response()
}

#[derive(Deserialize)]
struct CallbackQuery {
    code: Option<String>,
    state: Option<String>,
    error: Option<String>,
}

async fn admin_callback(State(st): State<AppState>, jar: PrivateCookieJar, Query(q): Query<CallbackQuery>) -> Response {
    if let Some(e) = q.error {
        return page(axum::http::StatusCode::FORBIDDEN, format!("Google sign-in failed: {}", html_escape(&e)));
    }
    let (Some(code), Some(state)) = (q.code, q.state) else {
        return page(axum::http::StatusCode::BAD_REQUEST, "Missing code or state.");
    };

    let Some(raw_flow) = jar.get(FLOW_COOKIE) else {
        return page(axum::http::StatusCode::BAD_REQUEST, "Login session expired. <a href=\"/admin\">Try again</a>.");
    };
    let jar = jar.add(expired_cookie(FLOW_COOKIE));
    let Ok(flow) = serde_json::from_str::<FlowData>(raw_flow.value()) else {
        return page(axum::http::StatusCode::BAD_REQUEST, "Invalid login session. <a href=\"/admin\">Try again</a>.");
    };
    if flow.expires_at < now_ts() {
        return page(axum::http::StatusCode::BAD_REQUEST, "Login session expired. <a href=\"/admin\">Try again</a>.");
    }
    if flow.csrf != state {
        return page(axum::http::StatusCode::BAD_REQUEST, "Invalid login state.");
    }

    let client = st.admin_oidc.client();
    let token_response = match client
        .exchange_code(AuthorizationCode::new(code))
        .map(|r| r.set_pkce_verifier(PkceCodeVerifier::new(flow.pkce_verifier)))
    {
        Ok(req) => match req.request_async(&st.admin_oidc.http_client).await {
            Ok(t) => t,
            Err(e) => {
                tracing::warn!("admin login: token exchange failed: {e:#}");
                return page(axum::http::StatusCode::BAD_GATEWAY, "Could not complete sign-in with Google.");
            }
        },
        Err(e) => {
            tracing::warn!("admin login: building token request failed: {e:#}");
            return page(axum::http::StatusCode::INTERNAL_SERVER_ERROR, "Could not complete sign-in with Google.");
        }
    };

    let Some(id_token) = token_response.id_token() else {
        return page(axum::http::StatusCode::BAD_GATEWAY, "Google did not return an ID token.");
    };
    let verifier = client.id_token_verifier();
    let claims = match id_token.claims(&verifier, &Nonce::new(flow.nonce)) {
        Ok(c) => c,
        Err(e) => {
            tracing::warn!("admin login: ID token verification failed: {e:#}");
            return page(axum::http::StatusCode::FORBIDDEN, "Could not verify Google sign-in.");
        }
    };

    let email = match claims.email() {
        Some(e) if claims.email_verified() == Some(true) => e.as_str().to_string(),
        _ => return page(axum::http::StatusCode::FORBIDDEN, "Your Google account has no verified email address."),
    };

    if !st.catalog.is_admin(&email) {
        tracing::warn!(email, "admin login rejected: not in catalog admins list");
        return page(axum::http::StatusCode::FORBIDDEN, "You are not authorized to access this page.");
    }

    let session = SessionData { email: email.clone(), expires_at: now_ts() + SESSION_TTL_SECS };
    let Ok(session_json) = serde_json::to_string(&session) else {
        return page(axum::http::StatusCode::INTERNAL_SERVER_ERROR, "Could not start session.");
    };
    tracing::info!(email, "admin signed in");
    let jar = jar.add(cookie(&st, SESSION_COOKIE, session_json));
    (jar, Redirect::to("/admin")).into_response()
}

async fn admin_logout(jar: PrivateCookieJar) -> Response {
    let jar = jar.add(expired_cookie(SESSION_COOKIE));
    // Redirect to the homepage rather than back to /admin: some password managers auto-follow
    // a login redirect and would immediately sign back in, making logout look like a no-op loop.
    (jar, Redirect::to("/")).into_response()
}

async fn admin_export(State(st): State<AppState>, jar: PrivateCookieJar) -> Response {
    let Some(email) = current_admin(&st, &jar) else {
        return Redirect::to("/admin").into_response();
    };

    let rows = match st.db.call(|c| db::list_orders_for_export(c)).await {
        Ok(r) => r,
        Err(e) => {
            tracing::error!("admin export: loading orders failed: {e:#}");
            return page(axum::http::StatusCode::INTERNAL_SERVER_ERROR, "Could not load orders.");
        }
    };
    let item_ids: Vec<String> = st.catalog.view((st.now)()).items.into_iter().map(|i| i.id).collect();
    let mut buf: Vec<u8> = Vec::new();
    if let Err(e) = export::write_csv(&rows, &item_ids, &mut buf) {
        tracing::error!("admin export: writing CSV failed: {e:#}");
        return page(axum::http::StatusCode::INTERNAL_SERVER_ERROR, "Could not build CSV.");
    }
    tracing::info!(email, order_count = rows.len(), "admin exported orders CSV");

    (
        [
            (axum::http::header::CONTENT_TYPE, "text/csv; charset=utf-8"),
            (axum::http::header::CONTENT_DISPOSITION, "attachment; filename=\"orders.csv\""),
        ],
        buf,
    )
        .into_response()
}

// ---------------------------------------------------------------------------------------------
// Orders report
// ---------------------------------------------------------------------------------------------

async fn orders_page(State(st): State<AppState>, jar: PrivateCookieJar) -> Response {
    let Some(email) = current_admin(&st, &jar) else {
        return Redirect::to("/admin").into_response();
    };
    let rows = match st.db.call(|c| db::list_orders_for_export(c)).await {
        Ok(r) => r,
        Err(e) => {
            tracing::error!("admin: loading orders report failed: {e:#}");
            return page(axum::http::StatusCode::INTERNAL_SERVER_ERROR, "Could not load orders.");
        }
    };
    tracing::info!(email, rows = rows.len(), "admin viewed orders report");
    // Dates are shown in the offset the catalog's cutoff is written in, like the fee report.
    let offset = *st.catalog.closes_at.offset();
    private_page("Orders", &orders_report_html(&rows, offset))
}

fn orders_report_html(rows: &[db::OrderRow], offset: FixedOffset) -> String {
    let esc = |s: &str| html_escape(s);
    let paid: Vec<&db::OrderRow> = rows.iter().filter(|o| o.status == shared::OrderStatus::Paid).collect();
    let review: Vec<&db::OrderRow> = rows.iter().filter(|o| o.status == shared::OrderStatus::NeedsReview).collect();
    let date = |o: &db::OrderRow| local_date(o.paid_at.as_deref().unwrap_or(&o.created_at), offset);
    let items = |o: &db::OrderRow| {
        o.lines.iter().map(|l| format!("{} × {}", l.qty, esc(&l.name))).collect::<Vec<_>>().join("<br>")
    };
    let mailto = |e: &str| {
        if e.is_empty() { String::new() } else { format!("<a href=\"mailto:{0}\">{0}</a>", esc(e)) }
    };
    let review_count = if review.is_empty() {
        "0".to_string()
    } else {
        format!("<span class=\"alert\">{}</span>", review.len())
    };

    let mut h = String::from("<h1>Orders</h1>");
    h += &format!(
        "<table>\
         <tr><th>Orders paid</th><td class=\"n\">{}</td></tr>\
         <tr><th>Total collected (before Stripe fees)</th><td class=\"n\">{}</td></tr>\
         <tr><th>Needs review</th><td class=\"n\">{review_count}</td></tr>\
         </table>",
        paid.len(),
        shared::format_cents(paid.iter().map(|o| o.total_cents).sum()),
    );

    if !review.is_empty() {
        h += "<h2 class=\"alert\">Needs review</h2><div class=\"scroll\"><table><tr><th>Buyer</th><th>Email</th>\
              <th>Items</th><th>Total</th><th>Paid at</th><th>Reason</th><th>Order</th></tr>";
        for o in review {
            h += &format!(
                "<tr><td>{}</td><td>{}</td><td>{}</td><td class=\"n\">{}</td><td>{}</td><td>{}</td><td>{}</td></tr>",
                esc(&o.buyer_name),
                mailto(&o.email),
                items(o),
                shared::format_cents(o.total_cents),
                esc(o.paid_at.as_deref().unwrap_or("")),
                esc(o.review_reason.as_deref().unwrap_or("")),
                esc(&o.id),
            );
        }
        h += "</table></div>";
    }

    h += &format!("<h2>Paid orders ({})</h2>", paid.len());
    if paid.is_empty() {
        h += "<p>No paid orders yet.</p>";
    } else {
        h += "<div class=\"scroll\"><table><tr><th>Date paid</th><th>Buyer</th><th>Email</th><th>Phone</th>\
              <th>Scout</th><th>Items</th><th>Total</th></tr>";
        for o in paid {
            h += &format!(
                "<tr><td>{}</td><td>{}</td><td>{}</td><td>{}</td><td>{}</td><td>{}</td><td class=\"n\">{}</td></tr>",
                date(o),
                esc(&o.buyer_name),
                mailto(&o.email),
                esc(&o.phone),
                esc(o.scout_name.as_deref().unwrap_or("")),
                items(o),
                shared::format_cents(o.total_cents),
            );
        }
        h += "</table></div>";
    }

    h += "<p><a href=\"/admin/export.csv\">Download orders CSV</a></p><p><a href=\"/admin\">Back to admin</a></p>";
    h
}

// ---------------------------------------------------------------------------------------------
// Annual camping fees
// ---------------------------------------------------------------------------------------------

/// Percent-encode a query-string value (scouting years are free text).
fn query_escape(s: &str) -> String {
    s.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => (b as char).to_string(),
            _ => format!("%{b:02X}"),
        })
        .collect()
}

/// The summary numbers, as a two-column table.
fn fee_summary_table(s: &db::AnnualFeeSummary) -> String {
    let review = if s.needs_review > 0 {
        format!("<span class=\"alert\">{}</span>", s.needs_review)
    } else {
        "0".into()
    };
    format!(
        "<table>\
         <tr><th>Scouts paid</th><td class=\"n\">{}</td></tr>\
         <tr><th>Total collected (before Stripe fees)</th><td class=\"n\">{}</td></tr>\
         <tr><th>Checkouts</th><td class=\"n\">{}</td></tr>\
         <tr><th>Needs review</th><td class=\"n\">{review}</td></tr>\
         </table>",
        s.scouts_paid,
        shared::format_cents(s.total_cents),
        s.checkouts,
    )
}

fn closing_line(cfg: &crate::catalog::AnnualFeeConfig, open: bool) -> String {
    let when = shared::format_local_datetime(&cfg.closes_at.to_rfc3339()).unwrap_or_else(|| cfg.closes_at.to_rfc3339());
    let state = if open { "open" } else { "closed" };
    format!("<p>Payments close {} — currently <strong>{state}</strong>.</p>", html_escape(&when))
}

/// The "Annual camping fees" section of `/admin`, for the configured scouting year.
fn fee_admin_section(cfg: &crate::catalog::AnnualFeeConfig, summary: &db::AnnualFeeSummary, open: bool) -> String {
    format!(
        "<h2>Annual camping fees {}</h2>{}{}\
         <p><a href=\"/admin/annual-fees\">View annual fee report</a></p>\
         <p><a href=\"/admin/annual-fees.csv\">Download annual fees CSV</a></p>",
        html_escape(&cfg.scouting_year),
        fee_summary_table(summary),
        closing_line(cfg, open),
    )
}

#[derive(Deserialize)]
struct YearQuery {
    year: Option<String>,
}

impl YearQuery {
    fn year(self) -> Option<String> {
        self.year.map(|y| y.trim().to_string()).filter(|y| !y.is_empty())
    }
}

/// `paid_at` (UTC) as a date in the troop's local offset: the one `closes_at` is written in.
fn local_date(paid_at: &str, offset: FixedOffset) -> String {
    match DateTime::parse_from_rfc3339(paid_at) {
        Ok(t) => {
            let t = t.with_timezone(&offset);
            format!("{:04}-{:02}-{:02}", t.year(), t.month(), t.day())
        }
        Err(_) => paid_at.to_string(),
    }
}

struct FeeReport {
    years: Vec<String>,
    summary: db::AnnualFeeSummary,
    rows: Vec<db::AnnualFeeRow>,
}

async fn annual_fees_page(State(st): State<AppState>, jar: PrivateCookieJar, Query(q): Query<YearQuery>) -> Response {
    let Some(email) = current_admin(&st, &jar) else {
        return Redirect::to("/admin").into_response();
    };
    let cfg = st.catalog.annual_fee.as_ref();
    let requested = q.year().or_else(|| cfg.map(|c| c.scouting_year.clone()));
    let loaded = st
        .db
        .call(move |c| {
            let years = db::annual_fee_years(c)?;
            // Without config or ?year=, show the newest year there is.
            let year = requested.or_else(|| years.first().cloned()).unwrap_or_default();
            let summary = db::annual_fee_summary(c, &year)?;
            let rows = db::list_annual_fees(c, Some(&year))?;
            Ok((year, FeeReport { years, summary, rows }))
        })
        .await;
    let (year, report) = match loaded {
        Ok(r) => r,
        Err(e) => {
            tracing::error!("admin: loading annual fee report failed: {e:#}");
            return page(axum::http::StatusCode::INTERNAL_SERVER_ERROR, "Could not load annual fees.");
        }
    };
    tracing::info!(email, year, rows = report.rows.len(), "admin viewed annual fee report");
    let offset = cfg.map(|c| *c.closes_at.offset()).unwrap_or_else(|| FixedOffset::east_opt(0).expect("UTC"));
    private_page("Annual camping fees", &fee_report_html(&year, &report, cfg, (st.now)(), offset))
}

fn fee_report_html(
    year: &str,
    r: &FeeReport,
    cfg: Option<&crate::catalog::AnnualFeeConfig>,
    now: chrono::DateTime<chrono::Utc>,
    offset: FixedOffset,
) -> String {
    let esc = |s: &str| html_escape(s);
    let mut h = format!("<h1>Annual camping fees {}</h1>", esc(year));

    if !r.years.is_empty() {
        let links: Vec<String> = r
            .years
            .iter()
            .map(|y| {
                if y == year {
                    format!("<strong>{}</strong>", esc(y))
                } else {
                    format!("<a href=\"/admin/annual-fees?year={}\">{}</a>", query_escape(y), esc(y))
                }
            })
            .collect();
        h += &format!("<p>Scouting years: {}</p>", links.join(" · "));
    }
    h += &fee_summary_table(&r.summary);
    if let Some(c) = cfg.filter(|c| c.scouting_year == year) {
        h += &closing_line(c, c.is_open(now));
    }

    // Same scout (case-insensitively) under more than one checkout: probably paid twice.
    let key = |f: &db::AnnualFeeRow| (f.scout_first_name.to_lowercase(), f.scout_last_name.to_lowercase());
    let mut checkouts: std::collections::HashMap<(String, String), std::collections::HashSet<&str>> = Default::default();
    for f in &r.rows {
        checkouts.entry(key(f)).or_default().insert(&f.payment_id);
    }
    let dup_flag = |f: &db::AnnualFeeRow| {
        if checkouts.get(&key(f)).is_some_and(|p| p.len() > 1) {
            " <span class=\"dup\">possible duplicate</span>"
        } else {
            ""
        }
    };
    let mailto = |e: &str| {
        if e.is_empty() { String::new() } else { format!("<a href=\"mailto:{0}\">{0}</a>", esc(e)) }
    };

    let review: Vec<&db::AnnualFeeRow> = r.rows.iter().filter(|f| f.status == shared::FeeStatus::NeedsReview).collect();
    if !review.is_empty() {
        h += "<h2 class=\"alert\">Needs review</h2><div class=\"scroll\"><table><tr><th>Scout</th><th>Payer</th>\
              <th>Payer email</th><th>Amount</th><th>Paid at</th><th>Reason</th><th>Stripe payment intent</th></tr>";
        for f in review {
            h += &format!(
                "<tr><td>{} {}{}</td><td>{}</td><td>{}</td><td class=\"n\">{}</td><td>{}</td><td>{}</td><td>{}</td></tr>",
                esc(&f.scout_first_name),
                esc(&f.scout_last_name),
                dup_flag(f),
                esc(&f.payer_name),
                mailto(&f.payer_email),
                shared::format_cents(f.amount_cents),
                esc(&f.paid_at),
                esc(f.review_reason.as_deref().unwrap_or("")),
                esc(f.stripe_payment_intent_id.as_deref().unwrap_or("")),
            );
        }
        h += "</table></div>";
    }

    let paid: Vec<&db::AnnualFeeRow> = r.rows.iter().filter(|f| f.status == shared::FeeStatus::Paid).collect();
    h += &format!("<h2>Paid scouts ({})</h2>", paid.len());
    if paid.is_empty() {
        h += "<p>No payments yet.</p>";
    } else {
        h += "<div class=\"scroll\"><table><tr><th>Last name</th><th>First name</th><th>Amount</th><th>Date paid</th>\
              <th>Payer</th><th>Payer email</th><th></th></tr>";
        for f in paid {
            h += &format!(
                "<tr><td>{}</td><td>{}</td><td class=\"n\">{}</td><td>{}</td><td>{}</td><td>{}</td><td>{}</td></tr>",
                esc(&f.scout_last_name),
                esc(&f.scout_first_name),
                shared::format_cents(f.amount_cents),
                local_date(&f.paid_at, offset),
                esc(&f.payer_name),
                mailto(&f.payer_email),
                dup_flag(f).trim_start(),
            );
        }
        h += "</table></div>";
    }

    h += &format!(
        "<p><a href=\"/admin/annual-fees.csv?year={}\">Download CSV for {}</a></p><p><a href=\"/admin\">Back to admin</a></p>",
        query_escape(year),
        esc(year)
    );
    h
}

async fn annual_fees_csv(State(st): State<AppState>, jar: PrivateCookieJar, Query(q): Query<YearQuery>) -> Response {
    let Some(email) = current_admin(&st, &jar) else {
        return Redirect::to("/admin").into_response();
    };
    let year = q.year();
    let y = year.clone();
    let rows = match st.db.call(move |c| db::list_annual_fees(c, y.as_deref())).await {
        Ok(r) => r,
        Err(e) => {
            tracing::error!("admin export: loading annual fees failed: {e:#}");
            return page(axum::http::StatusCode::INTERNAL_SERVER_ERROR, "Could not load annual fees.");
        }
    };
    let mut buf: Vec<u8> = Vec::new();
    if let Err(e) = export::write_annual_fees_csv(&rows, &mut buf) {
        tracing::error!("admin export: writing annual fees CSV failed: {e:#}");
        return page(axum::http::StatusCode::INTERNAL_SERVER_ERROR, "Could not build CSV.");
    }
    tracing::info!(email, year, row_count = rows.len(), "admin exported annual fees CSV");

    // The year is free text; keep the header value to safe filename characters.
    let label: String = year
        .as_deref()
        .unwrap_or("all")
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '_' })
        .collect();
    (
        [
            (axum::http::header::CONTENT_TYPE, "text/csv; charset=utf-8".to_string()),
            (axum::http::header::CONTENT_DISPOSITION, format!("attachment; filename=\"annual-fees-{label}.csv\"")),
            (axum::http::header::CACHE_CONTROL, "no-store".to_string()),
        ],
        buf,
    )
        .into_response()
}

// ---------------------------------------------------------------------------------------------
// TroopTrack sync
// ---------------------------------------------------------------------------------------------

/// Longest date range one sync may cover; one request per event, so keep it to about a year.
const TT_MAX_RANGE_DAYS: i64 = 400;

#[derive(Deserialize)]
struct TtSyncForm {
    username: String,
    password: String,
    start_on: String,
    end_on: String,
    event_types: String,
}

/// What the form shows: the last submission, or defaults.
struct TtFormValues {
    username: String,
    start_on: String,
    end_on: String,
    event_types: String,
}

enum TtNotice {
    Synced { run: db::TtSyncRun, youth: usize, unknown: usize, types_seen: Vec<String> },
    Error(String),
}

async fn trooptrack_page(State(st): State<AppState>, jar: PrivateCookieJar) -> Response {
    let Some(email) = current_admin(&st, &jar) else {
        return Redirect::to("/admin").into_response();
    };
    tracing::info!(email, "admin viewed trooptrack sync page");
    render_trooptrack(&st, None, None).await
}

async fn trooptrack_sync(
    State(st): State<AppState>,
    jar: PrivateCookieJar,
    headers: HeaderMap,
    Form(form): Form<TtSyncForm>,
) -> Response {
    let Some(email) = current_admin(&st, &jar) else {
        return Redirect::to("/admin").into_response();
    };
    if foreign_origin(&st, &headers) {
        tracing::warn!(email, "trooptrack sync rejected: foreign origin");
        return page(axum::http::StatusCode::FORBIDDEN, "Request refused.");
    }
    let Some(cfg) = st.trooptrack.clone() else {
        return Redirect::to("/admin/trooptrack").into_response();
    };

    let TtSyncForm { username, password, start_on, end_on, event_types } = form;
    let password = SecretString::from(password);
    let values = TtFormValues {
        username: username.trim().to_string(),
        start_on: start_on.trim().to_string(),
        end_on: end_on.trim().to_string(),
        event_types: event_types.trim().to_string(),
    };
    let fail = |msg: &str, values: TtFormValues| {
        let st = st.clone();
        let msg = msg.to_string();
        async move { render_trooptrack(&st, Some(TtNotice::Error(msg)), Some(values)).await }
    };

    let parse = |s: &str| chrono::NaiveDate::parse_from_str(s, "%Y-%m-%d").ok();
    let (Some(start), Some(end)) = (parse(&values.start_on), parse(&values.end_on)) else {
        return fail("Enter both dates.", values).await;
    };
    if end < start || (end - start).num_days() > TT_MAX_RANGE_DAYS {
        return fail(&format!("The end date must be after the start date, and at most {TT_MAX_RANGE_DAYS} days later."), values).await;
    }
    if values.username.is_empty() || secrecy::ExposeSecret::expose_secret(&password).is_empty() {
        return fail("Enter your TroopTrack username and password.", values).await;
    }
    let types: Vec<String> =
        values.event_types.split(',').map(|t| t.trim().to_string()).filter(|t| !t.is_empty()).collect();

    let started = std::time::Instant::now();
    let req = trooptrack::SyncRequest {
        username: values.username.clone(),
        password,
        start_on: start,
        end_on: end,
        event_types: types.clone(),
    };
    let result = match trooptrack::sync(&cfg, req).await {
        Ok(r) => r,
        Err(trooptrack::SyncError::BadLogin) => {
            tracing::warn!(email, "trooptrack sync: sign-in rejected");
            return fail("TroopTrack didn't accept that username and password.", values).await;
        }
        Err(e) => {
            tracing::error!(email, "trooptrack sync failed: {e:#}");
            return fail("Couldn't fetch from TroopTrack. Try again in a minute; if it keeps failing, check the server log.", values).await;
        }
    };

    let snap = result.snapshot;
    let attended: Vec<&db::TtAttendance> = snap.attendance.iter().filter(|a| a.attended).collect();
    let run = db::TtSyncRun {
        synced_by: email.clone(),
        synced_at: db::ts((st.now)()),
        start_on: start.to_string(),
        end_on: end.to_string(),
        event_types: types.join(", "),
        users: snap.users.len() as i64,
        events: snap.events.len() as i64,
        attendees: attended.len() as i64,
    };
    let youth = snap.users.iter().filter(|u| u.kind == db::MemberKind::Youth).count();
    let unknown = snap.users.iter().filter(|u| u.kind == db::MemberKind::Unknown).count();
    let stored_run = run.clone();
    if let Err(e) = st.db.call(move |c| db::store_tt_snapshot(c, &snap, &stored_run)).await {
        tracing::error!(email, "trooptrack sync: storing failed: {e:#}");
        return fail("Fetched from TroopTrack but couldn't save it. Check the server log.", values).await;
    }
    tracing::info!(
        email,
        users = run.users,
        youth,
        unknown,
        events = run.events,
        attendees = run.attendees,
        elapsed_ms = started.elapsed().as_millis() as u64,
        "trooptrack sync stored"
    );
    let notice = TtNotice::Synced { run, youth, unknown, types_seen: result.event_types_seen.into_iter().collect() };
    render_trooptrack(&st, Some(notice), Some(values)).await
}

async fn render_trooptrack(st: &AppState, notice: Option<TtNotice>, values: Option<TtFormValues>) -> Response {
    let loaded = st
        .db
        .call(|c| Ok((db::last_tt_sync(c)?, db::list_tt_events(c)?, db::tt_users_of_unknown_kind(c)?)))
        .await;
    let (last, events, unknown) = match loaded {
        Ok(r) => r,
        Err(e) => {
            tracing::error!("admin: loading trooptrack data failed: {e:#}");
            return page(axum::http::StatusCode::INTERNAL_SERVER_ERROR, "Could not load TroopTrack data.");
        }
    };
    let values = values.unwrap_or_else(|| {
        let (start, end) = st
            .catalog
            .annual_fee
            .as_ref()
            .and_then(|c| trooptrack::scouting_year_range(&c.scouting_year))
            .unwrap_or_else(|| trooptrack::current_scouting_year_range((st.now)().date_naive()));
        TtFormValues {
            username: String::new(),
            start_on: start.to_string(),
            end_on: end.to_string(),
            event_types: last.as_ref().map(|r| r.event_types.clone()).unwrap_or_else(|| "Campout".into()),
        }
    });
    let offset = st.catalog.annual_fee.as_ref().map(|c| *c.closes_at.offset()).unwrap_or(*st.catalog.closes_at.offset());
    let rate = st.catalog.annual_fee.as_ref().and_then(|c| c.campout_rate_cents);
    private_page(
        "TroopTrack sync",
        &trooptrack_html(st.trooptrack.is_some(), notice.as_ref(), &values, last.as_ref(), &events, &unknown, rate, offset),
    )
}

#[allow(clippy::too_many_arguments)]
fn trooptrack_html(
    configured: bool,
    notice: Option<&TtNotice>,
    v: &TtFormValues,
    last: Option<&db::TtSyncRun>,
    events: &[db::TtEventSummary],
    unknown: &[db::TtUser],
    campout_rate_cents: Option<i64>,
    offset: FixedOffset,
) -> String {
    let esc = |s: &str| html_escape(s);
    let mut h = String::from("<h1>TroopTrack sync</h1>");
    if !configured {
        h += "<p class=\"alert\">TroopTrack sync is off: set <code>TT_PARTNER_TOKEN</code> on the server.</p>";
    }

    match notice {
        Some(TtNotice::Error(msg)) => h += &format!("<p class=\"alert\">{}</p>", esc(msg)),
        Some(TtNotice::Synced { run, youth, unknown, types_seen }) => {
            h += &format!(
                "<p><strong>Synced.</strong> {} members ({youth} youth), {} events, {} attendees.</p>",
                run.users, run.events, run.attendees
            );
            if *unknown > 0 {
                h += &format!(
                    "<p class=\"alert\">{unknown} members couldn't be classified as youth or adult; see the list below.</p>"
                );
            }
            if !types_seen.is_empty() {
                h += &format!(
                    "<p>Event types in that date range: {}.</p>",
                    types_seen.iter().map(|t| esc(t)).collect::<Vec<_>>().join(", ")
                );
            }
        }
        None => {}
    }

    match last {
        Some(r) => {
            h += &format!(
                "<p>Last sync {} by {}: {} to {}, event types “{}”.</p>",
                local_date(&r.synced_at, offset),
                esc(&r.synced_by),
                esc(&r.start_on),
                esc(&r.end_on),
                esc(&r.event_types),
            )
        }
        None => h += "<p>Not synced yet.</p>",
    }

    if configured {
        h += &format!(
            "<form method=\"post\" action=\"/admin/trooptrack\">\
             <p><label>TroopTrack username<br><input name=\"username\" autocomplete=\"username\" required value=\"{}\"></label></p>\
             <p><label>TroopTrack password<br><input name=\"password\" type=\"password\" autocomplete=\"current-password\" required></label></p>\
             <p><label>From <input name=\"start_on\" type=\"date\" required value=\"{}\"></label> \
                <label>to <input name=\"end_on\" type=\"date\" required value=\"{}\"></label></p>\
             <p><label>Event types (comma-separated; blank for all)<br><input name=\"event_types\" size=\"40\" value=\"{}\"></label></p>\
             <p><button type=\"submit\">Sync from TroopTrack</button></p>\
             <p><small>Your TroopTrack password is used once, to sign in for this sync, and is not saved. \
             Syncing can take a minute.</small></p>\
             </form>",
            esc(&v.username),
            esc(&v.start_on),
            esc(&v.end_on),
            esc(&v.event_types),
        );
    }

    if !unknown.is_empty() {
        h += &format!(
            "<h2 class=\"alert\">Members not classified as youth or adult ({})</h2><div class=\"scroll\"><table>\
             <tr><th>Last name</th><th>First name</th><th>TroopTrack id</th></tr>",
            unknown.len()
        );
        for u in unknown {
            h += &format!(
                "<tr><td>{}</td><td>{}</td><td class=\"n\">{}</td></tr>",
                esc(&u.last_name),
                esc(&u.first_name),
                u.tt_user_id
            );
        }
        h += "</table></div>";
    }

    h += &format!("<h2>Synced events ({})</h2>", events.len());
    h += &match campout_rate_cents {
        Some(c) => format!(
            "<p>Scouts who didn't pay the annual fee are billed {} per campout attended \
             (<code>campout_rate_cents</code> in catalog.yaml).</p>",
            shared::format_cents(c)
        ),
        None => "<p>No campout rate set: add <code>campout_rate_cents</code> to the <code>annual_fee</code> block \
                 in catalog.yaml.</p>"
            .to_string(),
    };
    if events.is_empty() {
        h += "<p>None yet.</p>";
    } else if events.iter().all(|s| s.youth_attended + s.adults_attended + s.unknown_attended == 0) {
        h += "<p class=\"alert\">No one is marked as attending any of these events. Check that attendance is \
              recorded in TroopTrack.</p>";
    }
    if !events.is_empty() {
        h += "<div class=\"scroll\"><table><tr><th>Date</th><th>Event</th><th>Type</th>\
              <th>Youth attended</th><th>Adults attended</th><th>Unclassified attended</th></tr>";
        for s in events {
            let e = &s.event;
            let unknown_cell = if s.unknown_attended > 0 {
                format!("<span class=\"alert\">{}</span>", s.unknown_attended)
            } else {
                "0".into()
            };
            h += &format!(
                "<tr><td>{}</td><td>{}</td><td>{}</td><td class=\"n\">{}</td>\
                 <td class=\"n\">{}</td><td class=\"n\">{unknown_cell}</td></tr>",
                e.activity_at.as_deref().map(|t| local_date(t, offset)).unwrap_or_default(),
                esc(&e.title),
                esc(&e.event_type),
                s.youth_attended,
                s.adults_attended,
            );
        }
        h += "</table></div>";
    }

    h += "<p><a href=\"/admin/members\">Members (active or inactive)</a> · <a href=\"/admin\">Back to admin</a></p>";
    h
}

// ---------------------------------------------------------------------------------------------
// Matching annual fee rows to TroopTrack members
// ---------------------------------------------------------------------------------------------

#[derive(Deserialize)]
struct MatchingQuery {
    year: Option<String>,
    notice: Option<String>,
}

#[derive(Deserialize)]
struct MatchingForm {
    action: String,
    year: String,
    fee_id: Option<i64>,
    tt_user_id: Option<String>,
}

/// The configured scouting year, else the newest with fee rows.
async fn default_fee_year(st: &AppState) -> String {
    if let Some(c) = &st.catalog.annual_fee {
        return c.scouting_year.clone();
    }
    st.db.call(|c| db::annual_fee_years(c)).await.ok().and_then(|y| y.into_iter().next()).unwrap_or_default()
}

fn matching_url(year: &str, notice: Option<&str>) -> String {
    match notice {
        Some(n) => format!("/admin/scout-matching?year={}&notice={}", query_escape(year), query_escape(n)),
        None => format!("/admin/scout-matching?year={}", query_escape(year)),
    }
}

/// The message for a `?notice=` code. Codes are fixed strings (plus a count), never free text.
fn matching_notice(code: &str) -> Option<(bool, String)> {
    let (kind, n) = code.split_once(':').unwrap_or((code, ""));
    let n: usize = n.parse().unwrap_or(0);
    Some(match kind {
        "exact" => (false, format!("Linked {n} exact name matches.")),
        "suggested" if n == 0 => (false, "No new likely matches found. Link the rest by hand.".to_string()),
        "suggested" => (false, format!("Found {n} likely matches. Accept or reject each one below.")),
        "no-suggestion" => (true, "That suggestion is gone; the page has been refreshed.".to_string()),
        "bad-link" => (true, "Pick a TroopTrack member to link.".to_string()),
        _ => return None,
    })
}

async fn matching_page(State(st): State<AppState>, jar: PrivateCookieJar, Query(q): Query<MatchingQuery>) -> Response {
    let Some(email) = current_admin(&st, &jar) else {
        return Redirect::to("/admin").into_response();
    };
    let year = match q.year.map(|y| y.trim().to_string()).filter(|y| !y.is_empty()) {
        Some(y) => y,
        None => default_fee_year(&st).await,
    };
    let y = year.clone();
    let loaded = st
        .db
        .call(move |c| {
            Ok((db::annual_fee_years(c)?, db::fee_match_rows(c, &y)?, db::matchable_members(c)?, db::inactive_member_ids(c)?))
        })
        .await;
    let (years, rows, members, inactive) = match loaded {
        Ok(r) => r,
        Err(e) => {
            tracing::error!("admin: loading scout matching failed: {e:#}");
            return page(axum::http::StatusCode::INTERNAL_SERVER_ERROR, "Could not load scout matching.");
        }
    };
    tracing::info!(email, year, rows = rows.len(), "admin viewed scout matching");
    let notice = q.notice.as_deref().and_then(matching_notice);
    private_page(
        "Match scouts to TroopTrack",
        &matching_html(&year, &years, &rows, &members, &inactive, notice),
    )
}

async fn matching_action(
    State(st): State<AppState>,
    jar: PrivateCookieJar,
    headers: HeaderMap,
    Form(form): Form<MatchingForm>,
) -> Response {
    let Some(email) = current_admin(&st, &jar) else {
        return Redirect::to("/admin").into_response();
    };
    if foreign_origin(&st, &headers) {
        tracing::warn!(email, "scout matching action rejected: foreign origin");
        return page(axum::http::StatusCode::FORBIDDEN, "Request refused.");
    }
    let year = form.year.trim().to_string();
    let now = db::ts((st.now)());
    let back = |notice: Option<&str>| Redirect::to(&matching_url(&year, notice)).into_response();
    let failed = |e: anyhow::Error| {
        tracing::error!(email, action = form.action, "scout matching action failed: {e:#}");
        page(axum::http::StatusCode::INTERNAL_SERVER_ERROR, "Could not save that change.")
    };

    match (form.action.as_str(), form.fee_id) {
        ("auto", _) => {
            let (y, by) = (year.clone(), email.clone());
            match st.db.call(move |c| db::auto_link_exact(c, &y, &by, &now)).await {
                Ok(n) => {
                    tracing::info!(email, year, linked = n, "scout matching: exact links");
                    back(Some(&format!("exact:{n}")))
                }
                Err(e) => failed(e),
            }
        }
        ("suggest", _) => {
            let y = year.clone();
            let stored = st
                .db
                .call(move |c| {
                    let (fees, roster, rejected) = (db::unlinked_fees(c, &y)?, db::matchable_members(c)?, db::rejected_pairs(c)?);
                    let suggestions = name_match::suggest(&fees, &roster, &rejected);
                    Ok((fees.len(), db::store_suggestions(c, &suggestions, &now)?))
                })
                .await;
            match stored {
                Ok((asked, n)) => {
                    tracing::info!(email, year, asked, stored = n, "scout matching: suggestions");
                    back(Some(&format!("suggested:{n}")))
                }
                Err(e) => failed(e),
            }
        }
        ("accept", Some(fee_id)) => {
            let by = email.clone();
            match st.db.call(move |c| db::accept_suggestion(c, fee_id, &by, &now)).await {
                Ok(true) => back(None),
                Ok(false) => back(Some("no-suggestion")),
                Err(e) => failed(e),
            }
        }
        ("reject", Some(fee_id)) => {
            let by = email.clone();
            match st.db.call(move |c| db::reject_suggestion(c, fee_id, &by, &now)).await {
                Ok(()) => back(None),
                Err(e) => failed(e),
            }
        }
        ("link", Some(fee_id)) => {
            let Some(user) = form.tt_user_id.as_deref().and_then(|u| u.trim().parse::<i64>().ok()) else {
                return back(Some("bad-link"));
            };
            let by = email.clone();
            match st.db.call(move |c| db::link_manual(c, fee_id, user, &by, &now)).await {
                Ok(true) => back(None),
                Ok(false) => back(Some("bad-link")),
                Err(e) => failed(e),
            }
        }
        ("unlink", Some(fee_id)) => match st.db.call(move |c| db::unlink(c, fee_id)).await {
            Ok(()) => back(None),
            Err(e) => failed(e),
        },
        _ => page(axum::http::StatusCode::BAD_REQUEST, "Unknown action."),
    }
}

fn matching_html(
    year: &str,
    years: &[String],
    rows: &[db::FeeMatchRow],
    members: &[db::TtUser],
    inactive: &std::collections::HashSet<i64>,
    notice: Option<(bool, String)>,
) -> String {
    let esc = |s: &str| html_escape(s);
    let full = |u: &db::TtUser| format!("{} {}", u.first_name, u.last_name);
    let hidden = |action: &str, fee_id: Option<i64>| {
        format!(
            "<input type=\"hidden\" name=\"action\" value=\"{action}\"><input type=\"hidden\" name=\"year\" value=\"{}\">{}",
            esc(year),
            fee_id.map(|id| format!("<input type=\"hidden\" name=\"fee_id\" value=\"{id}\">")).unwrap_or_default()
        )
    };
    let button = |action: &str, fee_id: Option<i64>, label: &str| {
        format!(
            "<form method=\"post\" action=\"/admin/scout-matching\" style=\"display:inline\">{}<button type=\"submit\">{label}</button></form>",
            hidden(action, fee_id)
        )
    };

    let mut h = format!("<h1>Match scouts to TroopTrack {}</h1>", esc(year));
    if years.len() > 1 {
        let links: Vec<String> = years
            .iter()
            .map(|y| {
                if y == year {
                    format!("<strong>{}</strong>", esc(y))
                } else {
                    format!("<a href=\"{}\">{}</a>", matching_url(y, None), esc(y))
                }
            })
            .collect();
        h += &format!("<p>Scouting years: {}</p>", links.join(" · "));
    }
    if let Some((is_error, msg)) = notice {
        h += &format!("<p{}>{}</p>", if is_error { " class=\"alert\"" } else { "" }, esc(&msg));
    }
    h += "<p>Each annual fee payment names a scout the way the parent typed it. Link each one to the scout's \
          TroopTrack record so campout attendance can be checked against who paid.</p>";

    let unlinked: Vec<&db::FeeMatchRow> = rows.iter().filter(|r| r.link.is_none()).collect();
    let linked: Vec<&db::FeeMatchRow> = rows.iter().filter(|r| r.link.is_some()).collect();
    let pending = unlinked.iter().filter(|r| r.suggestion.is_some()).count();
    h += &format!(
        "<table><tr><th>Payments (scouts)</th><td class=\"n\">{}</td></tr>\
         <tr><th>Linked</th><td class=\"n\">{}</td></tr>\
         <tr><th>Waiting for a match</th><td class=\"n\">{}</td></tr>\
         <tr><th>Suggestions to review</th><td class=\"n\">{pending}</td></tr></table>",
        rows.len(),
        linked.len(),
        unlinked.len(),
    );

    if members.is_empty() {
        h += "<p class=\"alert\">No TroopTrack scouts on file. <a href=\"/admin/trooptrack\">Sync from TroopTrack</a> first.</p>";
    } else if !unlinked.is_empty() {
        h += "<p>";
        h += &button("auto", None, "Link exact name matches");
        h += " ";
        h += &button("suggest", None, "Suggest likely matches");
        h += "<br><small>Suggestions compare names on this server, allowing for nicknames (Bobby for Robert), \
              short forms and typos. Nothing is linked until you accept it.</small>";
        h += "</p>";
    }

    let options: String = members
        .iter()
        .map(|m| {
            let note = match (m.kind == db::MemberKind::Unknown, inactive.contains(&m.tt_user_id)) {
                (true, true) => " (unclassified, inactive)",
                (true, false) => " (unclassified)",
                (false, true) => " (inactive)",
                (false, false) => "",
            };
            format!("<option value=\"{}\">{}, {}{note}</option>", m.tt_user_id, esc(&m.last_name), esc(&m.first_name))
        })
        .collect();

    h += &format!("<h2>Waiting for a match ({})</h2>", unlinked.len());
    if unlinked.is_empty() {
        h += "<p>Every payment is linked.</p>";
    } else {
        h += "<div class=\"scroll\"><table><tr><th>Scout as typed</th><th>Payer</th><th>Suggestion</th><th>Link by hand</th></tr>";
        for r in &unlinked {
            let f = &r.fee;
            let suggestion = match &r.suggestion {
                Some((s, u)) => format!(
                    "<strong>{}</strong> <small>({} confidence: {})</small><br>{} {}",
                    esc(&full(u)),
                    esc(&s.confidence),
                    esc(&s.reason),
                    button("accept", Some(f.annual_fee_id), "Accept"),
                    button("reject", Some(f.annual_fee_id), "Reject"),
                ),
                None => String::new(),
            };
            let manual = if members.is_empty() {
                String::new()
            } else {
                format!(
                    "<form method=\"post\" action=\"/admin/scout-matching\">{}<select name=\"tt_user_id\" required>\
                     <option value=\"\">Choose…</option>{options}</select> <button type=\"submit\">Link</button></form>",
                    hidden("link", Some(f.annual_fee_id))
                )
            };
            h += &format!(
                "<tr><td>{} {}</td><td>{}</td><td>{suggestion}</td><td>{manual}</td></tr>",
                esc(&f.scout_first_name),
                esc(&f.scout_last_name),
                esc(&f.payer_name),
            );
        }
        h += "</table></div>";
    }

    h += &format!("<h2>Linked ({})</h2>", linked.len());
    if !linked.is_empty() {
        h += "<div class=\"scroll\"><table><tr><th>Scout as typed</th><th>TroopTrack scout</th><th>How</th><th></th></tr>";
        for r in &linked {
            let (u, method) = r.link.as_ref().expect("filtered to linked");
            let how = match method.as_str() {
                "exact" => "exact name",
                "suggested" => "accepted suggestion",
                _ => "by hand",
            };
            h += &format!(
                "<tr><td>{} {}</td><td>{}</td><td>{how}</td><td>{}</td></tr>",
                esc(&r.fee.scout_first_name),
                esc(&r.fee.scout_last_name),
                esc(&full(u)),
                button("unlink", Some(r.fee.annual_fee_id), "Unlink"),
            );
        }
        h += "</table></div>";
    }

    h += "<p><a href=\"/admin/trooptrack\">TroopTrack sync</a> · <a href=\"/admin\">Back to admin</a></p>";
    h
}

// ---- Members: the local active flag ----------------------------------------------------------

#[derive(Deserialize, Default)]
struct MembersQuery {
    /// youth (default), adult, unknown or all.
    kind: Option<String>,
    /// all (default), active or inactive.
    status: Option<String>,
    /// name (default) or last (most recent campout first).
    sort: Option<String>,
}

#[derive(Deserialize)]
struct MembersForm {
    tt_user_id: i64,
    active: String,
    #[serde(default)]
    kind: String,
    #[serde(default)]
    status: String,
    #[serde(default)]
    sort: String,
}

/// The filter values, each limited to the known choices.
fn members_filters(kind: Option<&str>, status: Option<&str>, sort: Option<&str>) -> (&'static str, &'static str, &'static str) {
    let kind = match kind {
        Some("adult") => "adult",
        Some("unknown") => "unknown",
        Some("all") => "all",
        _ => "youth",
    };
    let status = match status {
        Some("active") => "active",
        Some("inactive") => "inactive",
        _ => "all",
    };
    let sort = if sort == Some("last") { "last" } else { "name" };
    (kind, status, sort)
}

fn members_url(kind: &str, status: &str, sort: &str) -> String {
    format!("/admin/members?kind={kind}&status={status}&sort={sort}")
}

async fn members_page(State(st): State<AppState>, jar: PrivateCookieJar, Query(q): Query<MembersQuery>) -> Response {
    let Some(email) = current_admin(&st, &jar) else {
        return Redirect::to("/admin").into_response();
    };
    let filters = members_filters(q.kind.as_deref(), q.status.as_deref(), q.sort.as_deref());
    let members = match st.db.call(|c| db::list_members(c)).await {
        Ok(m) => m,
        Err(e) => {
            tracing::error!("admin: loading members failed: {e:#}");
            return page(axum::http::StatusCode::INTERNAL_SERVER_ERROR, "Could not load members.");
        }
    };
    tracing::info!(email, "admin viewed members");
    let offset = st.catalog.annual_fee.as_ref().map(|c| *c.closes_at.offset()).unwrap_or(*st.catalog.closes_at.offset());
    private_page("TroopTrack members", &members_html(&members, filters, offset))
}

async fn members_action(
    State(st): State<AppState>,
    jar: PrivateCookieJar,
    headers: HeaderMap,
    Form(form): Form<MembersForm>,
) -> Response {
    let Some(email) = current_admin(&st, &jar) else {
        return Redirect::to("/admin").into_response();
    };
    if foreign_origin(&st, &headers) {
        tracing::warn!(email, "members action rejected: foreign origin");
        return page(axum::http::StatusCode::FORBIDDEN, "Request refused.");
    }
    let active = match form.active.as_str() {
        "1" => true,
        "0" => false,
        _ => return page(axum::http::StatusCode::BAD_REQUEST, "Unknown action."),
    };
    let (kind, status, sort) = members_filters(Some(&form.kind), Some(&form.status), Some(&form.sort));
    let (id, by, now) = (form.tt_user_id, email.clone(), db::ts((st.now)()));
    match st.db.call(move |c| db::set_member_active(c, id, active, &by, &now)).await {
        Ok(true) => {
            tracing::info!(email, tt_user_id = id, active, "member active flag set");
            Redirect::to(&format!("{}#m{id}", members_url(kind, status, sort))).into_response()
        }
        Ok(false) => page(axum::http::StatusCode::NOT_FOUND, "No such member."),
        Err(e) => {
            tracing::error!(email, "setting member active failed: {e:#}");
            page(axum::http::StatusCode::INTERNAL_SERVER_ERROR, "Could not save that change.")
        }
    }
}

fn members_html(members: &[db::MemberRow], (kind, status, sort): (&str, &str, &str), offset: FixedOffset) -> String {
    let esc = |s: &str| html_escape(s);
    let kind_label = |k: db::MemberKind| match k {
        db::MemberKind::Youth => "youth",
        db::MemberKind::Adult => "adult",
        db::MemberKind::Unknown => "unclassified",
    };
    let of_kind: Vec<&db::MemberRow> =
        members.iter().filter(|m| kind == "all" || m.user.kind.as_str() == kind).collect();
    let active_n = of_kind.iter().filter(|m| m.active).count();
    let mut shown: Vec<&db::MemberRow> = of_kind
        .iter()
        .copied()
        .filter(|m| match status {
            "active" => m.active,
            "inactive" => !m.active,
            _ => true,
        })
        .collect();
    if sort == "last" {
        // Most recent campout first; never attended last, by name (the list's order).
        shown.sort_by(|a, b| b.last_attended.cmp(&a.last_attended));
    }

    let select = |name: &str, current: &str, opts: &[(&str, &str)]| {
        let o: String = opts
            .iter()
            .map(|(v, l)| format!("<option value=\"{v}\"{}>{l}</option>", if *v == current { " selected" } else { "" }))
            .collect();
        format!("<select name=\"{name}\">{o}</select>")
    };
    let mut h = String::from("<h1>TroopTrack members</h1>");
    h += "<p>Active is kept here only (TroopTrack has no such field) and a sync never changes it. Mark \
          members inactive when they've stopped coming; it's for sorting and filtering, and doesn't \
          stop anything.</p>";
    if members.is_empty() {
        h += "<p class=\"alert\">No TroopTrack members on file. <a href=\"/admin/trooptrack\">Sync from TroopTrack</a> first.</p>";
        h += "<p><a href=\"/admin\">Back to admin</a></p>";
        return h;
    }
    h += &format!(
        "<form method=\"get\" action=\"/admin/members\">{} {} {} <button type=\"submit\">Show</button></form>",
        select("kind", kind, &[("youth", "Youth"), ("adult", "Adults"), ("unknown", "Unclassified"), ("all", "Everyone")]),
        select("status", status, &[("all", "active and inactive"), ("active", "active only"), ("inactive", "inactive only")]),
        select("sort", sort, &[("name", "by name"), ("last", "by last campout")]),
    );
    h += &format!(
        "<p>{} members: {active_n} active, {} inactive. Showing {}.</p>",
        of_kind.len(),
        of_kind.len() - active_n,
        shown.len()
    );
    if shown.is_empty() {
        h += "<p><a href=\"/admin\">Back to admin</a></p>";
        return h;
    }
    h += "<div class=\"scroll\"><table><tr><th>Name</th><th>Kind</th><th>Campouts attended</th><th>Last campout</th>\
          <th>Status</th><th></th></tr>";
    for m in shown {
        let u = &m.user;
        let (state, button, to) = if m.active { ("active", "Mark inactive", "0") } else { ("inactive", "Mark active", "1") };
        let state = match &m.active_set {
            Some((by, at)) => format!("<span title=\"set by {} on {}\">{state}</span>", esc(by), local_date(at, offset)),
            None => state.to_string(),
        };
        h += &format!(
            "<tr id=\"m{id}\"{dim}><td>{} {}</td><td>{}</td><td class=\"n\">{}</td><td>{}</td><td>{state}</td>\
             <td><form method=\"post\" action=\"/admin/members\" style=\"display:inline\">\
             <input type=\"hidden\" name=\"tt_user_id\" value=\"{id}\"><input type=\"hidden\" name=\"active\" value=\"{to}\">\
             <input type=\"hidden\" name=\"kind\" value=\"{kind}\"><input type=\"hidden\" name=\"status\" value=\"{status}\">\
             <input type=\"hidden\" name=\"sort\" value=\"{sort}\"><button type=\"submit\">{button}</button></form></td></tr>",
            esc(&u.first_name),
            esc(&u.last_name),
            kind_label(u.kind),
            m.attended,
            m.last_attended.as_deref().map(|t| local_date(t, offset)).unwrap_or_default(),
            id = u.tt_user_id,
            dim = if m.active { "" } else { " style=\"color:#777\"" },
        );
    }
    h += "</table></div>";
    h += "<p><a href=\"/admin/trooptrack\">TroopTrack sync</a> · <a href=\"/admin\">Back to admin</a></p>";
    h
}

// ---- Campout invoices ------------------------------------------------------------------------

#[derive(Deserialize, Default)]
struct InvoicesQuery {
    year: Option<String>,
    /// due (default): scouts with a campout not yet invoiced; all: everyone billable.
    show: Option<String>,
    notice: Option<String>,
}

/// Longest invoice number accepted.
const MAX_INVOICE_NUMBER: usize = 40;

fn invoices_url(year: &str, show: &str, notice: Option<&str>) -> String {
    let mut u = format!("/admin/invoices?year={}&show={show}", query_escape(year));
    if let Some(n) = notice {
        u += &format!("&notice={}", query_escape(n));
    }
    u
}

fn invoices_notice(code: &str) -> Option<(bool, String)> {
    let (kind, n) = code.split_once(':').unwrap_or((code, ""));
    let n: usize = n.parse().unwrap_or(0);
    Some(match kind {
        "recorded" => (false, format!("Recorded the invoice number for {n} campouts.")),
        "cleared" => (false, "Cleared the invoice number.".to_string()),
        "bad-number" => (true, format!("Enter an invoice number of 1-{MAX_INVOICE_NUMBER} characters.")),
        "none-selected" => (true, "Check at least one campout to record the invoice for.".to_string()),
        "not-found" => (true, "That invoice number was already gone; the page has been refreshed.".to_string()),
        _ => return None,
    })
}

/// The campout rate for `year`: the configured one, if `year` is the configured scouting year.
fn campout_rate(st: &AppState, year: &str) -> Option<i64> {
    st.catalog.annual_fee.as_ref().filter(|c| c.scouting_year == year).and_then(|c| c.campout_rate_cents)
}

async fn load_invoices(st: &AppState, year: &str) -> Result<Option<(Vec<db::BillableCampout>, i64, Vec<String>)>, anyhow::Error> {
    let Some((start, end)) = trooptrack::scouting_year_range(year) else {
        return Ok(None);
    };
    let (y, s, e) = (year.to_string(), start.to_string(), end.to_string());
    let r = st
        .db
        .call(move |c| Ok((db::billable_campouts(c, &y, &s, &e)?, db::unlinked_paid_fee_count(c, &y)?, db::annual_fee_years(c)?)))
        .await?;
    Ok(Some(r))
}

async fn invoices_page(State(st): State<AppState>, jar: PrivateCookieJar, Query(q): Query<InvoicesQuery>) -> Response {
    let Some(email) = current_admin(&st, &jar) else {
        return Redirect::to("/admin").into_response();
    };
    let year = match q.year.map(|y| y.trim().to_string()).filter(|y| !y.is_empty()) {
        Some(y) => y,
        None => default_fee_year(&st).await,
    };
    let show = if q.show.as_deref() == Some("all") { "all" } else { "due" };
    let (rows, unlinked, years) = match load_invoices(&st, &year).await {
        Ok(Some(r)) => r,
        Ok(None) => {
            return page(
                axum::http::StatusCode::BAD_REQUEST,
                "The scouting year should start with its first year, like 2026-2027.",
            )
        }
        Err(e) => {
            tracing::error!("admin: loading campout invoices failed: {e:#}");
            return page(axum::http::StatusCode::INTERNAL_SERVER_ERROR, "Could not load the invoice report.");
        }
    };
    tracing::info!(email, year, rows = rows.len(), "admin viewed campout invoices");
    let offset = st.catalog.annual_fee.as_ref().map(|c| *c.closes_at.offset()).unwrap_or(*st.catalog.closes_at.offset());
    let notice = q.notice.as_deref().and_then(invoices_notice);
    private_page(
        "Campout invoices",
        &invoices_html(&year, &years, show, &rows, unlinked, campout_rate(&st, &year), notice, offset),
    )
}

async fn invoices_action(
    State(st): State<AppState>,
    jar: PrivateCookieJar,
    headers: HeaderMap,
    Form(form): Form<std::collections::HashMap<String, String>>,
) -> Response {
    let Some(email) = current_admin(&st, &jar) else {
        return Redirect::to("/admin").into_response();
    };
    if foreign_origin(&st, &headers) {
        tracing::warn!(email, "invoice action rejected: foreign origin");
        return page(axum::http::StatusCode::FORBIDDEN, "Request refused.");
    }
    let field = |k: &str| form.get(k).map(|v| v.trim()).unwrap_or("");
    let year = field("year").to_string();
    let show = if field("show") == "all" { "all" } else { "due" };
    let back = |notice: &str| Redirect::to(&invoices_url(&year, show, Some(notice))).into_response();
    let Ok(user) = field("tt_user_id").parse::<i64>() else {
        return page(axum::http::StatusCode::BAD_REQUEST, "Unknown action.");
    };
    let now = db::ts((st.now)());
    let failed = |e: anyhow::Error| {
        tracing::error!(email, "invoice action failed: {e:#}");
        page(axum::http::StatusCode::INTERNAL_SERVER_ERROR, "Could not save that change.")
    };
    match field("action") {
        "record" => {
            let number = field("invoice_number").to_string();
            if number.is_empty() || number.chars().count() > MAX_INVOICE_NUMBER || number.chars().any(char::is_control) {
                return back("bad-number");
            }
            let events: Vec<i64> = form
                .iter()
                .filter(|(_, v)| !v.is_empty())
                .filter_map(|(k, _)| k.strip_prefix("ev_")?.parse().ok())
                .collect();
            if events.is_empty() {
                return back("none-selected");
            }
            let (rate, by) = (campout_rate(&st, &year), email.clone());
            let n = number.clone();
            match st.db.call(move |c| db::record_campout_invoice(c, user, &events, &n, rate, &by, &now)).await {
                Ok(count) => {
                    tracing::info!(email, tt_user_id = user, invoice = number, campouts = count, "campout invoice recorded");
                    back(&format!("recorded:{count}"))
                }
                Err(e) => failed(e),
            }
        }
        "clear" => {
            let Ok(event) = field("event_id").parse::<i64>() else {
                return page(axum::http::StatusCode::BAD_REQUEST, "Unknown action.");
            };
            match st.db.call(move |c| db::clear_campout_invoice(c, user, event)).await {
                Ok(true) => {
                    tracing::info!(email, tt_user_id = user, tt_event_id = event, "campout invoice cleared");
                    back("cleared")
                }
                Ok(false) => back("not-found"),
                Err(e) => failed(e),
            }
        }
        _ => page(axum::http::StatusCode::BAD_REQUEST, "Unknown action."),
    }
}

async fn invoices_csv(State(st): State<AppState>, jar: PrivateCookieJar, Query(q): Query<InvoicesQuery>) -> Response {
    let Some(email) = current_admin(&st, &jar) else {
        return Redirect::to("/admin").into_response();
    };
    let year = match q.year.map(|y| y.trim().to_string()).filter(|y| !y.is_empty()) {
        Some(y) => y,
        None => default_fee_year(&st).await,
    };
    let rows = match load_invoices(&st, &year).await {
        Ok(Some((rows, _, _))) => rows,
        Ok(None) => return page(axum::http::StatusCode::BAD_REQUEST, "Unknown scouting year."),
        Err(e) => {
            tracing::error!("admin export: loading campout invoices failed: {e:#}");
            return page(axum::http::StatusCode::INTERNAL_SERVER_ERROR, "Could not load the invoice report.");
        }
    };
    let mut buf: Vec<u8> = Vec::new();
    if let Err(e) = export::write_campout_invoices_csv(&rows, campout_rate(&st, &year), &mut buf) {
        tracing::error!("admin export: writing campout invoices CSV failed: {e:#}");
        return page(axum::http::StatusCode::INTERNAL_SERVER_ERROR, "Could not build CSV.");
    }
    tracing::info!(email, year, row_count = rows.len(), "admin exported campout invoices CSV");
    let label: String = year.chars().map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '_' }).collect();
    (
        [
            (axum::http::header::CONTENT_TYPE, "text/csv; charset=utf-8".to_string()),
            (axum::http::header::CONTENT_DISPOSITION, format!("attachment; filename=\"campout-invoices-{label}.csv\"")),
            (axum::http::header::CACHE_CONTROL, "no-store".to_string()),
        ],
        buf,
    )
        .into_response()
}

#[allow(clippy::too_many_arguments)]
fn invoices_html(
    year: &str,
    years: &[String],
    show: &str,
    rows: &[db::BillableCampout],
    unlinked: i64,
    rate: Option<i64>,
    notice: Option<(bool, String)>,
    offset: FixedOffset,
) -> String {
    let esc = |s: &str| html_escape(s);
    let money = |c: Option<i64>| c.map(shared::format_cents).unwrap_or_default();
    let mut h = format!("<h1>Campout invoices {}</h1>", esc(year));
    if years.len() > 1 {
        let links: Vec<String> = years
            .iter()
            .map(|y| if y == year { format!("<strong>{}</strong>", esc(y)) } else { format!("<a href=\"{}\">{}</a>", invoices_url(y, show, None), esc(y)) })
            .collect();
        h += &format!("<p>Scouting years: {}</p>", links.join(" · "));
    }
    if let Some((is_error, msg)) = notice {
        h += &format!("<p{}>{}</p>", if is_error { " class=\"alert\"" } else { "" }, esc(&msg));
    }
    h += "<p>Youth members who attended a synced campout this scouting year (August 1 to July 31) and \
          have no paid annual fee linked to them. Record the invoice number once you've sent the invoice.</p>";
    if unlinked > 0 {
        h += &format!(
            "<p class=\"alert\">{unlinked} paid annual fee payments for {} aren't linked to a TroopTrack scout yet, so \
             those scouts may show up here as unpaid. <a href=\"{}\">Link them first</a>.</p>",
            esc(year),
            matching_url(year, None)
        );
    }
    match rate {
        Some(c) => h += &format!("<p>Rate: {} per campout (<code>campout_rate_cents</code> in catalog.yaml).</p>", shared::format_cents(c)),
        None => {
            h += "<p class=\"alert\">No campout rate for this year: set <code>campout_rate_cents</code> in the \
                  <code>annual_fee</code> block of catalog.yaml. Amounts are left blank.</p>"
        }
    }

    // Group by scout (rows come sorted by scout).
    let mut scouts: Vec<Vec<&db::BillableCampout>> = Vec::new();
    for r in rows {
        match scouts.last_mut() {
            Some(g) if g[0].scout.tt_user_id == r.scout.tt_user_id => g.push(r),
            _ => scouts.push(vec![r]),
        }
    }
    let open = rows.iter().filter(|r| r.invoice.is_none()).count();
    let due_scouts = scouts.iter().filter(|g| g.iter().any(|r| r.invoice.is_none())).count();
    h += &format!(
        "<table><tr><th>Scouts who camped without the annual fee</th><td class=\"n\">{}</td></tr>\
         <tr><th>Campouts attended</th><td class=\"n\">{}</td></tr>\
         <tr><th>Not yet invoiced</th><td class=\"n\">{open} campouts, {due_scouts} scouts</td></tr>{}</table>",
        scouts.len(),
        rows.len(),
        rate.map(|c| format!("<tr><th>Amount not yet invoiced</th><td class=\"n\">{}</td></tr>", shared::format_cents(c * open as i64)))
            .unwrap_or_default(),
    );
    h += &format!(
        "<p>{} · <a href=\"/admin/invoices.csv?year={}\">Download CSV</a></p>",
        if show == "all" {
            format!("Showing everyone. <a href=\"{}\">Show only scouts with campouts to invoice</a>", invoices_url(year, "due", None))
        } else {
            format!("Showing scouts with campouts to invoice. <a href=\"{}\">Show everyone</a>", invoices_url(year, "all", None))
        },
        query_escape(year),
    );

    let shown: Vec<&Vec<&db::BillableCampout>> =
        scouts.iter().filter(|g| show == "all" || g.iter().any(|r| r.invoice.is_none())).collect();
    if shown.is_empty() {
        h += if rows.is_empty() {
            "<p>No one to bill. If that's unexpected, <a href=\"/admin/trooptrack\">sync from TroopTrack</a>.</p>"
        } else {
            "<p>Every campout has an invoice number.</p>"
        };
    } else {
        let hidden = |name: &str, value: &str| format!("<input type=\"hidden\" name=\"{name}\" value=\"{}\">", esc(value));
        h += "<div class=\"scroll\"><table><tr><th>Scout</th><th>Date</th><th>Campout</th><th>Amount</th><th>Invoice</th></tr>";
        for g in shown {
            let s = &g[0];
            let uid = s.scout.tt_user_id;
            let mut labels = Vec::new();
            if !s.active {
                labels.push("inactive");
            }
            if s.fee_in_review {
                labels.push("annual fee needs review");
            }
            let labels = if labels.is_empty() { String::new() } else { format!("<br><small>({})</small>", labels.join(", ")) };
            let record_form = if g.iter().any(|r| r.invoice.is_none()) {
                format!(
                    "<form id=\"inv-{uid}\" method=\"post\" action=\"/admin/invoices\">{}{}{}{}\
                     <input name=\"invoice_number\" required maxlength=\"{MAX_INVOICE_NUMBER}\" size=\"10\" placeholder=\"Invoice #\"> \
                     <button type=\"submit\">Record for checked</button></form>",
                    hidden("action", "record"),
                    hidden("year", year),
                    hidden("show", show),
                    hidden("tt_user_id", &uid.to_string()),
                )
            } else {
                String::new()
            };
            for (i, r) in g.iter().enumerate() {
                let scout_cell = if i == 0 {
                    format!(
                        "<td rowspan=\"{}\"><strong>{} {}</strong>{labels}{record_form}</td>",
                        g.len(),
                        esc(&s.scout.first_name),
                        esc(&s.scout.last_name)
                    )
                } else {
                    String::new()
                };
                let (amount, invoice) = match &r.invoice {
                    Some(inv) => (
                        money(inv.amount_cents.or(rate)),
                        format!(
                            "<span title=\"recorded by {} on {}\">{}</span> \
                             <form method=\"post\" action=\"/admin/invoices\" style=\"display:inline\">{}{}{}{}{}\
                             <button type=\"submit\">Clear</button></form>",
                            esc(&inv.recorded_by),
                            local_date(&inv.recorded_at, offset),
                            esc(&inv.invoice_number),
                            hidden("action", "clear"),
                            hidden("year", year),
                            hidden("show", show),
                            hidden("tt_user_id", &uid.to_string()),
                            hidden("event_id", &r.tt_event_id.to_string()),
                        ),
                    ),
                    None => (
                        money(rate),
                        format!(
                            "<label><input type=\"checkbox\" form=\"inv-{uid}\" name=\"ev_{}\" value=\"1\" checked> not invoiced</label>",
                            r.tt_event_id
                        ),
                    ),
                };
                h += &format!(
                    "<tr>{scout_cell}<td>{}</td><td>{}</td><td class=\"n\">{amount}</td><td>{invoice}</td></tr>",
                    r.activity_at.as_deref().map(|t| local_date(t, offset)).unwrap_or_default(),
                    esc(&r.title),
                );
            }
        }
        h += "</table></div>";
    }
    h += "<p><a href=\"/admin/members\">Members</a> · <a href=\"/admin/trooptrack\">TroopTrack sync</a> · \
          <a href=\"/admin\">Back to admin</a></p>";
    h
}
