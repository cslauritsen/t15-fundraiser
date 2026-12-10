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
    auth::{
        ceremony::Ceremony,
        roles::{Role, Roles},
        session::SignInMethod,
        store,
    },
    catalog_store::CatalogStore,
    db::{self, Db},
    ratelimit::RateLimiter,
    router,
    stripe::{CreatedSession, PaymentProvider, SessionInfo, SessionRequest, sign},
    trooptrack, tt_token,
};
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
        catalog: CatalogStore::open(&db, Some(catalog), None, false).unwrap().0,
        db: db.clone(),
        provider: stripe.clone(),
        webhook_secret: Arc::new(SECRET.into()),
        base_url: "https://fundraiser.test".into(),
        limiter: Arc::new(RateLimiter::new(10, Duration::from_secs(60))),
        now: Arc::new(move || Utc.timestamp_opt(c.load(Ordering::SeqCst), 0).unwrap()),
        trust_proxy: false,
        ceremony: Arc::new(Ceremony::new("https://fundraiser.test").unwrap()),
        invite_ttl: chrono::Duration::hours(72),
        auth_limiter: Arc::new(RateLimiter::new(10, Duration::from_secs(60))),
        trooptrack: trooptrack.map(|mut t| {
            // Retries without Retry-After shouldn't slow the tests down.
            t.retry.base_delay = Duration::from_millis(5);
            Arc::new(t)
        }),
    };
    let admin_token = store::new_token();
    let (hash, now) = (store::hash_token(&admin_token), (state.now)());
    db.call_blocking(|c| {
        let user = store::create_user(c, "00000000-0000-4000-8000-000000000001", ADMIN, "Test Admin", now)?;
        store::set_roles(c, user, Roles::from_slice(&[Role::Superuser]))?;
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
async fn admin_page_without_session_shows_the_passkey_sign_in_page() {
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
async fn admin_landing_page_summarises_the_greenery_sale_and_the_annual_fees() {
    let h = harness();
    pay_order_at(&h, wreaths(2), "2026-10-01T08:00:00Z", "2026-10-03T12:00:00Z", 7000).await;
    pay_order_at(&h, json!([{"item_id": "box", "qty": 1}]), "2026-10-02T08:00:00Z", "2026-10-02T12:00:00Z", 5500).await;
    pay_order_at(&h, wreaths(1), "2026-10-02T09:00:00Z", "2026-10-04T12:00:00Z", 1).await; // needs review
    pay_fee(&h, &[("Bobby", "Smith")], None).await;

    let (s, headers, html) = admin_get(&h, "/admin", true).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(headers.get("cache-control").unwrap(), "no-store");
    assert!(html.contains("<h1>Overview</h1>") && html.contains("Greenery sale"), "{html}");
    assert!(html.contains("<th>Orders paid</th><td class=\"n\">2</td>"), "{html}");
    assert!(html.contains("<td class=\"n\">$125.00</td>"), "{html}");
    assert!(html.contains("<th>Needs review</th><td class=\"n\"><span class=\"alert\">1</span></td>"), "{html}");
    // Item by item, paid orders only: two wreaths ($70.00) and one box ($55.00).
    assert!(html.contains("<td>Wreath</td><td class=\"n\">2</td><td class=\"n\">$70.00</td>"), "{html}");
    assert!(html.contains("<td>Boxed Wreath</td><td class=\"n\">1</td><td class=\"n\">$55.00</td>"), "{html}");
    assert!(html.contains("Orders close") && html.contains("currently <strong>"), "{html}");
    // The annual fee summary sits below the greenery one.
    assert!(html.find("Greenery sale").unwrap() < html.find("Annual camping fees").unwrap(), "{html}");
    assert!(html.contains("href=\"/admin/orders\">View orders report"), "{html}");
}

#[tokio::test]
async fn signed_in_pages_have_the_navigation_and_sign_in_does_not() {
    let h = harness();
    for path in ["/admin", "/admin/orders", "/admin/annual-fees", "/admin/account", "/admin/users", "/admin/qbo-export"] {
        let (s, _, html) = admin_get(&h, path, true).await;
        assert_eq!(s, StatusCode::OK, "{path}");
        assert!(html.contains("<nav class=\"side\""), "{path}: {html}");
        for want in ["Reports", "Invoicing", "Security", "href=\"/admin/orders\"", "href=\"/admin/account\"", "action=\"/admin/logout\""] {
            assert!(html.contains(want), "{path} lacks {want}: {html}");
        }
    }
    // Signed out there is nothing to navigate to.
    let (_, _, html) = admin_get(&h, "/admin", false).await;
    assert!(!html.contains("<nav") && !html.contains("/admin/logout"), "{html}");
    // The script that marks the current page is a file, not inline.
    let (s, headers, js) = admin_get(&h, "/admin/nav.js", false).await;
    assert_eq!(s, StatusCode::OK);
    assert!(headers.get("content-type").unwrap().to_str().unwrap().starts_with("text/javascript"));
    assert!(js.contains("aria-current"), "{js}");
}

#[tokio::test]
async fn navigation_leaves_out_features_that_are_not_configured() {
    // The default test harness has the annual fee but no TroopTrack.
    let h = harness();
    let (_, _, html) = admin_get(&h, "/admin", true).await;
    assert!(html.contains("href=\"/admin/annual-fees\"") && html.contains("href=\"/admin/invoices\""), "{html}");
    assert!(!html.contains("<h2>TroopTrack</h2>") && !html.contains("href=\"/admin/members\""), "{html}");
    assert!(!html.contains("href=\"/admin/households\""), "{html}");

    let h = harness_with(CATALOG.split("annual_fee:").next().unwrap());
    let (_, _, html) = admin_get(&h, "/admin", true).await;
    assert!(!html.contains("href=\"/admin/annual-fees\"") && !html.contains("href=\"/admin/invoices\""), "{html}");
    assert!(html.contains("href=\"/admin/orders\""), "{html}");

    let h = tt_harness().await;
    let (_, _, html) = admin_get(&h, "/admin", true).await;
    assert!(html.contains("<h2>TroopTrack</h2>") && html.contains("href=\"/admin/members\""), "{html}");
    assert!(html.contains("href=\"/admin/households\""), "{html}");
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
///
/// `GET /v1/users/{id}` answers from `details` (an id that is absent fails with a 500, so a test
/// can make one user's detail request fail by removing it).
type TtDetails = Arc<Mutex<std::collections::HashMap<i64, Value>>>;

fn user_detail(households: Value) -> Value {
    // Carries the fields the app must ignore, to show they don't get in the way.
    json!({"user": {"money_accounts": [{"balance": "12.00"}], "ranks": [{"name": "Scout"}], "households": households}})
}

fn default_tt_details() -> TtDetails {
    let home = json!({"household_id": 10, "name": "Smith Home", "line1": "1 Main St", "line2": "", "city": "Anytown", "state": "OH", "zip_code": "44100"});
    let other = json!({"household_id": "20", "name": "Smith Other", "line1": "", "line2": "", "city": "", "state": "", "zip_code": ""});
    Arc::new(Mutex::new(
        [(7, user_detail(json!([home, other]))), (8, user_detail(json!([home]))), (9, user_detail(json!([])))].into(),
    ))
}

/// Misbehaviour the fake TroopTrack can be told to show, and what it saw.
#[derive(Default)]
struct TtFaults {
    /// Answer this many `GET /v1/users` with 429 before answering normally.
    users_429: std::sync::atomic::AtomicU32,
    /// The `Retry-After` on those 429s (none when empty).
    retry_after: Mutex<String>,
    /// Refuse the user token, as when it has expired.
    token_revoked: std::sync::atomic::AtomicBool,
    /// Successful `POST /v1/tokens`.
    sign_ins: std::sync::atomic::AtomicU32,
}

async fn fake_trooptrack(details: TtDetails, faults: Arc<TtFaults>) -> String {
    use axum::{Json, http::HeaderMap, response::IntoResponse, routing::{get, post}};
    let f = faults.clone();
    let authed = move |h: &HeaderMap| {
        h.get("x-partner-token").is_some_and(|v| v == "partner")
            && h.get("x-user-token").is_some_and(|v| v == "tok")
            && !f.token_revoked.load(Ordering::SeqCst)
    };
    let (a1, a2, a3, a4) = (authed.clone(), authed.clone(), authed.clone(), authed);
    let (f_tokens, f_users) = (faults.clone(), faults);
    let app = Router::new()
        .route(
            "/v1/tokens",
            post(move |h: HeaderMap| async move {
                let ok = h.get("x-username").is_some_and(|v| v == "treasurer")
                    && h.get("x-user-password").is_some_and(|v| v == "pw");
                if ok {
                    f_tokens.sign_ins.fetch_add(1, Ordering::SeqCst);
                    (StatusCode::OK, Json(json!({"users": [{"token": "tok", "user_id": 1}]})))
                } else {
                    (StatusCode::UNAUTHORIZED, Json(json!({"error": "bad login"})))
                }
            }),
        )
        .route(
            "/v1/users",
            get(move |h: HeaderMap| async move {
                if !a1(&h) {
                    return (StatusCode::UNAUTHORIZED, Json(json!({}))).into_response();
                }
                if f_users.users_429.fetch_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1)).is_ok() {
                    let ra = f_users.retry_after.lock().unwrap().clone();
                    let mut resp = (StatusCode::TOO_MANY_REQUESTS, Json(json!({"error": "slow down"}))).into_response();
                    if !ra.is_empty() {
                        resp.headers_mut().insert("retry-after", ra.parse().unwrap());
                    }
                    return resp;
                }
                (StatusCode::OK, Json(json!({"users": [
                    {"user_id": 7, "first_name": "Alex", "last_name": "Smith", "scout": true},
                    {"user_id": 8, "first_name": "Pat", "last_name": "Smith", "scout": false, "email": " pat@example.com "},
                    {"user_id": 9, "first_name": "Sam", "last_name": "Doe", "email": ""}
                ]}))).into_response()
            }),
        )
        .route(
            "/v1/users/{id}",
            get(move |h: HeaderMap, axum::extract::Path(id): axum::extract::Path<i64>| {
                let details = details.clone();
                let a2 = a2.clone();
                async move {
                    if !a2(&h) {
                        return (StatusCode::UNAUTHORIZED, Json(json!({})));
                    }
                    match details.lock().unwrap().get(&id) {
                        Some(v) => (StatusCode::OK, Json(v.clone())),
                        None => (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({"error": "boom"}))),
                    }
                }
            }),
        )
        .route(
            "/v1/events",
            get(move |h: HeaderMap| async move {
                if !a3(&h) {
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
            get(move |h: HeaderMap, axum::extract::Path(id): axum::extract::Path<i64>| async move {
                if !a4(&h) {
                    return (StatusCode::UNAUTHORIZED, Json(json!({})));
                }
                if id != 101 {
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
    tt_harness_with(default_tt_details()).await
}

async fn tt_harness_with(details: TtDetails) -> Harness {
    tt_harness_faults(details, Arc::default()).await
}

async fn tt_harness_faults(details: TtDetails, faults: Arc<TtFaults>) -> Harness {
    let base_url = fake_trooptrack(details, faults).await;
    let cipher = tt_token::TokenCipher::new(&[9; 32]);
    let cfg = trooptrack::TtConfig::new(base_url, "partner".into(), cipher, chrono::Duration::minutes(50));
    harness_full(CATALOG, Some(cfg))
}

/// POST a form to `uri` as the signed-in admin, without following a redirect.
async fn tt_post_raw(h: &Harness, uri: &str, form: &str, origin: Option<&str>) -> (StatusCode, Option<String>, String) {
    let mut b = Request::builder()
        .method(Method::POST)
        .uri(uri)
        .header("content-type", "application/x-www-form-urlencoded")
        .header("cookie", admin_cookie(h));
    if let Some(o) = origin {
        b = b.header("origin", o);
    }
    let resp = h.app.clone().oneshot(b.body(Body::from(form.to_string())).unwrap()).await.unwrap();
    let status = resp.status();
    let location = resp.headers().get("location").map(|l| l.to_str().unwrap().to_string());
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    (status, location, String::from_utf8(bytes.to_vec()).unwrap())
}

/// The sync page once no sync is running (it stops sending `Refresh`).
async fn tt_page_when_done(h: &Harness) -> String {
    for _ in 0..500 {
        let (_, headers, html) = admin_get(h, "/admin/trooptrack", true).await;
        if !headers.contains_key("refresh") {
            return html;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("the sync didn't finish");
}

/// POST the sync form as a signed-in admin. A started sync redirects to the sync page; this
/// waits for the sync to end and returns that page, as if the browser had followed along.
async fn tt_post(h: &Harness, form: &str, origin: Option<&str>) -> (StatusCode, String) {
    let (status, location, html) = tt_post_raw(h, "/admin/trooptrack", form, origin).await;
    if status == StatusCode::SEE_OTHER && location.as_deref() == Some("/admin/trooptrack") {
        return (StatusCode::OK, tt_page_when_done(h).await);
    }
    (status, html)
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
    assert!(!html.contains("action=\"/admin/trooptrack\""), "no sync form: {html}");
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
    // The page names the TroopTrack user but never echoes the password.
    assert!(html.contains("as <strong>treasurer</strong>"), "{html}");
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

/// The sync form without credentials, for an admin with a stored sign-in.
const TT_FORM_NO_PASSWORD: &str = "start_on=2026-08-01&end_on=2027-07-31&event_types=Campout";

#[tokio::test]
async fn trooptrack_sign_in_is_kept_for_the_next_sync() {
    let faults = Arc::new(TtFaults::default());
    let h = tt_harness_faults(default_tt_details(), faults.clone()).await;
    let (_, html) = tt_post(&h, TT_FORM, None).await;
    assert!(html.contains("<strong>Synced.</strong>"), "{html}");
    // 12:00 UTC + 50 minutes, shown in the annual fee's -05:00.
    assert!(html.contains("Signed in to TroopTrack as <strong>treasurer</strong> until 7:50 AM."), "{html}");
    assert!(!html.contains("name=\"password\""), "no password field while signed in: {html}");
    assert!(html.contains("action=\"/admin/trooptrack/forget\""), "{html}");

    // Ten minutes later, sync again without the password.
    h.clock.fetch_add(10 * 60, Ordering::SeqCst);
    let (_, html) = tt_post(&h, TT_FORM_NO_PASSWORD, None).await;
    assert!(html.contains("<strong>Synced.</strong>"), "{html}");
    assert_eq!(faults.sign_ins.load(Ordering::SeqCst), 1, "signed in once");

    // Past the TTL the token is gone and the password is needed again.
    h.clock.fetch_add(41 * 60, Ordering::SeqCst);
    let (_, html) = tt_post(&h, TT_FORM_NO_PASSWORD, None).await;
    assert!(html.contains("Enter your TroopTrack username and password"), "{html}");
    assert!(html.contains("name=\"password\""), "{html}");
    let rows: i64 = h.db.call(|c| c.query_row("SELECT COUNT(*) FROM tt_tokens", [], |r| r.get(0))).await.unwrap();
    assert_eq!(rows, 0, "the expired token was deleted");
}

#[tokio::test]
async fn trooptrack_sync_without_a_stored_sign_in_asks_for_the_password() {
    let h = tt_harness().await;
    let (_, html) = tt_post(&h, TT_FORM_NO_PASSWORD, None).await;
    assert!(html.contains("Enter your TroopTrack username and password"), "{html}");
    assert!(h.db.call(|c| db::last_tt_sync(c)).await.unwrap().is_none());
}

#[tokio::test]
async fn trooptrack_token_refused_by_trooptrack_is_forgotten() {
    let faults = Arc::new(TtFaults::default());
    let h = tt_harness_faults(default_tt_details(), faults.clone()).await;
    tt_post(&h, TT_FORM, None).await;
    faults.token_revoked.store(true, Ordering::SeqCst);
    let (_, html) = tt_post(&h, TT_FORM_NO_PASSWORD, None).await;
    assert!(html.contains("TroopTrack no longer accepts your sign-in"), "{html}");
    assert!(html.contains("name=\"password\""), "{html}");
}

#[tokio::test]
async fn trooptrack_sign_out_forgets_the_token() {
    let h = tt_harness().await;
    tt_post(&h, TT_FORM, None).await;
    let (s, _, _) = tt_post_raw(&h, "/admin/trooptrack/forget", "", Some("https://evil.example")).await;
    assert_eq!(s, StatusCode::FORBIDDEN);
    let (s, location, _) = tt_post_raw(&h, "/admin/trooptrack/forget", "", None).await;
    assert_eq!((s, location.as_deref()), (StatusCode::SEE_OTHER, Some("/admin/trooptrack")));
    let (_, _, html) = admin_get(&h, "/admin/trooptrack", true).await;
    assert!(html.contains("name=\"password\""), "{html}");
}

#[tokio::test]
async fn admin_logout_also_forgets_the_trooptrack_token() {
    let h = tt_harness().await;
    tt_post(&h, TT_FORM, None).await;
    let (s, _, _) = tt_post_raw(&h, "/admin/logout", "", None).await;
    assert_eq!(s, StatusCode::SEE_OTHER);
    let rows: i64 = h.db.call(|c| c.query_row("SELECT COUNT(*) FROM tt_tokens", [], |r| r.get(0))).await.unwrap();
    assert_eq!(rows, 0);
}

#[tokio::test]
async fn trooptrack_sync_waits_out_a_rate_limit_and_shows_it() {
    let faults = Arc::new(TtFaults::default());
    faults.users_429.store(2, Ordering::SeqCst);
    *faults.retry_after.lock().unwrap() = "1".into();
    let h = tt_harness_faults(default_tt_details(), faults.clone()).await;

    let (s, location, _) = tt_post_raw(&h, "/admin/trooptrack", TT_FORM, None).await;
    assert_eq!((s, location.as_deref()), (StatusCode::SEE_OTHER, Some("/admin/trooptrack")));

    // While it waits, the page says so, reloads itself and won't start a second sync.
    let mut seen = String::new();
    for _ in 0..50 {
        let (_, headers, html) = admin_get(&h, "/admin/trooptrack", true).await;
        assert_eq!(headers.get("refresh").unwrap(), "3");
        if html.contains("TroopTrack asked us to slow down") {
            seen = html;
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(seen.contains("<strong>Sync running</strong>, started by admin@example.com"), "{seen}");
    assert!(seen.contains("disabled>Sync running…</button>"), "{seen}");
    let (_, again) = tt_post(&h, TT_FORM_NO_PASSWORD, None).await;
    assert!(again.contains("A sync is already running"), "{again}");

    let html = tt_page_when_done(&h).await;
    assert!(html.contains("<strong>Synced.</strong> 3 members (1 youth), 1 events, 2 attendees."), "{html}");
    assert_eq!(faults.users_429.load(Ordering::SeqCst), 0, "both 429s were answered");
}

#[tokio::test]
async fn trooptrack_sync_retries_a_429_without_retry_after() {
    let faults = Arc::new(TtFaults::default());
    faults.users_429.store(3, Ordering::SeqCst);
    let h = tt_harness_faults(default_tt_details(), faults).await;
    let (_, html) = tt_post(&h, TT_FORM, None).await;
    assert!(html.contains("<strong>Synced.</strong>"), "{html}");
}

#[tokio::test]
async fn trooptrack_sync_gives_up_when_asked_to_wait_too_long() {
    let faults = Arc::new(TtFaults::default());
    faults.users_429.store(1, Ordering::SeqCst);
    *faults.retry_after.lock().unwrap() = "3600".into();
    let h = tt_harness_faults(default_tt_details(), faults).await;
    let (_, html) = tt_post(&h, TT_FORM, None).await;
    assert!(html.contains("TroopTrack is limiting requests and asked us to wait 60 minutes"), "{html}");
    assert!(h.db.call(|c| db::last_tt_sync(c)).await.unwrap().is_none());
    // The sign-in is kept, so trying later needs no password.
    assert!(html.contains("Signed in to TroopTrack as"), "{html}");
}

// ---- Households -----------------------------------------------------------------------------

/// POST the households form as a signed-in admin; returns status and Location.
async fn hh_post(h: &Harness, form: &str, origin: Option<&str>) -> (StatusCode, String) {
    let mut b = Request::builder()
        .method(Method::POST)
        .uri("/admin/households")
        .header("content-type", "application/x-www-form-urlencoded")
        .header("cookie", admin_cookie(h));
    if let Some(o) = origin {
        b = b.header("origin", o);
    }
    let resp = h.app.clone().oneshot(b.body(Body::from(form.to_string())).unwrap()).await.unwrap();
    let loc = resp.headers().get("location").map(|l| l.to_str().unwrap().to_string()).unwrap_or_default();
    (resp.status(), loc)
}

async fn household_ids(h: &Harness, user: i64) -> Vec<i64> {
    h.db.call(move |c| db::household_ids_of_user(c, user)).await.unwrap()
}

async fn billing_choice(h: &Harness, user: i64) -> Option<i64> {
    h.db.call(move |c| db::get_billing_household(c, user)).await.unwrap().map(|b| b.tt_household_id)
}

#[tokio::test]
async fn households_sync_stores_households_emails_and_reports_them() {
    let h = tt_harness().await;
    let (_, html) = tt_post(&h, TT_FORM, None).await;
    assert!(html.contains("<p>2 households (<a href=\"/admin/households\">view</a>).</p>"), "{html}");
    assert!(!html.contains("details couldn't be fetched"), "{html}");
    assert!(html.contains("takes a few minutes"), "{html}");

    assert_eq!(household_ids(&h, 7).await, [10, 20]);
    assert_eq!(household_ids(&h, 8).await, [10]);
    assert!(household_ids(&h, 9).await.is_empty());
    let hs = h.db.call(|c| db::list_households(c)).await.unwrap();
    assert_eq!(hs.len(), 2);
    assert_eq!(
        (hs[0].household.name.as_str(), hs[0].household.line1.as_str(), hs[0].household.zip_code.as_str()),
        ("Smith Home", "1 Main St", "44100")
    );
    assert_eq!(hs[0].member_ids, [7, 8]);
    assert_eq!(hs[1].household.tt_household_id, 20);
    let emails: Vec<(i64, Option<String>)> = h
        .db
        .call(|c| {
            c.prepare("SELECT tt_user_id, email FROM tt_users ORDER BY tt_user_id")?
                .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
                .collect()
        })
        .await
        .unwrap();
    assert_eq!(emails, [(7, None), (8, Some("pat@example.com".into())), (9, None)]);
}

#[tokio::test]
async fn households_failed_detail_fetch_keeps_old_memberships() {
    let details = default_tt_details();
    let h = tt_harness_with(details.clone()).await;
    tt_post(&h, TT_FORM, None).await;

    {
        let mut d = details.lock().unwrap();
        d.remove(&7); // Alex's request now fails.
        let moved = json!({"household_id": 30, "name": "Smith Move"});
        d.insert(8, user_detail(json!([moved])));
    }
    let (_, html) = tt_post(&h, TT_FORM, None).await;
    assert!(html.contains("1 members' household details couldn't be fetched"), "{html}");
    assert_eq!(household_ids(&h, 7).await, [10, 20], "failed fetch keeps Alex's households");
    assert_eq!(household_ids(&h, 8).await, [30], "successful fetch replaces Pat's");
    // Household 10 still has Alex, so the partial sync doesn't empty it.
    let hs = h.db.call(|c| db::list_households(c)).await.unwrap();
    assert_eq!(hs.iter().find(|x| x.household.tt_household_id == 10).unwrap().member_ids, [7]);
    assert!(h.db.call(|c| db::last_tt_sync(c)).await.unwrap().is_some());
}

#[tokio::test]
async fn households_billing_choice_survives_resync_and_is_cleared_when_the_scout_leaves() {
    let details = default_tt_details();
    let h = tt_harness_with(details.clone()).await;
    tt_post(&h, TT_FORM, None).await;
    let (s, loc) = hh_post(&h, "action=set&tt_user_id=7&tt_household_id=20", None).await;
    assert_eq!((s, loc.as_str()), (StatusCode::SEE_OTHER, "/admin/households?notice=set#s7"));
    assert_eq!(billing_choice(&h, 7).await, Some(20));

    let (_, html) = tt_post(&h, TT_FORM, None).await;
    assert_eq!(billing_choice(&h, 7).await, Some(20), "kept while Alex stays in household 20");
    assert!(!html.contains("so that choice was removed"), "{html}");

    // Alex leaves household 20 in TroopTrack.
    let home = json!({"household_id": 10, "name": "Smith Home"});
    details.lock().unwrap().insert(7, user_detail(json!([home])));
    let (_, html) = tt_post(&h, TT_FORM, None).await;
    assert_eq!(billing_choice(&h, 7).await, None);
    assert_eq!(household_ids(&h, 7).await, [10]);
    assert!(html.contains("1 scouts left the household chosen to bill them, so that choice was removed"), "{html}");
}

#[tokio::test]
async fn households_page_requires_sign_in() {
    let h = harness();
    let (s, headers, _) = admin_get(&h, "/admin/households", false).await;
    assert_eq!((s, headers.get("location").unwrap().to_str().unwrap()), (StatusCode::SEE_OTHER, "/admin"));
    let req = Request::builder()
        .method(Method::POST)
        .uri("/admin/households")
        .header("content-type", "application/x-www-form-urlencoded")
        .body(Body::from("action=clear&tt_user_id=7"))
        .unwrap();
    let resp = h.app.clone().oneshot(req).await.unwrap();
    assert_eq!(resp.headers().get("location").unwrap(), "/admin");
}

#[tokio::test]
async fn households_page_before_any_sync_says_to_sync() {
    let h = harness();
    let (s, headers, html) = admin_get(&h, "/admin/households", true).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(headers.get("cache-control").unwrap(), "no-store");
    assert!(html.contains("No households yet"), "{html}");
}

#[tokio::test]
async fn households_page_flags_scouts_needing_a_choice_and_scouts_in_no_household() {
    let h = tt_harness().await;
    tt_post(&h, TT_FORM, None).await;
    // A second scout with no household.
    h.db.call(|c| {
        c.execute(
            "INSERT INTO tt_users (tt_user_id, first_name, last_name, member_kind, synced_at) VALUES (11, 'Lone', 'Scout', 'youth', 'x')",
            [],
        )
    })
    .await
    .unwrap();

    let (s, _, html) = admin_get(&h, "/admin/households", true).await;
    assert_eq!(s, StatusCode::OK);
    assert!(html.contains("Scouts in several households (1 need a billing choice)"), "{html}");
    assert!(html.contains("Alex Smith <span class=\"alert\">(not billed until chosen)"), "{html}");
    assert!(html.contains("name=\"tt_household_id\" value=\"10\""), "{html}");
    assert!(html.contains("name=\"tt_household_id\" value=\"20\""), "{html}");
    assert!(html.contains("Scouts in no household (1)"), "{html}");
    assert!(html.contains("<li>Lone Scout</li>"), "{html}");
    assert!(html.contains("Smith Home"), "{html}");
    assert!(html.contains("Pat Smith <small>adult</small>"), "{html}");
    assert!(html.contains("(no billing household chosen)"), "{html}");

    hh_post(&h, "action=set&tt_user_id=7&tt_household_id=10", None).await;
    let (_, _, html) = admin_get(&h, "/admin/households?notice=set", true).await;
    assert!(html.contains("Saved the billing household."), "{html}");
    assert!(!html.contains("need a billing choice"), "{html}");
    assert!(html.contains("<strong>(billed here)</strong>"), "{html}");
    assert!(html.contains("(billed elsewhere)"), "{html}");
    assert!(html.contains("value=\"10\" checked"), "{html}");
    assert!(html.contains("value=\"clear\""), "{html}");

    let (_, _, html) = admin_get(&h, "/admin/households?notice=%3Cscript%3E", true).await;
    assert!(!html.contains("<script>"), "{html}");
    let (_, _, admin) = admin_get(&h, "/admin", true).await;
    assert!(admin.contains("href=\"/admin/households\""), "{admin}");
}

#[tokio::test]
async fn households_action_chooses_clears_and_validates() {
    let h = tt_harness().await;
    tt_post(&h, TT_FORM, None).await;

    let (s, _) = hh_post(&h, "action=set&tt_user_id=7&tt_household_id=10", Some("https://evil.example")).await;
    assert_eq!(s, StatusCode::FORBIDDEN);
    assert_eq!(billing_choice(&h, 7).await, None);

    let (s, loc) = hh_post(&h, "action=set&tt_user_id=7&tt_household_id=10", Some("https://fundraiser.test")).await;
    assert_eq!((s, loc.as_str()), (StatusCode::SEE_OTHER, "/admin/households?notice=set#s7"));
    assert_eq!(billing_choice(&h, 7).await, Some(10));
    let by: String = h
        .db
        .call(|c| c.query_row("SELECT chosen_by FROM scout_billing_household WHERE tt_user_id = 7", [], |r| r.get(0)))
        .await
        .unwrap();
    assert_eq!(by, ADMIN);

    // Changing it replaces the choice.
    hh_post(&h, "action=set&tt_user_id=7&tt_household_id=20", None).await;
    assert_eq!(billing_choice(&h, 7).await, Some(20));

    // A household the scout isn't in, and a scout in only one household.
    let (_, loc) = hh_post(&h, "action=set&tt_user_id=7&tt_household_id=99", None).await;
    assert_eq!(loc, "/admin/households?notice=not-member#s7");
    assert_eq!(billing_choice(&h, 7).await, Some(20));
    let (_, loc) = hh_post(&h, "action=set&tt_user_id=8&tt_household_id=10", None).await;
    assert_eq!(loc, "/admin/households?notice=not-needed#s8");
    assert_eq!(billing_choice(&h, 8).await, None);

    let (_, loc) = hh_post(&h, "action=clear&tt_user_id=7", None).await;
    assert_eq!(loc, "/admin/households?notice=cleared#s7");
    assert_eq!(billing_choice(&h, 7).await, None);
    let (_, loc) = hh_post(&h, "action=clear&tt_user_id=7", None).await;
    assert_eq!(loc, "/admin/households?notice=not-found#s7");

    assert_eq!(hh_post(&h, "action=bogus&tt_user_id=7", None).await.0, StatusCode::BAD_REQUEST);
    assert_eq!(hh_post(&h, "action=set&tt_user_id=7", None).await.0, StatusCode::BAD_REQUEST);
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
    assert_eq!(headers.get("referrer-policy").unwrap(), "same-origin");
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

// ---- invitation and recovery tests ----------------------------------------------------------

mod invites {
    use super::*;
    use t15_fundraiser::auth::invite::invite_admin_cli;
    use webauthn_authenticator_rs::{WebauthnAuthenticator, softpasskey::SoftPasskey};
    use webauthn_rs::prelude::{CreationChallengeResponse, Url};

    const ORIGIN: &str = "https://fundraiser.test";

    struct Reply {
        status: StatusCode,
        headers: axum::http::HeaderMap,
        body: String,
    }

    impl Reply {
        fn json(&self) -> Value {
            serde_json::from_str(&self.body).unwrap_or(Value::Null)
        }
        fn cookie(&self) -> Option<String> {
            let v = self.headers.get("set-cookie")?.to_str().ok()?;
            Some(v.split(';').next()?.to_string())
        }
        fn location(&self) -> Option<&str> {
            self.headers.get("location").and_then(|v| v.to_str().ok())
        }
    }

    async fn call(h: &Harness, method: Method, uri: &str, headers: &[(&str, &str)], body: String) -> Reply {
        let mut b = Request::builder().method(method).uri(uri);
        for (k, v) in headers {
            b = b.header(*k, *v);
        }
        let resp = h.app.clone().oneshot(b.body(Body::from(body)).unwrap()).await.unwrap();
        let (status, headers) = (resp.status(), resp.headers().clone());
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        Reply { status, headers, body: String::from_utf8(bytes.to_vec()).unwrap() }
    }

    async fn get(h: &Harness, uri: &str) -> Reply {
        call(h, Method::GET, uri, &[], String::new()).await
    }

    async fn post_json(h: &Harness, uri: &str, body: Value) -> Reply {
        call(h, Method::POST, uri, &[("content-type", "application/json")], body.to_string()).await
    }

    /// A form POST as the seeded admin.
    async fn post_form(h: &Harness, uri: &str, form: &str, origin: Option<&str>) -> Reply {
        let cookie = admin_cookie(h);
        let mut headers = vec![("content-type", "application/x-www-form-urlencoded"), ("cookie", cookie.as_str())];
        if let Some(o) = origin {
            headers.push(("origin", o));
        }
        call(h, Method::POST, uri, &headers, form.to_string()).await
    }

    fn at(h: &Harness) -> DateTime<Utc> {
        Utc.timestamp_opt(h.clock.load(Ordering::SeqCst), 0).unwrap()
    }

    fn advance_minutes(h: &Harness, m: i64) {
        h.clock.fetch_add(m * 60, Ordering::SeqCst);
    }

    /// Creates an invitation the way the CLI does and returns its token.
    async fn invite(h: &Harness, email: &str) -> String {
        let (now, email) = (at(h), email.to_string());
        h.db
            .call(move |c| Ok(invite_admin_cli(c, ORIGIN, chrono::Duration::hours(72), now, &email, None, Roles::from_slice(&[Role::Superuser]))))
            .await
            .unwrap()
            .unwrap()
            .token
    }

    fn new_authenticator() -> WebauthnAuthenticator<SoftPasskey> {
        WebauthnAuthenticator::new(SoftPasskey::new(true))
    }

    /// Answers the `options` a `start` endpoint returned, as a browser's `credential.toJSON()`.
    /// The software authenticator cannot store resident keys, so ask it for a plain one (see the
    /// `auth::ceremony` tests); a browser honours the `required` that the unit tests check.
    fn register(auth: &mut WebauthnAuthenticator<SoftPasskey>, options: &Value) -> Value {
        let mut options = options.clone();
        options["publicKey"]["authenticatorSelection"] = json!({"requireResidentKey": false, "userVerification": "required"});
        let options: CreationChallengeResponse = serde_json::from_value(options).unwrap();
        let reg = auth.do_registration(Url::parse(ORIGIN).unwrap(), options).unwrap();
        serde_json::to_value(&reg).unwrap()
    }

    async fn start(h: &Harness, token: &str) -> Reply {
        post_json(h, &format!("/admin/invite/{token}/start"), json!({})).await
    }

    async fn finish(h: &Harness, token: &str, challenge_id: &Value, response: &Value) -> Reply {
        let body = json!({"challenge_id": challenge_id, "response": response, "nickname": "Laptop"});
        post_json(h, &format!("/admin/invite/{token}/finish"), body).await
    }

    /// The whole browser side of accepting an invitation.
    async fn accept(h: &Harness, token: &str, auth: &mut WebauthnAuthenticator<SoftPasskey>) -> Reply {
        let s = start(h, token).await;
        assert_eq!(s.status, StatusCode::OK, "{}", s.body);
        let j = s.json();
        let response = register(auth, &j["options"]);
        finish(h, token, &j["challenge_id"], &response).await
    }

    async fn user(h: &Harness, email: &str) -> Option<store::AdminUser> {
        let email = email.to_string();
        h.db.call(move |c| store::find_user_by_email(c, &email)).await.unwrap()
    }

    async fn export_status(h: &Harness, cookie: &str) -> StatusCode {
        export_status_with_cookie(h, cookie).await.0
    }

    fn count_codes(c: &rusqlite::Connection, uid: i64) -> rusqlite::Result<i64> {
        c.query_row("SELECT COUNT(*) FROM admin_recovery_codes WHERE user_id = ?1", [uid], |r| r.get(0))
    }

    async fn code_hashes(h: &Harness, uid: i64) -> Vec<String> {
        h.db
            .call(move |c| {
                let mut s = c.prepare("SELECT code_hash FROM admin_recovery_codes WHERE user_id = ?1")?;
                s.query_map([uid], |r| r.get(0))?.collect()
            })
            .await
            .unwrap()
    }

    /// The codes a recovery-codes page shows, in order.
    fn codes_on(html: &str) -> Vec<String> {
        html.split("<pre id=\"codes\">").nth(1).unwrap().split("</pre>").next().unwrap().lines().map(str::to_string).collect()
    }

    /// (signed_in_with, last_verified_at, created_at) of the admin's newest session.
    async fn newest_session(h: &Harness, uid: i64) -> (String, String, String) {
        h.db
            .call(move |c| {
                c.query_row(
                    "SELECT signed_in_with, last_verified_at, created_at FROM admin_sessions WHERE user_id = ?1 ORDER BY id DESC",
                    [uid],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
            })
            .await
            .unwrap()
    }

    // --- display ---------------------------------------------------------------------------

    #[tokio::test]
    async fn dead_invitation_links_all_show_the_same_generic_page() {
        let h = harness();
        let unknown = get(&h, "/admin/invite/nonsense").await;
        assert!(unknown.body.contains("This invitation is no longer valid"), "{}", unknown.body);

        let used = invite(&h, "used@example.org").await;
        assert_eq!(accept(&h, &used, &mut new_authenticator()).await.status, StatusCode::OK);

        let revoked = invite(&h, "revoked@example.org").await;
        let id = h.db.call(|c| store::list_invitations(c)).await.unwrap().into_iter().find(|i| i.email == "revoked@example.org").unwrap().id;
        let now = at(&h);
        h.db.call(move |c| store::revoke_invitation(c, id, "x", now)).await.unwrap();

        let expired = invite(&h, "expired@example.org").await;
        advance_minutes(&h, 73 * 60);

        let pages = [
            unknown,
            get(&h, &format!("/admin/invite/{used}")).await,
            get(&h, &format!("/admin/invite/{revoked}")).await,
            get(&h, &format!("/admin/invite/{expired}")).await,
        ];
        for p in &pages {
            assert_eq!((p.status, p.body.as_str()), (pages[0].status, pages[0].body.as_str()));
            assert_eq!(p.headers.get("cache-control").unwrap(), "no-store");
            assert_eq!(p.headers.get("referrer-policy").unwrap(), "same-origin");
        }
        // The ceremony endpoints refuse them alike.
        for t in [&used, &revoked, &expired, &"nonsense".to_string()] {
            assert_eq!(start(&h, t).await.status, StatusCode::GONE);
        }
    }

    #[tokio::test]
    async fn viewing_an_invitation_does_not_consume_it() {
        let h = harness();
        let token = invite(&h, "new@example.org").await;
        for _ in 0..3 {
            let p = get(&h, &format!("/admin/invite/{token}")).await;
            assert_eq!(p.status, StatusCode::OK);
            assert_eq!(p.headers.get("referrer-policy").unwrap(), "same-origin");
            assert!(p.body.contains("new@example.org") && p.body.contains("data-passkey-register"), "{}", p.body);
            assert!(p.body.contains(&format!("data-start-url=\"/admin/invite/{token}/start\"")), "{}", p.body);
            assert!(p.body.contains(&format!("data-finish-url=\"/admin/invite/{token}/finish\"")), "{}", p.body);
            assert!(p.body.contains("name=\"nickname\"") && p.body.contains("data-passkey-error"), "{}", p.body);
            assert!(p.body.contains("<script src=\"/admin/webauthn.js\" defer></script>"), "{}", p.body);
        }
        let inv = h.db.call(|c| store::list_invitations(c)).await.unwrap();
        assert!(inv.iter().all(|i| i.used_at.is_none()));
        assert!(user(&h, "new@example.org").await.is_none());
    }

    // --- accepting -------------------------------------------------------------------------

    #[tokio::test]
    async fn accepting_an_invitation_creates_the_admin_passkey_codes_and_session() {
        let h = harness();
        let token = invite(&h, "New@Example.org").await;
        let done = accept(&h, &token, &mut new_authenticator()).await;
        assert_eq!(done.status, StatusCode::OK, "{}", done.body);
        assert_eq!(done.headers.get("cache-control").unwrap(), "no-store");
        let html = done.json()["html"].as_str().unwrap().to_string();

        let u = user(&h, "new@example.org").await.expect("admin created");
        assert_eq!(u.display_name, "new");
        let uid = u.id;
        let passkeys = h.db.call(move |c| store::list_passkeys(c, uid)).await.unwrap();
        assert_eq!(passkeys.len(), 1);
        assert_eq!(passkeys[0].nickname, "Laptop");

        // The page lists ten codes; the database holds only their hashes.
        let shown = codes_on(&html);
        assert_eq!(shown.len(), 10, "{html}");
        let stored = code_hashes(&h, uid).await;
        assert_eq!(stored.len(), 10);
        for code in &shown {
            assert!(!stored.contains(code));
            assert!(stored.contains(&store::hash_recovery_code(code)), "{code}");
        }
        assert!(html.contains("/admin/account") && html.contains("download"), "{html}");

        // A real, freshly verified session came with it.
        let cookie = done.cookie().expect("session cookie");
        assert_eq!(export_status(&h, &cookie).await, StatusCode::OK);
        let (how, verified, created) = newest_session(&h, uid).await;
        assert_eq!((how.as_str(), verified), ("invitation", created));
        let set_cookie = done.headers.get("set-cookie").unwrap().to_str().unwrap();
        assert!(set_cookie.contains("HttpOnly") && set_cookie.contains("Path=/admin"), "{set_cookie}");

        // The invitation is spent: the same token cannot be used again, by page or ceremony.
        assert_eq!(start(&h, &token).await.status, StatusCode::GONE);
        assert!(get(&h, &format!("/admin/invite/{token}")).await.body.contains("no longer valid"));
        // Only the token's hash was stored.
        let stored_token: String = h.db.call(|c| c.query_row("SELECT token_hash FROM admin_invitations", [], |r| r.get(0))).await.unwrap();
        assert_eq!(stored_token, store::hash_token(&token));
    }

    #[tokio::test]
    async fn two_finishes_race_and_only_one_wins() {
        let h = harness();
        let token = invite(&h, "race@example.org").await;
        // Two tabs each ran `start` before either finished.
        let (a, b) = (start(&h, &token).await.json(), start(&h, &token).await.json());
        let (ra, rb) = (register(&mut new_authenticator(), &a["options"]), register(&mut new_authenticator(), &b["options"]));
        let first = finish(&h, &token, &a["challenge_id"], &ra).await;
        let second = finish(&h, &token, &b["challenge_id"], &rb).await;
        assert_eq!(first.status, StatusCode::OK);
        assert_eq!(second.status, StatusCode::GONE);
        assert!(second.cookie().is_none());
        let n: i64 = h.db.call(|c| c.query_row("SELECT COUNT(*) FROM admin_passkeys", [], |r| r.get(0))).await.unwrap();
        assert_eq!(n, 1);
    }

    #[tokio::test]
    async fn a_failed_ceremony_leaves_the_invitation_unconsumed() {
        let h = harness();
        let token = invite(&h, "retry@example.org").await;
        let s = start(&h, &token).await.json();
        let good = register(&mut new_authenticator(), &s["options"]);

        // Garbage from the browser, a response for another challenge, and an unknown challenge id.
        let other = start(&h, &token).await.json();
        let bad = [
            (s["challenge_id"].clone(), json!({"id": "x"})),
            (other["challenge_id"].clone(), good.clone()),
            (json!("no-such-challenge"), good.clone()),
        ];
        for (cid, response) in &bad {
            let r = finish(&h, &token, cid, response).await;
            assert_eq!(r.status, StatusCode::BAD_REQUEST, "{}", r.body);
            assert!(r.json()["error"].is_string() && r.cookie().is_none());
        }
        assert!(user(&h, "retry@example.org").await.is_none());
        assert_eq!(get(&h, &format!("/admin/invite/{token}")).await.status, StatusCode::OK);

        // The same link works on a fresh attempt.
        assert_eq!(accept(&h, &token, &mut new_authenticator()).await.status, StatusCode::OK);
        assert!(user(&h, "retry@example.org").await.is_some());
    }

    #[tokio::test]
    async fn a_challenge_is_single_use() {
        let h = harness();
        let token = invite(&h, "once@example.org").await;
        let s = start(&h, &token).await.json();
        let response = register(&mut new_authenticator(), &s["options"]);
        assert_eq!(finish(&h, &token, &s["challenge_id"], &response).await.status, StatusCode::OK);
        // Even with a new invitation, the old challenge id is gone.
        let again = invite(&h, "once@example.org").await;
        assert_eq!(finish(&h, &again, &s["challenge_id"], &response).await.status, StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn a_challenge_from_another_invitation_is_refused() {
        let h = harness();
        let (a, b) = (invite(&h, "a@example.org").await, invite(&h, "b@example.org").await);
        let s = start(&h, &a).await.json();
        let response = register(&mut new_authenticator(), &s["options"]);
        assert_eq!(finish(&h, &b, &s["challenge_id"], &response).await.status, StatusCode::BAD_REQUEST);
        assert!(user(&h, "b@example.org").await.is_none());
    }

    #[tokio::test]
    async fn reinviting_an_existing_admin_replaces_passkeys_codes_and_sessions() {
        let h = harness();
        let first = accept(&h, &invite(&h, "me@example.org").await, &mut new_authenticator()).await;
        let old_cookie = first.cookie().unwrap();
        let u = user(&h, "me@example.org").await.unwrap();
        let (uid, old_handle) = (u.id, u.webauthn_id.clone());
        let old_keys = h.db.call(move |c| store::list_passkeys(c, uid)).await.unwrap();
        let old_hashes = code_hashes(&h, uid).await;

        let token = invite(&h, "me@example.org").await;
        let s = start(&h, &token).await.json();
        assert_eq!(s["options"]["publicKey"]["user"]["name"], "me@example.org");
        let response = register(&mut new_authenticator(), &s["options"]);
        let done = finish(&h, &token, &s["challenge_id"], &response).await;
        assert_eq!(done.status, StatusCode::OK, "{}", done.body);

        // Same account and user handle, everything else replaced.
        let after = user(&h, "me@example.org").await.unwrap();
        assert_eq!((after.id, after.webauthn_id), (uid, old_handle));
        let keys = h.db.call(move |c| store::list_passkeys(c, uid)).await.unwrap();
        assert_eq!(keys.len(), 1);
        assert_ne!(keys[0].credential_id, old_keys[0].credential_id);
        let new_hashes = code_hashes(&h, uid).await;
        assert_eq!(new_hashes.len(), 10);
        assert!(new_hashes.iter().all(|n| !old_hashes.contains(n)));
        assert_eq!(export_status(&h, &old_cookie).await, StatusCode::SEE_OTHER);
        assert_eq!(export_status(&h, &done.cookie().unwrap()).await, StatusCode::OK);
        let n: i64 = h.db.call(|c| c.query_row("SELECT COUNT(*) FROM admin_users WHERE email = 'me@example.org'", [], |r| r.get(0))).await.unwrap();
        assert_eq!(n, 1);
    }

    #[tokio::test]
    async fn an_admin_disabled_after_the_link_was_made_cannot_enroll() {
        let h = harness();
        accept(&h, &invite(&h, "later@example.org").await, &mut new_authenticator()).await;
        let token = invite(&h, "later@example.org").await;
        let s = start(&h, &token).await.json();
        let uid = user(&h, "later@example.org").await.unwrap().id;
        let now = at(&h);
        h.db.call(move |c| store::disable_user(c, uid, "x", now)).await.unwrap();
        let response = register(&mut new_authenticator(), &s["options"]);
        assert_eq!(finish(&h, &token, &s["challenge_id"], &response).await.status, StatusCode::GONE);
        assert_eq!(start(&h, &token).await.status, StatusCode::GONE);
    }

    // --- creating and revoking invitations ---------------------------------------------------

    #[tokio::test]
    async fn the_invite_form_shows_the_link_once_and_stores_only_its_hash() {
        let h = harness();
        let r = post_form(&h, "/admin/users/invite", "email=Pat%40Example.org&display_name=+Pat+Q+&role_treasurer=1", None).await;
        assert_eq!(r.status, StatusCode::OK, "{}", r.body);
        assert_eq!(r.headers.get("cache-control").unwrap(), "no-store");
        assert_eq!(r.headers.get("referrer-policy").unwrap(), "same-origin");
        assert!(r.body.contains("pat@example.org") && r.body.contains("2026-10-04 12:00 UTC"), "{}", r.body);
        let link = r.body.split("value=\"").nth(1).unwrap().split('"').next().unwrap().to_string();
        assert!(link.starts_with("https://fundraiser.test/admin/invite/"), "{link}");
        let token = link.rsplit('/').next().unwrap().to_string();
        let rows = h.db.call(|c| store::list_invitations(c)).await.unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!((rows[0].created_by.as_str(), rows[0].display_name.as_str()), (ADMIN, "Pat Q"));
        let stored: String = h.db.call(|c| c.query_row("SELECT token_hash FROM admin_invitations", [], |r| r.get(0))).await.unwrap();
        assert_eq!(stored, store::hash_token(&token));
        assert_eq!(get(&h, &format!("/admin/invite/{token}")).await.status, StatusCode::OK);
        // A second invitation for the same email revokes the first.
        let r2 = post_form(&h, "/admin/users/invite", "email=pat%40example.org&display_name=Pat&role_treasurer=1", None).await;
        assert_eq!(r2.status, StatusCode::OK);
        assert_eq!(get(&h, &format!("/admin/invite/{token}")).await.status, StatusCode::GONE);
    }

    #[tokio::test]
    async fn the_invite_form_validates_and_refuses_disabled_admins() {
        let h = harness();
        let too_long = format!("email=a%40example.org&display_name={}&role_treasurer=1", "x".repeat(81));
        for form in ["email=nope&display_name=A&role_treasurer=1", "email=a%40example.org&display_name=+&role_treasurer=1", too_long.as_str()] {
            assert_eq!(post_form(&h, "/admin/users/invite", form, None).await.status, StatusCode::BAD_REQUEST, "{form}");
        }
        // An active admin can be re-invited (recovery).
        assert_eq!(post_form(&h, "/admin/users/invite", "email=admin%40example.com&display_name=Me&role_treasurer=1", None).await.status, StatusCode::OK);
        // A disabled one cannot.
        accept(&h, &invite(&h, "off@example.org").await, &mut new_authenticator()).await;
        let uid = user(&h, "off@example.org").await.unwrap().id;
        let now = at(&h);
        h.db.call(move |c| store::disable_user(c, uid, ADMIN, now)).await.unwrap();
        let before = h.db.call(|c| store::list_invitations(c)).await.unwrap().len();
        let r = post_form(&h, "/admin/users/invite", "email=off%40example.org&display_name=Off&role_treasurer=1", None).await;
        assert_eq!(r.status, StatusCode::CONFLICT);
        assert!(r.body.contains("Re-enable this admin first"), "{}", r.body);
        assert_eq!(h.db.call(|c| store::list_invitations(c)).await.unwrap().len(), before);
    }

    #[tokio::test]
    async fn invite_revoke_and_regenerate_need_a_recent_passkey_check() {
        let h = harness();
        let token = invite(&h, "x@example.org").await;
        let id = h.db.call(|c| store::list_invitations(c)).await.unwrap()[0].id;
        let admin_id = user(&h, ADMIN).await.unwrap().id;
        let codes_before = h.db.call(move |c| count_codes(c, admin_id)).await.unwrap();
        advance_minutes(&h, 11);
        let revoke = format!("/admin/users/invitations/{id}/revoke");
        for (uri, form) in [
            ("/admin/users/invite", "email=y%40example.org&display_name=Y&role_treasurer=1"),
            (revoke.as_str(), ""),
            ("/admin/account/recovery-codes", ""),
        ] {
            assert_eq!(post_form(&h, uri, form, None).await.status, StatusCode::FORBIDDEN, "{uri}");
        }
        // Nothing happened.
        assert_eq!(h.db.call(|c| store::list_invitations(c)).await.unwrap().len(), 1);
        assert_eq!(get(&h, &format!("/admin/invite/{token}")).await.status, StatusCode::OK);
        assert_eq!(h.db.call(move |c| count_codes(c, admin_id)).await.unwrap(), codes_before);
        // A fresh check lets them through.
        let sid: i64 = h.db.call(move |c| c.query_row("SELECT id FROM admin_sessions WHERE user_id = ?1", [admin_id], |r| r.get(0))).await.unwrap();
        let now = at(&h);
        h.db.call(move |c| store::set_last_verified(c, sid, now)).await.unwrap();
        let r = post_form(&h, &revoke, "", None).await;
        assert_eq!((r.status, r.location()), (StatusCode::SEE_OTHER, Some("/admin/users")));
        assert_eq!(get(&h, &format!("/admin/invite/{token}")).await.status, StatusCode::GONE);
        let rows = h.db.call(|c| store::list_invitations(c)).await.unwrap();
        assert_eq!(rows[0].revoked_by.as_deref(), Some(ADMIN));
        assert_eq!(post_form(&h, "/admin/account/recovery-codes", "", None).await.status, StatusCode::OK);
    }

    #[tokio::test]
    async fn invitation_handlers_need_a_session_and_refuse_foreign_origins() {
        let h = harness();
        invite(&h, "x@example.org").await;
        let id = h.db.call(|c| store::list_invitations(c)).await.unwrap()[0].id;
        // Signed out: redirected to /admin.
        for uri in ["/admin/users/invite".to_string(), format!("/admin/users/invitations/{id}/revoke"), "/admin/account/recovery-codes".to_string()] {
            let r = call(&h, Method::POST, &uri, &[("content-type", "application/x-www-form-urlencoded")], "email=a%40b.org&display_name=A&role_treasurer=1".into()).await;
            assert_eq!((r.status, r.location()), (StatusCode::SEE_OTHER, Some("/admin")), "{uri}");
        }
        // Foreign origin: refused.
        for (uri, form) in [
            ("/admin/users/invite".to_string(), "email=a%40b.org&display_name=A&role_treasurer=1"),
            (format!("/admin/users/invitations/{id}/revoke"), ""),
            ("/admin/account/recovery-codes".to_string(), ""),
            ("/admin/recover".to_string(), "email=a%40b.org&code=x"),
        ] {
            assert_eq!(post_form(&h, &uri, form, Some("https://evil.test")).await.status, StatusCode::FORBIDDEN, "{uri}");
        }
        assert_eq!(h.db.call(|c| store::list_invitations(c)).await.unwrap().len(), 1);
        // Ceremony POSTs: foreign origin and wrong content type, with JSON errors.
        let token = invite(&h, "y@example.org").await;
        let r = call(&h, Method::POST, &format!("/admin/invite/{token}/start"), &[("content-type", "application/json"), ("origin", "https://evil.test")], "{}".into()).await;
        assert_eq!(r.status, StatusCode::FORBIDDEN);
        assert!(r.json()["error"].is_string());
        let r = call(&h, Method::POST, &format!("/admin/invite/{token}/start"), &[("content-type", "text/plain")], "{}".into()).await;
        assert_eq!(r.status, StatusCode::UNSUPPORTED_MEDIA_TYPE);
        let r = call(&h, Method::POST, &format!("/admin/invite/{token}/finish"), &[("content-type", "application/json"), ("origin", "https://evil.test")], "{}".into()).await;
        assert_eq!(r.status, StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn ceremony_endpoints_are_rate_limited_per_address() {
        let h = harness();
        let token = invite(&h, "limit@example.org").await;
        let mut statuses = Vec::new();
        for _ in 0..12 {
            statuses.push(start(&h, &token).await.status);
        }
        assert_eq!(statuses.iter().filter(|s| **s == StatusCode::OK).count(), 10, "{statuses:?}");
        assert_eq!(statuses[11], StatusCode::TOO_MANY_REQUESTS);
    }

    // --- recovery codes --------------------------------------------------------------------

    /// An admin with a known set of codes, created by accepting an invitation; returns the codes.
    async fn admin_with_codes(h: &Harness, email: &str) -> Vec<String> {
        let done = accept(h, &invite(h, email).await, &mut new_authenticator()).await;
        codes_on(done.json()["html"].as_str().unwrap())
    }

    async fn recover(h: &Harness, email: &str, code: &str) -> Reply {
        let form = format!("email={}&code={}", email.replace('@', "%40"), code.replace(' ', "+"));
        call(h, Method::POST, "/admin/recover", &[("content-type", "application/x-www-form-urlencoded")], form).await
    }

    #[tokio::test]
    async fn recovery_form_is_served_privately() {
        let h = harness();
        let p = get(&h, "/admin/recover").await;
        assert_eq!(p.status, StatusCode::OK);
        assert!(p.body.contains("name=\"email\"") && p.body.contains("name=\"code\""), "{}", p.body);
        assert_eq!(p.headers.get("cache-control").unwrap(), "no-store");
        assert_eq!(p.headers.get("referrer-policy").unwrap(), "same-origin");
    }

    #[tokio::test]
    async fn a_recovery_code_signs_in_once() {
        let h = harness();
        let codes = admin_with_codes(&h, "rec@example.org").await;
        // Typed sloppily: lowercase, no dashes, padded.
        let sloppy = format!(" {} ", codes[0].replace('-', "").to_lowercase());
        let ok = recover(&h, "REC@example.org", &sloppy).await;
        assert_eq!((ok.status, ok.location()), (StatusCode::SEE_OTHER, Some("/admin/account?notice=recovered")));
        let cookie = ok.cookie().expect("session cookie");
        assert_eq!(export_status(&h, &cookie).await, StatusCode::OK);
        let uid = user(&h, "rec@example.org").await.unwrap().id;
        let (how, verified, created) = newest_session(&h, uid).await;
        assert_eq!((how.as_str(), verified), ("recovery_code", created));
        assert_eq!(h.db.call(move |c| store::count_unused_recovery_codes(c, uid)).await.unwrap(), 9);
        // Reuse fails; another unused code still works.
        let again = recover(&h, "rec@example.org", &codes[0]).await;
        assert_eq!(again.status, StatusCode::UNAUTHORIZED);
        assert!(again.cookie().is_none());
        assert_eq!(recover(&h, "rec@example.org", &codes[1]).await.status, StatusCode::SEE_OTHER);
    }

    #[tokio::test]
    async fn every_recovery_failure_looks_the_same() {
        let h = harness();
        let codes = admin_with_codes(&h, "same@example.org").await;
        let off = admin_with_codes(&h, "off@example.org").await;
        let uid = user(&h, "off@example.org").await.unwrap().id;
        let now = at(&h);
        h.db.call(move |c| store::disable_user(c, uid, ADMIN, now)).await.unwrap();
        assert_eq!(recover(&h, "same@example.org", &codes[0]).await.status, StatusCode::SEE_OTHER);

        let replies = [
            recover(&h, "nobody@example.org", &codes[1]).await,           // unknown email
            recover(&h, "same@example.org", "AAAA-BBBB-CCCC-DDDD").await, // wrong code
            recover(&h, "same@example.org", &codes[0]).await,             // used code
            recover(&h, "off@example.org", &off[0]).await,                // disabled admin
            recover(&h, "same@example.org", &off[1]).await,               // someone else's code
        ];
        for r in &replies {
            assert_eq!((r.status, r.body.as_str()), (StatusCode::UNAUTHORIZED, replies[0].body.as_str()));
            assert!(r.cookie().is_none());
        }
        // The disabled admin's code was not spent by the refused attempt.
        assert_eq!(h.db.call(move |c| store::count_unused_recovery_codes(c, uid)).await.unwrap(), 10);
    }

    #[tokio::test]
    async fn recovery_attempts_are_throttled_per_email_and_only_failures_count() {
        let h = harness();
        let codes = admin_with_codes(&h, "slow@example.org").await;
        // Successes do not count against the email. (The per-address limiter allows 10 requests
        // a minute on the real clock, enrollment included, so this test stays within that.)
        assert_eq!(recover(&h, "slow@example.org", &codes[0]).await.status, StatusCode::SEE_OTHER);
        let n: i64 = h.db.call(|c| c.query_row("SELECT COUNT(*) FROM admin_recovery_failures", [], |r| r.get(0))).await.unwrap();
        assert_eq!(n, 0);
        // Five failures, spread out because the per-address budget is 10 a minute.
        for i in 0..5 {
            assert_eq!(recover(&h, "Slow@Example.org", "WRONG-CODE").await.status, StatusCode::UNAUTHORIZED, "{i}");
            advance_minutes(&h, 1);
        }
        // The email is now locked: even a correct code gets the generic error, and is not spent.
        let locked = recover(&h, "slow@example.org", &codes[5]).await;
        assert_eq!(locked.status, StatusCode::UNAUTHORIZED);
        assert!(locked.cookie().is_none());
        let uid = user(&h, "slow@example.org").await.unwrap().id;
        assert_eq!(h.db.call(move |c| store::count_unused_recovery_codes(c, uid)).await.unwrap(), 9);
        // Throttled attempts are not recorded, so the lock cannot extend itself.
        let n: i64 = h.db.call(|c| c.query_row("SELECT COUNT(*) FROM admin_recovery_failures", [], |r| r.get(0))).await.unwrap();
        assert_eq!(n, 5);
        // The window passes.
        advance_minutes(&h, 16);
        assert_eq!(recover(&h, "slow@example.org", &codes[5]).await.status, StatusCode::SEE_OTHER);
    }

    #[tokio::test]
    async fn failures_for_unknown_emails_are_recorded_lowercased_and_capped() {
        let h = harness();
        recover(&h, &format!("{}@example.org", "A".repeat(400)), "x").await;
        let stored: String = h.db.call(|c| c.query_row("SELECT email FROM admin_recovery_failures", [], |r| r.get(0))).await.unwrap();
        assert_eq!(stored.chars().count(), 254);
        assert_eq!(stored, stored.to_lowercase());
    }

    #[tokio::test]
    async fn recovery_is_rate_limited_per_address() {
        let h = harness();
        let mut statuses = Vec::new();
        for i in 0..12 {
            // Distinct emails, so the per-email throttle is not what answers.
            statuses.push(recover(&h, &format!("u{i}@example.org"), "x").await.status);
        }
        assert_eq!(statuses[9], StatusCode::UNAUTHORIZED);
        assert_eq!(statuses[10], StatusCode::TOO_MANY_REQUESTS);
    }

    #[tokio::test]
    async fn regenerating_codes_replaces_the_whole_set() {
        let h = harness();
        let old = admin_with_codes(&h, "regen@example.org").await;
        let uid = user(&h, "regen@example.org").await.unwrap().id;
        // A fresh session (as after a passkey sign-in or step-up).
        let token = store::new_token();
        let (hash, now) = (store::hash_token(&token), at(&h));
        h.db.call(move |c| store::create_session(c, &hash, uid, "passkey", "test", now)).await.unwrap();
        let cookie = format!("admin_session={token}");
        let r = call(&h, Method::POST, "/admin/account/recovery-codes", &[("cookie", &cookie)], String::new()).await;
        assert_eq!(r.status, StatusCode::OK, "{}", r.body);
        assert_eq!(r.headers.get("cache-control").unwrap(), "no-store");
        let new = codes_on(&r.body);
        assert_eq!(new.len(), 10);
        assert!(new.iter().all(|c| !old.contains(c)));
        // Old codes are dead, new ones work, and only hashes are stored.
        assert_eq!(recover(&h, "regen@example.org", &old[0]).await.status, StatusCode::UNAUTHORIZED);
        assert_eq!(recover(&h, "regen@example.org", &new[0]).await.status, StatusCode::SEE_OTHER);
        let stored = code_hashes(&h, uid).await;
        assert_eq!(stored.len(), 10);
        assert!(stored.iter().all(|s| !new.contains(s)));
    }

    // --- roles ---------------------------------------------------------------------------------

    #[tokio::test]
    async fn the_invite_form_assigns_roles_and_requires_one() {
        let h = harness();
        let r = post_form(&h, "/admin/users/invite", "email=t%40example.org&display_name=T&role_treasurer=1&role_shop_manager=1", None).await;
        assert_eq!(r.status, StatusCode::OK, "{}", r.body);
        assert!(r.body.contains("Treasurer") && r.body.contains("Shop manager"), "the link page says which roles: {}", r.body);
        let link = r.body.split("value=\"").nth(1).unwrap().split('"').next().unwrap().to_string();
        let token = link.rsplit('/').next().unwrap().to_string();
        let mut auth = new_authenticator();
        assert_eq!(accept(&h, &token, &mut auth).await.status, StatusCode::OK);
        let u = user(&h, "t@example.org").await.unwrap();
        assert_eq!(u.roles, Roles::from_slice(&[Role::Treasurer, Role::ShopManager]));

        let r = post_form(&h, "/admin/users/invite", "email=n%40example.org&display_name=N", None).await;
        assert_eq!(r.status, StatusCode::BAD_REQUEST);
        assert!(r.body.contains("Choose at least one role"), "{}", r.body);
        assert_eq!(h.db.call(|c| store::list_invitations(c)).await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn accepting_a_recovery_invitation_gives_the_invitations_roles() {
        let h = harness();
        let token = invite(&h, "pat@example.org").await;
        accept(&h, &token, &mut new_authenticator()).await;
        assert_eq!(user(&h, "pat@example.org").await.unwrap().roles, Roles::from_slice(&[Role::Superuser]));
        // A superuser re-invites Pat (lost passkey) as treasurer only.
        let r = post_form(&h, "/admin/users/invite", "email=pat%40example.org&display_name=Pat&role_treasurer=1", None).await;
        let link = r.body.split("value=\"").nth(1).unwrap().split('"').next().unwrap().to_string();
        accept(&h, link.rsplit('/').next().unwrap(), &mut new_authenticator()).await;
        assert_eq!(user(&h, "pat@example.org").await.unwrap().roles, Roles::from_slice(&[Role::Treasurer]));
    }
}

// ---- QuickBooks customer and product snapshots -------------------------------------------------

/// An invented customer export in the real layout: titles, blank row, header in B-G, timestamp footer.
fn qbo_customers_xlsx(rows: &[(&str, &str)]) -> Vec<u8> {
    let mut wb = rust_xlsxwriter::Workbook::new();
    let ws = wb.add_worksheet();
    ws.write_string(0, 0, "Troop 99").unwrap();
    ws.write_string(1, 0, "Customer Contact List").unwrap();
    for (c, l) in ["Customer", "Phone Numbers", "Email", "Full Name", "Billing Address", "Shipping Address"].iter().enumerate() {
        ws.write_string(3, c as u16 + 1, *l).unwrap();
    }
    for (i, (name, email)) in rows.iter().enumerate() {
        ws.write_string(i as u32 + 4, 1, *name).unwrap();
        if !email.is_empty() {
            ws.write_string(i as u32 + 4, 3, *email).unwrap();
        }
    }
    ws.write_string(rows.len() as u32 + 5, 0, " Saturday, December 05, 2026 08:46 PM GMT-05:00").unwrap();
    wb.save_to_buffer().unwrap()
}

async fn qbo_upload(h: &Harness, path: &str, file: Option<&[u8]>, origin: Option<&str>) -> (StatusCode, String, String) {
    let boundary = "XBOUNDARYX";
    let mut body: Vec<u8> = Vec::new();
    match file {
        Some(f) => {
            body.extend_from_slice(
                format!("--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"export.xlsx\"\r\nContent-Type: application/octet-stream\r\n\r\n")
                    .as_bytes(),
            );
            body.extend_from_slice(f);
            body.extend_from_slice(b"\r\n");
        }
        None => body.extend_from_slice(format!("--{boundary}\r\nContent-Disposition: form-data; name=\"other\"\r\n\r\nx\r\n").as_bytes()),
    }
    body.extend_from_slice(format!("--{boundary}--\r\n").as_bytes());
    let mut b = Request::builder()
        .method(Method::POST)
        .uri(path)
        .header("content-type", format!("multipart/form-data; boundary={boundary}"))
        .header("cookie", admin_cookie(h));
    if let Some(o) = origin {
        b = b.header("origin", o);
    }
    let resp = h.app.clone().oneshot(b.body(Body::from(body)).unwrap()).await.unwrap();
    let status = resp.status();
    let loc = resp.headers().get("location").map(|l| l.to_str().unwrap().to_string()).unwrap_or_default();
    let text = String::from_utf8(resp.into_body().collect().await.unwrap().to_bytes().to_vec()).unwrap();
    (status, loc, text)
}

#[tokio::test]
async fn qbo_customer_upload_reconciles_and_proposes_renames_without_relinking() {
    let h = harness();
    let (s, headers, _) = admin_get(&h, "/admin/qbo-customers", false).await;
    assert_eq!((s, headers.get("location").unwrap().to_str().unwrap()), (StatusCode::SEE_OTHER, "/admin"));
    let (_, _, admin) = admin_get(&h, "/admin", true).await;
    assert!(admin.contains("/admin/qbo-customers") && admin.contains("/admin/qbo-products"), "{admin}");
    let (_, headers, html) = admin_get(&h, "/admin/qbo-customers", true).await;
    assert_eq!(headers.get("cache-control").unwrap(), "no-store");
    assert!(html.contains("No customer snapshot yet"), "{html}");

    let names = [
        ("Pat Smith (Alex)", "pat@example.org"),
        ("Smith, Pat", "pat@example.org, sam@example.org"),
        ("Pat/Sam Jones (Robin)", ""),
        ("Pat O'Neil (Jo)", ""),
        ("Zoë  Müller 2", ""),
    ];
    let (s, loc, _) = qbo_upload(&h, "/admin/qbo-customers", Some(&qbo_customers_xlsx(&names)), None).await;
    assert_eq!((s, loc.as_str()), (StatusCode::SEE_OTHER, "/admin/qbo-customers?notice=uploaded:5:0:0"));
    let (_, _, html) = admin_get(&h, &loc, true).await;
    assert!(html.contains("Uploaded: 5 added, 0 gone, 0 returned"), "{html}");
    assert!(html.contains("report stamped Saturday, December 05, 2026"), "{html}");
    // Names survive upload, storage and listing byte for byte.
    let stored: Vec<String> = h.db.call(|c| Ok(db::list_qbo_customers(c)?.into_iter().map(|c| c.display_name).collect())).await.unwrap();
    for (n, _) in names {
        assert!(stored.iter().any(|s| s == n), "{n} in {stored:?}");
    }
    let (_, _, html) = admin_get(&h, "/admin/qbo-customers?q=o%27neil", true).await;
    assert!(html.contains("1 shown") && !html.contains("<td>Zoë"), "{html}");

    // Link a household to "Pat Smith (Alex)", then re-upload without it but with a renamed customer
    // that shares the stored email.
    h.db.call(|c| {
        let snap = db::TtSnapshot {
            users: vec![db::TtUser { tt_user_id: 7, first_name: "Alex".into(), last_name: "Smith".into(), kind: db::MemberKind::Youth }],
            events: vec![],
            attendance: vec![],
        };
        let run = db::TtSyncRun {
            synced_by: ADMIN.into(),
            synced_at: "2026-10-20T00:00:00Z".into(),
            start_on: "2026-08-01".into(),
            end_on: "2027-07-31".into(),
            event_types: "Campout".into(),
            users: 1,
            events: 0,
            attendees: 0,
        };
        db::store_tt_snapshot(c, &snap, &run)?;
        let hh = db::TtHousehold {
            tt_household_id: 55,
            name: "Smith household".into(),
            line1: String::new(),
            line2: String::new(),
            city: String::new(),
            state: String::new(),
            zip_code: String::new(),
        };
        db::replace_household_memberships(c, 7, &[hh], "2026-10-20T00:00:00Z")?;
        db::set_household_customer(
            c,
            &db::HouseholdCustomer {
                tt_household_id: 55,
                display_name: "Pat Smith (Alex)".into(),
                email_at_link: "pat@example.org".into(),
                state: db::LinkState::Linked,
                confirmed_by: ADMIN.into(),
                confirmed_at: "2026-10-21T00:00:00Z".into(),
                members_at_link: "7".into(),
            },
        )
    })
    .await
    .unwrap();
    let next = [("Pat Smith-Rivera (Alex)", "PAT@example.org"), ("Pat/Sam Jones (Robin)", ""), ("Pat O'Neil (Jo)", ""), ("Brand New", "")];
    let (_, loc, _) = qbo_upload(&h, "/admin/qbo-customers", Some(&qbo_customers_xlsx(&next)), None).await;
    assert!(loc.ends_with("notice=uploaded:2:3:0"), "{loc}");
    let (_, _, html) = admin_get(&h, &loc, true).await;
    assert!(html.contains("Smith household") && html.contains("Pat Smith (Alex)"), "{html}");
    assert!(
        html.contains("Possible rename") && html.contains("Pat Smith-Rivera (Alex)") && html.contains("shares the email address pat@example.org"),
        "{html}"
    );
    // Proposal only: the link is unchanged and the old customer is kept, marked missing.
    let link = h.db.call(|c| db::get_household_customer(c, 55)).await.unwrap().unwrap();
    assert_eq!(link.display_name, "Pat Smith (Alex)");
    assert!(html.contains("missing"), "{html}");

    // Returned: the old names come back, so nothing linked is missing any more.
    let (_, loc, _) = qbo_upload(&h, "/admin/qbo-customers", Some(&qbo_customers_xlsx(&names)), None).await;
    assert!(loc.ends_with("notice=uploaded:0:2:3"), "{loc}");
    let (_, _, html) = admin_get(&h, &loc, true).await;
    assert!(html.contains("No linked customer is missing"), "{html}");
}

#[tokio::test]
async fn qbo_uploads_refuse_bad_origin_bad_files_and_oversize() {
    let h = harness();
    let good = qbo_customers_xlsx(&[("Pat Smith (Alex)", "")]);
    let (s, _, _) = qbo_upload(&h, "/admin/qbo-customers", Some(&good), Some("https://evil.example")).await;
    assert_eq!(s, StatusCode::FORBIDDEN);
    let (s, _, html) = qbo_upload(&h, "/admin/qbo-customers", None, None).await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    assert!(html.contains("Choose a file"), "{html}");
    // Malformed: not a report, a corrupt xlsx, duplicate names.
    let (s, _, html) = qbo_upload(&h, "/admin/qbo-customers", Some(b"hello,world\n1,2\n"), None).await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    assert!(html.contains("No header row") && html.contains("Nothing was changed"), "{html}");
    let (s, _, _) = qbo_upload(&h, "/admin/qbo-customers", Some(b"PK\x03\x04 not really"), None).await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    let dup = qbo_customers_xlsx(&[("Pat Smith", ""), ("Pat Smith", "")]);
    let (s, _, html) = qbo_upload(&h, "/admin/qbo-customers", Some(&dup), None).await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    assert!(html.contains("&quot;Pat Smith&quot;") && html.contains("more than once"), "{html}");
    // Oversize.
    let big = vec![b'a'; 5 * 1024 * 1024 + 1];
    let (s, _, html) = qbo_upload(&h, "/admin/qbo-customers", Some(&big), None).await;
    assert_eq!(s, StatusCode::PAYLOAD_TOO_LARGE);
    assert!(html.contains("larger than 5 MB"), "{html}");
    let huge = vec![b'a'; 6 * 1024 * 1024];
    let (s, _, _) = qbo_upload(&h, "/admin/qbo-products", Some(&huge), None).await;
    assert_eq!(s, StatusCode::PAYLOAD_TOO_LARGE);
    // Nothing was stored by any refusal, and a good file still works afterwards.
    let n = h.db.call(|c| Ok(db::list_qbo_customers(c)?.len())).await.unwrap();
    assert_eq!(n, 0);
    let (s, _, _) = qbo_upload(&h, "/admin/qbo-customers", Some(&good), None).await;
    assert_eq!(s, StatusCode::SEE_OTHER);
}

#[tokio::test]
async fn qbo_product_upload_shows_summary_search_and_rate_differences() {
    let catalog = CATALOG.replace("max_scouts: 3", "max_scouts: 3\n  campout_rate_cents: 4000");
    let h = harness_with(&catalog);
    let sample = std::fs::read(concat!(env!("CARGO_MANIFEST_DIR"), "/../samples/Troop 15_Product_Service List.csv")).unwrap();
    let (s, loc, _) = qbo_upload(&h, "/admin/qbo-products", Some(&sample), None).await;
    assert_eq!((s, loc.as_str()), (StatusCode::SEE_OTHER, "/admin/qbo-products?notice=uploaded:112:0:0"));
    let (_, headers, html) = admin_get(&h, &loc, true).await;
    assert_eq!(headers.get("cache-control").unwrap(), "no-store");
    assert!(html.contains("Uploaded: 112 added, 0 gone, 0 returned"), "{html}");
    assert!(html.contains("Products (112)") && html.contains("adkdep"), "{html}");
    assert!(html.contains("differs from campout rate") && html.contains("$40.00"), "{html}");
    let (_, _, html) = admin_get(&h, "/admin/qbo-products?q=adkdep", true).await;
    assert!(html.contains("1 shown"), "{html}");
    // Re-upload with two products: the rest are gone.
    let two = "Product/Service full name,Type\r\nadkdep,Service\r\nNew Camp,Service\r\n";
    let (_, loc, _) = qbo_upload(&h, "/admin/qbo-products", Some(two.as_bytes()), None).await;
    assert!(loc.ends_with("notice=uploaded:1:111:0"), "{loc}");
    let (_, _, html) = admin_get(&h, &loc, true).await;
    assert!(html.contains("Gone (111)") && html.contains("Added (1)"), "{html}");
    // Names with a colon or surrounding spaces are stored verbatim and flagged.
    let odd = "Product/Service full name,Type\r\n Padded ,Service\r\nCamps:Spring,Service\r\n";
    qbo_upload(&h, "/admin/qbo-products", Some(odd.as_bytes()), None).await;
    let (_, _, html) = admin_get(&h, "/admin/qbo-products", true).await;
    assert!(html.contains("<td> Padded </td>") && html.contains("name has surrounding spaces"), "{html}");
    assert!(html.contains("Camps:Spring") && html.contains("name contains a colon"), "{html}");
}

// ---- Household -> customer links ---------------------------------------------------------------

/// POST the link form as a signed-in admin; returns status, Location and body.
async fn link_post(h: &Harness, form: &str, origin: Option<&str>) -> (StatusCode, String, String) {
    let mut b = Request::builder()
        .method(Method::POST)
        .uri("/admin/households/link")
        .header("content-type", "application/x-www-form-urlencoded")
        .header("cookie", admin_cookie(h));
    if let Some(o) = origin {
        b = b.header("origin", o);
    }
    let resp = h.app.clone().oneshot(b.body(Body::from(form.to_string())).unwrap()).await.unwrap();
    let status = resp.status();
    let loc = resp.headers().get("location").map(|l| l.to_str().unwrap().to_string()).unwrap_or_default();
    let text = String::from_utf8(resp.into_body().collect().await.unwrap().to_bytes().to_vec()).unwrap();
    (status, loc, text)
}

async fn upload_customers(h: &Harness, rows: &[(&str, &str)]) -> String {
    let (s, loc, _) = qbo_upload(h, "/admin/qbo-customers", Some(&qbo_customers_xlsx(rows)), None).await;
    assert_eq!(s, StatusCode::SEE_OTHER);
    loc
}

async fn customer_id(h: &Harness, name: &str) -> i64 {
    let n = name.to_string();
    h.db.call(move |c| Ok(db::get_qbo_customer(c, &n)?.unwrap().id)).await.unwrap()
}

async fn link_of(h: &Harness, hid: i64) -> Option<db::HouseholdCustomer> {
    h.db.call(move |c| db::get_household_customer(c, hid)).await.unwrap()
}

async fn exportable(h: &Harness, hid: i64) -> Result<(String, db::CustomerKind), db::NotExportable> {
    h.db.call(move |c| db::exportable_customer(c, hid)).await.unwrap()
}

/// Synced households 10 (Alex, Pat; Pat's email is pat@example.com) and 20 (Alex).
async fn linking_harness(customers: &[(&str, &str)]) -> Harness {
    let h = tt_harness().await;
    tt_post(&h, TT_FORM, None).await;
    upload_customers(&h, customers).await;
    h
}

#[tokio::test]
async fn linking_ranks_candidates_and_exports_only_confirmed_links() {
    let h = linking_harness(&[("Pat Smith (Alex)", "pat@example.com"), ("Jordan Jones (Robin)", ""), ("Zed Other", "")]).await;
    let (_, _, html) = admin_get(&h, "/admin/households", true).await;
    assert!(html.contains("<th>QuickBooks customer</th>"), "{html}");
    assert!(html.contains("unlinked: not billed until linked"), "{html}");
    assert!(html.contains("Pat Smith (Alex)") && html.contains("shares the email address pat@example.com"), "{html}");
    assert!(html.contains("Confirm this customer"), "{html}");
    assert!(!html.contains("Jordan Jones"), "unrelated customers are not suggested: {html}");
    // Nothing is exportable until the treasurer confirms.
    assert_eq!(exportable(&h, 10).await, Err(db::NotExportable::Unlinked));
    assert_eq!(exportable(&h, 20).await, Err(db::NotExportable::Unlinked));

    // Search over all customers: query param, no JS.
    let (_, _, html) = admin_get(&h, "/admin/households?find=20&q=zed", true).await;
    assert!(html.contains("Zed Other"), "{html}");
    let (_, _, html) = admin_get(&h, "/admin/households?find=20&q=nomatch", true).await;
    assert!(html.contains("No customer in the latest snapshot matches that."), "{html}");

    let cid = customer_id(&h, "Pat Smith (Alex)").await;
    let (s, loc, _) = link_post(&h, &format!("action=confirm&tt_household_id=10&customer_id={cid}"), None).await;
    assert_eq!((s, loc.as_str()), (StatusCode::SEE_OTHER, "/admin/households?notice=linked#h10"));
    let l = link_of(&h, 10).await.unwrap();
    assert_eq!(
        (l.display_name.as_str(), l.email_at_link.as_str(), l.state, l.confirmed_by.as_str(), l.members_at_link.as_str()),
        ("Pat Smith (Alex)", "pat@example.com", db::LinkState::Linked, ADMIN, "7,8")
    );
    assert_eq!(exportable(&h, 10).await, Ok(("Pat Smith (Alex)".to_string(), db::CustomerKind::Existing)));
    assert_eq!(exportable(&h, 20).await, Err(db::NotExportable::Unlinked));
    let (_, _, html) = admin_get(&h, "/admin/households?notice=linked", true).await;
    assert!(html.contains("<strong>linked</strong>") && html.contains("Linked the household to that customer."), "{html}");

    // A customer that is not in the snapshot can't be linked, and a missing id is refused.
    let (_, loc, _) = link_post(&h, "action=confirm&tt_household_id=20&customer_id=99999", None).await;
    assert_eq!(loc, "/admin/households?notice=no-customer#h20");
    assert!(link_of(&h, 20).await.is_none());

    // The customer is renamed in QBO: it goes missing and a close name appears. The rename is
    // proposed on the customers page but the link is never changed by itself.
    upload_customers(&h, &[("Pat Smith (Alexander)", "pat@example.com"), ("Jordan Jones (Robin)", "")]).await;
    assert_eq!(exportable(&h, 10).await, Err(db::NotExportable::Broken));
    assert_eq!(link_of(&h, 10).await.unwrap().display_name, "Pat Smith (Alex)");
    let (_, _, html) = admin_get(&h, "/admin/households", true).await;
    assert!(html.contains("broken: customer not in the latest snapshot, not billed"), "{html}");
    assert!(html.contains("Pat Smith (Alexander)"), "the renamed customer is offered: {html}");
    let (_, _, html) = admin_get(&h, "/admin/qbo-customers", true).await;
    assert!(html.contains("Possible rename") && html.contains("Pat Smith (Alexander)"), "{html}");

    // Relinking is the treasurer's act; unlinking is always possible.
    let cid2 = customer_id(&h, "Pat Smith (Alexander)").await;
    link_post(&h, &format!("action=confirm&tt_household_id=10&customer_id={cid2}"), None).await;
    assert_eq!(exportable(&h, 10).await, Ok(("Pat Smith (Alexander)".to_string(), db::CustomerKind::Existing)));
    let (_, loc, _) = link_post(&h, "action=unlink&tt_household_id=10", None).await;
    assert_eq!(loc, "/admin/households?notice=unlinked#h10");
    assert_eq!(exportable(&h, 10).await, Err(db::NotExportable::Unlinked));
    let (_, loc, _) = link_post(&h, "action=unlink&tt_household_id=10", None).await;
    assert_eq!(loc, "/admin/households?notice=no-link#h10");
}

#[tokio::test]
async fn a_customer_shared_by_two_households_needs_explicit_confirmation() {
    let h = linking_harness(&[("Pat Smith (Alex)", "pat@example.com")]).await;
    let cid = customer_id(&h, "Pat Smith (Alex)").await;
    link_post(&h, &format!("action=confirm&tt_household_id=10&customer_id={cid}"), None).await;

    let (_, _, html) = admin_get(&h, "/admin/households?find=20&q=pat", true).await;
    assert!(html.contains("Already the customer of") && html.contains("name=\"confirm_shared\""), "{html}");

    let (s, loc, _) = link_post(&h, &format!("action=confirm&tt_household_id=20&customer_id={cid}"), None).await;
    assert_eq!((s, loc.as_str()), (StatusCode::SEE_OTHER, "/admin/households?notice=shared-unconfirmed#h20"));
    assert!(link_of(&h, 20).await.is_none());

    let (_, loc, _) = link_post(&h, &format!("action=confirm&tt_household_id=20&customer_id={cid}&confirm_shared=1"), None).await;
    assert_eq!(loc, "/admin/households?notice=linked#h20");
    assert_eq!(link_of(&h, 20).await.unwrap().display_name, "Pat Smith (Alex)");
    // Both households show the shared customer.
    let (_, _, html) = admin_get(&h, "/admin/households", true).await;
    assert_eq!(html.matches("Shared customer: also used by").count(), 2, "{html}");
    assert!(html.contains("<a href=\"#h20\">Smith Other</a>") && html.contains("<a href=\"#h10\">Smith Home</a>"), "{html}");
}

#[tokio::test]
async fn a_new_customer_becomes_linked_when_its_exact_name_is_uploaded() {
    let h = linking_harness(&[("Zed Other", "")]).await;
    // Suggested name: first adult by name and the scouts' first names.
    let (_, _, html) = admin_get(&h, "/admin/households", true).await;
    assert!(html.contains("value=\"Pat Smith (Alex)\""), "{html}");

    let (s, loc, _) = link_post(&h, "action=new&tt_household_id=10&new_name=Pat+Smith+%28Alex%29", None).await;
    assert_eq!((s, loc.as_str()), (StatusCode::SEE_OTHER, "/admin/households?notice=new#h10"));
    let l = link_of(&h, 10).await.unwrap();
    assert_eq!((l.state, l.display_name.as_str(), l.email_at_link.as_str()), (db::LinkState::New, "Pat Smith (Alex)", ""));
    assert_eq!(exportable(&h, 10).await, Ok(("Pat Smith (Alex)".to_string(), db::CustomerKind::New)));
    let (_, _, html) = admin_get(&h, "/admin/households", true).await;
    assert!(html.contains("new: to be created in QuickBooks"), "{html}");

    // A near miss does not promote it.
    let loc = upload_customers(&h, &[("Zed Other", ""), ("Pat Smith (Alexander)", "")]).await;
    assert_eq!(loc, "/admin/qbo-customers?notice=uploaded:1:0:0");
    assert_eq!(link_of(&h, 10).await.unwrap().state, db::LinkState::New);

    // The exact name does, keeping who confirmed it and picking up the email cell.
    let loc = upload_customers(&h, &[("Zed Other", ""), ("Pat Smith (Alex)", "pat@example.com")]).await;
    assert_eq!(loc, "/admin/qbo-customers?notice=uploaded:1:1:0:1");
    let l = link_of(&h, 10).await.unwrap();
    assert_eq!((l.state, l.confirmed_by.as_str(), l.email_at_link.as_str()), (db::LinkState::Linked, ADMIN, "pat@example.com"));
    assert_eq!(exportable(&h, 10).await, Ok(("Pat Smith (Alex)".to_string(), db::CustomerKind::Existing)));
    let (_, _, html) = admin_get(&h, &loc, true).await;
    assert!(html.contains("1 household(s) waiting for a new customer are now linked to it."), "{html}");
}

#[tokio::test]
async fn new_customer_names_are_validated_and_collisions_refused() {
    let h = linking_harness(&[("Jo Lee", ""), ("Pat Smith (Alex)", "")]).await;
    for (body, why) in [
        ("new_name=+jo+++LEE+".to_string(), "equals an existing name after trimming and case"),
        ("new_name=".to_string(), "empty"),
        ("new_name=A%3AB".to_string(), "colon"),
        ("new_name=Tab%09Name".to_string(), "tab"),
        ("new_name=Line%0ABreak".to_string(), "line break"),
        (format!("new_name={}", "x".repeat(101)), "too long"),
    ] {
        let (s, _, text) = link_post(&h, &format!("action=new&tt_household_id=10&{body}"), None).await;
        assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "{why}: {text}");
        assert!(text.contains("Cannot use that name"), "{why}: {text}");
        assert!(link_of(&h, 10).await.is_none(), "{why}");
    }
    // Similar but not equal: a warning that needs a second, explicit submit.
    let (s, _, text) = link_post(&h, "action=new&tt_household_id=10&new_name=Lee%2C+Jo", None).await;
    assert_eq!(s, StatusCode::OK);
    assert!(text.contains("Similar customer exists") && text.contains("Jo Lee") && text.contains("confirm_similar"), "{text}");
    assert!(link_of(&h, 10).await.is_none());
    let (s, loc, _) = link_post(&h, "action=new&tt_household_id=10&new_name=Lee%2C+Jo&confirm_similar=1", None).await;
    assert_eq!((s, loc.as_str()), (StatusCode::SEE_OTHER, "/admin/households?notice=new#h10"));
    assert_eq!(link_of(&h, 10).await.unwrap().display_name, "Lee, Jo");
    // Two households can't both wait to create the same customer.
    let (s, _, text) = link_post(&h, "action=new&tt_household_id=20&new_name=lee%2C++jo&confirm_similar=1", None).await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "{text}");
    assert!(link_of(&h, 20).await.is_none());
    // Spaces are collapsed in what is stored.
    link_post(&h, "action=new&tt_household_id=20&new_name=+Kim++Park+%28Sam%29+", None).await;
    assert_eq!(link_of(&h, 20).await.unwrap().display_name, "Kim Park (Sam)");
}

#[derive(Clone, Default)]
struct LogBuf(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for LogBuf {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(b);
        Ok(b.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for LogBuf {
    type Writer = LogBuf;
    fn make_writer(&'a self) -> LogBuf {
        self.clone()
    }
}

#[tokio::test]
async fn link_posts_check_origin_and_session_and_are_audited() {
    let h = linking_harness(&[("Pat Smith (Alex)", "pat@example.com")]).await;
    let cid = customer_id(&h, "Pat Smith (Alex)").await;
    let form = format!("action=confirm&tt_household_id=10&customer_id={cid}");
    let (s, _, _) = link_post(&h, &form, Some("https://evil.example")).await;
    assert_eq!(s, StatusCode::FORBIDDEN);
    assert!(link_of(&h, 10).await.is_none());
    let (s, _, _) = link_post(&h, "action=new&tt_household_id=10&new_name=Kim+Park", Some("https://evil.example")).await;
    assert_eq!(s, StatusCode::FORBIDDEN);
    let (s, _, _) = link_post(&h, "action=unlink&tt_household_id=10", Some("https://evil.example")).await;
    assert_eq!(s, StatusCode::FORBIDDEN);

    // Signed out: bounced to sign-in, nothing changes.
    let req = Request::builder()
        .method(Method::POST)
        .uri("/admin/households/link")
        .header("content-type", "application/x-www-form-urlencoded")
        .body(Body::from(form.clone()))
        .unwrap();
    let resp = h.app.clone().oneshot(req).await.unwrap();
    assert_eq!(resp.headers().get("location").unwrap(), "/admin");
    assert!(link_of(&h, 10).await.is_none());

    // Each change leaves a log line naming the admin, and never the customer's name.
    let buf = LogBuf::default();
    let sub = tracing_subscriber::fmt().with_writer(buf.clone()).with_ansi(false).finish();
    let _guard = tracing::subscriber::set_default(sub);
    link_post(&h, &form, None).await;
    link_post(&h, "action=ack&tt_household_id=10", None).await;
    link_post(&h, "action=unlink&tt_household_id=10", None).await;
    link_post(&h, "action=new&tt_household_id=10&new_name=Kim+Park", None).await;
    let log = String::from_utf8(buf.0.lock().unwrap().clone()).unwrap();
    for line in ["household linked to QBO customer", "household membership change acknowledged", "household unlinked from QBO customer", "household set to create a new QBO customer"] {
        assert!(log.lines().any(|l| l.contains(line) && l.contains(ADMIN)), "{line} in {log}");
    }
    assert!(!log.contains("Pat Smith") && !log.contains("Kim Park"), "{log}");
}

#[tokio::test]
async fn membership_changes_after_confirmation_are_flagged_until_acknowledged() {
    let details = default_tt_details();
    let h = tt_harness_with(details.clone()).await;
    tt_post(&h, TT_FORM, None).await;
    upload_customers(&h, &[("Pat Smith (Alex)", "pat@example.com")]).await;
    let cid = customer_id(&h, "Pat Smith (Alex)").await;
    link_post(&h, &format!("action=confirm&tt_household_id=10&customer_id={cid}"), None).await;
    let (_, _, html) = admin_get(&h, "/admin/households", true).await;
    assert!(!html.contains("Membership changed since confirmed"), "{html}");

    // Pat leaves household 10 in TroopTrack.
    details.lock().unwrap().insert(8, user_detail(json!([])));
    tt_post(&h, TT_FORM, None).await;
    let (_, _, html) = admin_get(&h, "/admin/households", true).await;
    assert!(html.contains("Membership changed since confirmed"), "{html}");
    // The link is kept, and still exportable: the flag asks for a second look, it doesn't block.
    assert_eq!(exportable(&h, 10).await, Ok(("Pat Smith (Alex)".to_string(), db::CustomerKind::Existing)));
    assert_eq!(link_of(&h, 10).await.unwrap().members_at_link, "7,8");

    let confirmed_at = link_of(&h, 10).await.unwrap().confirmed_at;
    let (_, loc, _) = link_post(&h, "action=ack&tt_household_id=10", None).await;
    assert_eq!(loc, "/admin/households?notice=acked#h10");
    let l = link_of(&h, 10).await.unwrap();
    assert_eq!((l.members_at_link.as_str(), l.confirmed_at), ("7", confirmed_at));
    let (_, _, html) = admin_get(&h, "/admin/households", true).await;
    assert!(!html.contains("Membership changed since confirmed"), "{html}");
}

// ---- QBO invoice export (campout products, preview, generate, download, void) -----------------

const EXPORT_CATALOG_EXTRA: &str = "  campout_rate_cents: 4000\nqbo_invoices:\n  terms: \"Due on receipt\"\n  number_prefix: \"C\"\n  first_number: 1001\n  note_to_customer: \"Thanks\"\n";

fn export_catalog() -> String {
    format!("{CATALOG}{EXPORT_CATALOG_EXTRA}")
}

fn up_record(by: &str) -> db::UploadRecord {
    db::UploadRecord { uploaded_by: by.into(), uploaded_at: "2026-10-01T00:00:00Z".into(), report_stamp: None, sha256: "x".into() }
}

fn hh(id: i64, name: &str) -> db::TtHousehold {
    db::TtHousehold { tt_household_id: id, name: name.into(), line1: String::new(), line2: String::new(), city: String::new(), state: String::new(), zip_code: String::new() }
}

fn set_link(c: &rusqlite::Connection, hid: i64, name: &str, state: db::LinkState) {
    db::set_household_customer(
        c,
        &db::HouseholdCustomer {
            tt_household_id: hid,
            display_name: name.into(),
            email_at_link: String::new(),
            state,
            confirmed_by: ADMIN.into(),
            confirmed_at: "2026-10-01T00:00:00Z".into(),
            members_at_link: String::new(),
        },
    )
    .unwrap();
}

fn cust(name: &str) -> db::QboCustomerRow {
    db::QboCustomerRow { display_name: name.into(), emails: String::new(), full_name: String::new(), phone: String::new(), billing_address: String::new() }
}

fn prod(name: &str, description: &str) -> db::QboProductRow {
    db::QboProductRow { full_name: name.into(), product_type: "Service".into(), description: description.into(), sales_price: None }
}

/// Invented troop: scouts 7 (Smith, existing customer), 8 (Jones, new customer), 9 (Brown, customer
/// vanished from the snapshot), 13 (Park, unlinked), 11 (no household), 12 (two households, no
/// choice). Events 101 (everyone) and 102 (scout 7). Only 101 has a product.
async fn export_harness() -> Harness {
    let h = harness_with(&export_catalog());
    let user = |id: i64, first: &str, last: &str, kind| db::TtUser { tt_user_id: id, first_name: first.into(), last_name: last.into(), kind };
    let event = |id: i64, title: &str, at: &str| db::TtEvent {
        tt_event_id: id,
        title: title.into(),
        event_type: "Campout".into(),
        activity_at: Some(at.into()),
        end_at: None,
    };
    let att = |e: i64, u: i64| db::TtAttendance { tt_event_id: e, tt_user_id: u, name: String::new(), rsvp_status: None, attended: true };
    let snap = db::TtSnapshot {
        users: vec![
            user(7, "Robert", "Smith", db::MemberKind::Youth),
            user(8, "Alex", "Jones", db::MemberKind::Youth),
            user(9, "Katie", "Brown", db::MemberKind::Youth),
            user(11, "Sam", "Nohome", db::MemberKind::Youth),
            user(12, "Dana", "Fox", db::MemberKind::Youth),
            user(13, "Lee", "Park", db::MemberKind::Youth),
        ],
        events: vec![
            event(101, "Fall Campout", "2026-09-18T18:00:00.000-04:00"),
            event(102, "Klondike Derby", "2026-10-16T18:00:00.000-04:00"),
        ],
        attendance: vec![att(101, 7), att(101, 8), att(101, 9), att(101, 11), att(101, 12), att(101, 13), att(102, 7)],
    };
    let run = db::TtSyncRun {
        synced_by: ADMIN.into(),
        synced_at: "2026-10-20T00:00:00Z".into(),
        start_on: "2026-08-01".into(),
        end_on: "2027-07-31".into(),
        event_types: "Campout".into(),
        users: 6,
        events: 2,
        attendees: 7,
    };
    h.db
        .call(move |c| {
            db::store_tt_snapshot(c, &snap, &run)?;
            for (uid, hs) in [
                (7, vec![hh(20, "Smith")]),
                (8, vec![hh(21, "Jones")]),
                (9, vec![hh(22, "Brown")]),
                (12, vec![hh(24, "Fox A"), hh(25, "Fox B")]),
                (13, vec![hh(26, "Park")]),
            ] {
                db::replace_household_memberships(c, uid, &hs, "2026-10-01T00:00:00Z")?;
            }
            db::upsert_qbo_customers(c, &[cust("Smith, Pat (Robert)"), cust("Brown Family")], &up_record(ADMIN))?;
            set_link(c, 20, "Smith, Pat (Robert)", db::LinkState::Linked);
            set_link(c, 21, "Alex Jones' Dad (Alex)", db::LinkState::New);
            set_link(c, 22, "Brown Family", db::LinkState::Linked);
            // Brown Family disappears from QBO: household 22 is now broken.
            db::upsert_qbo_customers(c, &[cust("Smith, Pat (Robert)")], &up_record(ADMIN))?;
            db::upsert_qbo_products(c, &[prod("Fall Camp", "September campout"), prod("Klondike", "Derby in October"), prod("Cat:Spring", "")], &up_record(ADMIN))?;
            db::set_campout_product(c, 101, "Fall Camp", ADMIN, "2026-10-01T00:00:00Z")
        })
        .await
        .unwrap();
    h
}

/// The `preview_hash` the generate form on the page currently carries.
async fn page_hash(h: &Harness) -> String {
    let (_, _, html) = admin_get(h, "/admin/qbo-export?year=2026-2027", true).await;
    let at = html.find("name=\"preview_hash\" value=\"").expect("hash on page") + "name=\"preview_hash\" value=\"".len();
    html[at..].split('"').next().unwrap().to_string()
}

/// Posts to the export page. A `generate` form gets the hash the page shows right now, as a
/// browser would send it, unless the test supplies its own.
async fn export_post(h: &Harness, form: &str, origin: Option<&str>) -> (StatusCode, String) {
    let form = if form.contains("action=generate") && !form.contains("preview_hash=") && origin.is_none() {
        format!("{form}&preview_hash={}", page_hash(h).await)
    } else {
        form.to_string()
    };
    let form = form.as_str();
    let mut b = Request::builder()
        .method(Method::POST)
        .uri("/admin/qbo-export")
        .header("content-type", "application/x-www-form-urlencoded")
        .header("cookie", admin_cookie(h));
    if let Some(o) = origin {
        b = b.header("origin", o);
    }
    let resp = h.app.clone().oneshot(b.body(Body::from(format!("year=2026-2027&{form}"))).unwrap()).await.unwrap();
    let loc = resp.headers().get("location").map(|l| l.to_str().unwrap().to_string()).unwrap_or_default();
    (resp.status(), loc)
}

type InvoiceRow = (i64, i64, String, Option<i64>, Option<String>, Option<String>);

async fn invoice_rows(h: &Harness) -> Vec<InvoiceRow> {
    h.db
        .call(|c| {
            c.prepare("SELECT tt_event_id, tt_user_id, invoice_number, qbo_batch_id, qbo_customer, qbo_product FROM campout_invoices ORDER BY invoice_number, tt_event_id, tt_user_id")?
                .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?)))?
                .collect()
        })
        .await
        .unwrap()
}

async fn stored_file(h: &Harness, batch: i64, seq: i64) -> String {
    h.db.call(move |c| c.query_row("SELECT body FROM qbo_export_files WHERE batch_id = ?1 AND seq = ?2", [batch, seq], |r| r.get(0))).await.unwrap()
}

async fn last_number(h: &Harness) -> i64 {
    h.db.call(|c| c.query_row("SELECT last_number FROM invoice_counter", [], |r| r.get(0))).await.unwrap()
}

#[tokio::test]
async fn export_preview_splits_ready_from_held_back_with_a_reason_per_line() {
    let h = export_harness().await;
    let (s, headers, _) = admin_get(&h, "/admin/qbo-export", false).await;
    assert_eq!((s, headers.get("location").unwrap().to_str().unwrap()), (StatusCode::SEE_OTHER, "/admin"));
    let (_, headers, html) = admin_get(&h, "/admin/qbo-export?year=2026-2027", true).await;
    assert_eq!(headers.get("cache-control").unwrap(), "no-store");
    assert!(html.contains("Ready (2 invoices)"), "{html}");
    assert!(html.contains("Smith, Pat (Robert)") && html.contains("Alex Jones' Dad (Alex)"), "{html}");
    assert!(html.contains("Held back (5 lines)"), "{html}");
    for reason in [
        "not in any TroopTrack household",
        "several households and no billing household chosen",
        "not linked to a QBO customer yet",
        "missing from the latest customer snapshot",
        "campout has no QBO product chosen",
    ] {
        assert!(html.contains(reason), "{reason} in {html}");
    }
    assert!(html.contains("existing customers") && html.contains("NEW customers"), "{html}");
    assert!(html.contains("snapshot: uploaded"), "{html}");
    assert!(html.contains("Suggested"), "{html}");
    // Nothing is written by looking.
    assert!(invoice_rows(&h).await.is_empty());
    assert_eq!(last_number(&h).await, 0);
}

#[tokio::test]
async fn export_generate_marks_campouts_invoiced_and_a_second_generate_is_empty() {
    let h = export_harness().await;
    let (s, loc) = export_post(&h, "action=generate", None).await;
    assert_eq!(s, StatusCode::SEE_OTHER);
    assert_eq!(loc, "/admin/qbo-export?year=2026-2027&notice=generated%3A1%3A2%3A2%3A2", "{loc}");
    // Existing customers first, then new; one number per household invoice.
    assert_eq!(
        invoice_rows(&h).await,
        vec![
            (101, 7, "C1001".into(), Some(1), Some("Smith, Pat (Robert)".into()), Some("Fall Camp".into())),
            (101, 8, "C1002".into(), Some(1), Some("Alex Jones' Dad (Alex)".into()), Some("Fall Camp".into())),
        ]
    );
    let amounts: Vec<Option<i64>> = h
        .db
        .call(|c| c.prepare("SELECT amount_cents FROM campout_invoices ORDER BY invoice_number")?.query_map([], |r| r.get(0))?.collect())
        .await
        .unwrap();
    assert_eq!(amounts, vec![Some(4000), Some(4000)]);
    let existing = stored_file(&h, 1, 1).await;
    let new = stored_file(&h, 1, 2).await;
    assert!(existing.starts_with("*InvoiceNo,*Customer,"), "{existing}");
    assert!(existing.contains("C1001,\"Smith, Pat (Robert)\",10/01/2026,10/01/2026,Due on receipt,,Campouts 2026-2027,Fall Camp,Robert Smith: Fall Campout (9/18/2026),1,40.00,40.00,09/18/2026,Thanks"), "{existing}");
    assert!(!existing.contains("Jones") && new.contains("C1002,Alex Jones' Dad (Alex),"), "{new}");

    // Byte-identical download with the right headers.
    for (seq, body) in [(1, &existing), (2, &new)] {
        let req = Request::builder().uri(format!("/admin/qbo-export/file/1/{seq}")).header("cookie", admin_cookie(&h)).body(Body::empty()).unwrap();
        let resp = h.app.clone().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let hd = resp.headers().clone();
        assert_eq!(hd.get("content-type").unwrap(), "text/csv; charset=utf-8");
        assert_eq!(hd.get("cache-control").unwrap(), "no-store");
        assert!(hd.get("content-disposition").unwrap().to_str().unwrap().starts_with("attachment; filename=\"qbo-batch1-"));
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        assert_eq!(bytes.as_ref(), body.as_bytes());
        assert!(!bytes.starts_with(&[0xEF, 0xBB, 0xBF]));
    }
    let req = Request::builder().uri("/admin/qbo-export/file/1/1").body(Body::empty()).unwrap();
    assert_eq!(h.app.clone().oneshot(req).await.unwrap().status(), StatusCode::SEE_OTHER);
    let (s, _, _) = admin_get(&h, "/admin/qbo-export/file/1/9", true).await;
    assert_eq!(s, StatusCode::NOT_FOUND);

    // Second generate: nothing, no numbers consumed, no batch.
    let (_, loc) = export_post(&h, "action=generate", None).await;
    assert_eq!(loc, "/admin/qbo-export?year=2026-2027&notice=nothing");
    assert_eq!(last_number(&h).await, 1002);
    assert_eq!(count(&h, "qbo_export_batches").await, 1);
    assert_eq!(invoice_rows(&h).await.len(), 2);

    // The page lists the batch with instructions; /admin/invoices shows where a number came from.
    let (_, _, html) = admin_get(&h, "/admin/qbo-export?year=2026-2027", true).await;
    for want in ["Batch 1", "MM/DD/YYYY", "Custom transaction numbers", "Tick \"add new customers\" ONLY for file 2", "Fall Camp", "C1001 to C1001", "$40.00"] {
        assert!(html.contains(want), "{want} in {html}");
    }
    let (_, _, inv) = admin_get(&h, "/admin/invoices?year=2026-2027&show=all", true).await;
    assert!(inv.contains("export batch 1"), "{inv}");
}

#[tokio::test]
async fn export_holds_back_a_campout_without_a_product_until_it_is_named() {
    let h = export_harness().await;
    export_post(&h, "action=generate", None).await;
    // Scout 7's Klondike line waited; name the product and it is billed in a later export.
    let (_, loc) = export_post(&h, "action=set_product&event_id=102&product=Klondike", None).await;
    assert!(loc.ends_with("notice=product-set"), "{loc}");
    export_post(&h, "action=generate", None).await;
    let rows = invoice_rows(&h).await;
    assert_eq!(rows.len(), 3);
    assert_eq!(rows[2], (102, 7, "C1003".into(), Some(2), Some("Smith, Pat (Robert)".into()), Some("Klondike".into())));
    // The first batch still carries the name it was billed under after a later product change.
    export_post(&h, "action=set_product&event_id=101&product=Cat%3ASpring&share_ok=1", None).await;
    assert_eq!(invoice_rows(&h).await[0].5.as_deref(), Some("Fall Camp"));
    assert!(stored_file(&h, 1, 1).await.contains(",Fall Camp,"));
}

#[tokio::test]
async fn export_void_makes_campouts_due_again_and_numbers_continue() {
    let h = export_harness().await;
    export_post(&h, "action=generate", None).await;
    let (_, loc) = export_post(&h, "action=void&batch_id=1", None).await;
    assert!(loc.ends_with("notice=void-unconfirmed"), "{loc}");
    assert_eq!(invoice_rows(&h).await.len(), 2);

    // A hand-recorded replacement for one of the campouts is left alone by the void.
    h.db.call(|c| db::record_campout_invoice(c, 8, &[101], "HAND-1", None, ADMIN, "2026-10-02T00:00:00Z")).await.unwrap();
    let (_, loc) = export_post(&h, "action=void&batch_id=1&confirm=yes", None).await;
    assert!(loc.ends_with("notice=voided%3A1"), "{loc}");
    assert_eq!(invoice_rows(&h).await, vec![(101, 8, "HAND-1".into(), None, None, None)]);
    let (_, loc) = export_post(&h, "action=void&batch_id=1&confirm=yes", None).await;
    assert!(loc.ends_with("notice=already-voided"), "{loc}");
    let (_, loc) = export_post(&h, "action=void&batch_id=77&confirm=yes", None).await;
    assert!(loc.ends_with("notice=void-gone"), "{loc}");

    // Voided batch: the file is kept for audit but no longer offered.
    let (s, _, body) = admin_get(&h, "/admin/qbo-export/file/1/1", true).await;
    assert_eq!(s, StatusCode::GONE);
    assert!(body.contains("was voided") && !body.contains("C1001"), "{body}");
    assert!(stored_file(&h, 1, 1).await.contains("C1001"));
    let (_, _, html) = admin_get(&h, "/admin/qbo-export", true).await;
    assert!(html.contains("VOIDED"), "{html}");
    assert!(!html.contains("/admin/qbo-export/file/1/"), "{html}");

    // Scout 7 is due again and gets the next number, never C1001/C1002.
    export_post(&h, "action=generate", None).await;
    assert_eq!(invoice_rows(&h).await.iter().map(|r| r.2.clone()).collect::<Vec<_>>(), vec!["C1003", "HAND-1"]);
    assert_eq!(last_number(&h).await, 1003);
    assert_eq!(count(&h, "qbo_export_batches").await, 2);
}

#[tokio::test]
async fn export_failure_mid_transaction_records_nothing_and_uses_no_numbers() {
    let h = export_harness().await;
    h.db
        .call(|c| {
            c.execute_batch("CREATE TRIGGER boom BEFORE INSERT ON campout_invoices WHEN NEW.tt_user_id = 8 BEGIN SELECT RAISE(ABORT, 'boom'); END;")
        })
        .await
        .unwrap();
    let (s, _) = export_post(&h, "action=generate", None).await;
    assert_eq!(s, StatusCode::INTERNAL_SERVER_ERROR);
    assert!(invoice_rows(&h).await.is_empty());
    assert_eq!(last_number(&h).await, 0);
    assert_eq!(count(&h, "qbo_export_batches").await, 0);
    assert_eq!(count(&h, "qbo_export_files").await, 0);
    h.db.call(|c| c.execute_batch("DROP TRIGGER boom")).await.unwrap();
    let (_, loc) = export_post(&h, "action=generate", None).await;
    assert!(loc.contains("generated"), "{loc}");
    assert_eq!(invoice_rows(&h).await[0].2, "C1001");
}

#[tokio::test]
async fn export_refuses_without_snapshots_or_config_and_explains() {
    // No qbo_invoices block.
    let h = harness_with(&CATALOG.replace("max_scouts: 3", "max_scouts: 3\n  campout_rate_cents: 4000"));
    let (_, _, html) = admin_get(&h, "/admin/qbo-export", true).await;
    assert!(html.contains("No <code>qbo_invoices</code> block"), "{html}");
    assert!(html.contains("No QBO customer snapshot") && html.contains("No QBO product snapshot"), "{html}");
    assert!(html.contains("disabled"), "{html}");
    let (_, loc) = export_post(&h, "action=generate", None).await;
    assert!(loc.ends_with("notice=refused"), "{loc}");
    // Config present but no snapshots: still refused and nothing written.
    let h = harness_with(&export_catalog());
    let (_, loc) = export_post(&h, "action=generate", None).await;
    assert!(loc.ends_with("notice=refused"), "{loc}");
    assert_eq!((count(&h, "qbo_export_batches").await, last_number(&h).await), (0, 0));
    let (s, _) = export_post(&h, "action=nonsense", None).await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    let (s, _, _) = admin_get(&h, "/admin/qbo-export?year=soon", true).await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn export_product_picks_come_from_the_snapshot_and_sharing_needs_confirmation() {
    let h = export_harness().await;
    let notice = |r: (StatusCode, String)| r.1.rsplit("notice=").next().unwrap().to_string();
    assert_eq!(notice(export_post(&h, "action=set_product&event_id=102&product=Typed+freely", None).await), "bad-product");
    assert_eq!(notice(export_post(&h, "action=set_product&event_id=102&product=", None).await), "bad-product");
    assert_eq!(notice(export_post(&h, "action=set_product&event_id=999&product=Klondike", None).await), "bad-event");
    // Fall Camp is already used by 101.
    assert_eq!(notice(export_post(&h, "action=set_product&event_id=102&product=Fall+Camp", None).await), "product-shared");
    assert_eq!(notice(export_post(&h, "action=set_product&event_id=102&product=Fall+Camp&share_ok=1", None).await), "product-set");
    assert_eq!(notice(export_post(&h, "action=set_product&event_id=102&product=Cat%3ASpring", None).await), "product-set-colon");
    let (_, _, html) = admin_get(&h, "/admin/qbo-export", true).await;
    assert!(html.contains("contains a colon"), "{html}");
    assert_eq!(notice(export_post(&h, "action=clear_product&event_id=102", None).await), "product-cleared");
    assert!(h.db.call(|c| db::get_campout_product(c, 102)).await.unwrap().is_none());

    // A product that vanishes from the snapshot holds its campout back.
    h.db.call(|c| db::upsert_qbo_products(c, &[prod("Klondike", "")], &up_record(ADMIN)).map(|_| ())).await.unwrap();
    let (_, _, html) = admin_get(&h, "/admin/qbo-export", true).await;
    assert!(html.contains("is not in the latest product snapshot"), "{html}");
    assert!(html.contains("Ready (0 invoices)"), "{html}");
    let (_, loc) = export_post(&h, "action=generate", None).await;
    assert!(loc.ends_with("notice=nothing"), "{loc}");
}

#[tokio::test]
async fn export_posts_check_origin_and_session_and_are_audited_without_names() {
    let h = export_harness().await;
    for form in ["action=generate", "action=void&batch_id=1&confirm=yes", "action=set_product&event_id=102&product=Klondike", "action=clear_product&event_id=101"] {
        let (s, _) = export_post(&h, form, Some("https://evil.example")).await;
        assert_eq!(s, StatusCode::FORBIDDEN, "{form}");
    }
    assert!(invoice_rows(&h).await.is_empty() && count(&h, "qbo_export_batches").await == 0);
    assert!(h.db.call(|c| db::get_campout_product(c, 102)).await.unwrap().is_none());
    assert!(h.db.call(|c| db::get_campout_product(c, 101)).await.unwrap().is_some());
    let req = Request::builder()
        .method(Method::POST)
        .uri("/admin/qbo-export")
        .header("content-type", "application/x-www-form-urlencoded")
        .body(Body::from("year=2026-2027&action=generate"))
        .unwrap();
    assert_eq!(h.app.clone().oneshot(req).await.unwrap().headers().get("location").unwrap(), "/admin");
    assert_eq!(count(&h, "qbo_export_batches").await, 0);

    // A process-wide subscriber (a thread-local one races with other tests' callsite registration);
    // only this module's lines are inspected, so parallel tests cannot disturb the checks.
    static LOG: std::sync::OnceLock<LogBuf> = std::sync::OnceLock::new();
    let buf = LOG
        .get_or_init(|| {
            let b = LogBuf::default();
            let sub = tracing_subscriber::fmt().with_writer(b.clone()).with_ansi(false).finish();
            let _ = tracing::subscriber::set_global_default(sub);
            b
        })
        .clone();
    export_post(&h, "action=set_product&event_id=102&product=Klondike", None).await;
    export_post(&h, "action=generate", None).await;
    admin_get(&h, "/admin/qbo-export/file/1/1", true).await;
    export_post(&h, "action=void&batch_id=1&confirm=yes", None).await;
    export_post(&h, "action=clear_product&event_id=102", None).await;
    let log: String = String::from_utf8(buf.0.lock().unwrap().clone())
        .unwrap()
        .lines()
        .filter(|l| l.contains("t15_fundraiser::admin_export"))
        .collect::<Vec<_>>()
        .join("\n");
    for line in ["QBO campout product set", "QBO export batch generated", "QBO export batch voided", "QBO campout product cleared", "QBO export file downloaded"] {
        assert!(log.lines().any(|l| l.contains(line) && l.contains(ADMIN)), "{line} in {log}");
    }
    for name in ["Smith", "Jones", "Robert", "Alex", "Pat"] {
        assert!(!log.contains(name), "{name} in {log}");
    }
}

async fn insert_unlinked_paid_fee(h: &Harness) {
    let row = db::AnnualFeeRow {
        payment_id: "af_unlinked".into(),
        line_no: 0,
        status: shared::FeeStatus::Paid,
        review_reason: None,
        scouting_year: "2026-2027".into(),
        scout_first_name: "Alex".into(),
        scout_last_name: "Jones".into(),
        amount_cents: 5000,
        payer_name: "Pat Payer".into(),
        payer_email: "payer@example.com".into(),
        stripe_session_id: "cs_unlinked".into(),
        stripe_payment_intent_id: None,
        paid_at: "2026-09-01T12:00:00Z".into(),
    };
    h.db.call(move |c| db::insert_fee_payment(c, None, &[row], "now")).await.unwrap();
}

#[tokio::test]
async fn export_refuses_while_paid_fees_are_unlinked_unless_overridden() {
    let h = export_harness().await;
    insert_unlinked_paid_fee(&h).await;
    let (_, _, html) = admin_get(&h, "/admin/qbo-export?year=2026-2027", true).await;
    assert!(html.contains("not linked to a TroopTrack scout yet") && html.contains("/admin/scout-matching?year=2026-2027"), "{html}");
    assert!(html.contains("name=\"override_unlinked\""), "{html}");
    let (_, loc) = export_post(&h, "action=generate", None).await;
    assert!(loc.ends_with("notice=unlinked-fees"), "{loc}");
    assert!(invoice_rows(&h).await.is_empty());
    assert_eq!((count(&h, "qbo_export_batches").await, last_number(&h).await), (0, 0));
    let (_, loc) = export_post(&h, "action=generate&override_unlinked=1", None).await;
    assert!(loc.contains("notice=generated"), "{loc}");
    assert_eq!(invoice_rows(&h).await.len(), 2);
    // With nothing unlinked there is no checkbox.
    let h = export_harness().await;
    let (_, _, html) = admin_get(&h, "/admin/qbo-export?year=2026-2027", true).await;
    assert!(!html.contains("override_unlinked"), "{html}");
}

#[tokio::test]
async fn export_generate_is_bound_to_the_preview_that_was_shown() {
    let h = export_harness().await;
    let hash = page_hash(&h).await;
    assert_eq!(hash, page_hash(&h).await, "stable between loads");
    // Scout 9's household is relinked after the preview was shown: a third invoice would appear.
    h.db
        .call(|c| {
            db::upsert_qbo_customers(c, &[cust("Smith, Pat (Robert)"), cust("Brown Family")], &up_record(ADMIN))?;
            Ok(())
        })
        .await
        .unwrap();
    assert_ne!(hash, page_hash(&h).await);
    let (_, loc) = export_post(&h, &format!("action=generate&preview_hash={hash}"), None).await;
    assert!(loc.ends_with("notice=preview-changed"), "{loc}");
    assert!(invoice_rows(&h).await.is_empty());
    assert_eq!((count(&h, "qbo_export_batches").await, last_number(&h).await), (0, 0));
    // A product change between preview and generate is refused too.
    let hash = page_hash(&h).await;
    export_post(&h, "action=set_product&event_id=101&product=Cat%3ASpring", None).await;
    let (_, loc) = export_post(&h, &format!("action=generate&preview_hash={hash}"), None).await;
    assert!(loc.ends_with("notice=preview-changed"), "{loc}");
    // A missing hash is refused; the fresh hash is accepted.
    let (_, loc) = export_post(&h, "action=generate&preview_hash=", None).await;
    assert!(loc.ends_with("notice=preview-changed"), "{loc}");
    assert!(invoice_rows(&h).await.is_empty());
    let fresh = page_hash(&h).await;
    let (_, loc) = export_post(&h, &format!("action=generate&preview_hash={fresh}"), None).await;
    assert!(loc.contains("notice=generated"), "{loc}");
    assert!(invoice_rows(&h).await.iter().all(|r| r.5.as_deref() == Some("Cat:Spring")));
}

#[tokio::test]
async fn export_preview_tags_inactive_scouts() {
    let h = export_harness().await;
    h.db.call(|c| c.execute("UPDATE tt_users SET active = 0 WHERE tt_user_id = 8", [])).await.unwrap();
    let (_, _, html) = admin_get(&h, "/admin/qbo-export?year=2026-2027", true).await;
    assert!(html.contains("Alex Jones <span class=\"dup\">inactive</span>"), "{html}");
    assert!(!html.contains("Robert Smith <span class=\"dup\">inactive</span>"), "{html}");
}

/// Scout 7 (Smith) paid the annual fee, linked to their TroopTrack record.
async fn make_smith_a_paid_member(h: &Harness) {
    let row = db::AnnualFeeRow {
        payment_id: "af_smith".into(),
        line_no: 0,
        status: shared::FeeStatus::Paid,
        review_reason: None,
        scouting_year: "2026-2027".into(),
        scout_first_name: "Robert".into(),
        scout_last_name: "Smith".into(),
        amount_cents: 5000,
        payer_name: "Pat Smith".into(),
        payer_email: "smith@example.com".into(),
        stripe_session_id: "cs_smith".into(),
        stripe_payment_intent_id: None,
        paid_at: "2026-09-01T12:00:00Z".into(),
    };
    h.db
        .call(move |c| {
            db::insert_fee_payment(c, None, &[row], "now")?;
            let id: i64 = c.query_row("SELECT id FROM annual_fees WHERE payment_id = 'af_smith'", [], |r| r.get(0))?;
            assert!(db::link_manual(c, id, 7, ADMIN, "now")?);
            Ok(())
        })
        .await
        .unwrap();
}

async fn surcharge_rows(h: &Harness) -> Vec<(i64, i64, String, i64)> {
    h.db
        .call(|c| {
            c.prepare("SELECT surcharge_id, tt_user_id, invoice_number, amount_cents FROM surcharge_invoices ORDER BY invoice_number, tt_user_id")?
                .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?
                .collect()
        })
        .await
        .unwrap()
}

#[tokio::test]
async fn surcharges_are_extra_lines_for_every_attendee_including_annual_fee_payers() {
    let h = export_harness().await;
    make_smith_a_paid_member(&h).await;
    let (_, loc) = export_post(&h, "action=add_surcharge&event_id=101&label=Lodging&amount=%2415", None).await;
    assert!(loc.ends_with("notice=surcharge-added"), "{loc}");
    let (_, _, html) = admin_get(&h, "/admin/qbo-export?year=2026-2027", true).await;
    assert!(html.contains("+ surcharge: Lodging") && html.contains("15.00"), "{html}");
    export_post(&h, "action=generate", None).await;
    // The paid scout owes the surcharge only; the unpaid scout owes the fee and the surcharge.
    assert_eq!(invoice_rows(&h).await.iter().map(|r| r.1).collect::<Vec<_>>(), vec![8]);
    assert_eq!(
        surcharge_rows(&h).await,
        vec![(1, 7, "C1001".to_string(), 1500), (1, 8, "C1002".to_string(), 1500)]
    );
    let existing = stored_file(&h, 1, 1).await;
    let new = stored_file(&h, 1, 2).await;
    assert!(
        existing.contains("Robert Smith: Fall Campout (9/18/2026) - surcharge: Lodging,1,15.00,15.00,09/18/2026"),
        "{existing}"
    );
    assert_eq!(new.matches("Fall Camp,").count(), 2, "{new}");
    assert!(new.contains("40.00,40.00") && new.contains("- surcharge: Lodging,1,15.00,15.00"), "{new}");
    // Billed once only.
    let (_, loc) = export_post(&h, "action=generate", None).await;
    assert!(loc.contains("notice=generated") || loc.ends_with("notice=nothing"), "{loc}");
    assert_eq!(surcharge_rows(&h).await.len(), 2);
    // Billed surcharges cannot be removed.
    let (_, loc) = export_post(&h, "action=delete_surcharge&surcharge_id=1", None).await;
    assert!(loc.ends_with("notice=surcharge-billed"), "{loc}");
    assert_eq!(count(&h, "campout_surcharges").await, 1);
}

#[tokio::test]
async fn voiding_a_batch_makes_its_surcharges_due_again_and_numbers_are_not_reused() {
    let h = export_harness().await;
    make_smith_a_paid_member(&h).await;
    export_post(&h, "action=add_surcharge&event_id=101&label=Food&amount=12.50", None).await;
    export_post(&h, "action=generate", None).await;
    assert_eq!(surcharge_rows(&h).await.len(), 2);
    let (_, loc) = export_post(&h, "action=void&batch_id=1&confirm=yes", None).await;
    assert!(loc.contains("notice=voided"), "{loc}");
    assert!(surcharge_rows(&h).await.is_empty());
    assert!(invoice_rows(&h).await.is_empty());
    export_post(&h, "action=generate", None).await;
    assert_eq!(surcharge_rows(&h).await.iter().map(|r| r.2.clone()).collect::<Vec<_>>(), vec!["C1003", "C1004"]);
}

#[tokio::test]
async fn surcharge_input_is_validated_and_an_unbilled_one_can_be_removed() {
    let h = export_harness().await;
    for form in [
        "label=&amount=5",
        "label=Lodging&amount=0",
        "label=Lodging&amount=-3",
        "label=Lodging&amount=1.234",
        "label=Lodging&amount=abc",
        "label=Lodging&amount=20000",
        "label=Lo%0Adging&amount=5",
    ] {
        let (_, loc) = export_post(&h, &format!("action=add_surcharge&event_id=101&{form}"), None).await;
        assert!(loc.ends_with("notice=bad-surcharge"), "{form}: {loc}");
    }
    let (_, loc) = export_post(&h, "action=add_surcharge&event_id=999&label=Lodging&amount=5", None).await;
    assert!(loc.ends_with("notice=bad-event"), "{loc}");
    assert_eq!(count(&h, "campout_surcharges").await, 0);
    export_post(&h, "action=add_surcharge&event_id=101&label=Lodging&amount=5", None).await;
    let (_, loc) = export_post(&h, "action=delete_surcharge&surcharge_id=1", None).await;
    assert!(loc.ends_with("notice=surcharge-removed"), "{loc}");
    assert_eq!(count(&h, "campout_surcharges").await, 0);
}

#[tokio::test]
async fn an_unbillable_campout_owes_no_fee_and_no_surcharges_until_made_billable_again() {
    let h = export_harness().await;
    export_post(&h, "action=add_surcharge&event_id=101&label=Lodging&amount=5", None).await;
    let (_, loc) = export_post(&h, "action=mark_unbillable&event_id=101&reason=Troop%20meeting", None).await;
    assert!(loc.ends_with("notice=marked-unbillable"), "{loc}");
    let (_, _, html) = admin_get(&h, "/admin/qbo-export?year=2026-2027", true).await;
    assert!(html.contains("Marked unbillable: Troop meeting") && html.contains("Make billable again"), "{html}");
    assert!(html.contains("Ready (0 invoices)"), "{html}");
    let (_, loc) = export_post(&h, "action=generate", None).await;
    assert!(loc.ends_with("notice=nothing"), "{loc}");
    assert!(invoice_rows(&h).await.is_empty() && surcharge_rows(&h).await.is_empty());
    // The old campout invoice report skips it too.
    let (_, _, inv) = admin_get(&h, "/admin/invoices", true).await;
    assert!(!inv.contains("Fall Campout"), "{inv}");
    let (_, loc) = export_post(&h, "action=clear_unbillable&event_id=101", None).await;
    assert!(loc.ends_with("notice=unbillable-cleared"), "{loc}");
    export_post(&h, "action=generate", None).await;
    assert_eq!(invoice_rows(&h).await.len(), 2);
    assert_eq!(surcharge_rows(&h).await.len(), 2);
    // Invoiced campouts cannot be marked unbillable behind the invoices' back.
    let (_, loc) = export_post(&h, "action=mark_unbillable&event_id=101", None).await;
    assert!(loc.ends_with("notice=unbillable-invoiced"), "{loc}");
}

// ---- Database-backed catalog (/admin/catalog, /admin/settings) ----------------------------------

/// POST a urlencoded form as the signed-in admin; returns status, Location and body.
async fn admin_form(h: &Harness, uri: &str, form: &str) -> (StatusCode, String, String) {
    let b = Request::builder()
        .method(Method::POST)
        .uri(uri)
        .header("content-type", "application/x-www-form-urlencoded")
        .header("cookie", admin_cookie(h));
    let resp = h.app.clone().oneshot(b.body(Body::from(form.to_string())).unwrap()).await.unwrap();
    let status = resp.status();
    let loc = resp.headers().get("location").map(|l| l.to_str().unwrap().to_string()).unwrap_or_default();
    let text = String::from_utf8(resp.into_body().collect().await.unwrap().to_bytes().to_vec()).unwrap();
    (status, loc, text)
}

/// POST multipart fields (name, filename, bytes) as the signed-in admin.
async fn admin_multipart(h: &Harness, uri: &str, fields: &[(&str, Option<&str>, &[u8])]) -> (StatusCode, String, String) {
    let boundary = "XBOUNDARYX";
    let mut body: Vec<u8> = Vec::new();
    for (name, file, bytes) in fields {
        let fname = file.map(|f| format!("; filename=\"{f}\"")).unwrap_or_default();
        body.extend_from_slice(format!("--{boundary}\r\nContent-Disposition: form-data; name=\"{name}\"{fname}\r\n\r\n").as_bytes());
        body.extend_from_slice(bytes);
        body.extend_from_slice(b"\r\n");
    }
    body.extend_from_slice(format!("--{boundary}--\r\n").as_bytes());
    let b = Request::builder()
        .method(Method::POST)
        .uri(uri)
        .header("content-type", format!("multipart/form-data; boundary={boundary}"))
        .header("cookie", admin_cookie(h));
    let resp = h.app.clone().oneshot(b.body(Body::from(body)).unwrap()).await.unwrap();
    let status = resp.status();
    let loc = resp.headers().get("location").map(|l| l.to_str().unwrap().to_string()).unwrap_or_default();
    let text = String::from_utf8(resp.into_body().collect().await.unwrap().to_bytes().to_vec()).unwrap();
    (status, loc, text)
}

async fn shop_ids(h: &Harness) -> Vec<String> {
    let (_, cat) = send(h, Method::GET, "/api/catalog", None).await;
    cat["items"].as_array().unwrap().iter().map(|i| i["id"].as_str().unwrap().to_string()).collect()
}

#[tokio::test]
async fn items_are_offered_only_inside_their_window() {
    // Harness clock: 2026-10-01T12:00:00Z. Dates are days at the shop's offset (-04:00).
    let catalog = CATALOG
        .replace("    max_qty: 5\n", "    max_qty: 5\n    not_before: 2026-10-02\n")
        .replace("    image_alt: A boxed wreath\n", "    image_alt: A boxed wreath\n    not_after: \"2026-10-01T07:59:59-04:00\"\n");
    let h = harness_with(&catalog);
    // wreath starts tomorrow, box ended this morning.
    assert!(shop_ids(&h).await.is_empty());
    let (s, body) = send(&h, Method::POST, "/api/checkout", Some(order_body(wreaths(1)))).await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "{body}");

    // 2026-10-02 starts at 04:00Z.
    h.clock.store(utc("2026-10-02T03:59:59Z").timestamp(), Ordering::SeqCst);
    assert!(shop_ids(&h).await.is_empty());
    h.clock.store(utc("2026-10-02T04:00:00Z").timestamp(), Ordering::SeqCst);
    assert_eq!(shop_ids(&h).await, ["wreath"]);
    place(&h, wreaths(1)).await;

    // The admin list shows every item with its status; the export still has a column for each.
    let (_, _, html) = admin_get(&h, "/admin/catalog", true).await;
    assert!(html.contains("from 2026-10-02") && html.contains("shown") && html.contains("ended"), "{html}");
}

#[tokio::test]
async fn admin_adds_edits_and_deletes_items_with_validation() {
    let h = harness();
    let form = "id=syrup&name=Maple+Syrup&description=Sweet&price=%2415.00&fulfillment=scout_delivery&max_qty=&image=syrup.png\
                &image_alt=A+bottle&not_before=&not_after=&position=1";
    let (s, loc, _) = admin_form(&h, "/admin/catalog/new", form).await;
    assert_eq!((s, loc.as_str()), (StatusCode::SEE_OTHER, "/admin/catalog?notice=created:syrup"));
    assert_eq!(shop_ids(&h).await, ["syrup", "wreath", "box"]);
    let (_, cat) = send(&h, Method::GET, "/api/catalog", None).await;
    assert_eq!((cat["items"][0]["price_cents"].as_i64(), cat["items"][0]["max_qty"].as_u64()), (Some(1500), Some(20)));

    // Same id again, a bad price and an inverted window are refused, keeping what was typed.
    let (s, _, html) = admin_form(&h, "/admin/catalog/new", form).await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(html.contains("already exists") && html.contains("Maple Syrup"), "{html}");
    let (s, _, html) = admin_form(&h, "/admin/catalog/new", &form.replace("%2415.00", "free")).await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(html.contains("Price must be"), "{html}");
    let edit = form.replace("not_before=", "not_before=2026-12-01").replace("not_after=", "not_after=2026-11-01");
    let (s, _, html) = admin_form(&h, "/admin/catalog/item/syrup", &edit).await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(html.contains("not_before is after not_after") && html.contains("Nothing was saved"), "{html}");

    // A valid edit moves it to the end and hides it until November.
    let edit = form.replace("not_before=", "not_before=2026-11-01").replace("position=1", "position=9");
    let (s, loc, _) = admin_form(&h, "/admin/catalog/item/syrup", &edit).await;
    assert_eq!((s, loc.as_str()), (StatusCode::SEE_OTHER, "/admin/catalog?notice=saved:syrup"));
    assert_eq!(shop_ids(&h).await, ["wreath", "box"]);
    let (_, _, html) = admin_get(&h, "/admin/catalog/item/syrup", true).await;
    assert!(html.contains("value=\"2026-11-01\"") && html.contains("value=\"15.00\"") && html.contains("value=\"3\""), "{html}");

    // Delete needs the box checked.
    let (s, _, _) = admin_form(&h, "/admin/catalog/item/syrup/delete", "").await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    let (s, _, _) = admin_form(&h, "/admin/catalog/item/syrup/delete", "confirm=1").await;
    assert_eq!(s, StatusCode::SEE_OTHER);
    let (s, _, _) = admin_get(&h, "/admin/catalog/item/syrup", true).await;
    assert_eq!(s, StatusCode::NOT_FOUND);

    // Changes are stored, not just live: a restart reads them back.
    let (store, _) = t15_fundraiser::catalog_store::CatalogStore::open(&h.db, None, None, false).unwrap();
    assert_eq!(store.get().item_ids(), ["wreath", "box"]);
}

#[tokio::test]
async fn catalog_pages_need_a_session_and_a_same_origin_post() {
    let h = harness();
    for uri in ["/admin/catalog", "/admin/catalog/new", "/admin/catalog/items.csv", "/admin/settings"] {
        let (s, headers, _) = admin_get(&h, uri, false).await;
        assert_eq!((s, headers.get("location").unwrap().to_str().unwrap()), (StatusCode::SEE_OTHER, "/admin"), "{uri}");
    }
    let req = Request::builder()
        .method(Method::POST)
        .uri("/admin/settings")
        .header("content-type", "application/x-www-form-urlencoded")
        .header("cookie", admin_cookie(&h))
        .header("origin", "https://evil.example")
        .body(Body::from("closes_at=2030-01-01T00:00:00Z"))
        .unwrap();
    assert_eq!(h.app.clone().oneshot(req).await.unwrap().status(), StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn catalog_csv_downloads_and_imports() {
    let h = harness();
    let (s, _, csv) = admin_get(&h, "/admin/catalog/items.csv", true).await;
    assert_eq!(s, StatusCode::OK);
    assert!(csv.starts_with("\u{feff}id,name,description,price,fulfillment,max_qty,image,image_alt,not_before,not_after"), "{csv}");
    assert!(csv.contains("wreath,Wreath,,35.00,scout_delivery,5,wreath.jpg,A wreath,,"), "{csv}");

    // Merge: update one, add one; the rest stays.
    let file = "id,name,price,fulfillment,image,image_alt,not_after\nbox,Big Box,60,direct_ship,box.jpg,A box,\ngarland,Garland,45.00,scout_delivery,g.jpg,Garland,2026-09-30\n";
    let (s, loc, _) = admin_multipart(&h, "/admin/catalog/import", &[("file", Some("items.csv"), file.as_bytes()), ("mode", None, b"merge")]).await;
    assert_eq!((s, loc.as_str()), (StatusCode::SEE_OTHER, "/admin/catalog?notice=imported:1:1:0"));
    assert_eq!(shop_ids(&h).await, ["wreath", "box"]); // garland's window is over
    let (_, cat) = send(&h, Method::GET, "/api/catalog", None).await;
    assert_eq!(cat["items"][1]["price_cents"], 6000);
    let (_, _, html) = admin_get(&h, &loc, true).await;
    assert!(html.contains("Imported: 1 added, 1 updated, 0 removed."), "{html}");

    // A bad row refuses the whole file.
    let bad = format!("{file}oops,,1,direct_ship,x.jpg,X,\n");
    let (s, _, html) = admin_multipart(&h, "/admin/catalog/import", &[("file", Some("items.csv"), bad.as_bytes())]).await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(html.contains("name is empty"), "{html}");

    // Replace: the file is the whole list.
    let (s, loc, _) = admin_multipart(&h, "/admin/catalog/import", &[("file", Some("items.csv"), file.as_bytes()), ("mode", None, b"replace")]).await;
    assert_eq!((s, loc.as_str()), (StatusCode::SEE_OTHER, "/admin/catalog?notice=imported:0:2:1"));
    assert_eq!(shop_ids(&h).await, ["box"]);
}

#[tokio::test]
async fn shop_settings_are_edited_in_the_admin() {
    let h = harness();
    let (_, _, html) = admin_get(&h, "/admin/settings", true).await;
    assert!(html.contains("value=\"2026-10-30T23:59:59-04:00\"") && html.contains("value=\"441\"") && html.contains("value=\"50.00\""), "{html}");

    // Moving the cutoff earlier closes the shop at once; turning off the fee hides its page.
    let form = "closes_at=2026-09-30T23:59:59-04:00&delivery_note=Soon&shipping_note=&support_email=help%40example.org\
                &support_phone=216-555-0100&local_zip_prefixes=441%2C+440&local_zips=";
    let (s, loc, _) = admin_form(&h, "/admin/settings", form).await;
    assert_eq!((s, loc.as_str()), (StatusCode::SEE_OTHER, "/admin/settings?notice=settings"));
    let (_, cat) = send(&h, Method::GET, "/api/catalog", None).await;
    assert_eq!((cat["open"].as_bool(), cat["delivery_note"].as_str()), (Some(false), Some("Soon")));
    assert_eq!(cat["local_zip_prefixes"], json!(["441", "440"]));
    assert_eq!(cat["support"]["email"], "help@example.org");
    let (s, _) = send(&h, Method::GET, "/api/annual-fee", None).await;
    assert_eq!(s, StatusCode::NOT_FOUND);

    // Turning it back on with a bad amount is refused and keeps what was typed.
    let fee = "&fee_enabled=1&fee_scouting_year=2027-2028&fee_amount=lots&fee_closes_at=2027-10-31T23:59:59-04:00&fee_max_scouts=4";
    let (s, _, html) = admin_form(&h, "/admin/settings", &format!("{form}{fee}")).await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(html.contains("Annual fee amount must be") && html.contains("value=\"2027-2028\""), "{html}");
    let (s, _, _) = admin_form(&h, "/admin/settings", &format!("{form}{}", fee.replace("lots", "75"))).await;
    assert_eq!(s, StatusCode::SEE_OTHER);
    let (_, info) = send(&h, Method::GET, "/api/annual-fee", None).await;
    assert_eq!((info["amount_cents"].as_i64(), info["max_scouts"].as_u64()), (Some(7500), Some(4)));

    // Removing every ZIP while scout-delivered items exist is refused.
    let (s, _, html) = admin_form(&h, "/admin/settings", &form.replace("441%2C+440", "")).await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(html.contains("no local_zip_prefixes"), "{html}");
}

#[tokio::test]
async fn uploaded_images_are_served_and_protected_while_in_use() {
    let h = harness();
    let png = b"\x89PNG\r\n\x1a\nnot really";
    let (s, loc, _) = admin_multipart(&h, "/admin/catalog/images", &[("file", Some("C:\\photos\\Syrup.png"), png), ("name", None, b"")]).await;
    assert_eq!((s, loc.as_str()), (StatusCode::SEE_OTHER, "/admin/catalog?notice=image:Syrup.png"));
    let resp = h.app.clone().oneshot(Request::get("/images/Syrup.png").body(Body::empty()).unwrap()).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(resp.headers()["content-type"], "image/png");
    assert_eq!(resp.into_body().collect().await.unwrap().to_bytes().as_ref(), png);
    let resp = h.app.clone().oneshot(Request::get("/images/nope.png").body(Body::empty()).unwrap()).await.unwrap();
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);

    // Not an image, or a bad name.
    let (s, _, html) = admin_multipart(&h, "/admin/catalog/images", &[("file", Some("x.png"), b"<svg/>")]).await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(html.contains("not a PNG"), "{html}");
    let (s, _, _) = admin_multipart(&h, "/admin/catalog/images", &[("file", Some("x.png"), png), ("name", None, b"x.svg")]).await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY);

    // In use: cannot be deleted until the item stops using it.
    let item = "name=Wreath&price=35&fulfillment=scout_delivery&max_qty=5&image=Syrup.png&image_alt=A+wreath";
    assert_eq!(admin_form(&h, "/admin/catalog/item/wreath", item).await.0, StatusCode::SEE_OTHER);
    let (s, _, html) = admin_form(&h, "/admin/catalog/images/delete", "name=Syrup.png").await;
    assert_eq!(s, StatusCode::CONFLICT);
    assert!(html.contains("used by wreath"), "{html}");
    assert_eq!(admin_form(&h, "/admin/catalog/item/wreath", &item.replace("Syrup.png", "wreath.jpg")).await.0, StatusCode::SEE_OTHER);
    assert_eq!(admin_form(&h, "/admin/catalog/images/delete", "name=Syrup.png").await.0, StatusCode::SEE_OTHER);
}

// ---- phone layout ----

/// The navigation collapses to a "Menu" bar on a phone, which depends on this markup: an open
/// `<details>` (so every link shows when the script doesn't run), a summary to tap, and the
/// inline script that closes it at the stylesheet's 700px breakpoint.
#[tokio::test]
async fn navigation_collapses_into_a_menu_on_phones_and_stays_open_without_script() {
    let h = harness();
    let (_, _, html) = admin_get(&h, "/admin/orders", true).await;
    assert!(html.contains("<details class=\"menu\" open><summary>Menu</summary>"), "{html}");
    assert!(html.contains("<script id=\"nav-collapse\">") && html.contains("(max-width:700px)"), "{html}");
    // Every link is inside the details, so a closed menu hides all of them and an open one shows all.
    let (details, nav_end) = (html.find("<details").unwrap(), html.find("</nav>").unwrap());
    for link in ["href=\"/admin/orders\"", "href=\"/admin/account\"", "action=\"/admin/logout\""] {
        let at = html.find(link).unwrap();
        assert!(details < at && at < nav_end, "{link} is outside the menu: {html}");
    }
    // The viewport meta tag is what makes the phone layout apply at all.
    assert!(html.contains("name=\"viewport\" content=\"width=device-width, initial-scale=1\""), "{html}");
}


// ---- Roles (RBAC) --------------------------------------------------------------------------------

const SUPER: &[Role] = &[Role::Superuser];
const SHOP: &[Role] = &[Role::ShopManager];
const TREAS: &[Role] = &[Role::Treasurer];
const NOBODY: &[Role] = &[];
const NO_ACCESS: &str = "You don't have access to this page";

/// A signed-in admin holding exactly `roles`; returns (user id, cookie).
fn admin_with(h: &Harness, email: &str, roles: &[Role]) -> (i64, String) {
    let (id, cookie) = add_admin(h, email, "Role Test", "ua");
    let r = Roles::from_slice(roles);
    h.db.call_blocking(move |c| store::set_roles(c, id, r)).unwrap();
    (id, cookie)
}

async fn post_as(h: &Harness, cookie: &str, uri: &str, form: &str) -> (StatusCode, String, String) {
    let req = Request::builder()
        .method(Method::POST)
        .uri(uri)
        .header("content-type", "application/x-www-form-urlencoded")
        .header("cookie", cookie)
        .body(Body::from(form.to_string()))
        .unwrap();
    let resp = h.app.clone().oneshot(req).await.unwrap();
    let status = resp.status();
    let loc = resp.headers().get("location").map(|l| l.to_str().unwrap().to_string()).unwrap_or_default();
    let text = String::from_utf8_lossy(&resp.into_body().collect().await.unwrap().to_bytes()).into_owned();
    (status, loc, text)
}

#[tokio::test]
async fn each_role_reaches_exactly_its_pages() {
    let h = harness();
    let cookies = [
        ("superuser", admin_with(&h, "su@example.org", SUPER).1),
        ("shop manager", admin_with(&h, "shop@example.org", SHOP).1),
        ("treasurer", admin_with(&h, "treas@example.org", TREAS).1),
        ("no role", admin_with(&h, "none@example.org", NOBODY).1),
    ];
    // Which of (superuser, shop manager, treasurer, no role) may open each page.
    let pages: &[(&str, [bool; 4])] = &[
        ("/admin", [true, true, true, true]),
        ("/admin/account", [true, true, true, true]),
        ("/admin/catalog", [true, true, false, false]),
        ("/admin/catalog/new", [true, true, false, false]),
        ("/admin/catalog/item/wreath", [true, true, false, false]),
        ("/admin/catalog/items.csv", [true, true, false, false]),
        ("/admin/settings", [true, true, true, false]),
        ("/admin/orders", [true, true, true, false]),
        ("/admin/export.csv", [true, true, true, false]),
        ("/admin/annual-fees", [true, false, true, false]),
        ("/admin/annual-fees.csv", [true, false, true, false]),
        ("/admin/invoices", [true, false, true, false]),
        ("/admin/invoices.csv", [true, false, true, false]),
        ("/admin/scout-matching", [true, false, true, false]),
        ("/admin/qbo-export", [true, false, true, false]),
        ("/admin/qbo-customers", [true, false, true, false]),
        ("/admin/qbo-products", [true, false, true, false]),
        ("/admin/users", [true, false, false, false]),
    ];
    for (uri, allowed) in pages {
        for ((who, cookie), may) in cookies.iter().zip(allowed) {
            let (s, body) = acct_get(&h, cookie, uri).await;
            if *may {
                assert!(s != StatusCode::FORBIDDEN && s != StatusCode::SEE_OTHER, "{who} should open {uri}, got {s}");
            } else {
                assert_eq!(s, StatusCode::FORBIDDEN, "{who} must not open {uri}");
                assert!(body.contains(NO_ACCESS), "{who} {uri}: {body}");
            }
        }
    }
}

#[tokio::test]
async fn forbidden_actions_are_refused_by_the_server_and_change_nothing() {
    let h = harness();
    let (_, shop) = admin_with(&h, "shop@example.org", SHOP);
    let (_, treas) = admin_with(&h, "treas@example.org", TREAS);
    let (other, _) = admin_with(&h, "victim@example.org", TREAS);
    let (_, none) = admin_with(&h, "none@example.org", NOBODY);

    // Security is superuser-only.
    for cookie in [&shop, &treas, &none] {
        let (s, _, body) = post_as(&h, cookie, "/admin/users/invite", "email=x%40example.org&display_name=X&role_superuser=1").await;
        assert_eq!(s, StatusCode::FORBIDDEN, "{body}");
        let (s, _, _) = post_as(&h, cookie, &format!("/admin/users/{other}/disable"), "").await;
        assert_eq!(s, StatusCode::FORBIDDEN);
        let (s, _, _) = post_as(&h, cookie, &format!("/admin/users/{other}/roles"), "role_superuser=1").await;
        assert_eq!(s, StatusCode::FORBIDDEN);
    }
    assert!(h.db.call(|c| store::list_invitations(c)).await.unwrap().is_empty());
    assert!(h.db.call(move |c| Ok(store::find_user(c, other)?.unwrap().disabled_at)).await.unwrap().is_none());
    assert_eq!(h.db.call(move |c| store::user_roles(c, other)).await.unwrap(), Roles::from_slice(TREAS));

    // The catalog is the shop manager's.
    let item = "id=x&name=X&price=1&fulfillment=direct_ship&image=box.jpg&image_alt=x";
    let (s, _, _) = post_as(&h, &treas, "/admin/catalog/new", item).await;
    assert_eq!(s, StatusCode::FORBIDDEN);
    let (s, _, _) = post_as(&h, &treas, "/admin/catalog/item/wreath/delete", "confirm=1").await;
    assert_eq!(s, StatusCode::FORBIDDEN);
    assert_eq!(shop_ids(&h).await, ["wreath", "box"]);

    // Invoicing is the treasurer's.
    let (s, _, _) = post_as(&h, &shop, "/admin/invoices", "year=2026-2027&action=clear").await;
    assert_eq!(s, StatusCode::FORBIDDEN);
    let (s, _, _) = post_as(&h, &shop, "/admin/scout-matching", "year=2026-2027&action=auto").await;
    assert_eq!(s, StatusCode::FORBIDDEN);
    let (s, _, _) = post_as(&h, &shop, "/admin/qbo-export", "year=2026-2027&action=generate").await;
    assert_eq!(s, StatusCode::FORBIDDEN);

    // No role, no settings.
    let (s, _, _) = post_as(&h, &none, "/admin/settings", "closes_at=2020-01-01T00:00:00Z").await;
    assert_eq!(s, StatusCode::FORBIDDEN);
    assert!(send(&h, Method::GET, "/api/catalog", None).await.1["open"].as_bool().unwrap());
}

#[tokio::test]
async fn signed_out_requests_still_go_to_sign_in_not_403() {
    let h = harness();
    for uri in ["/admin/catalog", "/admin/invoices", "/admin/users"] {
        let (s, headers, _) = admin_get(&h, uri, false).await;
        assert_eq!((s, headers.get("location").unwrap().to_str().unwrap()), (StatusCode::SEE_OTHER, "/admin"), "{uri}");
    }
}

/// The `href`s in the side navigation.
fn nav_links(html: &str) -> Vec<String> {
    let nav = html.split("<nav class=\"side\"").nth(1).unwrap().split("</nav>").next().unwrap();
    nav.split("href=\"").skip(1).map(|p| p.split('"').next().unwrap().to_string()).collect()
}

#[tokio::test]
async fn the_navigation_and_overview_show_only_what_the_role_may_use() {
    let h = harness();
    let links = |cookie: String| {
        let h = &h;
        async move { nav_links(&acct_get(h, &cookie, "/admin").await.1) }
    };
    let has = |l: &[String], want: &str| l.iter().any(|x| x == want);

    let shop = links(admin_with(&h, "shop@example.org", SHOP).1).await;
    for want in ["/admin/catalog", "/admin/settings", "/admin/orders", "/admin/account"] {
        assert!(has(&shop, want), "shop manager lacks {want}: {shop:?}");
    }
    for hidden in ["/admin/annual-fees", "/admin/invoices", "/admin/scout-matching", "/admin/qbo-export", "/admin/qbo-customers", "/admin/users"] {
        assert!(!has(&shop, hidden), "shop manager sees {hidden}");
    }

    let treas = links(admin_with(&h, "treas@example.org", TREAS).1).await;
    for want in ["/admin/settings", "/admin/orders", "/admin/annual-fees", "/admin/invoices", "/admin/qbo-export", "/admin/account"] {
        assert!(has(&treas, want), "treasurer lacks {want}: {treas:?}");
    }
    for hidden in ["/admin/catalog", "/admin/users"] {
        assert!(!has(&treas, hidden), "treasurer sees {hidden}");
    }

    let sup = links(admin_cookie(&h)).await;
    for want in ["/admin/catalog", "/admin/invoices", "/admin/users"] {
        assert!(has(&sup, want), "superuser lacks {want}");
    }

    let (_, none) = admin_with(&h, "none@example.org", NOBODY);
    let (_, html) = acct_get(&h, &none, "/admin").await;
    assert!(html.contains("You have no role yet"), "{html}");
    let l = nav_links(&html);
    assert!(has(&l, "/admin/account") && !has(&l, "/admin/orders") && !has(&l, "/admin/settings"), "{l:?}");

    // The overview's money sections follow the same rules.
    let (_, html) = acct_get(&h, &admin_with(&h, "shop2@example.org", SHOP).1, "/admin").await;
    assert!(html.contains("Greenery sale") && !html.contains("Annual camping fees"), "{html}");
    let (_, html) = acct_get(&h, &admin_with(&h, "treas2@example.org", TREAS).1, "/admin").await;
    assert!(html.contains("Greenery sale") && html.contains("Annual camping fees"), "{html}");
}

#[tokio::test]
async fn settings_sections_follow_the_role() {
    let h = harness();
    let (_, shop) = admin_with(&h, "shop@example.org", SHOP);
    let (_, treas) = admin_with(&h, "treas@example.org", TREAS);

    let (_, html) = acct_get(&h, &shop, "/admin/settings").await;
    assert!(html.contains("name=\"closes_at\"") && !html.contains("name=\"fee_enabled\"") && !html.contains("name=\"qbo_enabled\""), "{html}");
    let (_, html) = acct_get(&h, &treas, "/admin/settings").await;
    assert!(!html.contains("name=\"closes_at\"") && html.contains("name=\"fee_enabled\"") && html.contains("name=\"qbo_enabled\""), "{html}");
    let (_, html) = acct_get(&h, &admin_cookie(&h), "/admin/settings").await;
    assert!(html.contains("name=\"closes_at\"") && html.contains("name=\"fee_enabled\""), "{html}");

    // A shop manager saves the shop section; fee fields they slip in are ignored.
    let shop_form = "closes_at=2026-10-30T23:59:59-04:00&delivery_note=By+scouts&local_zip_prefixes=441\
                     &fee_enabled=1&fee_scouting_year=HACK&fee_amount=1&fee_closes_at=2027-01-31T23:59:59-05:00&fee_max_scouts=3";
    let (s, loc, body) = post_as(&h, &shop, "/admin/settings", shop_form).await;
    assert_eq!((s, loc.as_str()), (StatusCode::SEE_OTHER, "/admin/settings?notice=settings"), "{body}");
    assert_eq!(send(&h, Method::GET, "/api/catalog", None).await.1["delivery_note"], "By scouts");
    let fee = send(&h, Method::GET, "/api/annual-fee", None).await.1;
    assert_eq!((fee["scouting_year"].as_str(), fee["amount_cents"].as_i64()), (Some("2026-2027"), Some(5000)));

    // A treasurer saves the fee and QuickBooks sections; a cutoff they slip in is ignored.
    let treas_form = "closes_at=2020-01-01T00:00:00-05:00&delivery_note=HACK\
                      &fee_enabled=1&fee_scouting_year=2026-2027&fee_amount=75&fee_closes_at=2027-01-31T23:59:59-05:00&fee_max_scouts=3\
                      &qbo_enabled=1&qbo_terms=Net+15&qbo_first_number=1";
    let (s, _, body) = post_as(&h, &treas, "/admin/settings", treas_form).await;
    assert_eq!(s, StatusCode::SEE_OTHER, "{body}");
    assert_eq!(send(&h, Method::GET, "/api/annual-fee", None).await.1["amount_cents"], 7500);
    let cat = send(&h, Method::GET, "/api/catalog", None).await.1;
    assert_eq!((cat["open"].as_bool(), cat["delivery_note"].as_str()), (Some(true), Some("By scouts")));

    // Leaving the fee box unticked is how a treasurer turns the fee off.
    let (s, _, _) = post_as(&h, &treas, "/admin/settings", "qbo_enabled=1&qbo_terms=Net+15").await;
    assert_eq!(s, StatusCode::SEE_OTHER);
    assert_eq!(send(&h, Method::GET, "/api/annual-fee", None).await.0, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn superusers_change_roles_on_the_admins_page() {
    let h = harness();
    let me = admin_user_id(&h);
    let (other, other_cookie) = admin_with(&h, "pat@example.org", TREAS);
    let c = admin_cookie(&h);

    let (_, html) = acct_get(&h, &c, "/admin/users").await;
    assert!(html.contains(&format!("action=\"/admin/users/{other}/roles\"")), "{html}");
    assert!(html.contains("name=\"role_treasurer\" value=\"1\" checked"), "{html}");
    assert!(html.contains("name=\"role_superuser\"") && html.contains("name=\"role_shop_manager\""), "{html}");

    let (s, loc) = acct_form(&h, &c, &format!("/admin/users/{other}/roles"), "role_shop_manager=1", None).await;
    assert_eq!((s, loc.as_str()), (StatusCode::SEE_OTHER, "/admin/users?notice=roles-saved"));
    assert_eq!(h.db.call(move |c| store::user_roles(c, other)).await.unwrap(), Roles::from_slice(SHOP));
    // It takes effect on their next request.
    assert_eq!(acct_get(&h, &other_cookie, "/admin/invoices").await.0, StatusCode::FORBIDDEN);
    assert_eq!(acct_get(&h, &other_cookie, "/admin/catalog").await.0, StatusCode::OK);

    // Taking every role away is allowed (they can still sign in and see their account).
    let (s, _) = acct_form(&h, &c, &format!("/admin/users/{other}/roles"), "", None).await;
    assert_eq!(s, StatusCode::SEE_OTHER);
    assert!(h.db.call(move |c| store::user_roles(c, other)).await.unwrap().is_empty());

    // A superuser cannot drop their own superuser role.
    let (s, _) = acct_form(&h, &c, &format!("/admin/users/{me}/roles"), "role_treasurer=1", None).await;
    assert_eq!(s, StatusCode::CONFLICT);
    assert!(h.db.call(move |c| store::user_roles(c, me)).await.unwrap().contains(Role::Superuser));

    // It needs a recent passkey check, like disabling, and a same-site POST.
    make_stale(&h);
    let (s, _) = acct_form(&h, &c, &format!("/admin/users/{other}/roles"), "role_superuser=1", None).await;
    assert_eq!(s, StatusCode::FORBIDDEN);
    assert!(h.db.call(move |c| store::user_roles(c, other)).await.unwrap().is_empty());
    h.db.call_blocking(|c| c.execute("UPDATE admin_sessions SET last_verified_at = '2026-10-01T12:00:00Z'", []).map(|_| ())).unwrap();
    let (s, _) = acct_form(&h, &c, &format!("/admin/users/{other}/roles"), "role_superuser=1", Some("https://evil.example")).await;
    assert_eq!(s, StatusCode::FORBIDDEN);
    let (s, _) = acct_form(&h, &c, "/admin/users/99999/roles", "role_superuser=1", None).await;
    assert_eq!(s, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn the_users_page_invite_form_offers_the_roles() {
    let h = harness();
    let (_, html) = acct_get(&h, &admin_cookie(&h), "/admin/users").await;
    let form = html.split("action=\"/admin/users/invite\"").nth(1).unwrap().split("</form>").next().unwrap();
    for name in ["role_superuser", "role_treasurer", "role_shop_manager"] {
        assert!(form.contains(&format!("name=\"{name}\"")), "{name}: {form}");
    }
}
