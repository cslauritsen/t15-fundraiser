//! End-to-end HTTP tests: real router and SQLite (in memory), fake Stripe.

use anyhow::Result;
use async_trait::async_trait;
use axum::{
    Router,
    body::Body,
    http::{Method, Request, StatusCode},
};
use chrono::{DateTime, TimeZone, Utc};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use std::sync::{Arc, Mutex, atomic::{AtomicI64, Ordering}};
use std::time::Duration;
use t15_fundraiser::{
    AppState,
    admin::AdminOidc,
    auth::{ceremony::Ceremony, session::SignInMethod, store},
    catalog::Catalog,
    db::{self, Db},
    ratelimit::RateLimiter,
    router,
    stripe::{CreatedSession, PaymentProvider, SessionInfo, SessionRequest, sign},
    trooptrack,
};
use axum_extra::extract::cookie::Key;
use tower::ServiceExt;

const CATALOG: &str = r#"
closes_at: "2026-10-30T23:59:59-04:00"
delivery_note: "Delivery Nov 16-24."
shipping_note: "Ships when it ships."
fulfillment:
  local_zip_prefixes: ["441"]
items:
  - id: wreath
    name: Wreath
    price_cents: 3500
    fulfillment: scout_delivery
    max_qty: 5
    image: wreath.jpg
    image_alt: A wreath
  - id: box
    name: Boxed Wreath
    price_cents: 5500
    fulfillment: direct_ship
    image: box.jpg
    image_alt: A boxed wreath
admins: ["admin@example.com"]
annual_fee:
  scouting_year: "2026-2027"
  amount_cents: 5000
  closes_at: "2027-01-31T23:59:59-05:00"
  max_scouts: 3
  note: "Covers campouts."
"#;

const ADMIN: &str = "admin@example.com";

const SECRET: &str = "whsec_test";

#[derive(Default)]
struct FakeStripe {
    created: Mutex<Vec<(String, i64)>>, // (order_id, total)
    requests: Mutex<Vec<SessionRequest>>,
    to_retrieve: Mutex<Option<SessionInfo>>,
    fail_create: Mutex<bool>,
}

#[async_trait]
impl PaymentProvider for FakeStripe {
    async fn create_session(&self, req: &SessionRequest) -> Result<CreatedSession> {
        if *self.fail_create.lock().unwrap() {
            anyhow::bail!("stripe down");
        }
        let total = req.lines.iter().map(|l| l.unit_amount * i64::from(l.qty)).sum();
        self.created.lock().unwrap().push((req.order_id.clone(), total));
        self.requests.lock().unwrap().push(req.clone());
        let id = format!("cs_{}", req.order_id);
        Ok(CreatedSession { url: format!("https://checkout.stripe.test/{id}"), id })
    }

    async fn retrieve_session(&self, _id: &str) -> Result<SessionInfo> {
        self.to_retrieve.lock().unwrap().clone().ok_or_else(|| anyhow::anyhow!("no session"))
    }
}

struct Harness {
    app: Router,
    db: Db,
    stripe: Arc<FakeStripe>,
    clock: Arc<AtomicI64>,
    /// Raw token of the session seeded for `ADMIN` (see `admin_cookie`).
    admin_token: String,
}

fn utc(s: &str) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(s).unwrap().with_timezone(&Utc)
}

// ---- Members: active flag --------------------------------------------------------------------

async fn members_post(h: &Harness, form: &str, origin: Option<&str>) -> (StatusCode, String) {
    let mut b = Request::builder()
        .method(Method::POST)
        .uri("/admin/members")
        .header("content-type", "application/x-www-form-urlencoded")
        .header("cookie", admin_cookie(h));
    if let Some(o) = origin {
        b = b.header("origin", o);
    }
    let resp = h.app.clone().oneshot(b.body(Body::from(form.to_string())).unwrap()).await.unwrap();
    let loc = resp.headers().get("location").map(|l| l.to_str().unwrap().to_string()).unwrap_or_default();
    (resp.status(), loc)
}

#[tokio::test]
async fn members_page_filters_and_toggles_the_active_flag() {
    let h = matching_harness().await;
    let (s, headers, _) = admin_get(&h, "/admin/members", false).await;
    assert_eq!((s, headers.get("location").unwrap().to_str().unwrap()), (StatusCode::SEE_OTHER, "/admin"));

    // Youth by default; adults aren't listed.
    let (_, headers, html) = admin_get(&h, "/admin/members", true).await;
    assert_eq!(headers.get("cache-control").unwrap(), "no-store");
    assert!(html.contains("3 members: 3 active, 0 inactive. Showing 3."), "{html}");
    assert!(html.contains("<td>Robert Smith</td><td>youth</td>") && !html.contains("Pat Smith"), "{html}");

    let (s, loc) = members_post(&h, "tt_user_id=9&active=0&kind=youth&status=active&sort=last", None).await;
    assert_eq!((s, loc.as_str()), (StatusCode::SEE_OTHER, "/admin/members?kind=youth&status=active&sort=last#m9"));
    let (_, _, html) = admin_get(&h, "/admin/members?kind=youth&status=active", true).await;
    assert!(html.contains("3 members: 2 active, 1 inactive. Showing 2."), "{html}");
    assert!(!html.contains("Katie Brown"), "{html}");
    let (_, _, html) = admin_get(&h, "/admin/members?status=inactive", true).await;
    assert!(html.contains("<td>Katie Brown</td><td>youth</td>"), "{html}");
    assert!(html.contains(&format!("title=\"set by {ADMIN}")), "{html}");
    assert!(html.contains("Mark active"), "{html}");

    // Inactive members are labelled in the matching page's member list.
    let (_, _, html) = admin_get(&h, "/admin/scout-matching", true).await;
    assert!(html.contains("Brown, Katie (inactive)</option>"), "{html}");

    let (_, _, html) = admin_get(&h, "/admin/members?kind=adult", true).await;
    assert!(html.contains("<td>Pat Smith</td><td>adult</td>"), "{html}");

    // Unknown filter values fall back to the defaults; bad input and foreign origins are refused.
    let (_, _, html) = admin_get(&h, "/admin/members?kind=%3Cscript%3E&sort=x", true).await;
    assert!(html.contains("Showing 3.") && !html.contains("<script>"), "{html}");
    assert_eq!(members_post(&h, "tt_user_id=9&active=yes", None).await.0, StatusCode::BAD_REQUEST);
    assert_eq!(members_post(&h, "tt_user_id=999&active=1", None).await.0, StatusCode::NOT_FOUND);
    assert_eq!(members_post(&h, "tt_user_id=9&active=1", Some("https://evil.example")).await.0, StatusCode::FORBIDDEN);
    let (_, _, html) = admin_get(&h, "/admin/members?status=inactive", true).await;
    assert!(html.contains("Showing 1."), "{html}");
}

// ---- Campout invoices -------------------------------------------------------------------------

/// Youth Robert (7), Alex (8), Katie (9) and adult Pat (10); fees paid for "Bobby Smith" and
/// "Alex Jones"; campouts 101 (Sep) and 102 (Oct) this year and 100 last year.
async fn invoice_harness() -> Harness {
    let catalog = CATALOG.replace("max_scouts: 3", "max_scouts: 3\n  campout_rate_cents: 4000");
    let h = harness_with(&catalog);
    let user = |id: i64, first: &str, last: &str, kind| db::TtUser { tt_user_id: id, first_name: first.into(), last_name: last.into(), kind };
    let event = |id: i64, title: &str, at: &str| db::TtEvent {
        tt_event_id: id,
        title: title.into(),
        event_type: "Campout".into(),
        activity_at: Some(at.into()),
        end_at: None,
    };
    let att = |e: i64, u: i64, attended: bool| db::TtAttendance { tt_event_id: e, tt_user_id: u, name: String::new(), rsvp_status: None, attended };
    let snap = db::TtSnapshot {
        users: vec![
            user(7, "Robert", "Smith", db::MemberKind::Youth),
            user(8, "Alex", "Jones", db::MemberKind::Youth),
            user(9, "Katie", "Brown", db::MemberKind::Youth),
            user(10, "Pat", "Smith", db::MemberKind::Adult),
        ],
        events: vec![
            event(100, "Last Year Campout", "2026-06-12T18:00:00.000-04:00"),
            event(101, "Fall Campout", "2026-09-18T18:00:00.000-04:00"),
            event(102, "Klondike", "2026-10-16T18:00:00.000-04:00"),
        ],
        attendance: vec![
            att(100, 9, true),
            att(101, 7, true),
            att(101, 8, true),
            att(101, 9, true),
            att(101, 10, true),
            att(102, 9, true),
            att(102, 7, false),
        ],
    };
    let run = db::TtSyncRun {
        synced_by: ADMIN.into(),
        synced_at: "2026-10-20T00:00:00Z".into(),
        start_on: "2026-08-01".into(),
        end_on: "2027-07-31".into(),
        event_types: "Campout".into(),
        users: 4,
        events: 3,
        attendees: 6,
    };
    h.db.call(move |c| db::store_tt_snapshot(c, &snap, &run)).await.unwrap();
    pay_fee(&h, &[("Bobby", "Smith"), ("Alex", "Jones")], None).await;
    h
}

async fn invoices_post(h: &Harness, form: &str, origin: Option<&str>) -> (StatusCode, String) {
    let mut b = Request::builder()
        .method(Method::POST)
        .uri("/admin/invoices")
        .header("content-type", "application/x-www-form-urlencoded")
        .header("cookie", admin_cookie(h));
    if let Some(o) = origin {
        b = b.header("origin", o);
    }
    let resp = h.app.clone().oneshot(b.body(Body::from(format!("year=2026-2027&{form}"))).unwrap()).await.unwrap();
    let loc = resp.headers().get("location").map(|l| l.to_str().unwrap().to_string()).unwrap_or_default();
    (resp.status(), loc)
}

#[tokio::test]
async fn invoice_report_lists_unpaid_campers_and_tracks_invoice_numbers() {
    let h = invoice_harness().await;
    let (s, headers, _) = admin_get(&h, "/admin/invoices", false).await;
    assert_eq!((s, headers.get("location").unwrap().to_str().unwrap()), (StatusCode::SEE_OTHER, "/admin"));
    let (_, _, admin) = admin_get(&h, "/admin", true).await;
    assert!(admin.contains("href=\"/admin/invoices\""), "{admin}");

    // Nothing linked yet: both payers' scouts look unpaid, and the page says so.
    let (_, headers, html) = admin_get(&h, "/admin/invoices", true).await;
    assert_eq!(headers.get("cache-control").unwrap(), "no-store");
    assert!(html.contains("2 paid annual fee payments for 2026-2027 aren't linked"), "{html}");
    assert!(html.contains("Rate: $40.00 per campout"), "{html}");
    assert!(html.contains("<strong>Alex Jones</strong>"), "{html}");

    // Linking a paid fee takes that scout off the report: Alex (exact name), then Robert.
    match_post(&h, "action=auto").await; // Alex Jones (exact)
    let (_, _, html) = admin_get(&h, "/admin/invoices", true).await;
    assert!(html.contains("1 paid annual fee payments"), "{html}");
    assert!(!html.contains("<strong>Alex Jones</strong>"), "{html}");
    let bobby = fee_id(&h, "Bobby").await;
    match_post(&h, &format!("action=link&fee_id={bobby}&tt_user_id=7")).await;
    let (_, _, html) = admin_get(&h, "/admin/invoices", true).await;
    assert!(!html.contains("aren't linked"), "{html}");
    assert!(!html.contains("Robert Smith") && !html.contains("Pat Smith"), "{html}");
    // Katie: two campouts this year (not last year's), $80 not yet invoiced.
    assert!(html.contains("<strong>Katie Brown</strong>"), "{html}");
    assert!(html.contains("<td>Fall Campout</td>") && html.contains("<td>Klondike</td>"), "{html}");
    assert!(!html.contains("Last Year Campout"), "{html}");
    assert!(html.contains("<td class=\"n\">2 campouts, 1 scouts</td>"), "{html}");
    assert!(html.contains("<td class=\"n\">$80.00</td>"), "{html}");
    assert!(html.contains("name=\"ev_101\"") && html.contains("name=\"ev_102\""), "{html}");

    // Record one invoice for both campouts.
    let (s, loc) = invoices_post(&h, "show=due&action=record&tt_user_id=9&invoice_number=INV-1001&ev_101=1&ev_102=1", None).await;
    assert_eq!((s, loc.as_str()), (StatusCode::SEE_OTHER, "/admin/invoices?year=2026-2027&show=due&notice=recorded%3A2"));
    let (_, _, html) = admin_get(&h, &loc, true).await;
    assert!(html.contains("Recorded the invoice number for 2 campouts."), "{html}");
    assert!(html.contains("Every campout has an invoice number."), "{html}");
    let (_, _, html) = admin_get(&h, "/admin/invoices?show=all", true).await;
    assert_eq!(html.matches(">INV-1001</span>").count(), 2, "{html}");
    assert!(html.contains("<td class=\"n\">0 campouts, 0 scouts</td>"), "{html}");

    // CSV.
    let (s, headers, csv) = admin_get(&h, "/admin/invoices.csv?year=2026-2027", true).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(headers.get("content-disposition").unwrap(), "attachment; filename=\"campout-invoices-2026-2027.csv\"");
    assert!(csv.contains("Brown,Katie,9,yes,2026-09-18,Fall Campout,$40.00,INV-1001,"), "{csv}");

    // Clear one; it's due again.
    let (_, loc) = invoices_post(&h, "show=all&action=clear&tt_user_id=9&event_id=102", None).await;
    assert!(loc.ends_with("notice=cleared"), "{loc}");
    let (_, _, html) = admin_get(&h, "/admin/invoices", true).await;
    assert!(html.contains("<td class=\"n\">1 campouts, 1 scouts</td>"), "{html}");
    let (_, loc) = invoices_post(&h, "action=clear&tt_user_id=9&event_id=102", None).await;
    assert!(loc.ends_with("notice=not-found"), "{loc}");

    // Validation and refusals.
    let (_, loc) = invoices_post(&h, "action=record&tt_user_id=9&invoice_number=&ev_102=1", None).await;
    assert!(loc.ends_with("notice=bad-number"), "{loc}");
    let long = "x".repeat(41);
    let (_, loc) = invoices_post(&h, &format!("action=record&tt_user_id=9&invoice_number={long}&ev_102=1"), None).await;
    assert!(loc.ends_with("notice=bad-number"), "{loc}");
    let (_, loc) = invoices_post(&h, "action=record&tt_user_id=9&invoice_number=INV-2", None).await;
    assert!(loc.ends_with("notice=none-selected"), "{loc}");
    // A campout the scout didn't attend isn't recorded.
    let (_, loc) = invoices_post(&h, "action=record&tt_user_id=7&invoice_number=INV-3&ev_102=1", None).await;
    assert!(loc.ends_with("notice=recorded%3A0"), "{loc}");
    assert_eq!(invoices_post(&h, "action=explode&tt_user_id=9", None).await.0, StatusCode::BAD_REQUEST);
    assert_eq!(
        invoices_post(&h, "action=record&tt_user_id=9&invoice_number=X&ev_102=1", Some("https://evil.example")).await.0,
        StatusCode::FORBIDDEN
    );
    let (s, _, _) = admin_get(&h, "/admin/invoices?year=next", true).await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    let (_, _, html) = admin_get(&h, "/admin/invoices?notice=%3Cscript%3E", true).await;
    assert!(!html.contains("<script>"), "{html}");
}

fn harness() -> Harness {
    harness_with(CATALOG)
}

fn harness_with(catalog: &str) -> Harness {
    harness_full(catalog, None)
}

fn harness_full(catalog: &str, trooptrack: Option<trooptrack::TtConfig>) -> Harness {
    let stripe = Arc::new(FakeStripe::default());
    let db = Db::open_in_memory().unwrap();
    let clock = Arc::new(AtomicI64::new(utc("2026-10-01T12:00:00Z").timestamp()));
    let c = clock.clone();
    let state = AppState {
        catalog: Arc::new(Catalog::parse(catalog, |_| true).unwrap()),
        db: db.clone(),
        provider: stripe.clone(),
        webhook_secret: Arc::new(SECRET.into()),
        base_url: "https://fundraiser.test".into(),
        limiter: Arc::new(RateLimiter::new(10, Duration::from_secs(60))),
        now: Arc::new(move || Utc.timestamp_opt(c.load(Ordering::SeqCst), 0).unwrap()),
        trust_proxy: false,
        admin_oidc: Arc::new(AdminOidc::dummy_for_tests("https://fundraiser.test")),
        cookie_key: Key::generate(),
        ceremony: Arc::new(Ceremony::new("https://fundraiser.test").unwrap()),
        invite_ttl: chrono::Duration::hours(72),
        auth_limiter: Arc::new(RateLimiter::new(10, Duration::from_secs(60))),
        trooptrack: trooptrack.map(Arc::new),
    };
    let admin_token = store::new_token();
    let (hash, now) = (store::hash_token(&admin_token), (state.now)());
    db.call_blocking(|c| {
        let user = store::create_user(c, "00000000-0000-4000-8000-000000000001", ADMIN, "Test Admin", now)?;
        store::create_session(c, &hash, user, SignInMethod::Passkey.as_str(), "test", now)
    })
    .unwrap();
    Harness { app: router(state, None), db, stripe, clock, admin_token }
}

async fn send(h: &Harness, method: Method, uri: &str, body: Option<Value>) -> (StatusCode, Value) {
    let b = Request::builder().method(method).uri(uri);
    let req = match body {
        Some(v) => b.header("content-type", "application/json").body(Body::from(v.to_string())).unwrap(),
        None => b.body(Body::empty()).unwrap(),
    };
    let resp = h.app.clone().oneshot(req).await.unwrap();
    let status = resp.status();
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    (status, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
}

fn order_body(lines: Value) -> Value {
    json!({
        "lines": lines,
        "email": "Pat@Example.com",
        "buyer_name": "Pat Smith",
        "phone": "(216) 555-0142",
        "scout_name": "Alex",
        "delivery": {"street": "1 Main St", "city": "Cleveland", "state": "OH", "zip": "44101"},
        "shipping": {"name": "Sam Jones", "line1": "9 Elm St", "line2": "Apt 2", "city": "Akron", "state": "OH", "postal_code": "44301"},
        "gift_message": "Merry Christmas!"
    })
}

fn wreaths(n: u32) -> Value {
    json!([{"item_id": "wreath", "qty": n}])
}

/// Place an order; returns (order_id, session_id).
async fn place(h: &Harness, lines: Value) -> (String, String) {
    let (status, body) = send(h, Method::POST, "/api/checkout", Some(order_body(lines))).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (order_id, _) = h.stripe.created.lock().unwrap().last().cloned().unwrap();
    assert_eq!(body["checkout_url"], format!("https://checkout.stripe.test/cs_{order_id}"));
    let sid = format!("cs_{order_id}");
    (order_id, sid)
}

async fn order(h: &Harness, id: &str) -> db::OrderRow {
    let id = id.to_string();
    h.db.call(move |c| db::get_order(c, &id)).await.unwrap().unwrap()
}

fn completed_event(event_id: &str, order_id: &str, session_id: &str, amount: i64) -> Value {
    json!({
        "id": event_id,
        "type": "checkout.session.completed",
        "data": {"object": {
            "id": session_id, "client_reference_id": order_id, "status": "complete",
            "payment_status": "paid", "amount_total": amount, "payment_intent": "pi_123"
        }}
    })
}

async fn webhook(h: &Harness, event: &Value) -> StatusCode {
    let payload = event.to_string();
    let sig = sign(SECRET, h.clock.load(Ordering::SeqCst), payload.as_bytes());
    let req = Request::builder()
        .method(Method::POST)
        .uri("/api/stripe/webhook")
        .header("stripe-signature", sig)
        .body(Body::from(payload))
        .unwrap();
    h.app.clone().oneshot(req).await.unwrap().status()
}

#[tokio::test]
async fn catalog_is_served_and_open() {
    let h = harness();
    let (s, body) = send(&h, Method::GET, "/api/catalog", None).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(body["open"], true);
    assert_eq!(body["items"].as_array().unwrap().len(), 2);
    assert_eq!(body["items"][0]["image_url"], "/images/wreath.jpg");
}

#[tokio::test]
async fn checkout_creates_pending_order_with_server_side_total() {
    let h = harness();
    let (order_id, _) = place(&h, wreaths(2)).await;
    let (_, total) = h.stripe.created.lock().unwrap()[0].clone();
    assert_eq!(total, 7000);
    let o = order(&h, &order_id).await;
    assert_eq!(o.status.as_str(), "pending");
    assert_eq!(o.email, "pat@example.com");
    assert_eq!(o.phone, "216-555-0142");
    assert_eq!(o.total_cents, 7000);
    assert_eq!(o.lines.len(), 1);
    // Delivery-only cart: the shipping address and gift message sent anyway are not stored.
    assert!(o.ship_to.is_none() && o.gift_message.is_none());
    assert_eq!(o.delivery.unwrap().zip, "44101");
    assert_eq!(o.stripe_session_id.as_deref(), Some(format!("cs_{order_id}").as_str()));
}

#[tokio::test]
async fn client_supplied_prices_are_ignored() {
    let h = harness();
    let mut body = order_body(wreaths(1));
    body["lines"][0]["price_cents"] = json!(1);
    body["total_cents"] = json!(1);
    let (s, _) = send(&h, Method::POST, "/api/checkout", Some(body)).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(h.stripe.created.lock().unwrap()[0].1, 3500);
}

#[tokio::test]
async fn mixed_cart_stores_delivery_shipping_and_gift_message() {
    let h = harness();
    let (order_id, _) = place(&h, json!([{"item_id": "wreath", "qty": 1}, {"item_id": "box", "qty": 1}])).await;
    let o = order(&h, &order_id).await;
    assert_eq!(o.delivery.unwrap().street, "1 Main St");
    let ship = o.ship_to.unwrap();
    assert_eq!((ship.name.as_str(), ship.line2.as_deref(), ship.state.as_str()), ("Sam Jones", Some("Apt 2"), "OH"));
    assert_eq!(o.gift_message.as_deref(), Some("Merry Christmas!"));
}

#[tokio::test]
async fn shipping_outside_contiguous_us_or_long_gift_message_is_rejected_before_payment() {
    let h = harness();
    let mut body = order_body(json!([{"item_id": "box", "qty": 1}]));
    body["shipping"]["state"] = json!("HI");
    body["gift_message"] = json!("This message is way too long");
    let (s, resp) = send(&h, Method::POST, "/api/checkout", Some(body)).await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY);
    let fields: Vec<&str> = resp["fields"].as_array().unwrap().iter().map(|f| f["field"].as_str().unwrap()).collect();
    assert_eq!(fields, ["shipping.state", "gift_message"], "{resp}");
    assert!(h.stripe.created.lock().unwrap().is_empty(), "no Stripe session, so nothing to refund");
}

#[tokio::test]
async fn invalid_checkout_returns_field_errors_and_creates_nothing() {
    let h = harness();
    let mut body = order_body(wreaths(1));
    body["delivery"]["zip"] = json!("90210");
    body["email"] = json!("nope");
    let (s, resp) = send(&h, Method::POST, "/api/checkout", Some(body)).await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY);
    let fields: Vec<&str> = resp["fields"].as_array().unwrap().iter().map(|f| f["field"].as_str().unwrap()).collect();
    assert!(fields.contains(&"email") && fields.contains(&"delivery.zip"), "{resp}");
    assert!(h.stripe.created.lock().unwrap().is_empty());
    let n: i64 = h.db.call(|c| c.query_row("SELECT COUNT(*) FROM orders", [], |r| r.get(0))).await.unwrap();
    assert_eq!(n, 0);
}

#[tokio::test]
async fn checkout_closes_at_cutoff() {
    let h = harness();
    h.clock.store(utc("2026-10-30T23:59:59-04:00").timestamp(), Ordering::SeqCst);
    let (s, _) = send(&h, Method::POST, "/api/checkout", Some(order_body(wreaths(1)))).await;
    assert_eq!(s, StatusCode::OK);
    h.clock.store(utc("2026-10-31T00:00:00-04:00").timestamp(), Ordering::SeqCst);
    let (s, body) = send(&h, Method::POST, "/api/checkout", Some(order_body(wreaths(1)))).await;
    assert_eq!(s, StatusCode::CONFLICT);
    assert_eq!(body["code"], "closed");
    let (_, cat) = send(&h, Method::GET, "/api/catalog", None).await;
    assert_eq!(cat["open"], false);
}

#[tokio::test]
async fn stripe_failure_marks_order_failed() {
    let h = harness();
    *h.stripe.fail_create.lock().unwrap() = true;
    let (s, body) = send(&h, Method::POST, "/api/checkout", Some(order_body(wreaths(1)))).await;
    assert_eq!(s, StatusCode::BAD_GATEWAY);
    assert_eq!(body["code"], "payment_unavailable");
    let status: String = h.db.call(|c| c.query_row("SELECT status FROM orders", [], |r| r.get(0))).await.unwrap();
    assert_eq!(status, "failed");
}

#[tokio::test]
async fn webhook_rejects_bad_signature() {
    let h = harness();
    let req = Request::builder()
        .method(Method::POST)
        .uri("/api/stripe/webhook")
        .header("stripe-signature", "t=1,v1=00")
        .body(Body::from("{}"))
        .unwrap();
    assert_eq!(h.app.clone().oneshot(req).await.unwrap().status(), StatusCode::BAD_REQUEST);
    let req = Request::builder().method(Method::POST).uri("/api/stripe/webhook").body(Body::from("{}")).unwrap();
    assert_eq!(h.app.clone().oneshot(req).await.unwrap().status(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn webhook_marks_paid_once_and_is_idempotent() {
    let h = harness();
    let (order_id, sid) = place(&h, wreaths(2)).await;
    let ev = completed_event("evt_1", &order_id, &sid, 7000);
    assert_eq!(webhook(&h, &ev).await, StatusCode::OK);
    let o = order(&h, &order_id).await;
    assert_eq!(o.status.as_str(), "paid");
    assert!(o.paid_at.is_some());

    // Redelivery of the same event, and a different event for the same session, are no-ops.
    let paid_at = o.paid_at.clone();
    h.clock.fetch_add(60, Ordering::SeqCst);
    assert_eq!(webhook(&h, &ev).await, StatusCode::OK);
    assert_eq!(webhook(&h, &completed_event("evt_2", &order_id, &sid, 7000)).await, StatusCode::OK);
    assert_eq!(order(&h, &order_id).await.paid_at, paid_at);
    let events: i64 = h.db.call(|c| c.query_row("SELECT COUNT(*) FROM stripe_events", [], |r| r.get(0))).await.unwrap();
    assert_eq!(events, 2, "each distinct event id is recorded once; the redelivery added nothing");
}

#[tokio::test]
async fn amount_mismatch_flags_order_instead_of_marking_paid() {
    let h = harness();
    let (order_id, sid) = place(&h, wreaths(2)).await;
    assert_eq!(webhook(&h, &completed_event("evt_m", &order_id, &sid, 100)).await, StatusCode::OK);
    let o = order(&h, &order_id).await;
    assert_eq!(o.status.as_str(), "needs_review");
    assert!(o.review_reason.unwrap().contains("100"));
}

#[tokio::test]
async fn unpaid_completed_session_is_ignored_until_async_success() {
    let h = harness();
    let (order_id, sid) = place(&h, wreaths(1)).await;
    let mut ev = completed_event("evt_u", &order_id, &sid, 3500);
    ev["data"]["object"]["payment_status"] = json!("unpaid");
    assert_eq!(webhook(&h, &ev).await, StatusCode::OK);
    assert_eq!(order(&h, &order_id).await.status.as_str(), "pending");

    let mut ev = completed_event("evt_ok", &order_id, &sid, 3500);
    ev["type"] = json!("checkout.session.async_payment_succeeded");
    assert_eq!(webhook(&h, &ev).await, StatusCode::OK);
    assert_eq!(order(&h, &order_id).await.status.as_str(), "paid");
}

#[tokio::test]
async fn expired_event_expires_pending_but_never_paid_orders() {
    let h = harness();
    let (pending_id, pending_sid) = place(&h, wreaths(1)).await;
    let (paid_id, paid_sid) = place(&h, wreaths(1)).await;
    webhook(&h, &completed_event("evt_p", &paid_id, &paid_sid, 3500)).await;

    for (n, (id, sid)) in [(&pending_id, &pending_sid), (&paid_id, &paid_sid)].into_iter().enumerate() {
        let ev = json!({"id": format!("evt_x{n}"), "type": "checkout.session.expired",
            "data": {"object": {"id": sid, "client_reference_id": id, "status": "expired", "payment_status": "unpaid"}}});
        assert_eq!(webhook(&h, &ev).await, StatusCode::OK);
    }
    assert_eq!(order(&h, &pending_id).await.status.as_str(), "expired");
    assert_eq!(order(&h, &paid_id).await.status.as_str(), "paid");
}

#[tokio::test]
async fn success_page_reconciles_when_webhook_is_late() {
    let h = harness();
    let (order_id, sid) = place(&h, wreaths(2)).await;
    let uri = format!("/api/orders/{order_id}/status?session_id={sid}");

    // Stripe says still open: order stays pending.
    *h.stripe.to_retrieve.lock().unwrap() = Some(SessionInfo {
        id: sid.clone(), order_id: Some(order_id.clone()), status: "open".into(),
        payment_status: "unpaid".into(), amount_total: 7000, payment_intent: None,
        ..Default::default()
    });
    let (s, body) = send(&h, Method::GET, &uri, None).await;
    assert_eq!((s, body["status"].as_str()), (StatusCode::OK, Some("pending")));

    // Stripe says paid: reconciled without any webhook.
    h.stripe.to_retrieve.lock().unwrap().as_mut().unwrap().payment_status = "paid".into();
    let (_, body) = send(&h, Method::GET, &uri, None).await;
    assert_eq!(body["status"], "paid");
    assert_eq!(body["total_cents"], 7000);
    assert_eq!(body["lines"][0]["name"], "Wreath");
    assert_eq!(order(&h, &order_id).await.status.as_str(), "paid");
}

#[tokio::test]
async fn status_requires_matching_session_id() {
    let h = harness();
    let (order_id, _) = place(&h, wreaths(1)).await;
    let (s, _) = send(&h, Method::GET, &format!("/api/orders/{order_id}/status?session_id=cs_wrong"), None).await;
    assert_eq!(s, StatusCode::NOT_FOUND);
    let (s, _) = send(&h, Method::GET, "/api/orders/nope/status?session_id=cs_x", None).await;
    assert_eq!(s, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn checkout_is_rate_limited() {
    let h = harness();
    for _ in 0..10 {
        let (s, _) = send(&h, Method::POST, "/api/checkout", Some(order_body(wreaths(1)))).await;
        assert_eq!(s, StatusCode::OK);
    }
    let (s, body) = send(&h, Method::POST, "/api/checkout", Some(order_body(wreaths(1)))).await;
    assert_eq!(s, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(body["code"], "rate_limited");
}

#[tokio::test]
async fn unknown_api_paths_are_json_404() {
    let h = harness();
    let (s, body) = send(&h, Method::GET, "/api/nope", None).await;
    assert_eq!(s, StatusCode::NOT_FOUND);
    assert_eq!(body["code"], "not_found");
}

#[tokio::test]
async fn admin_page_without_session_shows_sign_in_instead_of_redirecting_to_google() {
    let h = harness();
    let (status, headers, html) = admin_get(&h, "/admin", false).await;
    assert_eq!(status, StatusCode::OK);
    assert!(headers.get("location").is_none() && headers.get("set-cookie").is_none(), "{headers:?}");
    assert_eq!(headers.get("cache-control").unwrap(), "no-store");
    assert!(html.contains("Admin sign-in") && !html.contains("google"), "{html}");
}

#[tokio::test]
async fn admin_export_without_session_redirects_to_admin() {
    let h = harness();
    let req = Request::builder().method(Method::GET).uri("/admin/export.csv").body(Body::empty()).unwrap();
    let resp = h.app.clone().oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::SEE_OTHER);
    assert_eq!(resp.headers().get("location").unwrap(), "/admin");
}

async fn export_status_with_cookie(h: &Harness, cookie: &str) -> (StatusCode, Option<String>) {
    let req = Request::builder().method(Method::GET).uri("/admin/export.csv").header("cookie", cookie).body(Body::empty()).unwrap();
    let resp = h.app.clone().oneshot(req).await.unwrap();
    let location = resp.headers().get("location").map(|v| v.to_str().unwrap().to_string());
    (resp.status(), location)
}

#[tokio::test]
async fn admin_export_with_bogus_cookie_is_treated_as_signed_out() {
    let h = harness();
    let (status, location) = export_status_with_cookie(&h, "admin_session=not-a-real-token").await;
    assert_eq!((status, location.as_deref()), (StatusCode::SEE_OTHER, Some("/admin")));
    // The seeded admin's real session still works, so the harness itself is sound.
    assert_eq!(export_status_with_cookie(&h, &admin_cookie(&h)).await.0, StatusCode::OK);
}

#[tokio::test]
async fn revoked_session_is_treated_as_signed_out() {
    let h = harness();
    let hash = store::hash_token(&h.admin_token);
    let now = utc("2026-10-01T12:00:00Z");
    h.db.call(move |c| store::revoke_session_by_hash(c, &hash, now)).await.unwrap();
    let (status, location) = export_status_with_cookie(&h, &admin_cookie(&h)).await;
    assert_eq!((status, location.as_deref()), (StatusCode::SEE_OTHER, Some("/admin")));
}

#[tokio::test]
async fn disabled_admin_is_treated_as_signed_out_and_regains_access_when_enabled() {
    let h = harness();
    let now = utc("2026-10-01T12:00:00Z");
    let user = h.db.call(|c| store::find_user_by_email(c, ADMIN)).await.unwrap().unwrap();
    h.db.call(move |c| store::disable_user(c, user.id, "other@example.com", now)).await.unwrap();
    let (status, _) = export_status_with_cookie(&h, &admin_cookie(&h)).await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    // Disabling also revoked the session row, so re-enabling does not bring it back.
    h.db.call(move |c| store::enable_user(c, user.id)).await.unwrap();
    assert_eq!(export_status_with_cookie(&h, &admin_cookie(&h)).await.0, StatusCode::SEE_OTHER);
}

async fn post_logout(h: &Harness, cookie: Option<String>, origin: Option<&str>) -> axum::http::Response<Body> {
    let mut b = Request::builder().method(Method::POST).uri("/admin/logout");
    if let Some(c) = cookie {
        b = b.header("cookie", c);
    }
    if let Some(o) = origin {
        b = b.header("origin", o);
    }
    h.app.clone().oneshot(b.body(Body::empty()).unwrap()).await.unwrap()
}

#[tokio::test]
async fn admin_logout_is_a_post_that_revokes_the_session_and_clears_the_cookie() {
    let h = harness();
    // GET no longer logs anyone out.
    let req = Request::builder().method(Method::GET).uri("/admin/logout").header("cookie", admin_cookie(&h)).body(Body::empty()).unwrap();
    assert_eq!(h.app.clone().oneshot(req).await.unwrap().status(), StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(export_status_with_cookie(&h, &admin_cookie(&h)).await.0, StatusCode::OK);

    let resp = post_logout(&h, Some(admin_cookie(&h)), Some("https://fundraiser.test")).await;
    assert_eq!(resp.status(), StatusCode::SEE_OTHER);
    assert_eq!(resp.headers().get("location").unwrap(), "/");
    let set_cookie = resp.headers().get("set-cookie").unwrap().to_str().unwrap();
    assert!(set_cookie.starts_with("admin_session=;") || set_cookie.starts_with("admin_session=\"\""), "{set_cookie}");
    assert!(set_cookie.contains("Max-Age=0") && set_cookie.contains("Path=/admin"), "{set_cookie}");
    // The session row itself is revoked, not just the browser's copy of the cookie.
    let (status, location) = export_status_with_cookie(&h, &admin_cookie(&h)).await;
    assert_eq!((status, location.as_deref()), (StatusCode::SEE_OTHER, Some("/admin")));
    // Logging out again, or without any session, still clears the cookie.
    assert!(post_logout(&h, None, None).await.headers().get("set-cookie").is_some());
}

#[tokio::test]
async fn admin_logout_from_a_foreign_origin_is_refused_and_keeps_the_session() {
    let h = harness();
    let resp = post_logout(&h, Some(admin_cookie(&h)), Some("https://evil.test")).await;
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);
    assert_eq!(export_status_with_cookie(&h, &admin_cookie(&h)).await.0, StatusCode::OK);
}

#[tokio::test]
async fn admin_home_logs_out_with_a_post_form() {
    let h = harness();
    let (_, _, html) = admin_get(&h, "/admin", true).await;
    assert!(html.contains("<form method=\"post\" action=\"/admin/logout\">"), "{html}");
    assert!(!html.contains("href=\"/admin/logout\""), "{html}");
}

#[tokio::test]
async fn session_cookie_is_reissued_when_last_seen_is_refreshed() {
    let h = harness();
    // Within the hour: no Set-Cookie.
    let req = Request::builder().method(Method::GET).uri("/admin/export.csv").header("cookie", admin_cookie(&h)).body(Body::empty()).unwrap();
    assert!(h.app.clone().oneshot(req).await.unwrap().headers().get("set-cookie").is_none());
    h.clock.fetch_add(2 * 3600, Ordering::SeqCst);
    let req = Request::builder().method(Method::GET).uri("/admin/export.csv").header("cookie", admin_cookie(&h)).body(Body::empty()).unwrap();
    let resp = h.app.clone().oneshot(req).await.unwrap();
    let set_cookie = resp.headers().get("set-cookie").unwrap().to_str().unwrap();
    assert!(set_cookie.starts_with(&admin_cookie(&h)), "{set_cookie}");
    assert!(set_cookie.contains("Max-Age=34560000") && set_cookie.contains("HttpOnly") && set_cookie.contains("Secure"), "{set_cookie}");
}

#[tokio::test]
async fn export_lists_paid_orders() {
    let h = harness();
    let (order_id, sid) = place(&h, json!([{"item_id": "wreath", "qty": 2}, {"item_id": "box", "qty": 1}])).await;
    place(&h, wreaths(1)).await; // stays pending: must not appear
    webhook(&h, &completed_event("evt_e", &order_id, &sid, 12500)).await;

    let rows = h.db.call(|c| db::list_orders_for_export(c)).await.unwrap();
    assert_eq!(rows.len(), 1);
    let mut out = Vec::new();
    t15_fundraiser::export::write_csv(&rows, &["box".to_string(), "wreath".to_string()], &mut out).unwrap();
    assert!(out.starts_with(b"\xEF\xBB\xBF"), "UTF-8 BOM for Excel");
    let csv = String::from_utf8(out).unwrap();
    let mut rdr = csv::ReaderBuilder::new().from_reader(csv.trim_start_matches('\u{feff}').as_bytes());
    let headers = rdr.headers().unwrap().clone();
    let record = rdr.records().next().unwrap().unwrap();
    let col = |name: &str| record.get(headers.iter().position(|h| h == name).expect(name)).unwrap().to_string();
    assert_eq!((col("wreath"), col("box")), ("2".to_string(), "1".to_string()), "{csv}");
    assert!(headers.iter().position(|h| h == "box") < headers.iter().position(|h| h == "wreath"), "catalog order");
    assert!(!csv.contains("Boxed Wreath"), "product names are not exported: {csv}");
    assert!(csv.contains("Sam Jones, 9 Elm St, Apt 2, Akron, OH 44301"), "{csv}");
    assert!(csv.contains("Merry Christmas!"), "{csv}");
    assert!(csv.contains("$125.00"), "{csv}");
    assert!(csv.contains("1 Main St, Cleveland, OH 44101"), "{csv}");
}

// ---------------------------------------------------------------------------------------------
// Annual camping fee
// ---------------------------------------------------------------------------------------------

fn fee_body(scouts: &[(&str, &str)]) -> Value {
    json!({
        "payer_name": "Pat Smith",
        "payer_email": "Pat@Example.com",
        "scouts": scouts.iter().map(|(f, l)| json!({"first_name": f, "last_name": l})).collect::<Vec<_>>(),
    })
}

/// Start a fee checkout; returns (payment_id, session_id, what was sent to Stripe).
async fn start_fee(h: &Harness, scouts: &[(&str, &str)]) -> (String, String, SessionRequest) {
    let (status, body) = send(h, Method::POST, "/api/annual-fee/checkout", Some(fee_body(scouts))).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let req = h.stripe.requests.lock().unwrap().last().cloned().unwrap();
    let sid = format!("cs_{}", req.order_id);
    assert_eq!(body["checkout_url"], format!("https://checkout.stripe.test/{sid}"));
    (req.order_id.clone(), sid, req)
}

/// The Checkout Session object Stripe would send back for `req`.
fn fee_session(req: &SessionRequest, amount_total: i64, payment_status: &str) -> Value {
    let mut metadata: serde_json::Map<String, Value> =
        req.metadata.iter().map(|(k, v)| (k.clone(), json!(v))).collect();
    metadata.insert("order_id".into(), json!(req.order_id));
    json!({
        "id": format!("cs_{}", req.order_id),
        "client_reference_id": req.order_id,
        "status": if payment_status == "paid" { "complete" } else { "open" },
        "payment_status": payment_status,
        "amount_total": amount_total,
        "payment_intent": "pi_fee",
        "customer_email": req.email,
        "customer_details": {"email": req.email},
        "metadata": metadata,
    })
}

fn event(event_id: &str, kind: &str, object: Value) -> Value {
    json!({"id": event_id, "type": kind, "data": {"object": object}})
}

async fn fee_rows(h: &Harness) -> Vec<db::AnnualFeeRow> {
    h.db.call(|c| db::list_annual_fees(c, None)).await.unwrap()
}

async fn count(h: &Harness, table: &'static str) -> i64 {
    h.db.call(move |c| c.query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |r| r.get(0))).await.unwrap()
}

#[tokio::test]
async fn fee_info_is_served_with_its_own_cutoff() {
    let h = harness();
    let (s, body) = send(&h, Method::GET, "/api/annual-fee", None).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(body["scouting_year"], "2026-2027");
    assert_eq!(body["amount_cents"], 5000);
    assert_eq!(body["max_scouts"], 3);
    assert_eq!(body["note"], "Covers campouts.");
    assert_eq!(body["closes_at"], "2027-01-31T23:59:59-05:00");
    assert_eq!(body["open"], true);

    // The greenery cutoff doesn't apply to fees.
    h.clock.store(utc("2026-12-01T12:00:00Z").timestamp(), Ordering::SeqCst);
    let (_, cat) = send(&h, Method::GET, "/api/catalog", None).await;
    let (_, fee) = send(&h, Method::GET, "/api/annual-fee", None).await;
    assert_eq!((cat["open"].as_bool(), fee["open"].as_bool()), (Some(false), Some(true)));
}

#[tokio::test]
async fn fee_endpoints_404_when_not_configured() {
    let without = CATALOG.split("annual_fee:").next().unwrap();
    let h = harness_with(without);
    let (s, body) = send(&h, Method::GET, "/api/annual-fee", None).await;
    assert_eq!((s, body["code"].as_str()), (StatusCode::NOT_FOUND, Some("not_found")));
    let (s, _) = send(&h, Method::POST, "/api/annual-fee/checkout", Some(fee_body(&[("Alex", "Smith")]))).await;
    assert_eq!(s, StatusCode::NOT_FOUND);
    let (s, _) = send(&h, Method::GET, "/api/annual-fee/af_x/status?session_id=cs_x", None).await;
    assert_eq!(s, StatusCode::NOT_FOUND);
    assert!(h.stripe.requests.lock().unwrap().is_empty());
}

#[tokio::test]
async fn fee_checkout_creates_session_per_scout_and_writes_nothing() {
    let h = harness();
    let now = h.clock.load(Ordering::SeqCst);
    let (payment_id, _, req) = start_fee(&h, &[(" Alex ", "Smith"), ("Jamie", "Smith")]).await;

    assert!(payment_id.starts_with("af_") && payment_id.len() == 3 + 36, "{payment_id}");
    assert_eq!(req.email, "pat@example.com");
    assert_eq!(req.description, format!("Troop 15 annual camping fee {payment_id}"));
    assert_eq!(req.lines.len(), 2);
    for (l, name) in req.lines.iter().zip(["Alex Smith", "Jamie Smith"]) {
        assert_eq!(l.name, format!("Annual camping fee 2026-2027 — {name}"));
        assert_eq!((l.unit_amount, l.qty, l.image_url.as_deref()), (5000, 1, None));
    }
    let meta: std::collections::HashMap<&str, &str> = req.metadata.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
    assert_eq!(meta["kind"], "annual_fee");
    assert_eq!(meta["scouting_year"], "2026-2027");
    assert_eq!(meta["amount_cents"], "5000");
    assert_eq!(meta["scout_count"], "2");
    assert_eq!(meta["scout_0"], "Alex\tSmith");
    assert_eq!(meta["scout_1"], "Jamie\tSmith");
    assert_eq!(meta["payer_name"], "Pat Smith");
    assert_eq!(
        req.success_url,
        format!("https://fundraiser.test/annual-fee/success?payment={payment_id}&session_id={{CHECKOUT_SESSION_ID}}")
    );
    assert_eq!(req.cancel_url, "https://fundraiser.test/annual-fee/cancel");
    assert_eq!(req.expires_at, now + 31 * 60);

    assert_eq!((count(&h, "annual_fees").await, count(&h, "orders").await), (0, 0), "nothing stored before payment");
}

#[tokio::test]
async fn fee_checkout_ignores_client_supplied_amounts() {
    let h = harness();
    let mut body = fee_body(&[("Alex", "Smith")]);
    body["amount_cents"] = json!(1);
    body["total_cents"] = json!(1);
    body["scouts"][0]["amount_cents"] = json!(1);
    let (s, _) = send(&h, Method::POST, "/api/annual-fee/checkout", Some(body)).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(h.stripe.created.lock().unwrap()[0].1, 5000);
}

#[tokio::test]
async fn invalid_fee_checkout_is_400_with_fields_and_no_session() {
    let h = harness();
    let mut body = fee_body(&[("Alex", "Smith"), ("alex", "SMITH"), ("", "Jones")]);
    body["payer_email"] = json!("nope");
    let (s, resp) = send(&h, Method::POST, "/api/annual-fee/checkout", Some(body)).await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    assert_eq!(resp["code"], "invalid");
    let fields: Vec<&str> = resp["fields"].as_array().unwrap().iter().map(|f| f["field"].as_str().unwrap()).collect();
    assert_eq!(fields, ["payer_email", "scouts", "scouts[2].first_name"], "{resp}");

    // max_scouts is 3 in the test config.
    let four = fee_body(&[("A", "Smith"), ("B", "Smith"), ("C", "Smith"), ("D", "Smith")]);
    let (s, resp) = send(&h, Method::POST, "/api/annual-fee/checkout", Some(four)).await;
    assert_eq!((s, resp["fields"][0]["field"].as_str()), (StatusCode::BAD_REQUEST, Some("scouts")));
    assert!(h.stripe.requests.lock().unwrap().is_empty());
}

#[tokio::test]
async fn fee_checkout_closes_at_its_cutoff() {
    let h = harness();
    h.clock.store(utc("2027-01-31T23:59:59-05:00").timestamp(), Ordering::SeqCst);
    start_fee(&h, &[("Alex", "Smith")]).await;
    h.clock.store(utc("2027-02-01T00:00:00-05:00").timestamp(), Ordering::SeqCst);
    let (s, body) = send(&h, Method::POST, "/api/annual-fee/checkout", Some(fee_body(&[("Alex", "Smith")]))).await;
    assert_eq!((s, body["code"].as_str()), (StatusCode::CONFLICT, Some("closed")));
    let (_, info) = send(&h, Method::GET, "/api/annual-fee", None).await;
    assert_eq!(info["open"], false);
    assert_eq!(h.stripe.requests.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn fee_name_check_flags_exact_and_prefix_matches_case_insensitively() {
    let h = harness();
    let (_, _, req) = start_fee(&h, &[("Alexander", "Smith"), ("Alex", "Smith")]).await;
    let ev = event("evt_n1", "checkout.session.completed", fee_session(&req, 10000, "paid"));
    assert_eq!(webhook(&h, &ev).await, StatusCode::OK);

    let check = |f: &'static str, l: &'static str| {
        let h = &h;
        async move { send(h, Method::GET, &format!("/api/annual-fee/check-name?first_name={f}&last_name={l}"), None).await }
    };
    let (s, b) = check("aLEX", "smith").await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(b["exact"], true);
    assert_eq!(b["similar"], json!([{"first_name": "Alexander", "last_name": "Smith"}]));

    let (_, b) = check("Al", "SMITH").await;
    assert_eq!((b["exact"].as_bool(), b["similar"].as_array().unwrap().len()), (Some(false), 2));

    // Different last name, or a first name that merely contains the text, is not a match;
    // LIKE wildcards are literal.
    for (f, l) in [("Alex", "Smyth"), ("lex", "Smith"), ("%", "Smith"), ("A_ex", "Smith")] {
        let (_, b) = check(f, l).await;
        assert_eq!((b["exact"].as_bool(), b["similar"].as_array().unwrap().len()), (Some(false), 0), "{f} {l}");
    }
}

#[tokio::test]
async fn paid_fee_webhook_records_one_paid_row_per_scout() {
    let h = harness();
    let (payment_id, sid, req) = start_fee(&h, &[("Alex", "Smith"), ("Jamie", "Smith")]).await;
    let ev = event("evt_f1", "checkout.session.completed", fee_session(&req, 10000, "paid"));
    assert_eq!(webhook(&h, &ev).await, StatusCode::OK);

    let rows = fee_rows(&h).await;
    assert_eq!(rows.len(), 2);
    for (i, r) in rows.iter().enumerate() {
        assert_eq!(r.status, shared::FeeStatus::Paid);
        assert_eq!((r.payment_id.as_str(), r.line_no), (payment_id.as_str(), i as i64));
        assert_eq!((r.scouting_year.as_str(), r.amount_cents), ("2026-2027", 5000));
        assert_eq!((r.payer_name.as_str(), r.payer_email.as_str()), ("Pat Smith", "pat@example.com"));
        assert_eq!((r.stripe_session_id.as_str(), r.stripe_payment_intent_id.as_deref()), (sid.as_str(), Some("pi_fee")));
        assert_eq!(r.paid_at, "2026-10-01T12:00:00Z");
        assert!(r.review_reason.is_none());
    }
    assert_eq!((rows[0].scout_first_name.as_str(), rows[1].scout_first_name.as_str()), ("Alex", "Jamie"));
    assert_eq!(count(&h, "orders").await, 0, "fees never touch orders");

    let (s, body) = send(&h, Method::GET, &format!("/api/annual-fee/{payment_id}/status?session_id={sid}"), None).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(body["status"], "paid");
    assert_eq!(body["total_cents"], 10000);
    assert_eq!(body["payer_email"], "pat@example.com");
    assert_eq!(body["scouting_year"], "2026-2027");
    assert_eq!(body["scouts"][1], json!({"first_name": "Jamie", "last_name": "Smith"}));
}

#[tokio::test]
async fn duplicate_fee_webhooks_are_no_ops() {
    let h = harness();
    let (_, _, req) = start_fee(&h, &[("Alex", "Smith"), ("Jamie", "Smith")]).await;
    let ev = event("evt_d1", "checkout.session.completed", fee_session(&req, 10000, "paid"));
    webhook(&h, &ev).await;
    let before = fee_rows(&h).await;

    h.clock.fetch_add(60, Ordering::SeqCst);
    assert_eq!(webhook(&h, &ev).await, StatusCode::OK, "redelivery");
    let other = event("evt_d2", "checkout.session.async_payment_succeeded", fee_session(&req, 10000, "paid"));
    assert_eq!(webhook(&h, &other).await, StatusCode::OK, "a second event for the same session");

    assert_eq!(fee_rows(&h).await, before, "same rows, same paid_at");
    assert_eq!(count(&h, "stripe_events").await, 2);
}

#[tokio::test]
async fn status_reconciliation_and_webhook_record_the_session_once() {
    let h = harness();
    let (payment_id, sid, req) = start_fee(&h, &[("Alex", "Smith"), ("Jamie", "Smith")]).await;
    let uri = format!("/api/annual-fee/{payment_id}/status?session_id={sid}");

    // Still open at Stripe: pending, described from the session metadata, nothing stored.
    let open = SessionInfo::from_json(&fee_session(&req, 10000, "unpaid")).unwrap();
    *h.stripe.to_retrieve.lock().unwrap() = Some(open);
    let (s, body) = send(&h, Method::GET, &uri, None).await;
    assert_eq!((s, body["status"].as_str()), (StatusCode::OK, Some("pending")));
    assert_eq!((body["total_cents"].as_i64(), body["scouts"].as_array().map(Vec::len)), (Some(10000), Some(2)));
    assert_eq!(count(&h, "annual_fees").await, 0);

    // Paid at Stripe, webhook not here yet: the status poll records it.
    let paid = SessionInfo::from_json(&fee_session(&req, 10000, "paid")).unwrap();
    *h.stripe.to_retrieve.lock().unwrap() = Some(paid);
    let (_, body) = send(&h, Method::GET, &uri, None).await;
    assert_eq!(body["status"], "paid");
    assert_eq!(count(&h, "annual_fees").await, 2);

    // Then the webhook arrives: no new rows.
    webhook(&h, &event("evt_r1", "checkout.session.completed", fee_session(&req, 10000, "paid"))).await;
    assert_eq!(count(&h, "annual_fees").await, 2);

    // Once rows exist, Stripe isn't asked again.
    *h.stripe.to_retrieve.lock().unwrap() = None;
    let (s, body) = send(&h, Method::GET, &uri, None).await;
    assert_eq!((s, body["status"].as_str()), (StatusCode::OK, Some("paid")));
}

#[tokio::test]
async fn fee_status_checks_the_session_belongs_to_the_payment() {
    let h = harness();
    let (payment_id, sid, req) = start_fee(&h, &[("Alex", "Smith")]).await;
    let (other_id, other_sid, other_req) = start_fee(&h, &[("Jamie", "Smith")]).await;

    // Stripe returns a session for a different payment: rejected, nothing recorded.
    *h.stripe.to_retrieve.lock().unwrap() = Some(SessionInfo::from_json(&fee_session(&other_req, 5000, "paid")).unwrap());
    let (s, _) = send(&h, Method::GET, &format!("/api/annual-fee/{payment_id}/status?session_id={other_sid}"), None).await;
    assert_eq!(s, StatusCode::NOT_FOUND);
    assert_eq!(count(&h, "annual_fees").await, 0);

    // Recorded rows are only shown with their own session id.
    webhook(&h, &event("evt_s1", "checkout.session.completed", fee_session(&req, 5000, "paid"))).await;
    let (s, _) = send(&h, Method::GET, &format!("/api/annual-fee/{payment_id}/status?session_id={other_sid}"), None).await;
    assert_eq!(s, StatusCode::NOT_FOUND);
    let (s, _) = send(&h, Method::GET, &format!("/api/annual-fee/{payment_id}/status?session_id={sid}"), None).await;
    assert_eq!(s, StatusCode::OK);

    // Order ids aren't fee payments.
    let (s, _) = send(&h, Method::GET, "/api/annual-fee/some-order-id/status?session_id=cs_x", None).await;
    assert_eq!(s, StatusCode::NOT_FOUND);

    // An expired session reports expired.
    let mut expired = fee_session(&other_req, 5000, "unpaid");
    expired["status"] = json!("expired");
    *h.stripe.to_retrieve.lock().unwrap() = Some(SessionInfo::from_json(&expired).unwrap());
    let (_, body) = send(&h, Method::GET, &format!("/api/annual-fee/{other_id}/status?session_id={other_sid}"), None).await;
    assert_eq!(body["status"], "expired");
}

#[tokio::test]
async fn fee_amount_mismatch_records_needs_review() {
    let h = harness();
    let (payment_id, sid, req) = start_fee(&h, &[("Alex", "Smith"), ("Jamie", "Smith")]).await;
    webhook(&h, &event("evt_m1", "checkout.session.completed", fee_session(&req, 5000, "paid"))).await;
    let rows = fee_rows(&h).await;
    assert_eq!(rows.len(), 2);
    assert!(rows.iter().all(|r| r.status == shared::FeeStatus::NeedsReview));
    assert!(rows[0].review_reason.as_deref().unwrap().contains("5000"), "{:?}", rows[0].review_reason);
    let (_, body) = send(&h, Method::GET, &format!("/api/annual-fee/{payment_id}/status?session_id={sid}"), None).await;
    assert_eq!(body["status"], "needs_review");
}

#[tokio::test]
async fn expired_or_unpaid_fee_webhooks_write_nothing() {
    let h = harness();
    let (_, _, req) = start_fee(&h, &[("Alex", "Smith")]).await;
    let mut expired = fee_session(&req, 5000, "unpaid");
    expired["status"] = json!("expired");
    assert_eq!(webhook(&h, &event("evt_x1", "checkout.session.expired", expired)).await, StatusCode::OK);
    let unpaid = fee_session(&req, 5000, "unpaid");
    assert_eq!(webhook(&h, &event("evt_x2", "checkout.session.completed", unpaid)).await, StatusCode::OK);
    assert_eq!((count(&h, "annual_fees").await, count(&h, "stripe_events").await), (0, 0));
}

#[tokio::test]
async fn paid_fee_webhook_after_cutoff_is_still_recorded() {
    let h = harness();
    h.clock.store(utc("2027-01-31T23:50:00-05:00").timestamp(), Ordering::SeqCst);
    let (_, _, req) = start_fee(&h, &[("Alex", "Smith")]).await;
    h.clock.store(utc("2027-02-01T00:10:00-05:00").timestamp(), Ordering::SeqCst);
    assert_eq!(webhook(&h, &event("evt_l1", "checkout.session.completed", fee_session(&req, 5000, "paid"))).await, StatusCode::OK);
    let rows = fee_rows(&h).await;
    assert_eq!((rows.len(), rows[0].status), (1, shared::FeeStatus::Paid));
}

#[tokio::test]
async fn order_and_fee_webhooks_are_routed_by_reference_prefix() {
    let h = harness();
    let (order_id, order_sid) = place(&h, wreaths(1)).await;
    let (_, _, req) = start_fee(&h, &[("Alex", "Smith")]).await;
    webhook(&h, &completed_event("evt_o", &order_id, &order_sid, 3500)).await;
    webhook(&h, &event("evt_f", "checkout.session.completed", fee_session(&req, 5000, "paid"))).await;
    assert_eq!(order(&h, &order_id).await.status.as_str(), "paid");
    assert_eq!(count(&h, "annual_fees").await, 1);
    assert_eq!(count(&h, "orders").await, 1);
}

// ---- admin ----------------------------------------------------------------------------------

/// A `Cookie` header value for the admin the harness seeded: a real `admin_users` row with a
/// live `admin_sessions` row, exactly what a passkey sign-in leaves behind.
fn admin_cookie(h: &Harness) -> String {
    format!("admin_session={}", h.admin_token)
}

/// GET as a signed-in admin (or signed out); returns status, headers, and body text.
async fn admin_get(h: &Harness, uri: &str, signed_in: bool) -> (StatusCode, axum::http::HeaderMap, String) {
    let mut b = Request::builder().method(Method::GET).uri(uri);
    if signed_in {
        b = b.header("cookie", admin_cookie(h));
    }
    let resp = h.app.clone().oneshot(b.body(Body::empty()).unwrap()).await.unwrap();
    let (status, headers) = (resp.status(), resp.headers().clone());
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    (status, headers, String::from_utf8(bytes.to_vec()).unwrap())
}

/// Pay for `scouts` through the webhook; `amount` overrides the correct total.
async fn pay_fee(h: &Harness, scouts: &[(&str, &str)], amount: Option<i64>) {
    let (payment_id, _, req) = start_fee(h, scouts).await;
    let total = amount.unwrap_or(5000 * scouts.len() as i64);
    webhook(h, &event(&format!("evt_{payment_id}"), "checkout.session.completed", fee_session(&req, total, "paid"))).await;
}

async fn insert_old_year_fee(h: &Harness, first: &str, last: &str) {
    let row = db::AnnualFeeRow {
        payment_id: "af_old".into(),
        line_no: 0,
        status: shared::FeeStatus::Paid,
        review_reason: None,
        scouting_year: "2025-2026".into(),
        scout_first_name: first.into(),
        scout_last_name: last.into(),
        amount_cents: 4000,
        payer_name: "Old Payer".into(),
        payer_email: "old@example.com".into(),
        stripe_session_id: "cs_old".into(),
        stripe_payment_intent_id: None,
        paid_at: "2025-10-01T12:00:00Z".into(),
    };
    h.db.call(move |c| db::insert_fee_payment(c, None, &[row], "now")).await.unwrap();
}

#[tokio::test]
async fn admin_fee_routes_redirect_when_signed_out() {
    let h = harness();
    for uri in ["/admin/annual-fees", "/admin/annual-fees.csv", "/admin/annual-fees?year=2026-2027"] {
        let (s, headers, _) = admin_get(&h, uri, false).await;
        assert_eq!(s, StatusCode::SEE_OTHER, "{uri}");
        assert_eq!(headers.get("location").unwrap(), "/admin", "{uri}");
    }
}

#[tokio::test]
async fn admin_page_shows_fee_summary_and_links() {
    let h = harness();
    pay_fee(&h, &[("Alex", "Smith"), ("Jamie", "Smith")], None).await;
    pay_fee(&h, &[("Sam", "Jones")], Some(1)).await;
    let (s, headers, html) = admin_get(&h, "/admin", true).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(headers.get("cache-control").unwrap(), "no-store");
    assert!(html.contains("Signed in as admin@example.com"), "{html}");
    assert!(html.contains("Download orders CSV"), "{html}");
    assert!(html.contains("Annual camping fees 2026-2027"), "{html}");
    assert!(html.contains("<th>Scouts paid</th><td class=\"n\">2</td>"), "{html}");
    // Sum of the recorded per-scout amounts, needs_review rows included (their money arrived).
    assert!(html.contains("$150.00"), "{html}");
    assert!(html.contains("<th>Checkouts</th><td class=\"n\">2</td>"), "{html}");
    assert!(html.contains("<span class=\"alert\">1</span>"), "needs review is highlighted: {html}");
    assert!(html.contains("January 31, 2027 at 11:59 PM") && html.contains("<strong>open</strong>"), "{html}");
    assert!(html.contains("href=\"/admin/annual-fees\">View annual fee report"), "{html}");
    assert!(html.contains("href=\"/admin/annual-fees.csv\">Download annual fees CSV"), "{html}");
    assert!(html.contains("Log out"));

    // Without the config block the section is omitted.
    let h = harness_with(CATALOG.split("annual_fee:").next().unwrap());
    let (_, _, html) = admin_get(&h, "/admin", true).await;
    assert!(html.contains("Download orders CSV") && !html.contains("Annual camping fees"), "{html}");
}

#[tokio::test]
async fn admin_fee_report_shows_totals_review_table_and_duplicates() {
    let h = harness();
    pay_fee(&h, &[("Zed", "Adams"), ("Alex", "Smith")], None).await;
    set_clock(&h, "2026-10-01T13:00:00Z");
    pay_fee(&h, &[("ALEX", "smith")], None).await; // a second parent paid for the same scout
    set_clock(&h, "2026-10-01T14:00:00Z");
    pay_fee(&h, &[("<b>Bobby</b>", "Tables & Co")], Some(1)).await;

    let (s, headers, html) = admin_get(&h, "/admin/annual-fees", true).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(headers.get("cache-control").unwrap(), "no-store");
    assert!(html.contains("<h1>Annual camping fees 2026-2027</h1>"), "{html}");
    assert!(html.contains("<th>Scouts paid</th><td class=\"n\">3</td>"), "{html}");
    assert!(html.contains("<th>Checkouts</th><td class=\"n\">3</td>"), "{html}");
    assert!(html.contains("$200.00"), "{html}");

    // Needs review comes first and is escaped.
    let review = html.find("Needs review</h2>").expect("needs review table");
    let paid = html.find("Paid scouts (3)").expect("paid table");
    assert!(review < paid);
    assert!(html.contains("&lt;b&gt;Bobby&lt;/b&gt; Tables &amp; Co"), "{html}");
    assert!(!html.contains("<b>Bobby"), "{html}");
    assert!(html.contains("Stripe amount 1 != 1 x 5000") && html.contains("pi_fee"), "{html}");

    // Paid table: dates local; mailto; duplicates flagged.
    assert!(html.contains("<td>2026-10-01</td>"), "{html}");
    assert!(html.contains("<a href=\"mailto:pat@example.com\">pat@example.com</a>"), "{html}");
    assert_eq!(html.matches("possible duplicate").count(), 2, "{html}");
    assert!(html.contains("href=\"/admin/annual-fees.csv?year=2026-2027\""), "{html}");
    assert!(html.contains("href=\"/admin\""), "{html}");
}

#[tokio::test]
async fn admin_fee_report_and_csv_filter_by_year() {
    let h = harness();
    pay_fee(&h, &[("Alex", "Smith")], None).await;
    insert_old_year_fee(&h, "Old", "Timer").await;

    let (_, _, html) = admin_get(&h, "/admin/annual-fees", true).await;
    assert!(html.contains("Smith") && !html.contains("Timer"), "defaults to the configured year: {html}");
    assert!(html.contains("<a href=\"/admin/annual-fees?year=2025-2026\">2025-2026</a>"), "{html}");

    let (_, _, html) = admin_get(&h, "/admin/annual-fees?year=2025-2026", true).await;
    assert!(html.contains("Timer") && !html.contains(">Smith<"), "{html}");
    assert!(html.contains("$40.00") && !html.contains("Payments close"), "{html}");

    // CSV: one year, or all years sorted by year.
    let (s, headers, csv) = admin_get(&h, "/admin/annual-fees.csv?year=2026-2027", true).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(headers.get("content-disposition").unwrap(), "attachment; filename=\"annual-fees-2026-2027.csv\"");
    assert_eq!(headers.get("cache-control").unwrap(), "no-store");
    let csv = csv.trim_start_matches('\u{feff}');
    let mut lines = csv.lines();
    assert_eq!(
        lines.next().unwrap(),
        "scouting_year,scout_last_name,scout_first_name,amount,status,paid_at,payer_name,payer_email,payment_id,stripe_payment_intent_id,review_reason"
    );
    let row = lines.next().unwrap();
    assert!(row.starts_with("2026-2027,Smith,Alex,$50.00,paid,2026-10-01T12:00:00Z,Pat Smith,pat@example.com,af_"), "{row}");
    assert!(lines.next().is_none());

    let (_, headers, csv) = admin_get(&h, "/admin/annual-fees.csv", true).await;
    assert_eq!(headers.get("content-disposition").unwrap(), "attachment; filename=\"annual-fees-all.csv\"");
    let years: Vec<&str> = csv.lines().skip(1).map(|l| l.split(',').next().unwrap()).collect();
    assert_eq!(years, ["2025-2026", "2026-2027"]);
}

fn set_clock(h: &Harness, at: &str) {
    h.clock.store(utc(at).timestamp(), Ordering::SeqCst);
}

#[tokio::test]
async fn admin_fee_report_and_csv_are_sorted_by_date_paid_ascending() {
    let h = harness();
    set_clock(&h, "2026-10-01T12:00:00Z");
    pay_fee(&h, &[("Zed", "Zimmer")], None).await;
    set_clock(&h, "2026-10-02T12:00:00Z");
    pay_fee(&h, &[("Alex", "Adams")], None).await;
    set_clock(&h, "2026-10-03T12:00:00Z");
    pay_fee(&h, &[("Mia", "Miller")], None).await;

    let (_, _, html) = admin_get(&h, "/admin/annual-fees", true).await;
    let pos = |n: &str| html.find(&format!("<td>{n}</td>")).unwrap_or_else(|| panic!("{n} missing: {html}"));
    assert!(pos("Zimmer") < pos("Adams") && pos("Adams") < pos("Miller"), "{html}");

    let (_, _, csv) = admin_get(&h, "/admin/annual-fees.csv", true).await;
    let last_names: Vec<&str> = csv.lines().skip(1).map(|l| l.split(',').nth(1).unwrap()).collect();
    assert_eq!(last_names, ["Zimmer", "Adams", "Miller"]);
}

/// Place an order at `placed` and pay it at `paid` (with `amount` as Stripe's total).
async fn pay_order_at(h: &Harness, lines: Value, placed: &str, paid: &str, amount: i64) -> String {
    set_clock(h, placed);
    let (order_id, sid) = place(h, lines).await;
    set_clock(h, paid);
    let status = webhook(h, &completed_event(&format!("evt_{order_id}"), &order_id, &sid, amount)).await;
    assert_eq!(status, StatusCode::OK);
    order_id
}

#[tokio::test]
async fn admin_order_routes_redirect_when_signed_out() {
    let h = harness();
    let (s, headers, _) = admin_get(&h, "/admin/orders", false).await;
    assert_eq!(s, StatusCode::SEE_OTHER);
    assert_eq!(headers.get("location").unwrap(), "/admin");
}

#[tokio::test]
async fn admin_page_links_to_order_report() {
    let h = harness();
    let (_, _, html) = admin_get(&h, "/admin", true).await;
    assert!(html.contains("href=\"/admin/orders\">View orders report"), "{html}");
}

#[tokio::test]
async fn admin_order_report_shows_summary_review_table_and_orders_by_date_paid() {
    let h = harness();
    // Placed in the opposite order to how they were paid.
    pay_order_at(&h, wreaths(2), "2026-10-01T08:00:00Z", "2026-10-03T12:00:00Z", 7000).await;
    pay_order_at(&h, json!([{"item_id": "box", "qty": 1}]), "2026-10-02T08:00:00Z", "2026-10-02T12:00:00Z", 5500).await;
    pay_order_at(&h, wreaths(1), "2026-10-02T09:00:00Z", "2026-10-04T12:00:00Z", 1).await; // needs review
    set_clock(&h, "2026-10-05T12:00:00Z");
    place(&h, wreaths(5)).await; // pending: never paid, so not reported

    let (s, headers, html) = admin_get(&h, "/admin/orders", true).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(headers.get("cache-control").unwrap(), "no-store");
    assert!(html.contains("<h1>Orders</h1>"), "{html}");
    assert!(html.contains("<th>Orders paid</th><td class=\"n\">2</td>"), "{html}");
    assert!(html.contains("<th>Total collected (before Stripe fees)</th><td class=\"n\">$125.00</td>"), "{html}");
    assert!(html.contains("<th>Needs review</th><td class=\"n\"><span class=\"alert\">1</span></td>"), "{html}");

    assert!(html.contains("Needs review</h2>") && html.contains("Stripe amount 1 != order total 3500"), "{html}");
    let review = html.find("Needs review</h2>").unwrap();
    let paid = html.find("Paid orders (2)").expect("paid table");
    assert!(review < paid, "{html}");

    // Paid table: ascending by date paid, so the box (paid the 2nd) precedes the wreaths (the 3rd).
    let paid_html = &html[paid..];
    let box_at = paid_html.find("1 × Boxed Wreath").expect("box line");
    let wreath_at = paid_html.find("2 × Wreath").expect("wreath line");
    assert!(box_at < wreath_at, "{html}");
    assert!(paid_html.contains("<td>2026-10-02</td>") && paid_html.contains("<td>2026-10-03</td>"), "{html}");
    assert!(paid_html.contains("Pat Smith"), "{html}");
    assert!(paid_html.contains("<a href=\"mailto:pat@example.com\">pat@example.com</a>"), "{html}");
    assert!(!html.contains("5 × Wreath"), "pending orders are left out: {html}");
    assert!(html.contains("href=\"/admin/export.csv\"") && html.contains("href=\"/admin\""), "{html}");
}

#[tokio::test]
async fn admin_order_report_with_no_orders_says_so() {
    let h = harness();
    let (s, _, html) = admin_get(&h, "/admin/orders", true).await;
    assert_eq!(s, StatusCode::OK);
    assert!(html.contains("Paid orders (0)") && html.contains("No paid orders yet."), "{html}");
    assert!(!html.contains("Needs review</h2>"), "{html}");
}

#[tokio::test]
async fn admin_orders_csv_is_sorted_by_date_paid_ascending() {
    let h = harness();
    let late = pay_order_at(&h, wreaths(1), "2026-10-01T08:00:00Z", "2026-10-03T12:00:00Z", 3500).await;
    let early = pay_order_at(&h, wreaths(1), "2026-10-02T08:00:00Z", "2026-10-02T12:00:00Z", 3500).await;
    let (_, _, csv) = admin_get(&h, "/admin/export.csv", true).await;
    let ids: Vec<&str> = csv.lines().skip(1).map(|l| l.split(',').next().unwrap()).collect();
    assert_eq!(ids, [early.as_str(), late.as_str()]);
}

// ---- TroopTrack sync ------------------------------------------------------------------------

/// A fake TroopTrack API on a random local port: user "treasurer" / "pw" signs in and gets
/// token "tok"; every other endpoint requires that token. Returns the base URL.
async fn fake_trooptrack() -> String {
    use axum::{Json, http::HeaderMap, routing::{get, post}};
    fn authed(h: &HeaderMap) -> bool {
        h.get("x-partner-token").is_some_and(|v| v == "partner") && h.get("x-user-token").is_some_and(|v| v == "tok")
    }
    let app = Router::new()
        .route(
            "/v1/tokens",
            post(|h: HeaderMap| async move {
                let ok = h.get("x-username").is_some_and(|v| v == "treasurer")
                    && h.get("x-user-password").is_some_and(|v| v == "pw");
                if ok {
                    (StatusCode::OK, Json(json!({"users": [{"token": "tok", "user_id": 1}]})))
                } else {
                    (StatusCode::UNAUTHORIZED, Json(json!({"error": "bad login"})))
                }
            }),
        )
        .route(
            "/v1/users",
            get(|h: HeaderMap| async move {
                if !authed(&h) {
                    return (StatusCode::UNAUTHORIZED, Json(json!({})));
                }
                (StatusCode::OK, Json(json!({"users": [
                    {"user_id": 7, "first_name": "Alex", "last_name": "Smith", "scout": true},
                    {"user_id": 8, "first_name": "Pat", "last_name": "Smith", "scout": false},
                    {"user_id": 9, "first_name": "Sam", "last_name": "Doe"}
                ]})))
            }),
        )
        .route(
            "/v1/events",
            get(|h: HeaderMap| async move {
                if !authed(&h) {
                    return (StatusCode::UNAUTHORIZED, Json(json!({})));
                }
                (StatusCode::OK, Json(json!({"events": [
                    {"event_id": "101", "title": "Fall Campout", "event_type": "Campout", "activity_at": "2026-09-18T18:00:00.000-04:00"},
                    {"event_id": "102", "title": "PLC", "event_type": "Meeting", "activity_at": "2026-09-20T19:00:00.000-04:00"}
                ]})))
            }),
        )
        .route(
            "/v1/events/{id}",
            get(|h: HeaderMap, axum::extract::Path(id): axum::extract::Path<i64>| async move {
                if !authed(&h) || id != 101 {
                    return (StatusCode::NOT_FOUND, Json(json!({})));
                }
                (StatusCode::OK, Json(json!({
                    "event": {"event_id": 101, "title": "Fall Campout", "event_type": "Campout", "dues": "40.0",
                              "camping_nights": 2, "hiking_miles": 0, "is_registration_closed?": true},
                    "invitees": [
                        {"user_id": 7, "name": "Alex Smith", "rsvp_status": "yes", "attended": "yes"},
                        {"user_id": 8, "name": "Pat Smith", "rsvp_status": "yes", "attended": "yes"},
                        {"user_id": 9, "name": "Sam Doe", "rsvp_status": "no", "attended": "no"}
                    ]
                })))
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    format!("http://{addr}")
}

async fn tt_harness() -> Harness {
    let base_url = fake_trooptrack().await;
    harness_full(CATALOG, Some(trooptrack::TtConfig { base_url, partner_token: "partner".into() }))
}

/// POST the sync form as a signed-in admin.
async fn tt_post(h: &Harness, form: &str, origin: Option<&str>) -> (StatusCode, String) {
    let mut b = Request::builder()
        .method(Method::POST)
        .uri("/admin/trooptrack")
        .header("content-type", "application/x-www-form-urlencoded")
        .header("cookie", admin_cookie(h));
    if let Some(o) = origin {
        b = b.header("origin", o);
    }
    let resp = h.app.clone().oneshot(b.body(Body::from(form.to_string())).unwrap()).await.unwrap();
    let status = resp.status();
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    (status, String::from_utf8(bytes.to_vec()).unwrap())
}

const TT_FORM: &str = "username=treasurer&password=pw&start_on=2026-08-01&end_on=2027-07-31&event_types=Campout";

#[tokio::test]
async fn trooptrack_routes_redirect_when_signed_out() {
    let h = tt_harness().await;
    let (s, headers, _) = admin_get(&h, "/admin/trooptrack", false).await;
    assert_eq!((s, headers.get("location").unwrap().to_str().unwrap()), (StatusCode::SEE_OTHER, "/admin"));
    let req = Request::builder()
        .method(Method::POST)
        .uri("/admin/trooptrack")
        .header("content-type", "application/x-www-form-urlencoded")
        .body(Body::from(TT_FORM))
        .unwrap();
    let resp = h.app.clone().oneshot(req).await.unwrap();
    assert_eq!(resp.headers().get("location").unwrap(), "/admin");
}

#[tokio::test]
async fn trooptrack_page_without_partner_token_says_sync_is_off() {
    let h = harness();
    let (s, _, html) = admin_get(&h, "/admin/trooptrack", true).await;
    assert_eq!(s, StatusCode::OK);
    assert!(html.contains("TroopTrack sync is off"), "{html}");
    assert!(!html.contains("<form"), "{html}");
    let (_, _, admin) = admin_get(&h, "/admin", true).await;
    assert!(!admin.contains("/admin/trooptrack"), "{admin}");
}

#[tokio::test]
async fn trooptrack_page_defaults_to_the_catalog_scouting_year() {
    let h = tt_harness().await;
    let (_, headers, html) = admin_get(&h, "/admin/trooptrack", true).await;
    assert_eq!(headers.get("cache-control").unwrap(), "no-store");
    assert!(html.contains("name=\"start_on\" type=\"date\" required value=\"2026-08-01\""), "{html}");
    assert!(html.contains("name=\"end_on\" type=\"date\" required value=\"2027-07-31\""), "{html}");
    assert!(html.contains("value=\"Campout\""), "{html}");
    assert!(html.contains("Not synced yet"), "{html}");
    let (_, _, admin) = admin_get(&h, "/admin", true).await;
    assert!(admin.contains("href=\"/admin/trooptrack\""), "{admin}");
}

#[tokio::test]
async fn trooptrack_sync_stores_campout_attendance() {
    let h = tt_harness().await;
    let (s, html) = tt_post(&h, TT_FORM, Some("https://fundraiser.test")).await;
    assert_eq!(s, StatusCode::OK);
    assert!(html.contains("<strong>Synced.</strong> 3 members (1 youth), 1 events, 2 attendees."), "{html}");
    assert!(html.contains("Event types in that date range: Campout, Meeting."), "{html}");
    assert!(html.contains("1 members couldn't be classified"), "{html}");
    assert!(html.contains("<td>Doe</td><td>Sam</td>"), "{html}");
    assert!(html.contains("<td>Fall Campout</td><td>Campout</td><td class=\"n\">1</td>"), "{html}");
    assert!(!html.contains("PLC"), "{html}");
    assert!(!html.contains("No one is marked as attending"), "{html}");
    assert!(html.contains("No campout rate set"), "{html}");
    assert!(html.contains("by admin@example.com"), "{html}");
    // The form keeps the username but never echoes the password.
    assert!(html.contains("value=\"treasurer\""), "{html}");
    assert!(!html.contains("value=\"pw\""), "{html}");

    let events = h.db.call(|c| db::list_tt_events(c)).await.unwrap();
    assert_eq!(events.len(), 1);
    assert_eq!((events[0].youth_attended, events[0].adults_attended, events[0].unknown_attended), (1, 1, 0));

    // Syncing again is idempotent.
    tt_post(&h, TT_FORM, None).await;
    let n: i64 = h.db.call(|c| c.query_row("SELECT COUNT(*) FROM tt_attendance", [], |r| r.get(0))).await.unwrap();
    assert_eq!(n, 3);
}

#[tokio::test]
async fn trooptrack_sync_with_wrong_password_stores_nothing() {
    let h = tt_harness().await;
    let (s, html) = tt_post(&h, &TT_FORM.replace("password=pw", "password=nope"), None).await;
    assert_eq!(s, StatusCode::OK);
    assert!(html.contains("didn't accept that username and password"), "{html}");
    assert!(html.contains("Not synced yet"), "{html}");
    assert!(h.db.call(|c| db::last_tt_sync(c)).await.unwrap().is_none());
}

#[tokio::test]
async fn trooptrack_sync_validates_the_form() {
    let h = tt_harness().await;
    let (_, html) = tt_post(&h, &TT_FORM.replace("end_on=2027-07-31", "end_on=2026-07-01"), None).await;
    assert!(html.contains("must be after the start date"), "{html}");
    let (_, html) = tt_post(&h, &TT_FORM.replace("end_on=2027-07-31", "end_on=2028-07-31"), None).await;
    assert!(html.contains("at most 400 days"), "{html}");
    let (_, html) = tt_post(&h, &TT_FORM.replace("password=pw", "password="), None).await;
    assert!(html.contains("Enter your TroopTrack username and password"), "{html}");
}

#[tokio::test]
async fn trooptrack_sync_refuses_a_foreign_origin() {
    let h = tt_harness().await;
    let (s, _) = tt_post(&h, TT_FORM, Some("https://evil.example")).await;
    assert_eq!(s, StatusCode::FORBIDDEN);
    assert!(h.db.call(|c| db::last_tt_sync(c)).await.unwrap().is_none());
}

// ---- Scout matching -------------------------------------------------------------------------

/// A harness with TroopTrack members and paid fees for "Bobby Smith", "Alex Jones" and
/// "Katie Brwon".
async fn matching_harness() -> Harness {
    let h = harness();
    let users = vec![
        db::TtUser { tt_user_id: 7, first_name: "Robert".into(), last_name: "Smith".into(), kind: db::MemberKind::Youth },
        db::TtUser { tt_user_id: 8, first_name: "Alex".into(), last_name: "Jones".into(), kind: db::MemberKind::Youth },
        db::TtUser { tt_user_id: 9, first_name: "Katie".into(), last_name: "Brown".into(), kind: db::MemberKind::Youth },
        db::TtUser { tt_user_id: 10, first_name: "Pat".into(), last_name: "Smith".into(), kind: db::MemberKind::Adult },
    ];
    let run = db::TtSyncRun {
        synced_by: ADMIN.into(),
        synced_at: "2026-10-01T00:00:00Z".into(),
        start_on: "2026-08-01".into(),
        end_on: "2027-07-31".into(),
        event_types: "Campout".into(),
        users: 4,
        events: 0,
        attendees: 0,
    };
    h.db.call(move |c| db::store_tt_snapshot(c, &db::TtSnapshot { users, ..Default::default() }, &run)).await.unwrap();
    pay_fee(&h, &[("Bobby", "Smith"), ("Alex", "Jones"), ("Katie", "Brwon")], None).await;
    h
}

/// POST a matching action; returns status and Location.
async fn match_post(h: &Harness, form: &str) -> (StatusCode, String) {
    let req = Request::builder()
        .method(Method::POST)
        .uri("/admin/scout-matching")
        .header("content-type", "application/x-www-form-urlencoded")
        .header("cookie", admin_cookie(h))
        .body(Body::from(format!("year=2026-2027&{form}")))
        .unwrap();
    let resp = h.app.clone().oneshot(req).await.unwrap();
    let loc = resp.headers().get("location").map(|l| l.to_str().unwrap().to_string()).unwrap_or_default();
    (resp.status(), loc)
}

async fn fee_id(h: &Harness, first: &str) -> i64 {
    let first = first.to_string();
    h.db.call(move |c| c.query_row("SELECT id FROM annual_fees WHERE scout_first_name = ?1", [first], |r| r.get(0))).await.unwrap()
}

#[tokio::test]
async fn scout_matching_redirects_when_signed_out() {
    let h = harness();
    let (s, headers, _) = admin_get(&h, "/admin/scout-matching", false).await;
    assert_eq!((s, headers.get("location").unwrap().to_str().unwrap()), (StatusCode::SEE_OTHER, "/admin"));
    let req = Request::builder()
        .method(Method::POST)
        .uri("/admin/scout-matching")
        .header("content-type", "application/x-www-form-urlencoded")
        .body(Body::from("year=2026-2027&action=auto"))
        .unwrap();
    let resp = h.app.clone().oneshot(req).await.unwrap();
    assert_eq!(resp.headers().get("location").unwrap(), "/admin");
}

#[tokio::test]
async fn scout_matching_without_trooptrack_data_says_to_sync_first() {
    let h = harness();
    pay_fee(&h, &[("Bobby", "Smith")], None).await;
    let (_, headers, html) = admin_get(&h, "/admin/scout-matching", true).await;
    assert_eq!(headers.get("cache-control").unwrap(), "no-store");
    assert!(html.contains("Sync from TroopTrack</a> first"), "{html}");
    assert!(!html.contains("Suggest likely matches"), "{html}");
    let (_, _, admin) = admin_get(&h, "/admin", true).await;
    assert!(admin.contains("href=\"/admin/scout-matching\""), "{admin}");
}

#[tokio::test]
async fn scout_matching_links_exact_names_then_suggestions_on_acceptance() {
    let h = matching_harness().await;
    let (_, _, html) = admin_get(&h, "/admin/scout-matching", true).await;
    assert!(html.contains("<h2>Waiting for a match (3)</h2>"), "{html}");
    assert!(html.contains("Suggest likely matches"), "{html}");
    // Adults aren't offered for linking.
    assert!(html.contains("Smith, Robert") && !html.contains("Smith, Pat"), "{html}");

    let (s, loc) = match_post(&h, "action=auto").await;
    assert_eq!((s, loc.as_str()), (StatusCode::SEE_OTHER, "/admin/scout-matching?year=2026-2027&notice=exact%3A1"));
    let (_, _, html) = admin_get(&h, &loc, true).await;
    assert!(html.contains("Linked 1 exact name matches."), "{html}");
    assert!(html.contains("<td>Alex Jones</td><td>Alex Jones</td><td>exact name</td>"), "{html}");

    let (bobby, katie) = (fee_id(&h, "Bobby").await, fee_id(&h, "Katie").await);
    let (_, loc) = match_post(&h, "action=suggest").await;
    assert_eq!(loc, "/admin/scout-matching?year=2026-2027&notice=suggested%3A2");
    let (_, _, html) = admin_get(&h, &loc, true).await;
    assert!(html.contains("Found 2 likely matches."), "{html}");
    assert!(
        html.contains("<strong>Robert Smith</strong> <small>(high confidence: “Bobby” is a common nickname for Robert; last name matches)</small>"),
        "{html}"
    );
    assert!(html.contains("<strong>Katie Brown</strong> <small>(medium confidence: first name matches; last name “Brwon” looks like a typo of Brown)</small>"), "{html}");

    // Suggestions don't count as links until accepted.
    let links: i64 = h.db.call(|c| c.query_row("SELECT COUNT(*) FROM scout_links", [], |r| r.get(0))).await.unwrap();
    assert_eq!(links, 1);
    match_post(&h, &format!("action=accept&fee_id={bobby}")).await;
    match_post(&h, &format!("action=reject&fee_id={katie}")).await;

    let (_, _, html) = admin_get(&h, "/admin/scout-matching", true).await;
    assert!(html.contains("<td>Bobby Smith</td><td>Robert Smith</td><td>accepted suggestion</td>"), "{html}");
    assert!(html.contains("<h2>Waiting for a match (1)</h2>"), "{html}");
    assert!(!html.contains("looks like a typo"), "{html}");
    // The rejected pair isn't suggested again.
    let (_, loc) = match_post(&h, "action=suggest").await;
    assert!(loc.ends_with("notice=suggested%3A0"), "{loc}");

    // Link Katie by hand instead, then undo it.
    let (_, loc) = match_post(&h, &format!("action=link&fee_id={katie}&tt_user_id=9")).await;
    assert_eq!(loc, "/admin/scout-matching?year=2026-2027");
    let (_, _, html) = admin_get(&h, "/admin/scout-matching", true).await;
    assert!(html.contains("<td>Katie Brwon</td><td>Katie Brown</td><td>by hand</td>"), "{html}");
    assert!(html.contains("Every payment is linked."), "{html}");
    assert!(!html.contains("Suggest likely matches"), "{html}");
    match_post(&h, &format!("action=unlink&fee_id={katie}")).await;
    let (_, _, html) = admin_get(&h, "/admin/scout-matching", true).await;
    assert!(html.contains("<h2>Waiting for a match (1)</h2>"), "{html}");
}

#[tokio::test]
async fn scout_matching_reports_bad_links() {
    let h = matching_harness().await;
    let katie = fee_id(&h, "Katie").await;
    let (_, loc) = match_post(&h, &format!("action=link&fee_id={katie}&tt_user_id=")).await;
    assert!(loc.ends_with("notice=bad-link"), "{loc}");
    let (_, loc) = match_post(&h, &format!("action=link&fee_id={katie}&tt_user_id=999")).await;
    assert!(loc.ends_with("notice=bad-link"), "{loc}");
    let (_, loc) = match_post(&h, &format!("action=accept&fee_id={katie}")).await;
    assert!(loc.ends_with("notice=no-suggestion"), "{loc}");
    let (s, _) = match_post(&h, "action=explode").await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    // Unknown notice codes are ignored rather than echoed.
    let (_, _, html) = admin_get(&h, "/admin/scout-matching?notice=%3Cscript%3E", true).await;
    assert!(!html.contains("<script>"), "{html}");
}

#[tokio::test]
async fn scout_matching_refuses_a_foreign_origin() {
    let h = matching_harness().await;
    let req = Request::builder()
        .method(Method::POST)
        .uri("/admin/scout-matching")
        .header("content-type", "application/x-www-form-urlencoded")
        .header("cookie", admin_cookie(&h))
        .header("origin", "https://evil.example")
        .body(Body::from("year=2026-2027&action=auto"))
        .unwrap();
    assert_eq!(h.app.clone().oneshot(req).await.unwrap().status(), StatusCode::FORBIDDEN);
}

// ---- passkey sign-in tests ----
//
// The software authenticator cannot store resident keys or return a user handle the way a real
// discoverable credential does, so these tests tell it which credential to use (`allowCredentials`)
// and add the user handle to its response, exactly as the round-trip test in `auth/ceremony.rs`
// does. Real browser behaviour (the credentials.get prompt, `webauthn.js`) is not covered here.

use webauthn_authenticator_rs::{WebauthnAuthenticator, softpasskey::SoftPasskey};
use webauthn_rs::prelude::{Base64UrlSafeData, CreationChallengeResponse, RequestChallengeResponse, Url, Uuid};

const ADMIN_HANDLE: &str = "00000000-0000-4000-8000-000000000001";
const SIGN_IN_FAILED: &str = "Sign-in failed";

type JsonReply = (StatusCode, axum::http::HeaderMap, Value);

fn fundraiser_origin() -> Url {
    Url::parse("https://fundraiser.test").unwrap()
}

/// A software authenticator holding one credential registered for an admin, which is also
/// stored as that admin's passkey.
struct Soft {
    authenticator: WebauthnAuthenticator<SoftPasskey>,
    credential_id: String,
}

fn enroll(h: &Harness, email: &str, handle: &str) -> Soft {
    let ceremony = Ceremony::new("https://fundraiser.test").unwrap();
    let mut authenticator = WebauthnAuthenticator::new(SoftPasskey::new(true));
    let user = t15_fundraiser::auth::ceremony::RegistrationUser {
        webauthn_id: handle.parse().unwrap(),
        email,
        display_name: "Test",
    };
    let started = ceremony.start_registration(&user, &[]).unwrap();
    let mut options: Value = serde_json::from_str(&started.options_json).unwrap();
    options["publicKey"]["authenticatorSelection"] = json!({"requireResidentKey": false, "userVerification": "required"});
    let options: CreationChallengeResponse = serde_json::from_value(options).unwrap();
    let reg = authenticator.do_registration(fundraiser_origin(), options).unwrap();
    let new = ceremony.finish_registration(&serde_json::to_string(&reg).unwrap(), &started.state_json).unwrap();
    let (cred, json, email, now) = (new.credential_id.clone(), new.passkey_json, email.to_string(), utc("2026-10-01T12:00:00Z"));
    h.db.call_blocking(move |c| {
        let user = store::find_user_by_email(c, &email)?.unwrap();
        store::add_passkey(c, user.id, &cred, &json, "test key", now)
    })
    .unwrap();
    Soft { authenticator, credential_id: new.credential_id }
}

impl Soft {
    /// Answers the `options` of a `/start` response the way a browser would.
    fn assert(&mut self, started: &Value, handle: &str) -> Value {
        let mut options = started["options"].clone();
        options["publicKey"]["allowCredentials"] = json!([{"type": "public-key", "id": self.credential_id}]);
        let options: RequestChallengeResponse = serde_json::from_value(options).unwrap();
        let mut assertion = self.authenticator.do_authentication(fundraiser_origin(), options).unwrap();
        let uuid: Uuid = handle.parse().unwrap();
        assertion.response.user_handle = Some(Base64UrlSafeData::from(uuid.as_bytes().to_vec()));
        serde_json::to_value(&assertion).unwrap()
    }
}

async fn post_raw(h: &Harness, uri: &str, body: &str, content_type: Option<&str>, cookie: Option<String>, origin: Option<&str>) -> JsonReply {
    let mut b = Request::builder().method(Method::POST).uri(uri);
    if let Some(ct) = content_type {
        b = b.header("content-type", ct);
    }
    if let Some(c) = cookie {
        b = b.header("cookie", c);
    }
    if let Some(o) = origin {
        b = b.header("origin", o);
    }
    let resp = h.app.clone().oneshot(b.body(Body::from(body.to_string())).unwrap()).await.unwrap();
    let (status, headers) = (resp.status(), resp.headers().clone());
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    (status, headers, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
}

async fn post_json(h: &Harness, uri: &str, body: Value, cookie: Option<String>) -> JsonReply {
    post_raw(h, uri, &body.to_string(), Some("application/json"), cookie, Some("https://fundraiser.test")).await
}

async fn login_start(h: &Harness) -> Value {
    let (s, _, v) = post_json(h, "/admin/login/start", json!({}), None).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    v
}

fn finish_body(started: &Value, response: Value) -> Value {
    json!({"challenge_id": started["challenge_id"], "response": response})
}

fn assert_generic_failure(r: &JsonReply) {
    assert_eq!(r.0, StatusCode::UNAUTHORIZED, "{}", r.2);
    assert_eq!(r.2, json!({"error": SIGN_IN_FAILED}));
    assert!(r.1.get("set-cookie").is_none(), "{:?}", r.1);
}

fn count_challenges(h: &Harness) -> i64 {
    h.db.call_blocking(|c| c.query_row("SELECT COUNT(*) FROM admin_webauthn_challenges", [], |r| r.get(0))).unwrap()
}

#[tokio::test]
async fn signed_out_admin_page_offers_passkey_sign_in() {
    let h = harness();
    let (status, headers, html) = admin_get(&h, "/admin", false).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(headers.get("cache-control").unwrap(), "no-store");
    assert_eq!(headers.get("referrer-policy").unwrap(), "no-referrer");
    for want in [
        "data-passkey-login",
        "Sign in with passkey",
        "href=\"/admin/recover\"",
        "<script src=\"/admin/webauthn.js\" defer>",
        "data-passkey-error",
    ] {
        assert!(html.contains(want), "{want} in {html}");
    }
}

#[tokio::test]
async fn webauthn_js_is_served_as_javascript_and_revalidates() {
    let h = harness();
    let req = Request::builder().uri("/admin/webauthn.js").body(Body::empty()).unwrap();
    let resp = h.app.clone().oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert!(resp.headers().get("content-type").unwrap().to_str().unwrap().starts_with("text/javascript"));
    assert_eq!(resp.headers().get("cache-control").unwrap(), "no-cache");
    let etag = resp.headers().get("etag").unwrap().clone();
    let body = String::from_utf8(resp.into_body().collect().await.unwrap().to_bytes().to_vec()).unwrap();
    assert!(body.contains("data-passkey-login") && body.contains("parseRequestOptionsFromJSON"));

    let req = Request::builder().uri("/admin/webauthn.js").header("if-none-match", etag).body(Body::empty()).unwrap();
    assert_eq!(h.app.clone().oneshot(req).await.unwrap().status(), StatusCode::NOT_MODIFIED);
}

#[tokio::test]
async fn login_start_returns_options_and_stores_a_challenge() {
    let h = harness();
    let (s, headers, v) = post_json(&h, "/admin/login/start", json!({}), None).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(headers.get("cache-control").unwrap(), "no-store");
    assert!(v["challenge_id"].as_str().is_some_and(|id| id.len() >= 40), "{v}");
    assert_eq!(v["options"]["publicKey"]["rpId"], "fundraiser.test");
    assert!(v["options"].get("mediation").is_none(), "button flow must not be conditional: {v}");
    assert_eq!(count_challenges(&h), 1);
}

#[tokio::test]
async fn login_endpoints_refuse_foreign_origins_and_non_json() {
    let h = harness();
    for uri in ["/admin/login/start", "/admin/login/finish"] {
        let (s, _, v) = post_raw(&h, uri, "{}", Some("application/json"), None, Some("https://evil.example")).await;
        assert_eq!((s, v["error"].as_str().is_some()), (StatusCode::FORBIDDEN, true), "{uri}");
        let (s, _, _) = post_raw(&h, uri, "{}", Some("application/x-www-form-urlencoded"), None, None).await;
        assert_eq!(s, StatusCode::UNSUPPORTED_MEDIA_TYPE, "{uri}");
        let (s, _, _) = post_raw(&h, uri, "{}", None, None, None).await;
        assert_eq!(s, StatusCode::UNSUPPORTED_MEDIA_TYPE, "{uri}");
    }
    assert_eq!(count_challenges(&h), 0);
}

#[tokio::test]
async fn login_finish_with_bad_input_gives_the_generic_error() {
    let h = harness();
    let garbage = post_raw(&h, "/admin/login/finish", "not json", Some("application/json"), None, None).await;
    assert_generic_failure(&garbage);
    let unknown = post_json(&h, "/admin/login/finish", json!({"challenge_id": "nope", "response": {}}), None).await;
    assert_generic_failure(&unknown);
    let started = login_start(&h).await;
    let junk = post_json(&h, "/admin/login/finish", finish_body(&started, json!({"id": "x"})), None).await;
    assert_generic_failure(&junk);
    // The failed attempt consumed the challenge.
    assert_eq!(count_challenges(&h), 0);
}

#[tokio::test]
async fn login_finish_succeeds_once_and_signs_the_admin_in() {
    let h = harness();
    let mut key = enroll(&h, ADMIN, ADMIN_HANDLE);
    h.clock.fetch_add(60, Ordering::SeqCst);

    let started = login_start(&h).await;
    let body = finish_body(&started, key.assert(&started, ADMIN_HANDLE));
    let (s, headers, v) = post_json(&h, "/admin/login/finish", body.clone(), None).await;
    assert_eq!((s, &v), (StatusCode::OK, &json!({"redirect": "/admin"})));
    assert_eq!(headers.get("cache-control").unwrap(), "no-store");
    let cookie = headers.get("set-cookie").unwrap().to_str().unwrap().to_string();
    assert!(cookie.starts_with("admin_session=") && cookie.contains("HttpOnly") && cookie.contains("Path=/admin"), "{cookie}");

    // The cookie works, and the session was recorded as a passkey sign-in.
    let token_cookie = cookie.split(';').next().unwrap().to_string();
    let req = Request::builder().uri("/admin").header("cookie", &token_cookie).body(Body::empty()).unwrap();
    let resp = h.app.clone().oneshot(req).await.unwrap();
    let html = String::from_utf8(resp.into_body().collect().await.unwrap().to_bytes().to_vec()).unwrap();
    assert!(html.contains(&format!("Signed in as {ADMIN}")), "{html}");
    let methods: Vec<String> = h
        .db
        .call_blocking(|c| {
            let mut st = c.prepare("SELECT signed_in_with FROM admin_sessions ORDER BY id")?;
            st.query_map([], |r| r.get(0))?.collect()
        })
        .unwrap();
    assert_eq!(methods, ["passkey", "passkey"]);

    // last_used_at was stamped with the (advanced) clock.
    let last_used: Option<String> = h.db.call_blocking(|c| c.query_row("SELECT last_used_at FROM admin_passkeys", [], |r| r.get(0))).unwrap();
    assert_eq!(last_used.as_deref(), Some(db::ts(utc("2026-10-01T12:01:00Z")).as_str()));

    // Replaying the identical request fails: the challenge was single use.
    assert_generic_failure(&post_json(&h, "/admin/login/finish", body, None).await);
}

#[tokio::test]
async fn login_finish_rejects_an_expired_challenge() {
    let h = harness();
    let mut key = enroll(&h, ADMIN, ADMIN_HANDLE);
    let started = login_start(&h).await;
    let body = finish_body(&started, key.assert(&started, ADMIN_HANDLE));
    h.clock.fetch_add(6 * 60, Ordering::SeqCst);
    assert_generic_failure(&post_json(&h, "/admin/login/finish", body, None).await);
}

#[tokio::test]
async fn login_finish_refuses_disabled_admins_and_admins_without_passkeys() {
    let h = harness();
    let mut key = enroll(&h, ADMIN, ADMIN_HANDLE);

    // An assertion whose user handle names an admin who has no passkeys.
    let other = "00000000-0000-4000-8000-000000000002";
    h.db.call_blocking(move |c| store::create_user(c, other, "other@example.com", "Other", utc("2026-10-01T12:00:00Z"))).unwrap();
    let started = login_start(&h).await;
    let body = finish_body(&started, key.assert(&started, other));
    assert_generic_failure(&post_json(&h, "/admin/login/finish", body, None).await);

    // A handle nobody owns.
    let started = login_start(&h).await;
    let body = finish_body(&started, key.assert(&started, "00000000-0000-4000-8000-0000000000ff"));
    assert_generic_failure(&post_json(&h, "/admin/login/finish", body, None).await);

    // A valid assertion from a disabled admin.
    h.db
        .call_blocking(|c| {
            let u = store::find_user_by_email(c, ADMIN)?.unwrap();
            store::disable_user(c, u.id, "someone@example.com", utc("2026-10-01T12:00:00Z"))
        })
        .unwrap();
    let started = login_start(&h).await;
    let body = finish_body(&started, key.assert(&started, ADMIN_HANDLE));
    assert_generic_failure(&post_json(&h, "/admin/login/finish", body, None).await);
}

#[tokio::test]
async fn login_endpoints_are_rate_limited_per_address() {
    let h = harness();
    for _ in 0..10 {
        let (s, _, _) = post_json(&h, "/admin/login/start", json!({}), None).await;
        assert_eq!(s, StatusCode::OK);
    }
    let (s, _, v) = post_json(&h, "/admin/login/start", json!({}), None).await;
    assert_eq!(s, StatusCode::TOO_MANY_REQUESTS);
    assert!(v["error"].as_str().is_some(), "{v}");
    // The budget is shared with finish.
    let (s, _, _) = post_json(&h, "/admin/login/finish", json!({"challenge_id": "x", "response": {}}), None).await;
    assert_eq!(s, StatusCode::TOO_MANY_REQUESTS);
}

#[tokio::test]
async fn verify_endpoints_need_a_session_and_a_local_origin() {
    let h = harness();
    for uri in ["/admin/verify/start", "/admin/verify/finish"] {
        let (s, headers, _) = post_json(&h, uri, json!({}), None).await;
        assert_eq!((s, headers.get("location").unwrap().to_str().unwrap()), (StatusCode::SEE_OTHER, "/admin"), "{uri}");
        let (s, _, _) = post_raw(&h, uri, "{}", Some("application/json"), Some(admin_cookie(&h)), Some("https://evil.example")).await;
        assert_eq!(s, StatusCode::FORBIDDEN, "{uri}");
    }
}

fn last_verified(h: &Harness, email: &str) -> String {
    let email = email.to_string();
    h.db
        .call_blocking(move |c| {
            c.query_row(
                "SELECT s.last_verified_at FROM admin_sessions s JOIN admin_users u ON u.id = s.user_id WHERE u.email = ?1",
                [email],
                |r| r.get(0),
            )
        })
        .unwrap()
}

#[tokio::test]
async fn step_up_marks_the_session_verified_only_for_the_signed_in_admin() {
    let h = harness();
    let mut mine = enroll(&h, ADMIN, ADMIN_HANDLE);
    // A second admin with her own passkey and session.
    let (other_handle, other_email) = ("00000000-0000-4000-8000-000000000002", "other@example.com");
    let hash = store::hash_token(&store::new_token());
    h.db
        .call_blocking(move |c| {
            let id = store::create_user(c, other_handle, other_email, "Other", utc("2026-10-01T12:00:00Z"))?;
            store::create_session(c, &hash, id, SignInMethod::Passkey.as_str(), "test", utc("2026-10-01T12:00:00Z"))
        })
        .unwrap();
    let mut theirs = enroll(&h, other_email, other_handle);
    h.clock.fetch_add(3600, Ordering::SeqCst);
    let stale = db::ts(utc("2026-10-01T12:00:00Z"));
    let fresh = db::ts(utc("2026-10-01T13:00:00Z"));
    assert_eq!(last_verified(&h, ADMIN), stale);

    // Someone else's passkey cannot verify my session.
    let (s, _, started) = post_json(&h, "/admin/verify/start", json!({}), Some(admin_cookie(&h))).await;
    assert_eq!(s, StatusCode::OK, "{started}");
    let body = finish_body(&started, theirs.assert(&started, other_handle));
    let (s, _, v) = post_json(&h, "/admin/verify/finish", body, Some(admin_cookie(&h))).await;
    assert_eq!((s, v["error"].as_str().is_some()), (StatusCode::UNAUTHORIZED, true));
    assert_eq!(last_verified(&h, ADMIN), stale);

    // A login challenge (not bound to this admin) cannot be used for step-up.
    let login = login_start(&h).await;
    let body = finish_body(&login, mine.assert(&login, ADMIN_HANDLE));
    let (s, _, _) = post_json(&h, "/admin/verify/finish", body, Some(admin_cookie(&h))).await;
    assert_eq!(s, StatusCode::UNAUTHORIZED);
    assert_eq!(last_verified(&h, ADMIN), stale);

    // The admin's own passkey does.
    let (_, _, started) = post_json(&h, "/admin/verify/start", json!({}), Some(admin_cookie(&h))).await;
    let body = finish_body(&started, mine.assert(&started, ADMIN_HANDLE));
    let (s, _, v) = post_json(&h, "/admin/verify/finish", body, Some(admin_cookie(&h))).await;
    assert_eq!((s, &v), (StatusCode::OK, &json!({"redirect": "/admin"})));
    assert_eq!(last_verified(&h, ADMIN), fresh);
    // The other admin's session is untouched.
    assert_eq!(last_verified(&h, other_email), stale);
}

// ---- account and users tests ----

const BASE_ORIGIN: &str = "https://fundraiser.test";

/// POST a urlencoded form with `cookie`; returns status and the `Location` header (if any).
async fn acct_form(h: &Harness, cookie: &str, uri: &str, body: &str, origin: Option<&str>) -> (StatusCode, String) {
    let mut b = Request::builder()
        .method(Method::POST)
        .uri(uri)
        .header("content-type", "application/x-www-form-urlencoded")
        .header("cookie", cookie);
    if let Some(o) = origin {
        b = b.header("origin", o);
    }
    let resp = h.app.clone().oneshot(b.body(Body::from(body.to_string())).unwrap()).await.unwrap();
    let loc = resp.headers().get("location").map(|l| l.to_str().unwrap().to_string()).unwrap_or_default();
    (resp.status(), loc)
}

async fn acct_json(h: &Harness, cookie: &str, uri: &str, body: Value) -> (StatusCode, Value) {
    let req = Request::builder()
        .method(Method::POST)
        .uri(uri)
        .header("content-type", "application/json")
        .header("cookie", cookie)
        .body(Body::from(body.to_string()))
        .unwrap();
    let resp = h.app.clone().oneshot(req).await.unwrap();
    let status = resp.status();
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    (status, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
}

async fn acct_get(h: &Harness, cookie: &str, uri: &str) -> (StatusCode, String) {
    let req = Request::builder().method(Method::GET).uri(uri).header("cookie", cookie).body(Body::empty()).unwrap();
    let resp = h.app.clone().oneshot(req).await.unwrap();
    let status = resp.status();
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    (status, String::from_utf8_lossy(&bytes).into_owned())
}

/// Adds another admin with one dummy passkey and one session; returns (user id, cookie).
fn add_admin(h: &Harness, email: &str, name: &str, ua: &str) -> (i64, String) {
    let token = store::new_token();
    let hash = store::hash_token(&token);
    let (email, name, ua) = (email.to_string(), name.to_string(), ua.to_string());
    let now = utc("2026-10-01T12:00:00Z");
    let id = h
        .db
        .call_blocking(move |c| {
            let wid = uuid::Uuid::new_v4().to_string();
            let id = store::create_user(c, &wid, &email, &name, now)?;
            store::add_passkey(c, id, &store::new_token(), "{}", "First key", now)?;
            store::create_session(c, &hash, id, SignInMethod::Passkey.as_str(), &ua, now)?;
            Ok(id)
        })
        .unwrap();
    (id, format!("admin_session={token}"))
}

fn admin_user_id(h: &Harness) -> i64 {
    h.db.call_blocking(|c| Ok(store::find_user_by_email(c, ADMIN)?.unwrap().id)).unwrap()
}

fn add_dummy_passkey(h: &Harness, user: i64, cred: &str) -> i64 {
    let cred = cred.to_string();
    h.db.call_blocking(move |c| store::add_passkey(c, user, &cred, "{}", "Second key", utc("2026-10-01T12:00:00Z"))).unwrap()
}

/// Makes every session's last passkey check old, so step-up is required.
fn make_stale(h: &Harness) {
    h.db.call_blocking(|c| c.execute("UPDATE admin_sessions SET last_verified_at = '2026-09-01T00:00:00Z'", []).map(|_| ())).unwrap();
}

fn passkey_ids(h: &Harness, user: i64) -> Vec<i64> {
    h.db.call_blocking(move |c| Ok(store::list_passkeys(c, user)?.into_iter().map(|p| p.id).collect())).unwrap()
}

#[tokio::test]
async fn account_and_users_routes_redirect_when_signed_out() {
    let h = harness();
    for uri in ["/admin/account", "/admin/users"] {
        let (s, headers, _) = admin_get(&h, uri, false).await;
        assert_eq!((s, headers.get("location").unwrap().to_str().unwrap()), (StatusCode::SEE_OTHER, "/admin"), "{uri}");
    }
    for uri in [
        "/admin/account/passkeys/1/rename",
        "/admin/account/passkeys/1/remove",
        "/admin/account/sessions/1/revoke",
        "/admin/account/sessions/revoke-others",
        "/admin/users/1/disable",
        "/admin/users/1/enable",
    ] {
        let req = Request::builder()
            .method(Method::POST)
            .uri(uri)
            .header("content-type", "application/x-www-form-urlencoded")
            .body(Body::from("nickname=x"))
            .unwrap();
        let resp = h.app.clone().oneshot(req).await.unwrap();
        assert_eq!((resp.status(), resp.headers().get("location").unwrap().to_str().unwrap()), (StatusCode::SEE_OTHER, "/admin"), "{uri}");
    }
    for uri in ["/admin/account/passkeys/start", "/admin/account/passkeys/finish"] {
        let (s, _) = send(&h, Method::POST, uri, Some(json!({}))).await;
        assert_eq!(s, StatusCode::SEE_OTHER, "{uri}");
    }
}

#[tokio::test]
async fn account_page_lists_passkeys_sessions_and_links_from_home() {
    let h = harness();
    let me = admin_user_id(&h);
    add_dummy_passkey(&h, me, "AAAAtwo1");
    add_dummy_passkey(&h, me, "AAAAthr3");
    // A second session for me, with a hostile user agent.
    let tok = store::new_token();
    let hash = store::hash_token(&tok);
    h.db.call_blocking(move |c| store::create_session(c, &hash, me, "recovery_code", "<script>alert(1)</script>", utc("2026-10-01T12:00:00Z"))).unwrap();

    let (s, html) = acct_get(&h, &admin_cookie(&h), "/admin/account").await;
    assert_eq!(s, StatusCode::OK);
    assert!(html.contains("data-passkey-register") && html.contains("/admin/webauthn.js"), "{html}");
    assert!(html.contains("Second key") && html.contains("/admin/account/passkeys/") && html.contains("data-step-up"), "{html}");
    assert!(html.contains("This session") && html.contains("Sign out everywhere else"), "{html}");
    assert!(html.contains("Recovery code"), "{html}");
    assert!(html.contains("0 unused recovery codes") && html.contains("running low"), "{html}");
    assert!(!html.contains("<script>alert(1)"), "{html}");
    assert!(html.contains("&lt;script&gt;alert(1)&lt;/script&gt;"), "{html}");
    assert!(!html.contains(&h.admin_token) && !html.contains(&store::hash_token(&h.admin_token)), "{html}");

    let (_, _, home) = admin_get(&h, "/admin", true).await;
    assert!(home.contains("href=\"/admin/account\"") && home.contains("href=\"/admin/users\"") && home.contains("Test Admin"), "{home}");
}

#[tokio::test]
async fn notices_only_render_whitelisted_codes() {
    let h = harness();
    let c = admin_cookie(&h);
    let (_, html) = acct_get(&h, &c, "/admin/account?notice=%3Cscript%3Ealert(1)%3C/script%3E").await;
    assert!(!html.contains("alert(1)"), "{html}");
    let (_, html) = acct_get(&h, &c, "/admin/account?notice=recovered").await;
    assert!(html.contains("Add a new passkey now") && html.contains("0 recovery codes"), "{html}");
    let (_, html) = acct_get(&h, &c, "/admin/users?notice=x%22%3E").await;
    assert!(!html.contains("x&quot;") && !html.contains("x\">"), "{html}");
    let (_, html) = acct_get(&h, &c, "/admin/users?notice=self-disable").await;
    assert!(html.contains("cannot disable yourself"), "{html}");
}

#[tokio::test]
async fn passkey_rename_and_remove_are_scoped_to_the_signed_in_admin() {
    let h = harness();
    let me = admin_user_id(&h);
    let mine = add_dummy_passkey(&h, me, "AAAAtwo1");
    add_dummy_passkey(&h, me, "AAAAthr3");
    let (other, other_cookie) = add_admin(&h, "b@example.com", "Bee", "x");
    let theirs = passkey_ids(&h, other)[0];
    let c = admin_cookie(&h);

    let (s, loc) = acct_form(&h, &c, &format!("/admin/account/passkeys/{theirs}/rename"), "nickname=Hijacked", None).await;
    assert_eq!((s, loc.as_str()), (StatusCode::SEE_OTHER, "/admin/account?notice=passkey-missing"));
    let (_, loc) = acct_form(&h, &c, &format!("/admin/account/passkeys/{theirs}/remove"), "", None).await;
    assert_eq!(loc, "/admin/account?notice=passkey-missing");
    assert_eq!(passkey_ids(&h, other), vec![theirs]);
    let (_, html) = acct_get(&h, &other_cookie, "/admin/account").await;
    assert!(html.contains("First key") && !html.contains("Hijacked"), "{html}");

    // Own passkey: rename trims; blank becomes the default.
    let (_, loc) = acct_form(&h, &c, &format!("/admin/account/passkeys/{mine}/rename"), "nickname=%20Laptop%20", None).await;
    assert_eq!(loc, "/admin/account?notice=passkey-renamed");
    let (_, html) = acct_get(&h, &c, "/admin/account").await;
    assert!(html.contains("value=\"Laptop\""), "{html}");
    acct_form(&h, &c, &format!("/admin/account/passkeys/{mine}/rename"), "nickname=%20%20", None).await;
    let (_, html) = acct_get(&h, &c, "/admin/account").await;
    assert!(html.contains("value=\"Passkey\""), "{html}");
}

#[tokio::test]
async fn the_last_passkey_cannot_be_removed_even_when_removals_race() {
    let h = harness();
    let me = admin_user_id(&h);
    let a = add_dummy_passkey(&h, me, "AAAAcrda");
    let b = add_dummy_passkey(&h, me, "AAAAcrdb");
    let c = admin_cookie(&h);
    let (ua, ub) = (format!("/admin/account/passkeys/{a}/remove"), format!("/admin/account/passkeys/{b}/remove"));
    let (r1, r2) = tokio::join!(acct_form(&h, &c, &ua, "", None), acct_form(&h, &c, &ub, "", None));
    let mut locs = vec![r1.1, r2.1];
    locs.sort();
    assert_eq!(locs, ["/admin/account?notice=last-passkey", "/admin/account?notice=passkey-removed"]);
    assert_eq!(passkey_ids(&h, me).len(), 1);
    let remaining = passkey_ids(&h, me)[0];
    let (_, loc) = acct_form(&h, &c, &format!("/admin/account/passkeys/{remaining}/remove"), "", None).await;
    assert_eq!(loc, "/admin/account?notice=last-passkey");
    assert_eq!(passkey_ids(&h, me).len(), 1);
    // And the page offers no remove button for it.
    let (_, html) = acct_get(&h, &c, "/admin/account").await;
    assert!(!html.contains("/remove\""), "{html}");
}

#[tokio::test]
async fn sessions_can_only_be_revoked_by_their_owner_and_not_the_current_one() {
    let h = harness();
    let me = admin_user_id(&h);
    let (other, other_cookie) = add_admin(&h, "b@example.com", "Bee", "x");
    let c = admin_cookie(&h);
    let their_session = h.db.call_blocking(move |c| Ok(store::list_sessions(c, other)?[0].id)).unwrap();
    let my_session = h.db.call_blocking(move |c| Ok(store::list_sessions(c, me)?[0].id)).unwrap();

    let (_, loc) = acct_form(&h, &c, &format!("/admin/account/sessions/{their_session}/revoke"), "", None).await;
    assert_eq!(loc, "/admin/account?notice=session-missing");
    assert_eq!(acct_get(&h, &other_cookie, "/admin/account").await.0, StatusCode::OK);

    let (_, loc) = acct_form(&h, &c, &format!("/admin/account/sessions/{my_session}/revoke"), "", None).await;
    assert_eq!(loc, "/admin/account?notice=session-current");
    assert_eq!(acct_get(&h, &c, "/admin/account").await.0, StatusCode::OK);

    // Two more sessions of mine: revoke one by id, the rest with "everywhere else".
    let mut extra = vec![];
    for _ in 0..2 {
        let tok = store::new_token();
        let hash = store::hash_token(&tok);
        let id = h.db.call_blocking(move |c| store::create_session(c, &hash, me, "passkey", "x", utc("2026-10-01T12:00:00Z"))).unwrap();
        extra.push((id, format!("admin_session={tok}")));
    }
    let (_, loc) = acct_form(&h, &c, &format!("/admin/account/sessions/{}/revoke", extra[0].0), "", None).await;
    assert_eq!(loc, "/admin/account?notice=session-revoked");
    assert_eq!(acct_get(&h, &extra[0].1, "/admin/account").await.0, StatusCode::SEE_OTHER);
    assert_eq!(acct_get(&h, &extra[1].1, "/admin/account").await.0, StatusCode::OK);
    let (_, loc) = acct_form(&h, &c, "/admin/account/sessions/revoke-others", "", None).await;
    assert_eq!(loc, "/admin/account?notice=sessions-revoked");
    assert_eq!(acct_get(&h, &extra[1].1, "/admin/account").await.0, StatusCode::SEE_OTHER);
    assert_eq!(acct_get(&h, &c, "/admin/account").await.0, StatusCode::OK);
    // Another admin's session survives "everywhere else".
    assert_eq!(acct_get(&h, &other_cookie, "/admin/account").await.0, StatusCode::OK);
}

#[tokio::test]
async fn step_up_is_required_for_sensitive_account_and_user_actions() {
    let h = harness();
    let me = admin_user_id(&h);
    let spare = add_dummy_passkey(&h, me, "AAAAtwo1");
    add_dummy_passkey(&h, me, "AAAAthr3");
    let (other, _) = add_admin(&h, "b@example.com", "Bee", "x");
    let c = admin_cookie(&h);
    make_stale(&h);

    let (s, body) = acct_json(&h, &c, "/admin/account/passkeys/start", json!({})).await;
    assert_eq!(s, StatusCode::FORBIDDEN, "{body}");
    let (s, _) = acct_form(&h, &c, &format!("/admin/account/passkeys/{spare}/remove"), "", None).await;
    assert_eq!(s, StatusCode::FORBIDDEN);
    assert_eq!(passkey_ids(&h, me).len(), 2);
    let (s, _) = acct_form(&h, &c, &format!("/admin/users/{other}/disable"), "", None).await;
    assert_eq!(s, StatusCode::FORBIDDEN);
    assert!(h.db.call_blocking(move |c| Ok(store::find_user(c, other)?.unwrap().disabled_at)).unwrap().is_none());
    let (s, _) = acct_form(&h, &c, &format!("/admin/users/{other}/enable"), "", None).await;
    assert_eq!(s, StatusCode::FORBIDDEN);

    // Rename does not need a fresh check.
    let (s, loc) = acct_form(&h, &c, &format!("/admin/account/passkeys/{spare}/rename"), "nickname=ok", None).await;
    assert_eq!((s, loc.as_str()), (StatusCode::SEE_OTHER, "/admin/account?notice=passkey-renamed"));

    // Fresh again: all allowed.
    h.db.call_blocking(|c| c.execute("UPDATE admin_sessions SET last_verified_at = '2026-10-01T12:00:00Z'", []).map(|_| ())).unwrap();
    let (s, body) = acct_json(&h, &c, "/admin/account/passkeys/start", json!({})).await;
    assert_eq!(s, StatusCode::OK, "{body}");
    assert!(body["challenge_id"].is_string() && body["options"]["publicKey"]["challenge"].is_string(), "{body}");
    let (_, loc) = acct_form(&h, &c, &format!("/admin/account/passkeys/{spare}/remove"), "", None).await;
    assert_eq!(loc, "/admin/account?notice=passkey-removed");
    let (s, loc) = acct_form(&h, &c, &format!("/admin/users/{other}/disable"), "", None).await;
    assert_eq!((s, loc.as_str()), (StatusCode::SEE_OTHER, "/admin/users?notice=user-disabled"));
}

#[tokio::test]
async fn disabling_revokes_sessions_and_enabling_restores_access_and_self_is_refused() {
    let h = harness();
    let me = admin_user_id(&h);
    let (other, other_cookie) = add_admin(&h, "b@example.com", "Bee", "x");
    let c = admin_cookie(&h);

    let (_, html) = acct_get(&h, &c, "/admin/users").await;
    assert!(html.contains("b@example.com") && html.contains(&format!("/admin/users/{other}/disable")), "{html}");
    assert!(!html.contains(&format!("/admin/users/{me}/disable")), "{html}");
    assert!(html.contains("replaces their passkeys and recovery codes"), "{html}");

    let (_, loc) = acct_form(&h, &c, &format!("/admin/users/{me}/disable"), "", None).await;
    assert_eq!(loc, "/admin/users?notice=self-disable");
    assert_eq!(acct_get(&h, &c, "/admin/account").await.0, StatusCode::OK);

    assert_eq!(acct_get(&h, &other_cookie, "/admin/account").await.0, StatusCode::OK);
    let (_, loc) = acct_form(&h, &c, &format!("/admin/users/{other}/disable"), "", None).await;
    assert_eq!(loc, "/admin/users?notice=user-disabled");
    assert_eq!(acct_get(&h, &other_cookie, "/admin/account").await.0, StatusCode::SEE_OTHER);
    let (_, html) = acct_get(&h, &c, "/admin/users").await;
    assert!(html.contains("Disabled") && html.contains("Re-enable"), "{html}");
    // Disabling twice is reported, not an error.
    let (_, loc) = acct_form(&h, &c, &format!("/admin/users/{other}/disable"), "", None).await;
    assert_eq!(loc, "/admin/users?notice=user-missing");

    let (_, loc) = acct_form(&h, &c, &format!("/admin/users/{other}/enable"), "", None).await;
    assert_eq!(loc, "/admin/users?notice=user-enabled");
    // Their sessions were revoked when they were disabled, so re-enabling does not revive them.
    assert_eq!(acct_get(&h, &other_cookie, "/admin/account").await.0, StatusCode::SEE_OTHER);
    let (_, loc) = acct_form(&h, &c, "/admin/users/9999/disable", "", None).await;
    assert_eq!(loc, "/admin/users?notice=user-missing");
}

#[tokio::test]
async fn users_page_escapes_names_and_shows_invitations_without_secrets() {
    let h = harness();
    add_admin(&h, "evil@example.com", "<img src=x onerror=alert(1)>", "x");
    let now = utc("2026-10-01T12:00:00Z");
    h.db.call_blocking(move |c| {
        c.execute(
            "INSERT INTO admin_invitations (token_hash, email, display_name, created_by, created_at, expires_at)
             VALUES ('secrethash-123', 'new@example.com', '<b>New</b>', ?1, ?2, ?3)",
            rusqlite::params![ADMIN, db::ts(now), db::ts(now + chrono::Duration::hours(72))],
        )?;
        Ok(())
    })
    .unwrap();
    let (s, html) = acct_get(&h, &admin_cookie(&h), "/admin/users").await;
    assert_eq!(s, StatusCode::OK);
    assert!(!html.contains("<img src=x") && html.contains("&lt;img src=x onerror=alert(1)&gt;"), "{html}");
    assert!(html.contains("new@example.com") && html.contains("Pending") && html.contains("/revoke"), "{html}");
    assert!(html.contains("action=\"/admin/users/invite\"") && html.contains("name=\"email\"") && html.contains("name=\"display_name\""), "{html}");
    assert!(!html.contains("secrethash-123"), "{html}");
}

#[tokio::test]
async fn account_and_user_posts_refuse_foreign_origins() {
    let h = harness();
    let me = admin_user_id(&h);
    let spare = add_dummy_passkey(&h, me, "AAAAtwo1");
    let (other, _) = add_admin(&h, "b@example.com", "Bee", "x");
    let c = admin_cookie(&h);
    for uri in [
        format!("/admin/account/passkeys/{spare}/rename"),
        format!("/admin/account/passkeys/{spare}/remove"),
        "/admin/account/sessions/revoke-others".to_string(),
        "/admin/account/sessions/99/revoke".to_string(),
        format!("/admin/users/{other}/disable"),
        format!("/admin/users/{other}/enable"),
    ] {
        let (s, _) = acct_form(&h, &c, &uri, "nickname=x", Some("https://evil.example")).await;
        assert_eq!(s, StatusCode::FORBIDDEN, "{uri}");
    }
    for uri in ["/admin/account/passkeys/start", "/admin/account/passkeys/finish"] {
        let req = Request::builder()
            .method(Method::POST)
            .uri(uri)
            .header("content-type", "application/json")
            .header("origin", "https://evil.example")
            .header("cookie", &c)
            .body(Body::from(json!({"challenge_id": "x", "response": {}}).to_string()))
            .unwrap();
        assert_eq!(h.app.clone().oneshot(req).await.unwrap().status(), StatusCode::FORBIDDEN, "{uri}");
    }
    assert_eq!(passkey_ids(&h, me).len(), 1);
    // The right origin is accepted.
    let (s, _) = acct_form(&h, &c, &format!("/admin/account/passkeys/{spare}/rename"), "nickname=x", Some(BASE_ORIGIN)).await;
    assert_eq!(s, StatusCode::SEE_OTHER);
}

#[tokio::test]
async fn add_passkey_ceremony_end_to_end_with_a_software_authenticator() {
    use webauthn_authenticator_rs::{WebauthnAuthenticator, softpasskey::SoftPasskey};
    use webauthn_rs::prelude::{CreationChallengeResponse, Url};

    let h = harness();
    let me = admin_user_id(&h);
    let c = admin_cookie(&h);
    let mut authenticator = WebauthnAuthenticator::new(SoftPasskey::new(true));

    let (s, started) = acct_json(&h, &c, "/admin/account/passkeys/start", json!({})).await;
    assert_eq!(s, StatusCode::OK, "{started}");
    let challenge_id = started["challenge_id"].as_str().unwrap().to_string();
    // The software authenticator cannot store resident keys, so ask it for a plain one (as in
    // auth/ceremony.rs); a browser honours the `required` that the ceremony unit test checks.
    assert_eq!(started["options"]["publicKey"]["authenticatorSelection"]["residentKey"], "required");
    let mut options = started["options"].clone();
    options["publicKey"]["authenticatorSelection"] = json!({"requireResidentKey": false, "userVerification": "required"});
    let options: CreationChallengeResponse = serde_json::from_value(options).unwrap();
    let reg = authenticator.do_registration(Url::parse(BASE_ORIGIN).unwrap(), options).unwrap();
    let response = serde_json::to_value(&reg).unwrap();

    // A challenge belongs to the admin it was minted for, and taking it burns it.
    let (_, other_cookie) = add_admin(&h, "b@example.com", "Bee", "x");
    let (s, _) = acct_json(&h, &other_cookie, "/admin/account/passkeys/finish", json!({"challenge_id": challenge_id, "response": response})).await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    let (s, _) = acct_json(&h, &c, "/admin/account/passkeys/finish", json!({"challenge_id": challenge_id, "response": response})).await;
    assert_eq!(s, StatusCode::BAD_REQUEST);

    let (_, started) = acct_json(&h, &c, "/admin/account/passkeys/start", json!({})).await;
    let challenge_id = started["challenge_id"].as_str().unwrap().to_string();
    let mut options = started["options"].clone();
    options["publicKey"]["authenticatorSelection"] = json!({"requireResidentKey": false, "userVerification": "required"});
    let reg = authenticator.do_registration(Url::parse(BASE_ORIGIN).unwrap(), serde_json::from_value(options).unwrap()).unwrap();
    let body = json!({"challenge_id": challenge_id, "response": serde_json::to_value(&reg).unwrap(), "nickname": "  Soft key  "});
    let (s, done) = acct_json(&h, &c, "/admin/account/passkeys/finish", body.clone()).await;
    assert_eq!((s, done["redirect"].as_str()), (StatusCode::OK, Some("/admin/account?notice=passkey-added")), "{done}");
    let rows = h.db.call_blocking(move |c| store::list_passkeys(c, me)).unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].nickname, "Soft key");

    // Replaying the same finish fails (single-use challenge).
    let (s, _) = acct_json(&h, &c, "/admin/account/passkeys/finish", body).await;
    assert_eq!(s, StatusCode::BAD_REQUEST);

    // The same authenticator is now excluded from new registrations.
    let (_, started) = acct_json(&h, &c, "/admin/account/passkeys/start", json!({})).await;
    assert_eq!(started["options"]["publicKey"]["excludeCredentials"][0]["id"], rows[0].credential_id, "{started}");
}
