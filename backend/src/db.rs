use crate::stripe::SessionInfo;
use anyhow::Result;
use rusqlite::{Connection, OptionalExtension, params};
use shared::{Delivery, FeeStatus, Fulfillment, OrderLine, OrderStatus, ShipTo, ValidatedOrder};
use std::sync::{Arc, Mutex};

/// Version 1: greenery orders.
const SCHEMA: &str = "
CREATE TABLE orders (
    id                       TEXT PRIMARY KEY,
    status                   TEXT NOT NULL CHECK (status IN ('pending','paid','expired','failed','needs_review')),
    email                    TEXT NOT NULL,
    buyer_name               TEXT NOT NULL,
    phone                    TEXT NOT NULL,
    scout_name               TEXT,
    total_cents              INTEGER NOT NULL,
    delivery_json            TEXT,
    shipping_json            TEXT,
    gift_message             TEXT,
    stripe_session_id        TEXT UNIQUE,
    stripe_payment_intent_id TEXT,
    review_reason            TEXT,
    created_at               TEXT NOT NULL,
    paid_at                  TEXT
);
CREATE TABLE order_items (
    order_id         TEXT NOT NULL REFERENCES orders(id),
    item_id          TEXT NOT NULL,
    name             TEXT NOT NULL,
    unit_price_cents INTEGER NOT NULL,
    qty              INTEGER NOT NULL,
    fulfillment      TEXT NOT NULL,
    PRIMARY KEY (order_id, item_id)
);
CREATE TABLE stripe_events (
    event_id    TEXT PRIMARY KEY,
    type        TEXT NOT NULL,
    received_at TEXT NOT NULL
);
";

/// Version 2: annual camping fees. Rows exist only for money that arrived.
const SCHEMA_V2: &str = "
CREATE TABLE annual_fees (
    id                        INTEGER PRIMARY KEY,
    payment_id                TEXT NOT NULL,
    line_no                   INTEGER NOT NULL,
    status                    TEXT NOT NULL CHECK (status IN ('paid','needs_review')),
    review_reason             TEXT,
    scouting_year             TEXT NOT NULL,
    scout_first_name          TEXT NOT NULL,
    scout_last_name           TEXT NOT NULL,
    amount_cents              INTEGER NOT NULL,
    payer_name                TEXT NOT NULL,
    payer_email               TEXT NOT NULL,
    stripe_session_id         TEXT NOT NULL,
    stripe_payment_intent_id  TEXT,
    paid_at                   TEXT NOT NULL,
    UNIQUE (payment_id, line_no)
);
CREATE INDEX annual_fees_session ON annual_fees(stripe_session_id);
";

/// Version 3: a local copy of TroopTrack members, campouts and attendance, refreshed by an
/// interactive sync from /admin/trooptrack (the TroopTrack token is too short-lived for a
/// background job). Every sync replaces the attendance of the events it fetched.
const SCHEMA_V3: &str = "
CREATE TABLE tt_users (
    tt_user_id   INTEGER PRIMARY KEY,
    first_name   TEXT NOT NULL,
    last_name    TEXT NOT NULL,
    member_kind  TEXT NOT NULL CHECK (member_kind IN ('youth','adult','unknown')),
    synced_at    TEXT NOT NULL
);
CREATE TABLE tt_events (
    tt_event_id  INTEGER PRIMARY KEY,
    title        TEXT NOT NULL,
    event_type   TEXT NOT NULL,
    activity_at  TEXT,
    end_at       TEXT,
    youth_fee    TEXT,
    synced_at    TEXT NOT NULL
);
CREATE TABLE tt_attendance (
    tt_event_id  INTEGER NOT NULL REFERENCES tt_events(tt_event_id) ON DELETE CASCADE,
    tt_user_id   INTEGER NOT NULL,
    name         TEXT NOT NULL,
    rsvp_status  TEXT,
    attended     INTEGER NOT NULL CHECK (attended IN (0, 1)),
    PRIMARY KEY (tt_event_id, tt_user_id)
);
CREATE TABLE tt_sync_runs (
    id           INTEGER PRIMARY KEY,
    synced_by    TEXT NOT NULL,
    synced_at    TEXT NOT NULL,
    start_on     TEXT NOT NULL,
    end_on       TEXT NOT NULL,
    event_types  TEXT NOT NULL,
    users        INTEGER NOT NULL,
    events       INTEGER NOT NULL,
    attendees    INTEGER NOT NULL
);
";

/// Version 4: links from annual fee rows (names typed by parents) to TroopTrack members.
/// A link is only ever made by the treasurer or by an exact, unambiguous name match; fuzzy
/// suggestions (`name_match`) wait in `match_suggestions` until accepted, and rejected pairs are
/// remembered so they aren't suggested again.
const SCHEMA_V4: &str = "
CREATE TABLE scout_links (
    annual_fee_id  INTEGER PRIMARY KEY REFERENCES annual_fees(id),
    tt_user_id     INTEGER NOT NULL,
    method         TEXT NOT NULL CHECK (method IN ('exact','suggested','manual')),
    linked_by      TEXT NOT NULL,
    linked_at      TEXT NOT NULL
);
CREATE INDEX scout_links_user ON scout_links(tt_user_id);
CREATE TABLE match_suggestions (
    annual_fee_id  INTEGER PRIMARY KEY REFERENCES annual_fees(id),
    tt_user_id     INTEGER NOT NULL,
    confidence     TEXT NOT NULL CHECK (confidence IN ('high','medium','low')),
    reason         TEXT NOT NULL,
    suggested_at   TEXT NOT NULL
);
CREATE TABLE match_rejections (
    annual_fee_id  INTEGER NOT NULL REFERENCES annual_fees(id),
    tt_user_id     INTEGER NOT NULL,
    rejected_by    TEXT NOT NULL,
    rejected_at    TEXT NOT NULL,
    PRIMARY KEY (annual_fee_id, tt_user_id)
);
";

/// Bring the schema up to date. Each step is additive and runs in its own transaction, so a
/// fresh database gets every version in turn, and an existing one just gains the new tables.
/// Version 5: a treasurer-set "active" flag on TroopTrack members, for sorting and filtering
/// (people join and fade away). TroopTrack has no such field and a re-sync never changes it.
/// Also drops TroopTrack's per-event youth fee: the campout rate comes from catalog.yaml.
const SCHEMA_V5: &str = "
ALTER TABLE tt_users ADD COLUMN active INTEGER NOT NULL DEFAULT 1 CHECK (active IN (0,1));
ALTER TABLE tt_users ADD COLUMN active_set_by TEXT;
ALTER TABLE tt_users ADD COLUMN active_set_at TEXT;
ALTER TABLE tt_events DROP COLUMN youth_fee;
";

/// Version 6: invoice numbers for campouts billed to scouts who didn't pay the annual fee, one
/// per scout per campout (one invoice may cover several campouts). `amount_cents` is the
/// configured rate when the invoice was recorded.
const SCHEMA_V6: &str = "
CREATE TABLE campout_invoices (
    tt_event_id     INTEGER NOT NULL REFERENCES tt_events(tt_event_id) ON DELETE CASCADE,
    tt_user_id      INTEGER NOT NULL,
    invoice_number  TEXT NOT NULL,
    amount_cents    INTEGER,
    recorded_by     TEXT NOT NULL,
    recorded_at     TEXT NOT NULL,
    PRIMARY KEY (tt_event_id, tt_user_id)
);
CREATE INDEX campout_invoices_number ON campout_invoices(invoice_number);
";

/// Version 7: passkey sign-in for /admin. Admin accounts, their WebAuthn credentials, recovery
/// codes, invitations, sessions and in-flight ceremonies. Tokens and codes are random and
/// high-entropy, so only their SHA-256 hex digest is stored. Admin rows are never deleted (they
/// are only disabled), which keeps the `*_by` audit columns elsewhere meaningful.
const SCHEMA_V7: &str = "
CREATE TABLE admin_users (
    id            INTEGER PRIMARY KEY,
    webauthn_id   TEXT NOT NULL UNIQUE,
    email         TEXT NOT NULL UNIQUE,
    display_name  TEXT NOT NULL,
    created_at    TEXT NOT NULL,
    disabled_at   TEXT,
    disabled_by   TEXT
);
CREATE TABLE admin_passkeys (
    id             INTEGER PRIMARY KEY,
    user_id        INTEGER NOT NULL REFERENCES admin_users(id),
    credential_id  TEXT NOT NULL UNIQUE,
    passkey_json   TEXT NOT NULL,
    nickname       TEXT NOT NULL,
    created_at     TEXT NOT NULL,
    last_used_at   TEXT
);
CREATE TABLE admin_recovery_codes (
    id          INTEGER PRIMARY KEY,
    user_id     INTEGER NOT NULL REFERENCES admin_users(id),
    code_hash   TEXT NOT NULL UNIQUE,
    created_at  TEXT NOT NULL,
    used_at     TEXT
);
CREATE TABLE admin_invitations (
    id            INTEGER PRIMARY KEY,
    token_hash    TEXT NOT NULL UNIQUE,
    email         TEXT NOT NULL,
    display_name  TEXT NOT NULL,
    created_by    TEXT NOT NULL,
    created_at    TEXT NOT NULL,
    expires_at    TEXT NOT NULL,
    used_at       TEXT,
    revoked_at    TEXT,
    revoked_by    TEXT
);
CREATE TABLE admin_sessions (
    id                INTEGER PRIMARY KEY,
    token_hash        TEXT NOT NULL UNIQUE,
    user_id           INTEGER NOT NULL REFERENCES admin_users(id),
    created_at        TEXT NOT NULL,
    last_seen_at      TEXT NOT NULL,
    last_verified_at  TEXT NOT NULL,
    signed_in_with    TEXT NOT NULL,
    user_agent        TEXT NOT NULL,
    revoked_at        TEXT
);
CREATE TABLE admin_webauthn_challenges (
    id             TEXT PRIMARY KEY,
    kind           TEXT NOT NULL,
    user_id        INTEGER,
    invitation_id  INTEGER,
    state_json     TEXT NOT NULL,
    expires_at     TEXT NOT NULL
);
CREATE TABLE admin_recovery_failures (
    id         INTEGER PRIMARY KEY,
    email      TEXT NOT NULL,
    failed_at  TEXT NOT NULL
);
CREATE INDEX admin_recovery_failures_email ON admin_recovery_failures(email, failed_at);
";

pub fn migrate(conn: &Connection) -> rusqlite::Result<()> {
    let version: i64 = conn.query_row("PRAGMA user_version", [], |r| r.get(0))?;
    if version < 1 {
        conn.execute_batch(&format!("BEGIN; {SCHEMA} PRAGMA user_version = 1; COMMIT;"))?;
    }
    if version < 2 {
        conn.execute_batch(&format!("BEGIN; {SCHEMA_V2} PRAGMA user_version = 2; COMMIT;"))?;
    }
    if version < 3 {
        conn.execute_batch(&format!("BEGIN; {SCHEMA_V3} PRAGMA user_version = 3; COMMIT;"))?;
    }
    if version < 4 {
        conn.execute_batch(&format!("BEGIN; {SCHEMA_V4} PRAGMA user_version = 4; COMMIT;"))?;
    }
    if version < 5 {
        conn.execute_batch(&format!("BEGIN; {SCHEMA_V5} PRAGMA user_version = 5; COMMIT;"))?;
    }
    if version < 6 {
        conn.execute_batch(&format!("BEGIN; {SCHEMA_V6} PRAGMA user_version = 6; COMMIT;"))?;
    }
    if version < 7 {
        conn.execute_batch(&format!("BEGIN; {SCHEMA_V7} PRAGMA user_version = 7; COMMIT;"))?;
    }
    Ok(())
}

/// One SQLite connection behind a mutex; all access runs on the blocking pool.
/// Plenty for a few dozen orders on a single node.
#[derive(Clone)]
pub struct Db {
    conn: Arc<Mutex<Connection>>,
}

impl Db {
    pub fn open(path: &str) -> Result<Self> {
        if let Some(dir) = std::path::Path::new(path).parent().filter(|d| !d.as_os_str().is_empty()) {
            std::fs::create_dir_all(dir)?;
        }
        Self::init(Connection::open(path)?)
    }

    pub fn open_in_memory() -> Result<Self> {
        Self::init(Connection::open_in_memory()?)
    }

    fn init(conn: Connection) -> Result<Self> {
        conn.query_row("PRAGMA journal_mode = WAL", [], |_| Ok(()))?;
        conn.execute_batch("PRAGMA foreign_keys = ON; PRAGMA busy_timeout = 5000;")?;
        migrate(&conn)?;
        Ok(Db { conn: Arc::new(Mutex::new(conn)) })
    }

    /// Runs `f` on the calling thread. For synchronous setup code (tests, the CLI) that has no
    /// runtime to await on; request handlers use `call`.
    pub fn call_blocking<T>(&self, f: impl FnOnce(&mut Connection) -> rusqlite::Result<T>) -> Result<T> {
        let mut guard = self.conn.lock().unwrap_or_else(|p| p.into_inner());
        f(&mut guard).map_err(Into::into)
    }

    pub async fn call<T: Send + 'static>(
        &self,
        f: impl FnOnce(&mut Connection) -> rusqlite::Result<T> + Send + 'static,
    ) -> Result<T> {
        let conn = self.conn.clone();
        tokio::task::spawn_blocking(move || {
            let mut guard = conn.lock().unwrap_or_else(|p| p.into_inner());
            f(&mut guard)
        })
        .await?
        .map_err(Into::into)
    }
}

pub fn ts(t: chrono::DateTime<chrono::Utc>) -> String {
    t.to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
}

#[derive(Debug, Clone)]
pub struct OrderRow {
    pub id: String,
    pub status: OrderStatus,
    pub email: String,
    pub buyer_name: String,
    pub phone: String,
    pub scout_name: Option<String>,
    pub total_cents: i64,
    pub delivery: Option<Delivery>,
    pub ship_to: Option<ShipTo>,
    pub gift_message: Option<String>,
    pub stripe_session_id: Option<String>,
    pub review_reason: Option<String>,
    pub created_at: String,
    pub paid_at: Option<String>,
    pub lines: Vec<OrderLine>,
}

pub fn insert_order(conn: &mut Connection, id: &str, o: &ValidatedOrder, now: &str) -> rusqlite::Result<()> {
    let tx = conn.transaction()?;
    tx.execute(
        "INSERT INTO orders (id, status, email, buyer_name, phone, scout_name, total_cents, delivery_json,
                             shipping_json, gift_message, created_at)
         VALUES (?1, 'pending', ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
        params![
            id,
            o.email,
            o.buyer_name,
            o.phone,
            o.scout_name,
            o.total_cents,
            o.delivery.as_ref().map(|d| serde_json::to_string(d).expect("serialize delivery")),
            o.shipping.as_ref().map(|s| serde_json::to_string(s).expect("serialize shipping")),
            o.gift_message,
            now,
        ],
    )?;
    for l in &o.lines {
        tx.execute(
            "INSERT INTO order_items (order_id, item_id, name, unit_price_cents, qty, fulfillment)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![id, l.item_id, l.name, l.unit_price_cents, l.qty, l.fulfillment.as_str()],
        )?;
    }
    tx.commit()
}

pub fn set_session_id(conn: &Connection, order_id: &str, session_id: &str) -> rusqlite::Result<()> {
    conn.execute("UPDATE orders SET stripe_session_id = ?2 WHERE id = ?1", params![order_id, session_id])?;
    Ok(())
}

pub fn mark_failed(conn: &Connection, order_id: &str) -> rusqlite::Result<()> {
    conn.execute("UPDATE orders SET status = 'failed' WHERE id = ?1 AND status = 'pending'", [order_id])?;
    Ok(())
}

fn load_lines(conn: &Connection, order_id: &str) -> rusqlite::Result<Vec<OrderLine>> {
    let mut stmt = conn.prepare(
        "SELECT item_id, name, unit_price_cents, qty, fulfillment FROM order_items WHERE order_id = ?1 ORDER BY rowid",
    )?;
    stmt.query_map([order_id], |r| {
        Ok(OrderLine {
            item_id: r.get(0)?,
            name: r.get(1)?,
            unit_price_cents: r.get(2)?,
            qty: r.get(3)?,
            fulfillment: Fulfillment::parse(&r.get::<_, String>(4)?).unwrap_or(Fulfillment::ScoutDelivery),
        })
    })?
    .collect()
}

fn row_to_order(r: &rusqlite::Row) -> rusqlite::Result<OrderRow> {
    let json = |i: usize| -> rusqlite::Result<Option<String>> { r.get(i) };
    Ok(OrderRow {
        id: r.get(0)?,
        status: OrderStatus::parse(&r.get::<_, String>(1)?).unwrap_or(OrderStatus::NeedsReview),
        email: r.get(2)?,
        buyer_name: r.get(3)?,
        phone: r.get(4)?,
        scout_name: r.get(5)?,
        total_cents: r.get(6)?,
        delivery: json(7)?.and_then(|s| serde_json::from_str(&s).ok()),
        ship_to: json(8)?.and_then(|s| serde_json::from_str(&s).ok()),
        stripe_session_id: r.get(9)?,
        review_reason: r.get(10)?,
        created_at: r.get(11)?,
        paid_at: r.get(12)?,
        gift_message: r.get(13)?,
        lines: Vec::new(),
    })
}

const ORDER_COLS: &str = "id, status, email, buyer_name, phone, scout_name, total_cents, delivery_json,
    shipping_json, stripe_session_id, review_reason, created_at, paid_at, gift_message";

pub fn get_order(conn: &Connection, id: &str) -> rusqlite::Result<Option<OrderRow>> {
    let row = conn
        .query_row(&format!("SELECT {ORDER_COLS} FROM orders WHERE id = ?1"), [id], row_to_order)
        .optional()?;
    row.map(|mut o| {
        o.lines = load_lines(conn, &o.id)?;
        Ok(o)
    })
    .transpose()
}

/// Orders that need a human: paid ones (to fulfil) and needs_review ones (to check), oldest payment first.
pub fn list_orders_for_export(conn: &Connection) -> rusqlite::Result<Vec<OrderRow>> {
    let mut stmt = conn.prepare(&format!(
        "SELECT {ORDER_COLS} FROM orders WHERE status IN ('paid','needs_review') ORDER BY COALESCE(paid_at, created_at), id"
    ))?;
    let mut rows = stmt.query_map([], row_to_order)?.collect::<rusqlite::Result<Vec<_>>>()?;
    for o in &mut rows {
        o.lines = load_lines(conn, &o.id)?;
    }
    Ok(rows)
}

#[derive(Debug, PartialEq, Eq)]
pub enum PaidOutcome {
    Paid,
    AlreadyPaid,
    /// This webhook event id was already processed.
    Duplicate,
    UnknownOrder,
    /// Stripe's total differs from ours; order flagged `needs_review`.
    AmountMismatch,
}

/// Insert the event id; false if we've seen it before.
fn record_event(tx: &rusqlite::Transaction, event: Option<(&str, &str)>, now: &str) -> rusqlite::Result<bool> {
    let Some((id, kind)) = event else { return Ok(true) };
    let n = tx.execute(
        "INSERT OR IGNORE INTO stripe_events (event_id, type, received_at) VALUES (?1, ?2, ?3)",
        params![id, kind, now],
    )?;
    Ok(n == 1)
}

/// Record a paid Checkout Session. `event` is `(event_id, event_type)` for webhooks
/// and `None` for the success-page reconcile. Idempotent.
pub fn apply_paid(
    conn: &mut Connection,
    event: Option<(&str, &str)>,
    s: &SessionInfo,
    now: &str,
) -> rusqlite::Result<PaidOutcome> {
    let tx = conn.transaction()?;
    if !record_event(&tx, event, now)? {
        return Ok(PaidOutcome::Duplicate);
    }
    let Some(order_id) = s.order_id.as_deref() else { return Ok(PaidOutcome::UnknownOrder) };
    let found: Option<(String, i64, Option<String>)> = tx
        .query_row(
            "SELECT status, total_cents, stripe_session_id FROM orders WHERE id = ?1",
            [order_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?;
    let Some((status, total, session_id)) = found else {
        tx.commit()?;
        return Ok(PaidOutcome::UnknownOrder);
    };
    if status == "paid" {
        tx.commit()?;
        return Ok(PaidOutcome::AlreadyPaid);
    }
    let mismatch = if s.amount_total != total {
        Some(format!("Stripe amount {} != order total {}", s.amount_total, total))
    } else if session_id.as_deref().is_some_and(|id| id != s.id) {
        Some(format!("Stripe session {} != recorded session {:?}", s.id, session_id))
    } else {
        None
    };
    if let Some(reason) = mismatch {
        tx.execute(
            "UPDATE orders SET status = 'needs_review', review_reason = ?2,
                    stripe_payment_intent_id = ?3, paid_at = ?4 WHERE id = ?1",
            params![order_id, reason, s.payment_intent, now],
        )?;
        tx.commit()?;
        return Ok(PaidOutcome::AmountMismatch);
    }
    tx.execute(
        "UPDATE orders SET status = 'paid', stripe_payment_intent_id = ?2, paid_at = ?3,
                stripe_session_id = COALESCE(stripe_session_id, ?4), review_reason = NULL WHERE id = ?1",
        params![order_id, s.payment_intent, now, s.id],
    )?;
    tx.commit()?;
    Ok(PaidOutcome::Paid)
}

/// Mark a pending order expired. Idempotent; never touches an order in any other state.
pub fn apply_expired(
    conn: &mut Connection,
    event: Option<(&str, &str)>,
    order_id: &str,
    now: &str,
) -> rusqlite::Result<bool> {
    let tx = conn.transaction()?;
    if !record_event(&tx, event, now)? {
        return Ok(false);
    }
    let n = tx.execute("UPDATE orders SET status = 'expired' WHERE id = ?1 AND status = 'pending'", [order_id])?;
    tx.commit()?;
    Ok(n == 1)
}

// ---------------------------------------------------------------------------------------------
// Annual camping fees
// ---------------------------------------------------------------------------------------------

/// One scout's fee: a row of `annual_fees` (minus the rowid).
#[derive(Debug, Clone, PartialEq)]
pub struct AnnualFeeRow {
    pub payment_id: String,
    pub line_no: i64,
    /// `Paid` or `NeedsReview`.
    pub status: FeeStatus,
    pub review_reason: Option<String>,
    pub scouting_year: String,
    pub scout_first_name: String,
    pub scout_last_name: String,
    pub amount_cents: i64,
    pub payer_name: String,
    pub payer_email: String,
    pub stripe_session_id: String,
    pub stripe_payment_intent_id: Option<String>,
    pub paid_at: String,
}

const FEE_COLS: &str = "payment_id, line_no, status, review_reason, scouting_year, scout_first_name, scout_last_name,
    amount_cents, payer_name, payer_email, stripe_session_id, stripe_payment_intent_id, paid_at";

fn row_to_fee(r: &rusqlite::Row) -> rusqlite::Result<AnnualFeeRow> {
    Ok(AnnualFeeRow {
        payment_id: r.get(0)?,
        line_no: r.get(1)?,
        status: FeeStatus::parse(&r.get::<_, String>(2)?).unwrap_or(FeeStatus::NeedsReview),
        review_reason: r.get(3)?,
        scouting_year: r.get(4)?,
        scout_first_name: r.get(5)?,
        scout_last_name: r.get(6)?,
        amount_cents: r.get(7)?,
        payer_name: r.get(8)?,
        payer_email: r.get(9)?,
        stripe_session_id: r.get(10)?,
        stripe_payment_intent_id: r.get(11)?,
        paid_at: r.get(12)?,
    })
}

#[derive(Debug, PartialEq, Eq)]
pub enum FeeInsertOutcome {
    /// Number of new rows (0 when the session was already recorded by another path).
    Inserted(usize),
    /// This webhook event id was already processed.
    Duplicate,
}

/// Record a paid fee checkout's rows and, for webhooks, the event id, in one transaction.
/// `INSERT OR IGNORE` on `(payment_id, line_no)` makes a second recording a no-op.
pub fn insert_fee_payment(
    conn: &mut Connection,
    event: Option<(&str, &str)>,
    rows: &[AnnualFeeRow],
    now: &str,
) -> rusqlite::Result<FeeInsertOutcome> {
    let tx = conn.transaction()?;
    if !record_event(&tx, event, now)? {
        return Ok(FeeInsertOutcome::Duplicate);
    }
    let mut n = 0;
    for f in rows {
        n += tx.execute(
            &format!("INSERT OR IGNORE INTO annual_fees ({FEE_COLS}) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)"),
            params![
                f.payment_id,
                f.line_no,
                f.status.as_str(),
                f.review_reason,
                f.scouting_year,
                f.scout_first_name,
                f.scout_last_name,
                f.amount_cents,
                f.payer_name,
                f.payer_email,
                f.stripe_session_id,
                f.stripe_payment_intent_id,
                f.paid_at,
            ],
        )?;
    }
    tx.commit()?;
    Ok(FeeInsertOutcome::Inserted(n))
}

/// One checkout's rows, in cart order.
pub fn fee_rows_for_payment(conn: &Connection, payment_id: &str) -> rusqlite::Result<Vec<AnnualFeeRow>> {
    let mut stmt = conn.prepare(&format!("SELECT {FEE_COLS} FROM annual_fees WHERE payment_id = ?1 ORDER BY line_no"))?;
    stmt.query_map([payment_id], row_to_fee)?.collect()
}

/// Every fee row, or one scouting year's, sorted by year, then oldest payment first.
pub fn list_annual_fees(conn: &Connection, year: Option<&str>) -> rusqlite::Result<Vec<AnnualFeeRow>> {
    let mut stmt = conn.prepare(&format!(
        "SELECT {FEE_COLS} FROM annual_fees WHERE ?1 IS NULL OR scouting_year = ?1
         ORDER BY scouting_year, paid_at, payment_id, line_no"
    ))?;
    stmt.query_map([year], row_to_fee)?.collect()
}

/// Distinct scouts already paid for `year` whose last name equals `last` and whose first name
/// starts with `first`, both case-insensitively. `%`, `_` and `\` in `first` are literal.
pub fn fee_name_matches(conn: &Connection, year: &str, first: &str, last: &str) -> rusqlite::Result<Vec<(String, String)>> {
    let escaped = first.to_lowercase().replace('\\', "\\\\").replace('%', "\\%").replace('_', "\\_");
    let mut stmt = conn.prepare(
        "SELECT DISTINCT scout_first_name, scout_last_name FROM annual_fees
         WHERE scouting_year = ?1 AND lower(scout_last_name) = lower(?2)
           AND lower(scout_first_name) LIKE ?3 || '%' ESCAPE '\\'
         ORDER BY scout_first_name COLLATE NOCASE, scout_last_name COLLATE NOCASE",
    )?;
    stmt.query_map(params![year, last, escaped], |r| Ok((r.get(0)?, r.get(1)?)))?.collect()
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AnnualFeeSummary {
    /// Rows with status `paid`.
    pub scouts_paid: i64,
    /// Sum of `amount_cents` over every row (all of it is money that arrived), before Stripe fees.
    pub total_cents: i64,
    /// Distinct `payment_id`s.
    pub checkouts: i64,
    pub needs_review: i64,
}

pub fn annual_fee_summary(conn: &Connection, year: &str) -> rusqlite::Result<AnnualFeeSummary> {
    conn.query_row(
        "SELECT COALESCE(SUM(status = 'paid'), 0), COALESCE(SUM(amount_cents), 0), COUNT(DISTINCT payment_id),
                COALESCE(SUM(status = 'needs_review'), 0)
         FROM annual_fees WHERE scouting_year = ?1",
        [year],
        |r| Ok(AnnualFeeSummary { scouts_paid: r.get(0)?, total_cents: r.get(1)?, checkouts: r.get(2)?, needs_review: r.get(3)? }),
    )
}

/// Scouting years that have fee rows, newest first.
pub fn annual_fee_years(conn: &Connection) -> rusqlite::Result<Vec<String>> {
    let mut stmt = conn.prepare("SELECT DISTINCT scouting_year FROM annual_fees ORDER BY scouting_year DESC")?;
    stmt.query_map([], |r| r.get(0))?.collect()
}

// ---------------------------------------------------------------------------------------------
// TroopTrack copy
// ---------------------------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MemberKind {
    Youth,
    Adult,
    /// TroopTrack's user record didn't say; shown on the sync page so it can be fixed.
    Unknown,
}

impl MemberKind {
    pub fn as_str(self) -> &'static str {
        match self {
            MemberKind::Youth => "youth",
            MemberKind::Adult => "adult",
            MemberKind::Unknown => "unknown",
        }
    }

    fn parse(s: &str) -> Self {
        match s {
            "youth" => MemberKind::Youth,
            "adult" => MemberKind::Adult,
            _ => MemberKind::Unknown,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct TtUser {
    pub tt_user_id: i64,
    pub first_name: String,
    pub last_name: String,
    pub kind: MemberKind,
}

#[derive(Debug, Clone, PartialEq)]
pub struct TtEvent {
    pub tt_event_id: i64,
    pub title: String,
    pub event_type: String,
    pub activity_at: Option<String>,
    pub end_at: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct TtAttendance {
    pub tt_event_id: i64,
    pub tt_user_id: i64,
    pub name: String,
    pub rsvp_status: Option<String>,
    pub attended: bool,
}

/// Everything one sync fetched.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct TtSnapshot {
    pub users: Vec<TtUser>,
    pub events: Vec<TtEvent>,
    pub attendance: Vec<TtAttendance>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct TtSyncRun {
    pub synced_by: String,
    pub synced_at: String,
    pub start_on: String,
    pub end_on: String,
    pub event_types: String,
    pub users: i64,
    pub events: i64,
    pub attendees: i64,
}

/// Store a sync in one transaction: users and events are upserted (people who have left the
/// troop keep their row, so old campouts still resolve), and each fetched event's attendance is
/// replaced wholesale. Events in the range that weren't fetched are left alone.
pub fn store_tt_snapshot(conn: &mut Connection, snap: &TtSnapshot, run: &TtSyncRun) -> rusqlite::Result<()> {
    let tx = conn.transaction()?;
    for u in &snap.users {
        tx.execute(
            "INSERT INTO tt_users (tt_user_id, first_name, last_name, member_kind, synced_at)
             VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT (tt_user_id) DO UPDATE SET first_name = excluded.first_name,
                 last_name = excluded.last_name, member_kind = excluded.member_kind, synced_at = excluded.synced_at",
            params![u.tt_user_id, u.first_name, u.last_name, u.kind.as_str(), run.synced_at],
        )?;
    }
    for e in &snap.events {
        tx.execute(
            "INSERT INTO tt_events (tt_event_id, title, event_type, activity_at, end_at, synced_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)
             ON CONFLICT (tt_event_id) DO UPDATE SET title = excluded.title, event_type = excluded.event_type,
                 activity_at = excluded.activity_at, end_at = excluded.end_at, synced_at = excluded.synced_at",
            params![e.tt_event_id, e.title, e.event_type, e.activity_at, e.end_at, run.synced_at],
        )?;
        tx.execute("DELETE FROM tt_attendance WHERE tt_event_id = ?1", [e.tt_event_id])?;
    }
    for a in &snap.attendance {
        tx.execute(
            "INSERT OR REPLACE INTO tt_attendance (tt_event_id, tt_user_id, name, rsvp_status, attended)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![a.tt_event_id, a.tt_user_id, a.name, a.rsvp_status, a.attended],
        )?;
    }
    tx.execute(
        "INSERT INTO tt_sync_runs (synced_by, synced_at, start_on, end_on, event_types, users, events, attendees)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
        params![run.synced_by, run.synced_at, run.start_on, run.end_on, run.event_types, run.users, run.events, run.attendees],
    )?;
    tx.commit()
}

pub fn last_tt_sync(conn: &Connection) -> rusqlite::Result<Option<TtSyncRun>> {
    conn.query_row(
        "SELECT synced_by, synced_at, start_on, end_on, event_types, users, events, attendees
         FROM tt_sync_runs ORDER BY id DESC LIMIT 1",
        [],
        |r| {
            Ok(TtSyncRun {
                synced_by: r.get(0)?,
                synced_at: r.get(1)?,
                start_on: r.get(2)?,
                end_on: r.get(3)?,
                event_types: r.get(4)?,
                users: r.get(5)?,
                events: r.get(6)?,
                attendees: r.get(7)?,
            })
        },
    )
    .optional()
}

/// A stored event with its attendance counts, split by member kind.
#[derive(Debug, Clone, PartialEq)]
pub struct TtEventSummary {
    pub event: TtEvent,
    pub youth_attended: i64,
    pub adults_attended: i64,
    /// Attended, but the person isn't in `tt_users` or their kind is unknown.
    pub unknown_attended: i64,
}

/// Stored events, oldest first.
pub fn list_tt_events(conn: &Connection) -> rusqlite::Result<Vec<TtEventSummary>> {
    let mut stmt = conn.prepare(
        "SELECT e.tt_event_id, e.title, e.event_type, e.activity_at, e.end_at,
                COALESCE(SUM(a.attended AND u.member_kind = 'youth'), 0),
                COALESCE(SUM(a.attended AND u.member_kind = 'adult'), 0),
                COALESCE(SUM(a.attended AND (u.member_kind IS NULL OR u.member_kind = 'unknown')), 0)
         FROM tt_events e
         LEFT JOIN tt_attendance a ON a.tt_event_id = e.tt_event_id
         LEFT JOIN tt_users u ON u.tt_user_id = a.tt_user_id
         GROUP BY e.tt_event_id
         ORDER BY e.activity_at, e.tt_event_id",
    )?;
    stmt.query_map([], |r| {
        Ok(TtEventSummary {
            event: TtEvent {
                tt_event_id: r.get(0)?,
                title: r.get(1)?,
                event_type: r.get(2)?,
                activity_at: r.get(3)?,
                end_at: r.get(4)?,
            },
            youth_attended: r.get(5)?,
            adults_attended: r.get(6)?,
            unknown_attended: r.get(7)?,
        })
    })?
    .collect()
}

/// Stored members whose youth/adult kind is unknown, by name.
pub fn tt_users_of_unknown_kind(conn: &Connection) -> rusqlite::Result<Vec<TtUser>> {
    let mut stmt = conn.prepare(
        "SELECT tt_user_id, first_name, last_name, member_kind FROM tt_users WHERE member_kind = 'unknown'
         ORDER BY last_name COLLATE NOCASE, first_name COLLATE NOCASE",
    )?;
    stmt.query_map([], |r| {
        Ok(TtUser {
            tt_user_id: r.get(0)?,
            first_name: r.get(1)?,
            last_name: r.get(2)?,
            kind: MemberKind::parse(&r.get::<_, String>(3)?),
        })
    })?
    .collect()
}

/// A TroopTrack member with the local active flag and campout attendance.
#[derive(Debug, Clone, PartialEq)]
pub struct MemberRow {
    pub user: TtUser,
    pub active: bool,
    /// Who last changed `active`, and when; None if never changed.
    pub active_set: Option<(String, String)>,
    /// Synced events the member attended.
    pub attended: i64,
    /// `activity_at` of the latest synced event attended.
    pub last_attended: Option<String>,
}

/// Every TroopTrack member, by name.
pub fn list_members(conn: &Connection) -> rusqlite::Result<Vec<MemberRow>> {
    let mut stmt = conn.prepare(
        "SELECT u.tt_user_id, u.first_name, u.last_name, u.member_kind, u.active, u.active_set_by, u.active_set_at,
                COUNT(e.tt_event_id), MAX(e.activity_at)
         FROM tt_users u
         LEFT JOIN tt_attendance a ON a.tt_user_id = u.tt_user_id AND a.attended = 1
         LEFT JOIN tt_events e ON e.tt_event_id = a.tt_event_id
         GROUP BY u.tt_user_id
         ORDER BY u.last_name COLLATE NOCASE, u.first_name COLLATE NOCASE, u.tt_user_id",
    )?;
    stmt.query_map([], |r| {
        let active_set = match (r.get::<_, Option<String>>(5)?, r.get::<_, Option<String>>(6)?) {
            (Some(by), Some(at)) => Some((by, at)),
            _ => None,
        };
        Ok(MemberRow {
            user: row_to_user(r, 0)?,
            active: r.get(4)?,
            active_set,
            attended: r.get(7)?,
            last_attended: r.get(8)?,
        })
    })?
    .collect()
}

/// Set a member's active flag. False if there's no such member.
pub fn set_member_active(conn: &Connection, tt_user_id: i64, active: bool, by: &str, now: &str) -> rusqlite::Result<bool> {
    Ok(conn.execute(
        "UPDATE tt_users SET active = ?2, active_set_by = ?3, active_set_at = ?4 WHERE tt_user_id = ?1",
        params![tt_user_id, active, by, now],
    )? == 1)
}

/// Ids of members marked inactive.
pub fn inactive_member_ids(conn: &Connection) -> rusqlite::Result<std::collections::HashSet<i64>> {
    let mut stmt = conn.prepare("SELECT tt_user_id FROM tt_users WHERE active = 0")?;
    stmt.query_map([], |r| r.get(0))?.collect()
}

// ---------------------------------------------------------------------------------------------
// Campout invoices: youth who camped without a paid annual fee
// ---------------------------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq)]
pub struct CampoutInvoice {
    pub invoice_number: String,
    pub amount_cents: Option<i64>,
    pub recorded_by: String,
    pub recorded_at: String,
}

/// One campout a youth member attended, in a year they have no paid annual fee linked.
#[derive(Debug, Clone, PartialEq)]
pub struct BillableCampout {
    pub scout: TtUser,
    pub active: bool,
    /// A fee row for the year is linked to this scout but needs review (not counted as paid).
    pub fee_in_review: bool,
    pub tt_event_id: i64,
    pub title: String,
    pub activity_at: Option<String>,
    pub invoice: Option<CampoutInvoice>,
}

/// Synced campouts dated `start_on`..=`end_on` (YYYY-MM-DD, by the event's own date) that a
/// youth member attended, for scouts with no *paid* annual fee row of `year` linked to them. By
/// scout name, then date.
pub fn billable_campouts(conn: &Connection, year: &str, start_on: &str, end_on: &str) -> rusqlite::Result<Vec<BillableCampout>> {
    let mut stmt = conn.prepare(
        "SELECT u.tt_user_id, u.first_name, u.last_name, u.member_kind, u.active,
                EXISTS(SELECT 1 FROM scout_links l JOIN annual_fees f ON f.id = l.annual_fee_id
                       WHERE l.tt_user_id = u.tt_user_id AND f.scouting_year = ?1 AND f.status = 'needs_review'),
                e.tt_event_id, e.title, e.activity_at,
                i.invoice_number, i.amount_cents, i.recorded_by, i.recorded_at
         FROM tt_attendance a
         JOIN tt_users u ON u.tt_user_id = a.tt_user_id AND u.member_kind = 'youth'
         JOIN tt_events e ON e.tt_event_id = a.tt_event_id
         LEFT JOIN campout_invoices i ON i.tt_event_id = a.tt_event_id AND i.tt_user_id = a.tt_user_id
         WHERE a.attended = 1
           AND substr(e.activity_at, 1, 10) BETWEEN ?2 AND ?3
           AND NOT EXISTS(SELECT 1 FROM scout_links l JOIN annual_fees f ON f.id = l.annual_fee_id
                          WHERE l.tt_user_id = u.tt_user_id AND f.scouting_year = ?1 AND f.status = 'paid')
         ORDER BY u.last_name COLLATE NOCASE, u.first_name COLLATE NOCASE, u.tt_user_id, e.activity_at, e.tt_event_id",
    )?;
    stmt.query_map(params![year, start_on, end_on], |r| {
        let invoice = match r.get::<_, Option<String>>(9)? {
            Some(invoice_number) => Some(CampoutInvoice {
                invoice_number,
                amount_cents: r.get(10)?,
                recorded_by: r.get(11)?,
                recorded_at: r.get(12)?,
            }),
            None => None,
        };
        Ok(BillableCampout {
            scout: row_to_user(r, 0)?,
            active: r.get(4)?,
            fee_in_review: r.get(5)?,
            tt_event_id: r.get(6)?,
            title: r.get(7)?,
            activity_at: r.get(8)?,
            invoice,
        })
    })?
    .collect()
}

/// Record `invoice_number` for each of `event_ids` the scout attended (others are skipped),
/// replacing any number recorded before. Returns how many were recorded.
pub fn record_campout_invoice(
    conn: &mut Connection,
    tt_user_id: i64,
    event_ids: &[i64],
    invoice_number: &str,
    amount_cents: Option<i64>,
    by: &str,
    now: &str,
) -> rusqlite::Result<usize> {
    let tx = conn.transaction()?;
    let mut n = 0;
    for id in event_ids {
        n += tx.execute(
            "INSERT INTO campout_invoices (tt_event_id, tt_user_id, invoice_number, amount_cents, recorded_by, recorded_at)
             SELECT ?1, ?2, ?3, ?4, ?5, ?6
             WHERE EXISTS(SELECT 1 FROM tt_attendance WHERE tt_event_id = ?1 AND tt_user_id = ?2 AND attended = 1)
             ON CONFLICT (tt_event_id, tt_user_id) DO UPDATE SET invoice_number = excluded.invoice_number,
                 amount_cents = excluded.amount_cents, recorded_by = excluded.recorded_by, recorded_at = excluded.recorded_at",
            params![id, tt_user_id, invoice_number, amount_cents, by, now],
        )?;
    }
    tx.commit()?;
    Ok(n)
}

/// Remove a recorded invoice number (e.g. entered by mistake). False if there was none.
pub fn clear_campout_invoice(conn: &Connection, tt_user_id: i64, tt_event_id: i64) -> rusqlite::Result<bool> {
    Ok(conn.execute(
        "DELETE FROM campout_invoices WHERE tt_event_id = ?1 AND tt_user_id = ?2",
        params![tt_event_id, tt_user_id],
    )? == 1)
}

/// Paid annual fee rows of `year` not yet linked to a TroopTrack member. Until they are, the
/// scouts they paid for show up as unpaid in the invoice report.
pub fn unlinked_paid_fee_count(conn: &Connection, year: &str) -> rusqlite::Result<i64> {
    conn.query_row(
        "SELECT COUNT(*) FROM annual_fees f WHERE f.scouting_year = ?1 AND f.status = 'paid'
           AND NOT EXISTS(SELECT 1 FROM scout_links l WHERE l.annual_fee_id = f.id)",
        [year],
        |r| r.get(0),
    )
}

// ---------------------------------------------------------------------------------------------
// Matching fee rows to TroopTrack members
// ---------------------------------------------------------------------------------------------

/// An annual fee row as the matching page needs it.
#[derive(Debug, Clone, PartialEq)]
pub struct FeeForMatch {
    pub annual_fee_id: i64,
    pub scout_first_name: String,
    pub scout_last_name: String,
    pub payer_name: String,
    pub paid_at: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Suggestion {
    pub annual_fee_id: i64,
    pub tt_user_id: i64,
    /// "high", "medium" or "low".
    pub confidence: String,
    pub reason: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct FeeMatchRow {
    pub fee: FeeForMatch,
    /// The linked member and how the link was made, if linked.
    pub link: Option<(TtUser, String)>,
    /// A pending suggestion (only on unlinked rows), with the suggested member.
    pub suggestion: Option<(Suggestion, TtUser)>,
}

fn row_to_user(r: &rusqlite::Row, at: usize) -> rusqlite::Result<TtUser> {
    Ok(TtUser {
        tt_user_id: r.get(at)?,
        first_name: r.get(at + 1)?,
        last_name: r.get(at + 2)?,
        kind: MemberKind::parse(&r.get::<_, String>(at + 3)?),
    })
}

/// Every fee row of `year` with its link or pending suggestion, by scout last name.
pub fn fee_match_rows(conn: &Connection, year: &str) -> rusqlite::Result<Vec<FeeMatchRow>> {
    let mut stmt = conn.prepare(
        "SELECT f.id, f.scout_first_name, f.scout_last_name, f.payer_name, f.paid_at,
                l.method, lu.tt_user_id, lu.first_name, lu.last_name, lu.member_kind,
                s.confidence, s.reason, su.tt_user_id, su.first_name, su.last_name, su.member_kind
         FROM annual_fees f
         LEFT JOIN scout_links l ON l.annual_fee_id = f.id
         LEFT JOIN tt_users lu ON lu.tt_user_id = l.tt_user_id
         LEFT JOIN match_suggestions s ON s.annual_fee_id = f.id AND l.annual_fee_id IS NULL
         LEFT JOIN tt_users su ON su.tt_user_id = s.tt_user_id
         WHERE f.scouting_year = ?1
         ORDER BY f.scout_last_name COLLATE NOCASE, f.scout_first_name COLLATE NOCASE, f.id",
    )?;
    stmt.query_map([year], |r| {
        let fee = FeeForMatch {
            annual_fee_id: r.get(0)?,
            scout_first_name: r.get(1)?,
            scout_last_name: r.get(2)?,
            payer_name: r.get(3)?,
            paid_at: r.get(4)?,
        };
        let link = match (r.get::<_, Option<String>>(5)?, r.get::<_, Option<i64>>(6)?) {
            (Some(method), Some(_)) => Some((row_to_user(r, 6)?, method)),
            _ => None,
        };
        let suggestion = match (r.get::<_, Option<String>>(10)?, r.get::<_, Option<i64>>(12)?) {
            (Some(confidence), Some(tt_user_id)) => Some((
                Suggestion { annual_fee_id: fee.annual_fee_id, tt_user_id, confidence, reason: r.get(11)? },
                row_to_user(r, 12)?,
            )),
            _ => None,
        };
        Ok(FeeMatchRow { fee, link, suggestion })
    })?
    .collect()
}

/// Members a fee row can be linked to: everyone but known adults, by name.
pub fn matchable_members(conn: &Connection) -> rusqlite::Result<Vec<TtUser>> {
    let mut stmt = conn.prepare(
        "SELECT tt_user_id, first_name, last_name, member_kind FROM tt_users WHERE member_kind != 'adult'
         ORDER BY last_name COLLATE NOCASE, first_name COLLATE NOCASE, tt_user_id",
    )?;
    stmt.query_map([], |r| row_to_user(r, 0))?.collect()
}

/// Unlinked fee rows of `year`.
pub fn unlinked_fees(conn: &Connection, year: &str) -> rusqlite::Result<Vec<FeeForMatch>> {
    Ok(fee_match_rows(conn, year)?.into_iter().filter(|r| r.link.is_none()).map(|r| r.fee).collect())
}

fn norm(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ").to_lowercase()
}

/// Link every unlinked fee row of `year` whose first and last name equal exactly one matchable
/// member's (ignoring case and extra spaces). Returns how many were linked.
pub fn auto_link_exact(conn: &mut Connection, year: &str, by: &str, now: &str) -> rusqlite::Result<usize> {
    let members = matchable_members(conn)?;
    let fees = unlinked_fees(conn, year)?;
    let tx = conn.transaction()?;
    let mut n = 0;
    for f in fees {
        let key = (norm(&f.scout_first_name), norm(&f.scout_last_name));
        let mut hits = members.iter().filter(|m| (norm(&m.first_name), norm(&m.last_name)) == key);
        if let (Some(m), None) = (hits.next(), hits.next()) {
            insert_link(&tx, f.annual_fee_id, m.tt_user_id, "exact", by, now)?;
            n += 1;
        }
    }
    tx.commit()?;
    Ok(n)
}

fn insert_link(conn: &Connection, fee_id: i64, tt_user_id: i64, method: &str, by: &str, now: &str) -> rusqlite::Result<()> {
    conn.execute(
        "INSERT INTO scout_links (annual_fee_id, tt_user_id, method, linked_by, linked_at) VALUES (?1, ?2, ?3, ?4, ?5)
         ON CONFLICT (annual_fee_id) DO UPDATE SET tt_user_id = excluded.tt_user_id, method = excluded.method,
             linked_by = excluded.linked_by, linked_at = excluded.linked_at",
        params![fee_id, tt_user_id, method, by, now],
    )?;
    conn.execute("DELETE FROM match_suggestions WHERE annual_fee_id = ?1", [fee_id])?;
    Ok(())
}

/// Link a fee row to a member the treasurer picked. False if either doesn't exist.
pub fn link_manual(conn: &Connection, fee_id: i64, tt_user_id: i64, by: &str, now: &str) -> rusqlite::Result<bool> {
    let ok: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM annual_fees WHERE id = ?1) AND EXISTS(SELECT 1 FROM tt_users WHERE tt_user_id = ?2)",
        params![fee_id, tt_user_id],
        |r| r.get(0),
    )?;
    if ok {
        insert_link(conn, fee_id, tt_user_id, "manual", by, now)?;
    }
    Ok(ok)
}

/// Turn a fee row's pending suggestion into a link. False if there was none.
pub fn accept_suggestion(conn: &Connection, fee_id: i64, by: &str, now: &str) -> rusqlite::Result<bool> {
    let Some(tt_user_id) = conn
        .query_row("SELECT tt_user_id FROM match_suggestions WHERE annual_fee_id = ?1", [fee_id], |r| r.get::<_, i64>(0))
        .optional()?
    else {
        return Ok(false);
    };
    insert_link(conn, fee_id, tt_user_id, "suggested", by, now)?;
    Ok(true)
}

/// Drop a fee row's pending suggestion and remember the pair so it isn't suggested again.
pub fn reject_suggestion(conn: &Connection, fee_id: i64, by: &str, now: &str) -> rusqlite::Result<()> {
    conn.execute(
        "INSERT OR IGNORE INTO match_rejections (annual_fee_id, tt_user_id, rejected_by, rejected_at)
         SELECT annual_fee_id, tt_user_id, ?2, ?3 FROM match_suggestions WHERE annual_fee_id = ?1",
        params![fee_id, by, now],
    )?;
    conn.execute("DELETE FROM match_suggestions WHERE annual_fee_id = ?1", [fee_id])?;
    Ok(())
}

/// Every rejected (annual_fee_id, tt_user_id) pair.
pub fn rejected_pairs(conn: &Connection) -> rusqlite::Result<std::collections::HashSet<(i64, i64)>> {
    let mut stmt = conn.prepare("SELECT annual_fee_id, tt_user_id FROM match_rejections")?;
    stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?.collect()
}

pub fn unlink(conn: &Connection, fee_id: i64) -> rusqlite::Result<()> {
    conn.execute("DELETE FROM scout_links WHERE annual_fee_id = ?1", [fee_id])?;
    Ok(())
}

/// Store new suggestions, replacing older ones for the same rows. Suggestions for rows that are
/// linked by now, for unknown fee rows or members, or for a pair the treasurer already rejected
/// are dropped. Returns how many were stored.
pub fn store_suggestions(conn: &mut Connection, suggestions: &[Suggestion], now: &str) -> rusqlite::Result<usize> {
    let tx = conn.transaction()?;
    let mut n = 0;
    for s in suggestions {
        n += tx.execute(
            "INSERT INTO match_suggestions (annual_fee_id, tt_user_id, confidence, reason, suggested_at)
             SELECT ?1, ?2, ?3, ?4, ?5
             WHERE EXISTS(SELECT 1 FROM annual_fees WHERE id = ?1)
               AND EXISTS(SELECT 1 FROM tt_users WHERE tt_user_id = ?2)
               AND NOT EXISTS(SELECT 1 FROM scout_links WHERE annual_fee_id = ?1)
               AND NOT EXISTS(SELECT 1 FROM match_rejections WHERE annual_fee_id = ?1 AND tt_user_id = ?2)
             ON CONFLICT (annual_fee_id) DO UPDATE SET tt_user_id = excluded.tt_user_id,
                 confidence = excluded.confidence, reason = excluded.reason, suggested_at = excluded.suggested_at",
            params![s.annual_fee_id, s.tt_user_id, s.confidence, s.reason, now],
        )?;
    }
    tx.commit()?;
    Ok(n)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fresh_database_gets_every_version() {
        let conn = Connection::open_in_memory().unwrap();
        migrate(&conn).unwrap();
        let v: i64 = conn.query_row("PRAGMA user_version", [], |r| r.get(0)).unwrap();
        assert_eq!(v, 7);
        assert_eq!(annual_fee_years(&conn).unwrap(), Vec::<String>::new());
        // Idempotent.
        migrate(&conn).unwrap();
    }

    #[test]
    fn v1_database_with_orders_migrates_to_latest() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(&format!("{SCHEMA} PRAGMA user_version = 1;")).unwrap();
        conn.execute(
            "INSERT INTO orders (id, status, email, buyer_name, phone, total_cents, created_at)
             VALUES ('o1', 'paid', 'a@b.co', 'Pat', '216-555-0142', 3500, '2026-10-01T00:00:00Z')",
            [],
        )
        .unwrap();
        conn.execute("INSERT INTO order_items VALUES ('o1', 'w2', 'Wreath', 3500, 1, 'scout_delivery')", []).unwrap();

        migrate(&conn).unwrap();

        let v: i64 = conn.query_row("PRAGMA user_version", [], |r| r.get(0)).unwrap();
        assert_eq!(v, 7);
        let o = get_order(&conn, "o1").unwrap().unwrap();
        assert_eq!((o.status, o.total_cents, o.lines.len()), (OrderStatus::Paid, 3500, 1));
        let n: i64 = conn.query_row("SELECT COUNT(*) FROM annual_fees", [], |r| r.get(0)).unwrap();
        assert_eq!(n, 0);
    }

    fn snapshot_run(at: &str) -> TtSyncRun {
        TtSyncRun {
            synced_by: "treasurer@example.org".into(),
            synced_at: at.into(),
            start_on: "2026-08-01".into(),
            end_on: "2027-07-31".into(),
            event_types: "Campout".into(),
            users: 0,
            events: 0,
            attendees: 0,
        }
    }

    fn user(id: i64, first: &str, kind: MemberKind) -> TtUser {
        TtUser { tt_user_id: id, first_name: first.into(), last_name: "Smith".into(), kind }
    }

    fn event(id: i64) -> TtEvent {
        TtEvent {
            tt_event_id: id,
            title: format!("Campout {id}"),
            event_type: "Campout".into(),
            activity_at: Some(format!("2026-09-{id:02}T18:00:00-04:00")),
            end_at: None,
        }
    }

    fn att(event: i64, user: i64, attended: bool) -> TtAttendance {
        TtAttendance { tt_event_id: event, tt_user_id: user, name: format!("User {user}"), rsvp_status: None, attended }
    }

    #[test]
    fn tt_snapshot_counts_attendance_by_kind_and_resync_replaces_it() {
        let mut conn = Connection::open_in_memory().unwrap();
        migrate(&conn).unwrap();
        let snap = TtSnapshot {
            users: vec![user(1, "Al", MemberKind::Youth), user(2, "Bo", MemberKind::Adult), user(3, "Cy", MemberKind::Unknown)],
            events: vec![event(10)],
            // User 4 isn't in tt_users at all; user 5 was invited but didn't go.
            attendance: vec![att(10, 1, true), att(10, 2, true), att(10, 3, true), att(10, 4, true), att(10, 5, false)],
        };
        store_tt_snapshot(&mut conn, &snap, &snapshot_run("2026-10-01T00:00:00Z")).unwrap();

        let ev = list_tt_events(&conn).unwrap();
        assert_eq!(ev.len(), 1);
        assert_eq!((ev[0].youth_attended, ev[0].adults_attended, ev[0].unknown_attended), (1, 1, 2));
        assert_eq!(tt_users_of_unknown_kind(&conn).unwrap(), vec![user(3, "Cy", MemberKind::Unknown)]);

        // A later sync of the same event: the youth now shows as not attended, and the
        // unknown member has been classified.
        let snap2 = TtSnapshot {
            users: vec![user(3, "Cy", MemberKind::Youth)],
            events: vec![event(10)],
            attendance: vec![att(10, 1, false), att(10, 3, true)],
        };
        store_tt_snapshot(&mut conn, &snap2, &snapshot_run("2026-10-02T00:00:00Z")).unwrap();
        let ev = list_tt_events(&conn).unwrap();
        assert_eq!((ev[0].youth_attended, ev[0].adults_attended, ev[0].unknown_attended), (1, 0, 0));
        assert!(tt_users_of_unknown_kind(&conn).unwrap().is_empty());
        // User 1 kept their row even though the second sync didn't include them.
        let n: i64 = conn.query_row("SELECT COUNT(*) FROM tt_users", [], |r| r.get(0)).unwrap();
        assert_eq!(n, 3);
        assert_eq!(last_tt_sync(&conn).unwrap().unwrap().synced_at, "2026-10-02T00:00:00Z");
    }

    /// One paid fee row for `year`; returns its id.
    fn fee(conn: &mut Connection, year: &str, first: &str, last: &str) -> i64 {
        let n: i64 = conn.query_row("SELECT COUNT(*) FROM annual_fees", [], |r| r.get(0)).unwrap();
        let row = AnnualFeeRow {
            payment_id: format!("af_{n}"),
            line_no: 0,
            status: FeeStatus::Paid,
            review_reason: None,
            scouting_year: year.into(),
            scout_first_name: first.into(),
            scout_last_name: last.into(),
            amount_cents: 5000,
            payer_name: "Parent".into(),
            payer_email: "p@example.com".into(),
            stripe_session_id: format!("cs_{n}"),
            stripe_payment_intent_id: None,
            paid_at: "2026-09-01T12:00:00Z".into(),
        };
        insert_fee_payment(conn, None, &[row], "now").unwrap();
        conn.last_insert_rowid()
    }

    fn members(conn: &mut Connection, users: Vec<TtUser>) {
        let snap = TtSnapshot { users, ..Default::default() };
        store_tt_snapshot(conn, &snap, &snapshot_run("2026-10-01T00:00:00Z")).unwrap();
    }

    fn tt(id: i64, first: &str, last: &str, kind: MemberKind) -> TtUser {
        TtUser { tt_user_id: id, first_name: first.into(), last_name: last.into(), kind }
    }

    #[test]
    fn exact_links_need_one_unambiguous_non_adult_match() {
        let mut conn = Connection::open_in_memory().unwrap();
        migrate(&conn).unwrap();
        members(&mut conn, vec![
            tt(1, "Alex", "Smith", MemberKind::Youth),
            tt(2, "Jordan", "Lee", MemberKind::Youth),
            tt(3, "Jordan", "Lee", MemberKind::Unknown),
            tt(4, "Pat", "Doe", MemberKind::Adult),
        ]);
        let alex = fee(&mut conn, "2026-2027", " alex ", "SMITH");
        let jordan = fee(&mut conn, "2026-2027", "Jordan", "Lee"); // two candidates
        let pat = fee(&mut conn, "2026-2027", "Pat", "Doe"); // only an adult
        let other_year = fee(&mut conn, "2025-2026", "Alex", "Smith");

        assert_eq!(auto_link_exact(&mut conn, "2026-2027", "t@x", "now").unwrap(), 1);
        let rows = fee_match_rows(&conn, "2026-2027").unwrap();
        let link = |id: i64| rows.iter().find(|r| r.fee.annual_fee_id == id).unwrap().link.clone();
        assert_eq!(link(alex).map(|(u, m)| (u.tt_user_id, m)), Some((1, "exact".to_string())));
        assert!(link(jordan).is_none() && link(pat).is_none());
        assert_eq!(unlinked_fees(&conn, "2025-2026").unwrap()[0].annual_fee_id, other_year);
        // Running it again links nothing new.
        assert_eq!(auto_link_exact(&mut conn, "2026-2027", "t@x", "now").unwrap(), 0);
        assert_eq!(matchable_members(&conn).unwrap().len(), 3);
    }

    #[test]
    fn suggestions_are_accepted_rejected_and_not_repeated() {
        let mut conn = Connection::open_in_memory().unwrap();
        migrate(&conn).unwrap();
        members(&mut conn, vec![tt(1, "Robert", "Smith", MemberKind::Youth), tt(2, "Kate", "Jones", MemberKind::Youth)]);
        let bobby = fee(&mut conn, "2026-2027", "Bobby", "Smith");
        let katie = fee(&mut conn, "2026-2027", "Katie", "Jonse");
        let sug = |f: i64, u: i64| Suggestion { annual_fee_id: f, tt_user_id: u, confidence: "high".into(), reason: "nickname".into() };

        // Unknown member 99 and unknown fee row 999 are dropped.
        let n = store_suggestions(&mut conn, &[sug(bobby, 1), sug(katie, 2), sug(katie, 99), sug(999, 1)], "now").unwrap();
        assert_eq!(n, 2);
        let rows = fee_match_rows(&conn, "2026-2027").unwrap();
        assert!(rows.iter().all(|r| r.suggestion.is_some()));

        assert!(accept_suggestion(&conn, bobby, "t@x", "now").unwrap());
        assert!(!accept_suggestion(&conn, bobby, "t@x", "now").unwrap()); // suggestion consumed
        reject_suggestion(&conn, katie, "t@x", "now").unwrap();

        let rows = fee_match_rows(&conn, "2026-2027").unwrap();
        let b = rows.iter().find(|r| r.fee.annual_fee_id == bobby).unwrap();
        assert_eq!(b.link.as_ref().map(|(u, m)| (u.tt_user_id, m.as_str())), Some((1, "suggested")));
        let k = rows.iter().find(|r| r.fee.annual_fee_id == katie).unwrap();
        assert!(k.link.is_none() && k.suggestion.is_none());

        // The rejected pair and the already-linked row aren't suggested again.
        assert_eq!(store_suggestions(&mut conn, &[sug(katie, 2), sug(bobby, 2)], "now").unwrap(), 0);

        // Manual link, then unlink.
        assert!(link_manual(&conn, katie, 2, "t@x", "now").unwrap());
        assert!(!link_manual(&conn, katie, 99, "t@x", "now").unwrap());
        unlink(&conn, katie).unwrap();
        assert_eq!(unlinked_fees(&conn, "2026-2027").unwrap().len(), 1);
    }

    #[test]
    fn members_keep_their_active_flag_across_syncs() {
        let mut conn = Connection::open_in_memory().unwrap();
        migrate(&conn).unwrap();
        let user = |id: i64, first: &str, kind| TtUser { tt_user_id: id, first_name: first.into(), last_name: "Smith".into(), kind };
        let run = TtSyncRun {
            synced_by: "t@x".into(),
            synced_at: "2026-10-01T00:00:00Z".into(),
            start_on: "2026-08-01".into(),
            end_on: "2027-07-31".into(),
            event_types: "Campout".into(),
            users: 2,
            events: 2,
            attendees: 2,
        };
        let event = |id: i64, at: &str| TtEvent {
            tt_event_id: id,
            title: format!("Campout {id}"),
            event_type: "Campout".into(),
            activity_at: Some(at.into()),
            end_at: None,
        };
        let att = |e: i64, u: i64, attended: bool| TtAttendance {
            tt_event_id: e,
            tt_user_id: u,
            name: String::new(),
            rsvp_status: None,
            attended,
        };
        let snap = TtSnapshot {
            users: vec![user(1, "Amy", MemberKind::Youth), user(2, "Ben", MemberKind::Youth)],
            events: vec![event(10, "2026-09-12T18:00:00Z"), event(11, "2026-10-10T18:00:00Z")],
            attendance: vec![att(10, 1, true), att(11, 1, true), att(11, 2, false)],
        };
        store_tt_snapshot(&mut conn, &snap, &run).unwrap();

        let m = list_members(&conn).unwrap();
        assert_eq!(m.iter().map(|r| (r.user.first_name.as_str(), r.active, r.attended)).collect::<Vec<_>>(), [("Amy", true, 2), ("Ben", true, 0)]);
        assert_eq!(m[0].last_attended.as_deref(), Some("2026-10-10T18:00:00Z"));
        assert_eq!(m[1].last_attended, None);

        assert!(set_member_active(&conn, 2, false, "t@x", "now").unwrap());
        assert!(!set_member_active(&conn, 99, false, "t@x", "now").unwrap());
        store_tt_snapshot(&mut conn, &snap, &run).unwrap(); // re-sync keeps the flag
        let m = list_members(&conn).unwrap();
        assert!(!m[1].active);
        assert_eq!(m[1].active_set, Some(("t@x".into(), "now".into())));
        assert_eq!(inactive_member_ids(&conn).unwrap(), std::collections::HashSet::from([2]));
    }

    #[test]
    fn v6_database_with_data_migrates_to_v7() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(&format!(
            "{SCHEMA} {SCHEMA_V2} {SCHEMA_V3} {SCHEMA_V4} {SCHEMA_V5} {SCHEMA_V6} PRAGMA user_version = 6;"
        ))
        .unwrap();
        conn.execute_batch(
            "INSERT INTO tt_users (tt_user_id, first_name, last_name, member_kind, synced_at)
                 VALUES (7, 'Alex', 'Smith', 'unknown', 'then');",
        )
        .unwrap();
        migrate(&conn).unwrap();
        let v: i64 = conn.query_row("PRAGMA user_version", [], |r| r.get(0)).unwrap();
        assert_eq!(v, 7);
        assert_eq!(list_members(&conn).unwrap().len(), 1, "existing data survives");
        // The new tables accept rows, and the foreign keys are wired up.
        conn.execute_batch(
            "INSERT INTO admin_users (id, webauthn_id, email, display_name, created_at)
                 VALUES (1, 'w', 'a@x', 'A', 'now');
             INSERT INTO admin_passkeys (user_id, credential_id, passkey_json, nickname, created_at)
                 VALUES (1, 'c', '{}', 'key', 'now');
             INSERT INTO admin_recovery_failures (email, failed_at) VALUES ('a@x', 'now');",
        )
        .unwrap();
        let index: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE name = 'admin_recovery_failures_email'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(index, 1);
        migrate(&conn).unwrap();
    }

    #[test]
    fn v4_database_with_trooptrack_data_migrates_to_v5() {
        let mut conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(&format!("{SCHEMA} {SCHEMA_V2} {SCHEMA_V3} {SCHEMA_V4} PRAGMA user_version = 4;")).unwrap();
        conn.execute_batch(
            "INSERT INTO tt_users (tt_user_id, first_name, last_name, member_kind, synced_at)
                 VALUES (7, 'Alex', 'Smith', 'unknown', 'then');
             INSERT INTO tt_events (tt_event_id, title, event_type, activity_at, end_at, youth_fee, synced_at)
                 VALUES (101, 'Fall Campout', 'Campout', '2026-09-18T18:00:00-04:00', NULL, '40.0', 'then');
             INSERT INTO tt_attendance (tt_event_id, tt_user_id, name, rsvp_status, attended)
                 VALUES (101, 7, 'Alex Smith', 'yes', 1);",
        )
        .unwrap();
        migrate(&conn).unwrap();
        let v: i64 = conn.query_row("PRAGMA user_version", [], |r| r.get(0)).unwrap();
        assert_eq!(v, 7);
        let cols: Vec<String> = conn
            .prepare("SELECT name FROM pragma_table_info('tt_events')")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert!(!cols.contains(&"youth_fee".to_string()), "{cols:?}");
        let events = list_tt_events(&conn).unwrap();
        assert_eq!((events.len(), events[0].unknown_attended), (1, 1));
        let m = list_members(&conn).unwrap();
        assert_eq!((m[0].active, m[0].attended), (true, 1));
        // And the stored data still takes a fresh sync.
        let run = TtSyncRun {
            synced_by: "t@x".into(),
            synced_at: "now".into(),
            start_on: "2026-08-01".into(),
            end_on: "2027-07-31".into(),
            event_types: "Campout".into(),
            users: 1,
            events: 0,
            attendees: 0,
        };
        let users = vec![TtUser { tt_user_id: 7, first_name: "Alex".into(), last_name: "Smith".into(), kind: MemberKind::Youth }];
        store_tt_snapshot(&mut conn, &TtSnapshot { users, ..Default::default() }, &run).unwrap();
        assert_eq!(list_tt_events(&conn).unwrap()[0].youth_attended, 1);
    }

    #[test]
    fn billable_campouts_are_unpaid_youth_who_attended_in_range() {
        let mut conn = Connection::open_in_memory().unwrap();
        migrate(&conn).unwrap();
        let user = |id: i64, first: &str, kind| TtUser { tt_user_id: id, first_name: first.into(), last_name: "Smith".into(), kind };
        let event = |id: i64, at: &str| TtEvent {
            tt_event_id: id,
            title: format!("Campout {id}"),
            event_type: "Campout".into(),
            activity_at: Some(at.into()),
            end_at: None,
        };
        let att = |e: i64, u: i64, attended: bool| TtAttendance { tt_event_id: e, tt_user_id: u, name: String::new(), rsvp_status: None, attended };
        let run = TtSyncRun {
            synced_by: "t@x".into(),
            synced_at: "now".into(),
            start_on: "2025-08-01".into(),
            end_on: "2027-07-31".into(),
            event_types: "Campout".into(),
            users: 0,
            events: 0,
            attendees: 0,
        };
        let snap = TtSnapshot {
            users: vec![
                user(1, "Amy", MemberKind::Youth),  // unpaid: billable
                user(2, "Ben", MemberKind::Youth),  // paid and linked: not billable
                user(3, "Cal", MemberKind::Youth),  // fee linked but needs review: billable, flagged
                user(4, "Dad", MemberKind::Adult),  // adult: never billable
            ],
            events: vec![
                event(10, "2026-09-18T18:00:00.000-04:00"),
                event(11, "2026-10-16T18:00:00.000-04:00"),
                event(12, "2026-07-31T18:00:00.000-04:00"), // previous scouting year
            ],
            attendance: vec![
                att(10, 1, true),
                att(11, 1, true),
                att(12, 1, true),
                att(10, 2, true),
                att(11, 3, true),
                att(10, 3, false), // RSVP'd, didn't come
                att(10, 4, true),
            ],
        };
        store_tt_snapshot(&mut conn, &snap, &run).unwrap();
        let fee = |payment: &str, first: &str, status| AnnualFeeRow {
            payment_id: payment.into(),
            line_no: 0,
            status,
            review_reason: None,
            scouting_year: "2026-2027".into(),
            scout_first_name: first.into(),
            scout_last_name: "Smith".into(),
            amount_cents: 5000,
            payer_name: "P".into(),
            payer_email: "p@x".into(),
            stripe_session_id: format!("cs_{payment}"),
            stripe_payment_intent_id: None,
            paid_at: "2026-09-01T00:00:00Z".into(),
        };
        insert_fee_payment(&mut conn, None, &[fee("af_b", "Ben", FeeStatus::Paid)], "now").unwrap();
        insert_fee_payment(&mut conn, None, &[fee("af_c", "Cal", FeeStatus::NeedsReview)], "now").unwrap();
        insert_fee_payment(&mut conn, None, &[fee("af_x", "Unlinked", FeeStatus::Paid)], "now").unwrap();
        let id_of = |c: &Connection, first: &str| -> i64 {
            c.query_row("SELECT id FROM annual_fees WHERE scout_first_name = ?1", [first], |r| r.get(0)).unwrap()
        };
        let (ben, cal) = (id_of(&conn, "Ben"), id_of(&conn, "Cal"));
        assert!(link_manual(&conn, ben, 2, "t@x", "now").unwrap());
        assert!(link_manual(&conn, cal, 3, "t@x", "now").unwrap());
        assert_eq!(unlinked_paid_fee_count(&conn, "2026-2027").unwrap(), 1);

        let rows = billable_campouts(&conn, "2026-2027", "2026-08-01", "2027-07-31").unwrap();
        let got: Vec<(&str, i64, bool)> = rows.iter().map(|r| (r.scout.first_name.as_str(), r.tt_event_id, r.fee_in_review)).collect();
        assert_eq!(got, [("Amy", 10, false), ("Amy", 11, false), ("Cal", 11, true)]);

        // One invoice for both of Amy's campouts; a campout she didn't attend is skipped.
        assert_eq!(record_campout_invoice(&mut conn, 1, &[10, 11, 99], "INV-7", Some(4000), "t@x", "now").unwrap(), 2);
        assert_eq!(record_campout_invoice(&mut conn, 3, &[10], "INV-8", None, "t@x", "now").unwrap(), 0); // Cal didn't attend 10
        let rows = billable_campouts(&conn, "2026-2027", "2026-08-01", "2027-07-31").unwrap();
        assert_eq!(rows[0].invoice.as_ref().map(|i| (i.invoice_number.as_str(), i.amount_cents)), Some(("INV-7", Some(4000))));
        // Re-recording replaces the number; clearing removes it.
        record_campout_invoice(&mut conn, 1, &[11], "INV-9", Some(4000), "t@x", "later").unwrap();
        assert!(clear_campout_invoice(&conn, 1, 10).unwrap());
        assert!(!clear_campout_invoice(&conn, 1, 10).unwrap());
        let rows = billable_campouts(&conn, "2026-2027", "2026-08-01", "2027-07-31").unwrap();
        assert_eq!(
            rows.iter().map(|r| r.invoice.as_ref().map(|i| i.invoice_number.as_str())).collect::<Vec<_>>(),
            [None, Some("INV-9"), None]
        );
    }
}
