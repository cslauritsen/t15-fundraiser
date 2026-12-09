//! `/admin/qbo-customers` and `/admin/qbo-products`: upload the QuickBooks customer and product
//! exports, show what changed, and list the current snapshot.
//! See prompts/qbo_invoice_import.prompt.md sections 5 and 7a.
//!
//!   GET  /admin/qbo-customers  -> snapshot age, latest upload summary, linked customers that have
//!                                 vanished (with proposed renames), searchable list (`?q=`).
//!   POST /admin/qbo-customers  -> multipart upload (`file`, .xlsx or .csv, at most 5 MB).
//!   GET/POST /admin/qbo-products -> the same for the product/service list.
//!
//! Uploads are parsed in memory and stored only as rows; the file itself is never written to disk
//! and its contents are never logged (only counts and the sha256). A rename proposal is only
//! shown: nothing here changes a household's customer link.

use crate::admin::{foreign_origin, html_escape, page, private_page};
use crate::db::{self, QboCustomer, QboProduct, StoredUpload, UploadRecord};
use crate::qbo_report::{self, ReportError};
use crate::{AppState, auth::AdminSession};
use axum::{
    Router,
    extract::{DefaultBodyLimit, Multipart, Query, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Redirect, Response},
    routing::get,
};
use chrono::{DateTime, Utc};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::collections::HashSet;

/// Largest accepted upload.
pub const MAX_UPLOAD_BYTES: usize = 5 * 1024 * 1024;
/// How many list rows a page shows.
const MAX_LIST_ROWS: usize = 500;
/// A rename is proposed for a name this close (see [`name_similarity`]).
const CLOSE_NAME: f64 = 0.9;
const MAX_PROPOSALS: usize = 3;

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/admin/qbo-customers", get(customers_page).post(customers_upload))
        .route("/admin/qbo-products", get(products_page).post(products_upload))
        // The multipart envelope adds a little to the file itself.
        .layer(DefaultBodyLimit::max(MAX_UPLOAD_BYTES + 64 * 1024))
}

#[derive(Deserialize)]
struct ListQuery {
    q: Option<String>,
    notice: Option<String>,
}

// ---- Rename proposals (pure) -------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq)]
pub enum RenameReason {
    /// The candidate lists this email address.
    SharedEmail(String),
    /// The names are alike once case, punctuation and word order are ignored.
    CloseName(f64),
}

impl RenameReason {
    pub fn describe(&self) -> String {
        match self {
            RenameReason::SharedEmail(e) => format!("shares the email address {e}"),
            RenameReason::CloseName(s) => format!("very close name ({:.0}% alike)", s * 100.0),
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct RenameProposal {
    /// The candidate's display name, verbatim.
    pub candidate: String,
    pub reason: RenameReason,
}

fn email_set(s: &str) -> Vec<String> {
    s.split(|c: char| c == ',' || c == ';' || c.is_whitespace())
        .map(|e| e.trim().to_lowercase())
        .filter(|e| e.contains('@'))
        .collect()
}

/// Case, punctuation and word order do not matter: `Smith, Pat (Alex)` equals `Pat Smith (Alex)`.
fn name_key(s: &str) -> String {
    let cleaned: String = s.chars().filter(|c| *c != '\'' && *c != '\u{2019}').collect::<String>().to_lowercase();
    let mut words: Vec<&str> = cleaned.split(|c: char| !c.is_alphanumeric()).filter(|w| !w.is_empty()).collect();
    words.sort_unstable();
    words.join(" ")
}

pub fn name_similarity(a: &str, b: &str) -> f64 {
    strsim::jaro_winkler(&name_key(a), &name_key(b))
}

/// Likely renames of a vanished customer: customers that share one of its email addresses
/// (`emails` is the text stored when it was linked plus its own email cell), then customers with a
/// very close name, best first, at most [`MAX_PROPOSALS`]. A proposal is advice only.
pub fn propose_renames(gone_name: &str, emails: &str, candidates: &[QboCustomer]) -> Vec<RenameProposal> {
    let mine: HashSet<String> = email_set(emails).into_iter().collect();
    let mut scored: Vec<(u8, f64, RenameProposal)> = Vec::new();
    for c in candidates.iter().filter(|c| c.display_name != gone_name) {
        if let Some(e) = email_set(&c.emails).into_iter().find(|e| mine.contains(e)) {
            scored.push((1, 1.0, RenameProposal { candidate: c.display_name.clone(), reason: RenameReason::SharedEmail(e) }));
            continue;
        }
        let s = name_similarity(gone_name, &c.display_name);
        if s >= CLOSE_NAME {
            scored.push((0, s, RenameProposal { candidate: c.display_name.clone(), reason: RenameReason::CloseName(s) }));
        }
    }
    scored.sort_by(|a, b| b.0.cmp(&a.0).then(b.1.total_cmp(&a.1)).then_with(|| a.2.candidate.cmp(&b.2.candidate)));
    scored.into_iter().take(MAX_PROPOSALS).map(|t| t.2).collect()
}

// ---- Shared page pieces ------------------------------------------------------------------------

fn age_days(uploaded_at: &str, now: DateTime<Utc>) -> Option<i64> {
    DateTime::parse_from_rfc3339(uploaded_at).ok().map(|t| (now - t.with_timezone(&Utc)).num_days().max(0))
}

fn age_text(days: i64) -> String {
    match days {
        0 => "today".into(),
        1 => "1 day ago".into(),
        n => format!("{n} days ago"),
    }
}

pub(crate) fn snapshot_line(what: &str, latest: Option<&StoredUpload>, now: DateTime<Utc>, warn_days: Option<i64>) -> String {
    let Some(u) = latest else {
        return format!("<p class=\"alert\">No {what} snapshot yet. Upload the export below.</p>");
    };
    let days = age_days(&u.record.uploaded_at, now);
    let age = days.map(age_text).unwrap_or_else(|| html_escape(&u.record.uploaded_at));
    let stale = matches!((days, warn_days), (Some(d), Some(w)) if d > w);
    let stamp = u.record.report_stamp.as_deref().map(|s| format!(", report stamped {}", html_escape(s))).unwrap_or_default();
    format!(
        "<p{cls}>Latest {what} snapshot: uploaded {age} by {by} ({rows} rows{stamp}).{warn}</p>",
        cls = if stale { " class=\"alert\"" } else { "" },
        by = html_escape(&u.record.uploaded_by),
        rows = u.row_count,
        warn = if stale { " It is older than the configured limit; upload a fresh export." } else { "" },
    )
}

fn upload_form(action: &str, what: &str, hint: &str) -> String {
    format!(
        "<h2>Upload {what}</h2><p>{hint} Accepts .xlsx or .csv, up to 5 MB. An upload replaces the view of what exists; \
         nothing is deleted.</p>\
         <form method=\"post\" action=\"{action}\" enctype=\"multipart/form-data\">\
         <input type=\"file\" name=\"file\" accept=\".xlsx,.csv\" required> <button class=\"btn-primary\" type=\"submit\">Upload</button></form>"
    )
}

fn search_form(action: &str, q: &str) -> String {
    format!(
        "<form method=\"get\" action=\"{action}\"><input type=\"search\" name=\"q\" value=\"{}\" placeholder=\"Search\"> \
         <button type=\"submit\">Search</button></form>",
        html_escape(q)
    )
}

fn notice_html(n: Option<(bool, String)>) -> String {
    match n {
        None => String::new(),
        Some((true, m)) => format!("<p class=\"alert\">{}</p>", html_escape(&m)),
        Some((false, m)) => format!("<p class=\"notice\"><strong>{}</strong></p>", html_escape(&m)),
    }
}

fn notice_for(code: &str, what: &str) -> Option<(bool, String)> {
    let mut parts = code.split(':');
    match (parts.next(), parts.next(), parts.next(), parts.next()) {
        (Some("uploaded"), Some(a), Some(g), Some(r)) => {
            let n = |s: &str| s.parse::<usize>().unwrap_or(0);
            let linked = match parts.next().map(n) {
                Some(p) if p > 0 => format!(" {p} household(s) waiting for a new customer are now linked to it."),
                _ => String::new(),
            };
            Some((false, format!("Uploaded: {} added, {} gone, {} returned ({what}).{linked}", n(a), n(g), n(r))))
        }
        _ => None,
    }
}

fn name_list(names: &[&str]) -> String {
    if names.is_empty() {
        return "<p>None.</p>".into();
    }
    let shown = names.iter().take(MAX_LIST_ROWS).map(|n| format!("<li>{}</li>", html_escape(n))).collect::<String>();
    let more = if names.len() > MAX_LIST_ROWS { format!("<p>...and {} more.</p>", names.len() - MAX_LIST_ROWS) } else { String::new() };
    format!("<ul>{shown}</ul>{more}")
}

/// Read the `file` field. Errors carry the status and message to show.
async fn read_upload(mut mp: Multipart) -> Result<Vec<u8>, (StatusCode, String)> {
    let too_large = || (StatusCode::PAYLOAD_TOO_LARGE, "That file is larger than 5 MB.".to_string());
    loop {
        match mp.next_field().await {
            Ok(Some(field)) if field.name() == Some("file") => {
                return match field.bytes().await {
                    Ok(b) if b.len() > MAX_UPLOAD_BYTES => Err(too_large()),
                    Ok(b) => Ok(b.to_vec()),
                    Err(e) if e.status() == StatusCode::PAYLOAD_TOO_LARGE => Err(too_large()),
                    Err(_) => Err((StatusCode::BAD_REQUEST, "The upload could not be read.".into())),
                };
            }
            Ok(Some(_)) => continue,
            Ok(None) => return Err((StatusCode::BAD_REQUEST, "Choose a file to upload.".into())),
            Err(e) if e.status() == StatusCode::PAYLOAD_TOO_LARGE => return Err(too_large()),
            Err(_) => return Err((StatusCode::BAD_REQUEST, "The upload could not be read.".into())),
        }
    }
}

/// Run a (CPU-heavy, possibly zip-inflating) report parser off the async worker threads.
async fn parse_off_thread<T: Send + 'static>(
    bytes: Vec<u8>,
    parse: fn(&[u8]) -> Result<T, ReportError>,
) -> Result<T, ReportError> {
    tokio::task::spawn_blocking(move || parse(&bytes))
        .await
        .unwrap_or_else(|_| Err(ReportError("The file could not be processed.".into())))
}

fn sha256_hex(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

fn snapshot_warn_days(st: &AppState) -> Option<i64> {
    st.catalog().qbo_invoices.as_ref().map(|q| q.snapshot_warn_days)
}

// ---- Customers ---------------------------------------------------------------------------------

struct CustomerData {
    latest: Option<StoredUpload>,
    customers: Vec<QboCustomer>,
    links: Vec<db::HouseholdCustomer>,
    households: Vec<db::HouseholdMembers>,
}

async fn load_customers(st: &AppState) -> anyhow::Result<CustomerData> {
    st.db
        .call(|c| {
            Ok(CustomerData {
                latest: db::latest_qbo_customer_upload(c)?,
                customers: db::list_qbo_customers(c)?,
                links: db::list_household_customers(c)?,
                households: db::list_households(c)?,
            })
        })
        .await
}

async fn customers_page(State(st): State<AppState>, AdminSession { email, .. }: AdminSession, Query(q): Query<ListQuery>) -> Response {
    render_customers(&st, &email, q.q.as_deref().unwrap_or(""), q.notice.as_deref().and_then(|n| notice_for(n, "customers")), StatusCode::OK).await
}

async fn render_customers(st: &AppState, email: &str, query: &str, notice: Option<(bool, String)>, status: StatusCode) -> Response {
    let d = match load_customers(st).await {
        Ok(d) => d,
        Err(e) => {
            tracing::error!(email, "admin: loading QBO customers failed: {e:#}");
            return page(StatusCode::INTERNAL_SERVER_ERROR, "Could not load the QuickBooks customers.");
        }
    };
    tracing::info!(email, customers = d.customers.len(), "admin viewed QBO customer snapshot");
    let html = customers_html(&d, query, notice, (st.now)(), snapshot_warn_days(st));
    let mut resp = private_page("QuickBooks customers", &html);
    *resp.status_mut() = status;
    resp
}

/// Linked households whose customer is no longer in the latest snapshot, with proposed renames.
fn broken_links_html(d: &CustomerData) -> String {
    let mut out = String::new();
    for link in d.links.iter().filter(|l| l.state == db::LinkState::Linked) {
        let Some(cust) = d.customers.iter().find(|c| c.display_name == link.display_name) else { continue };
        let Some(since) = cust.missing_since else { continue };
        // A rename shows up as a customer first seen in the upload that lost the old one, or later.
        let candidates: Vec<QboCustomer> =
            d.customers.iter().filter(|c| c.missing_since.is_none() && c.first_seen_upload >= since).cloned().collect();
        let proposals = propose_renames(&cust.display_name, &format!("{} {}", link.email_at_link, cust.emails), &candidates);
        let hh = d
            .households
            .iter()
            .find(|h| h.household.tt_household_id == link.tt_household_id)
            .map(|h| html_escape(&h.household.name))
            .unwrap_or_else(|| format!("household {}", link.tt_household_id));
        let advice = if proposals.is_empty() {
            "No likely rename among the new customers.".to_string()
        } else {
            let items: String = proposals
                .iter()
                .map(|p| format!("<li>{} <small>({})</small></li>", html_escape(&p.candidate), html_escape(&p.reason.describe())))
                .collect();
            format!("Possible rename, to confirm when you relink (nothing was changed):<ul>{items}</ul>")
        };
        out += &format!(
            "<tr><td>{hh}</td><td>{}</td><td>{advice}</td></tr>",
            html_escape(&cust.display_name)
        );
    }
    if out.is_empty() {
        return "<p>No linked customer is missing from the snapshot.</p>".into();
    }
    format!(
        "<div class=\"scroll\"><table><tr><th>Household</th><th>Linked customer (now missing)</th><th>Proposal</th></tr>{out}</table></div>"
    )
}

fn customers_html(d: &CustomerData, query: &str, notice: Option<(bool, String)>, now: DateTime<Utc>, warn: Option<i64>) -> String {
    let mut body = String::from("<p><a href=\"/admin\">Admin</a> | <a href=\"/admin/qbo-products\">Products</a></p><h1>QuickBooks customers</h1>");
    body += &notice_html(notice);
    body += &snapshot_line("customer", d.latest.as_ref(), now, warn);
    body += &upload_form(
        "/admin/qbo-customers",
        "a customer export",
        "In QuickBooks: Reports > Customer Contact List > Export to Excel. Upload a fresh export whenever customers are added, renamed or merged in QuickBooks.",
    );
    if let Some(latest) = &d.latest {
        let added: Vec<&str> = d.customers.iter().filter(|c| c.first_seen_upload == latest.id).map(|c| c.display_name.as_str()).collect();
        let gone: Vec<&str> = d.customers.iter().filter(|c| c.missing_since == Some(latest.id)).map(|c| c.display_name.as_str()).collect();
        body += &format!("<h2>Latest upload</h2><h3>Added ({})</h3>{}<h3>Gone ({})</h3>{}", added.len(), name_list(&added), gone.len(), name_list(&gone));
    }
    body += "<h2>Linked customers missing from the snapshot</h2>";
    body += &broken_links_html(d);
    body += &format!("<h2>Customers ({})</h2>", d.customers.len());
    body += &search_form("/admin/qbo-customers", query);
    let needle = query.trim().to_lowercase();
    let shared = |name: &str| d.links.iter().filter(|l| l.display_name == name).count();
    let matching: Vec<&QboCustomer> = d
        .customers
        .iter()
        .filter(|c| {
            needle.is_empty()
                || [&c.display_name, &c.emails, &c.full_name, &c.billing_address].iter().any(|f| f.to_lowercase().contains(&needle))
        })
        .collect();
    let mut rows = String::new();
    for c in matching.iter().take(MAX_LIST_ROWS) {
        rows += &format!(
            "<tr><td>{}</td><td>{}</td><td>{}</td><td>{}</td><td>{}</td></tr>",
            html_escape(&c.display_name),
            html_escape(&c.emails),
            html_escape(&c.full_name),
            if c.missing_since.is_some() { "missing" } else { "" },
            match shared(&c.display_name) {
                0 => String::new(),
                n => format!("{n} household(s)"),
            },
        );
    }
    body += &format!(
        "<p>{} shown{}.</p><div class=\"scroll\"><table><tr><th>Customer</th><th>Email</th><th>Full name</th><th>Status</th><th>Linked</th></tr>{rows}</table></div>",
        matching.len().min(MAX_LIST_ROWS),
        if matching.len() > MAX_LIST_ROWS { format!(" of {}; narrow the search", matching.len()) } else { String::new() },
    );
    body
}

fn rejected(e: &ReportError) -> (StatusCode, String) {
    (StatusCode::BAD_REQUEST, format!("The file was not accepted: {e} Nothing was changed."))
}

async fn customers_upload(
    State(st): State<AppState>,
    AdminSession { email, .. }: AdminSession,
    headers: HeaderMap,
    multipart: Multipart,
) -> Response {
    if foreign_origin(&st, &headers) {
        tracing::warn!(email, "QBO customer upload rejected: foreign origin");
        return page(StatusCode::FORBIDDEN, "Request refused.");
    }
    let bytes = match read_upload(multipart).await {
        Ok(b) => b,
        Err((status, msg)) => {
            tracing::warn!(email, status = status.as_u16(), "QBO customer upload refused");
            return render_customers(&st, &email, "", Some((true, msg)), status).await;
        }
    };
    let sha = sha256_hex(&bytes);
    let (rows, stamp) = match parse_off_thread(bytes.clone(), qbo_report::parse_customers).await {
        Ok(r) => r,
        Err(e) => {
            // The message can quote a customer name, so it goes to the page, not the log.
            tracing::warn!(email, sha256 = sha, bytes = bytes.len(), "QBO customer upload rejected: unreadable or invalid");
            let (status, msg) = rejected(&e);
            return render_customers(&st, &email, "", Some((true, msg)), status).await;
        }
    };
    let rec = UploadRecord { uploaded_by: email.clone(), uploaded_at: db::ts((st.now)()), report_stamp: stamp, sha256: sha.clone() };
    let n = rows.len();
    // The one automatic link change: `new` households whose exact name now exists become `linked`.
    let saved = st
        .db
        .call(move |c| {
            let diff = db::upsert_qbo_customers(c, &rows, &rec)?;
            let promoted = db::promote_new_households(c)?;
            Ok((diff, promoted))
        })
        .await;
    match saved {
        Ok((diff, promoted)) => {
            tracing::info!(
                email, sha256 = sha, rows = n, added = diff.added.len(), gone = diff.gone.len(), returned = diff.returned.len(),
                promoted = promoted.len(), "QBO customer snapshot uploaded"
            );
            for hid in &promoted {
                tracing::info!(email, tt_household_id = hid, "new-customer household became linked after upload");
            }
            let promoted = if promoted.is_empty() { String::new() } else { format!(":{}", promoted.len()) };
            Redirect::to(&format!("/admin/qbo-customers?notice=uploaded:{}:{}:{}{promoted}", diff.added.len(), diff.gone.len(), diff.returned.len())).into_response()
        }
        Err(e) => {
            tracing::error!(email, "QBO customer snapshot save failed: {e:#}");
            page(StatusCode::INTERNAL_SERVER_ERROR, "Could not save the upload. Nothing was changed.")
        }
    }
}

// ---- Products ----------------------------------------------------------------------------------

struct ProductData {
    latest: Option<StoredUpload>,
    products: Vec<QboProduct>,
}

/// "40.00", "$1,040.5" -> cents; None for anything else.
pub fn price_cents(s: &str) -> Option<i64> {
    let t: String = s.chars().filter(|c| *c != '$' && *c != ',' && !c.is_whitespace()).collect();
    let v: f64 = t.parse().ok()?;
    v.is_finite().then(|| (v * 100.0).round() as i64)
}

fn money(cents: i64) -> String {
    format!("${}.{:02}", cents / 100, cents % 100)
}

async fn products_page(State(st): State<AppState>, AdminSession { email, .. }: AdminSession, Query(q): Query<ListQuery>) -> Response {
    render_products(&st, &email, q.q.as_deref().unwrap_or(""), q.notice.as_deref().and_then(|n| notice_for(n, "products")), StatusCode::OK).await
}

async fn render_products(st: &AppState, email: &str, query: &str, notice: Option<(bool, String)>, status: StatusCode) -> Response {
    let d = st
        .db
        .call(|c| Ok(ProductData { latest: db::latest_qbo_product_upload(c)?, products: db::list_qbo_products(c)? }))
        .await;
    let d = match d {
        Ok(d) => d,
        Err(e) => {
            tracing::error!(email, "admin: loading QBO products failed: {e:#}");
            return page(StatusCode::INTERNAL_SERVER_ERROR, "Could not load the QuickBooks products.");
        }
    };
    tracing::info!(email, products = d.products.len(), "admin viewed QBO product snapshot");
    let rate = st.catalog().annual_fee.as_ref().and_then(|a| a.campout_rate_cents);
    let html = products_html(&d, query, notice, (st.now)(), snapshot_warn_days(st), rate);
    let mut resp = private_page("QuickBooks products", &html);
    *resp.status_mut() = status;
    resp
}

fn products_html(d: &ProductData, query: &str, notice: Option<(bool, String)>, now: DateTime<Utc>, warn: Option<i64>, rate: Option<i64>) -> String {
    let mut body = String::from("<p><a href=\"/admin\">Admin</a> | <a href=\"/admin/qbo-customers\">Customers</a></p><h1>QuickBooks products</h1>");
    body += &notice_html(notice);
    body += &snapshot_line("product", d.latest.as_ref(), now, warn);
    body += &upload_form(
        "/admin/qbo-products",
        "a product list",
        "In QuickBooks: Sales > Products and services > export, or the Product/Service List report. Create a campout's product in QuickBooks first, then upload a fresh list.",
    );
    if let Some(latest) = &d.latest {
        let added: Vec<&str> = d.products.iter().filter(|p| p.first_seen_upload == latest.id).map(|p| p.full_name.as_str()).collect();
        let gone: Vec<&str> = d.products.iter().filter(|p| p.missing_since == Some(latest.id)).map(|p| p.full_name.as_str()).collect();
        body += &format!("<h2>Latest upload</h2><h3>Added ({})</h3>{}<h3>Gone ({})</h3>{}", added.len(), name_list(&added), gone.len(), name_list(&gone));
    }
    let differs = |p: &QboProduct| match (rate, p.sales_price.as_deref().and_then(price_cents)) {
        (Some(r), Some(c)) => c != r,
        _ => false,
    };
    if let Some(r) = rate {
        let n = d.products.iter().filter(|p| p.missing_since.is_none() && differs(p)).count();
        body += &format!(
            "<p>The billed amount is always the configured campout rate, {}. {n} products have a different Sales price (marked below); \
             that price is not used.</p>",
            money(r)
        );
    }
    body += &format!("<h2>Products ({})</h2>", d.products.len());
    body += &search_form("/admin/qbo-products", query);
    let needle = query.trim().to_lowercase();
    let matching: Vec<&QboProduct> = d
        .products
        .iter()
        .filter(|p| needle.is_empty() || p.full_name.to_lowercase().contains(&needle) || p.description.to_lowercase().contains(&needle))
        .collect();
    let mut rows = String::new();
    for p in matching.iter().take(MAX_LIST_ROWS) {
        let mut flags = Vec::new();
        if p.missing_since.is_some() {
            flags.push("missing");
        }
        if p.full_name.contains(':') {
            flags.push("name contains a colon (category:item)");
        }
        if p.full_name != p.full_name.trim() {
            flags.push("name has surrounding spaces");
        }
        let price = p.sales_price.as_deref().map(|s| {
            format!("{}{}", html_escape(s), if differs(p) { " <span class=\"dup\">(differs from campout rate)</span>" } else { "" })
        });
        rows += &format!(
            "<tr><td>{}</td><td>{}</td><td>{}</td><td class=\"n\">{}</td><td>{}</td></tr>",
            html_escape(&p.full_name),
            html_escape(&p.product_type),
            html_escape(&p.description).replace('\n', "<br>"),
            price.unwrap_or_default(),
            flags.join("; "),
        );
    }
    body += &format!(
        "<p>{} shown{}.</p><div class=\"scroll\"><table><tr><th>Product/Service</th><th>Type</th><th>Description</th><th>Sales price</th><th>Notes</th></tr>{rows}</table></div>",
        matching.len().min(MAX_LIST_ROWS),
        if matching.len() > MAX_LIST_ROWS { format!(" of {}; narrow the search", matching.len()) } else { String::new() },
    );
    body
}

async fn products_upload(
    State(st): State<AppState>,
    AdminSession { email, .. }: AdminSession,
    headers: HeaderMap,
    multipart: Multipart,
) -> Response {
    if foreign_origin(&st, &headers) {
        tracing::warn!(email, "QBO product upload rejected: foreign origin");
        return page(StatusCode::FORBIDDEN, "Request refused.");
    }
    let bytes = match read_upload(multipart).await {
        Ok(b) => b,
        Err((status, msg)) => {
            tracing::warn!(email, status = status.as_u16(), "QBO product upload refused");
            return render_products(&st, &email, "", Some((true, msg)), status).await;
        }
    };
    let sha = sha256_hex(&bytes);
    let (rows, stamp) = match parse_off_thread(bytes.clone(), qbo_report::parse_products).await {
        Ok(r) => r,
        Err(e) => {
            tracing::warn!(email, sha256 = sha, bytes = bytes.len(), "QBO product upload rejected: unreadable or invalid");
            let (status, msg) = rejected(&e);
            return render_products(&st, &email, "", Some((true, msg)), status).await;
        }
    };
    let rec = UploadRecord { uploaded_by: email.clone(), uploaded_at: db::ts((st.now)()), report_stamp: stamp, sha256: sha.clone() };
    let n = rows.len();
    match st.db.call(move |c| db::upsert_qbo_products(c, &rows, &rec)).await {
        Ok(diff) => {
            tracing::info!(
                email, sha256 = sha, rows = n, added = diff.added.len(), gone = diff.gone.len(), returned = diff.returned.len(),
                "QBO product snapshot uploaded"
            );
            Redirect::to(&format!("/admin/qbo-products?notice=uploaded:{}:{}:{}", diff.added.len(), diff.gone.len(), diff.returned.len())).into_response()
        }
        Err(e) => {
            tracing::error!(email, "QBO product snapshot save failed: {e:#}");
            page(StatusCode::INTERNAL_SERVER_ERROR, "Could not save the upload. Nothing was changed.")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cust(name: &str, emails: &str) -> QboCustomer {
        QboCustomer {
            id: 1,
            display_name: name.into(),
            emails: emails.into(),
            full_name: String::new(),
            phone: String::new(),
            billing_address: String::new(),
            first_seen_upload: 2,
            last_seen_upload: 2,
            missing_since: None,
        }
    }

    #[test]
    fn rename_is_proposed_by_shared_email_first_then_close_name() {
        let cands = [
            cust("Pat Smith-Jones (Alex)", "other@example.org"),
            cust("Smith, Pat (Alex)", ""),
            cust("Quinn Rivera", "Shared@Example.org, x@example.org"),
            cust("Totally Different", ""),
        ];
        let got = propose_renames("Pat Smith (Alex)", "shared@example.org", &cands);
        assert_eq!(got[0].candidate, "Quinn Rivera");
        assert_eq!(got[0].reason, RenameReason::SharedEmail("shared@example.org".into()));
        assert_eq!(got[1].candidate, "Smith, Pat (Alex)");
        assert!(matches!(got[1].reason, RenameReason::CloseName(s) if s > 0.99));
        assert!(got.iter().all(|p| p.candidate != "Totally Different"));
        assert!(got.len() <= MAX_PROPOSALS);
    }

    #[test]
    fn no_proposal_for_unrelated_names_or_the_same_name() {
        let cands = [cust("Pat Jones (Sam)", ""), cust("Pat Smith (Alex)", "")];
        assert!(propose_renames("Pat Smith (Alex)", "", &cands).is_empty());
        assert!(propose_renames("Pat Smith (Alex)", "no-address-here", &[cust("Zed Zee", "")]).is_empty());
        assert!(name_similarity("Pat O'Neil (Jo)", "pat oneil (jo)") > 0.99);
    }

    #[test]
    fn prices_parse_to_cents() {
        assert_eq!(price_cents("40.00"), Some(4000));
        assert_eq!(price_cents("$1,040.5"), Some(104050));
        assert_eq!(price_cents(""), None);
        assert_eq!(price_cents("abc"), None);
        assert_eq!(money(4005), "$40.05");
    }

    #[test]
    fn ages() {
        let now = DateTime::parse_from_rfc3339("2026-11-10T00:00:00Z").unwrap().with_timezone(&Utc);
        assert_eq!(age_days("2026-11-03T00:00:00Z", now), Some(7));
        assert_eq!(age_days("garbage", now), None);
        assert_eq!(age_text(0), "today");
    }
}
