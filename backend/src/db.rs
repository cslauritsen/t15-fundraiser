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
/// Also drops TroopTrack's per-event youth fee: the campout rate comes from the catalog settings.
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

/// Version 8: QuickBooks invoice CSV export (prompts/qbo_invoice_import.prompt.md, section 8).
/// TroopTrack households and the treasurer's billing choice for scouts in several of them; the
/// QBO customer and product snapshots (keyed by exact display name, since QBO exports no id;
/// `missing_since` is the id of the first upload that lacked the row, rows are never deleted);
/// the confirmed household-to-customer link; a product per campout; export batches with their
/// stored files; and a one-row invoice number counter that can never go down, so voiding a batch
/// does not free its numbers.
const SCHEMA_V8: &str = "
ALTER TABLE tt_users ADD COLUMN email TEXT;
CREATE TABLE tt_households (
    tt_household_id  INTEGER PRIMARY KEY,
    name             TEXT NOT NULL DEFAULT '',
    line1            TEXT NOT NULL DEFAULT '',
    line2            TEXT NOT NULL DEFAULT '',
    city             TEXT NOT NULL DEFAULT '',
    state            TEXT NOT NULL DEFAULT '',
    zip_code         TEXT NOT NULL DEFAULT '',
    synced_at        TEXT NOT NULL
);
CREATE TABLE tt_household_members (
    tt_household_id  INTEGER NOT NULL REFERENCES tt_households(tt_household_id) ON DELETE CASCADE,
    tt_user_id       INTEGER NOT NULL REFERENCES tt_users(tt_user_id) ON DELETE CASCADE,
    PRIMARY KEY (tt_household_id, tt_user_id)
);
CREATE INDEX tt_household_members_user ON tt_household_members(tt_user_id);
CREATE TABLE scout_billing_household (
    tt_user_id       INTEGER PRIMARY KEY REFERENCES tt_users(tt_user_id) ON DELETE CASCADE,
    tt_household_id  INTEGER NOT NULL REFERENCES tt_households(tt_household_id) ON DELETE CASCADE,
    chosen_by        TEXT NOT NULL,
    chosen_at        TEXT NOT NULL
);
CREATE TABLE qbo_customer_uploads (
    id            INTEGER PRIMARY KEY,
    uploaded_by   TEXT NOT NULL,
    uploaded_at   TEXT NOT NULL,
    report_stamp  TEXT,
    row_count     INTEGER NOT NULL CHECK (row_count >= 0),
    sha256        TEXT NOT NULL
);
CREATE TABLE qbo_customers (
    id                INTEGER PRIMARY KEY,
    display_name      TEXT NOT NULL UNIQUE CHECK (display_name <> ''),
    emails            TEXT NOT NULL DEFAULT '',
    full_name         TEXT NOT NULL DEFAULT '',
    phone             TEXT NOT NULL DEFAULT '',
    billing_address   TEXT NOT NULL DEFAULT '',
    first_seen_upload INTEGER NOT NULL REFERENCES qbo_customer_uploads(id),
    last_seen_upload  INTEGER NOT NULL REFERENCES qbo_customer_uploads(id),
    missing_since     INTEGER REFERENCES qbo_customer_uploads(id)
);
CREATE INDEX qbo_customers_missing ON qbo_customers(missing_since);
CREATE TABLE household_customers (
    tt_household_id  INTEGER PRIMARY KEY REFERENCES tt_households(tt_household_id),
    display_name     TEXT NOT NULL CHECK (display_name <> ''),
    email_at_link    TEXT NOT NULL DEFAULT '',
    state            TEXT NOT NULL CHECK (state IN ('linked','new')),
    confirmed_by     TEXT NOT NULL,
    confirmed_at     TEXT NOT NULL,
    members_at_link  TEXT NOT NULL DEFAULT ''
);
CREATE INDEX household_customers_name ON household_customers(display_name);
CREATE TABLE qbo_product_uploads (
    id            INTEGER PRIMARY KEY,
    uploaded_by   TEXT NOT NULL,
    uploaded_at   TEXT NOT NULL,
    report_stamp  TEXT,
    row_count     INTEGER NOT NULL CHECK (row_count >= 0),
    sha256        TEXT NOT NULL
);
CREATE TABLE qbo_products (
    id                INTEGER PRIMARY KEY,
    full_name         TEXT NOT NULL UNIQUE CHECK (full_name <> ''),
    product_type      TEXT NOT NULL DEFAULT '',
    description       TEXT NOT NULL DEFAULT '',
    sales_price       TEXT,
    first_seen_upload INTEGER NOT NULL REFERENCES qbo_product_uploads(id),
    last_seen_upload  INTEGER NOT NULL REFERENCES qbo_product_uploads(id),
    missing_since     INTEGER REFERENCES qbo_product_uploads(id)
);
CREATE INDEX qbo_products_missing ON qbo_products(missing_since);
CREATE TABLE campout_products (
    tt_event_id   INTEGER PRIMARY KEY REFERENCES tt_events(tt_event_id),
    product_name  TEXT NOT NULL CHECK (product_name <> ''),
    set_by        TEXT NOT NULL,
    set_at        TEXT NOT NULL
);
CREATE TABLE qbo_export_batches (
    id             INTEGER PRIMARY KEY,
    scouting_year  TEXT NOT NULL,
    invoice_date   TEXT NOT NULL,
    created_by     TEXT NOT NULL,
    created_at     TEXT NOT NULL,
    voided_by      TEXT,
    voided_at      TEXT,
    CHECK ((voided_by IS NULL) = (voided_at IS NULL))
);
CREATE TABLE qbo_export_files (
    batch_id       INTEGER NOT NULL REFERENCES qbo_export_batches(id),
    seq            INTEGER NOT NULL CHECK (seq >= 1),
    kind           TEXT NOT NULL CHECK (kind IN ('existing','new')),
    filename       TEXT NOT NULL,
    body           TEXT NOT NULL,
    invoice_count  INTEGER NOT NULL CHECK (invoice_count >= 0),
    total_cents    INTEGER NOT NULL CHECK (total_cents >= 0),
    PRIMARY KEY (batch_id, seq)
);
ALTER TABLE campout_invoices ADD COLUMN qbo_batch_id INTEGER REFERENCES qbo_export_batches(id);
ALTER TABLE campout_invoices ADD COLUMN qbo_customer TEXT;
ALTER TABLE campout_invoices ADD COLUMN qbo_product TEXT;
CREATE INDEX campout_invoices_batch ON campout_invoices(qbo_batch_id);
CREATE TABLE invoice_counter (
    id           INTEGER PRIMARY KEY CHECK (id = 1),
    last_number  INTEGER NOT NULL CHECK (last_number >= 0)
);
INSERT INTO invoice_counter (id, last_number) VALUES (1, 0);
CREATE TRIGGER invoice_counter_never_decreases BEFORE UPDATE ON invoice_counter
WHEN NEW.last_number < OLD.last_number
BEGIN SELECT RAISE(ABORT, 'invoice counter cannot decrease'); END;
CREATE TRIGGER invoice_counter_keep_row BEFORE DELETE ON invoice_counter
BEGIN SELECT RAISE(ABORT, 'invoice counter row cannot be deleted'); END;
";

/// Version 9: campouts the treasurer marked unbillable, and per-campout surcharges. A surcharge
/// is a flat extra charge for every scout who attended one campout, billed as its own invoice line
/// whether or not the scout paid the annual fee; `surcharge_invoices` records what was billed.
const SCHEMA_V9: &str = "
CREATE TABLE campout_unbillable (
    tt_event_id  INTEGER PRIMARY KEY REFERENCES tt_events(tt_event_id),
    reason       TEXT NOT NULL DEFAULT '',
    set_by       TEXT NOT NULL,
    set_at       TEXT NOT NULL
);
CREATE TABLE campout_surcharges (
    id            INTEGER PRIMARY KEY,
    tt_event_id   INTEGER NOT NULL REFERENCES tt_events(tt_event_id),
    label         TEXT NOT NULL CHECK (label <> ''),
    amount_cents  INTEGER NOT NULL CHECK (amount_cents > 0),
    created_by    TEXT NOT NULL,
    created_at    TEXT NOT NULL
);
CREATE INDEX campout_surcharges_event ON campout_surcharges(tt_event_id);
CREATE TABLE surcharge_invoices (
    surcharge_id    INTEGER NOT NULL REFERENCES campout_surcharges(id),
    tt_user_id      INTEGER NOT NULL,
    invoice_number  TEXT NOT NULL,
    amount_cents    INTEGER NOT NULL,
    recorded_by     TEXT NOT NULL,
    recorded_at     TEXT NOT NULL,
    qbo_batch_id    INTEGER REFERENCES qbo_export_batches(id),
    qbo_customer    TEXT,
    qbo_product     TEXT,
    PRIMARY KEY (surcharge_id, tt_user_id)
);
CREATE INDEX surcharge_invoices_batch ON surcharge_invoices(qbo_batch_id);
";

/// Each admin's TroopTrack user token, encrypted (see `tt_token`), until `expires_at`.
const SCHEMA_V10: &str = "
CREATE TABLE tt_tokens (
    admin_user_id INTEGER PRIMARY KEY REFERENCES admin_users(id),
    tt_username   TEXT NOT NULL,
    nonce         BLOB NOT NULL,
    ciphertext    BLOB NOT NULL,
    created_at    TEXT NOT NULL,
    expires_at    TEXT NOT NULL
);
";

/// The catalog, moved out of catalog.yaml (see `catalog_store`): shop-wide settings as one JSON
/// row, the items in display order, and product images uploaded at /admin/catalog.
const SCHEMA_V11: &str = "
CREATE TABLE catalog_settings (
    id         INTEGER PRIMARY KEY CHECK (id = 1),
    json       TEXT NOT NULL,
    updated_at TEXT NOT NULL,
    updated_by TEXT NOT NULL
);
CREATE TABLE catalog_items (
    id          TEXT PRIMARY KEY,
    position    INTEGER NOT NULL,
    name        TEXT NOT NULL,
    description TEXT NOT NULL,
    price_cents INTEGER NOT NULL,
    fulfillment TEXT NOT NULL,
    max_qty     INTEGER NOT NULL,
    image       TEXT NOT NULL,
    image_alt   TEXT NOT NULL,
    not_before  TEXT,
    not_after   TEXT
);
CREATE TABLE catalog_images (
    name         TEXT PRIMARY KEY,
    content_type TEXT NOT NULL,
    bytes        BLOB NOT NULL,
    uploaded_at  TEXT NOT NULL,
    uploaded_by  TEXT NOT NULL
);
";

/// Admin roles (see `auth::roles`): a comma-separated list on each admin and on each invitation.
/// Admins who predate roles get none and are given theirs with the `set-roles` command.
const SCHEMA_V12: &str = "
ALTER TABLE admin_users ADD COLUMN roles TEXT NOT NULL DEFAULT '';
ALTER TABLE admin_invitations ADD COLUMN roles TEXT NOT NULL DEFAULT '';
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
    if version < 8 {
        conn.execute_batch(&format!("BEGIN; {SCHEMA_V8} PRAGMA user_version = 8; COMMIT;"))?;
    }
    if version < 9 {
        conn.execute_batch(&format!("BEGIN; {SCHEMA_V9} PRAGMA user_version = 9; COMMIT;"))?;
    }
    if version < 10 {
        conn.execute_batch(&format!("BEGIN; {SCHEMA_V10} PRAGMA user_version = 10; COMMIT;"))?;
    }
    if version < 11 {
        conn.execute_batch(&format!("BEGIN; {SCHEMA_V11} PRAGMA user_version = 11; COMMIT;"))?;
    }
    if version < 12 {
        conn.execute_batch(&format!("BEGIN; {SCHEMA_V12} PRAGMA user_version = 12; COMMIT;"))?;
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
    /// The QBO export batch that generated this invoice number; None when recorded by hand.
    pub qbo_batch_id: Option<i64>,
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
                i.invoice_number, i.amount_cents, i.recorded_by, i.recorded_at, i.qbo_batch_id
         FROM tt_attendance a
         JOIN tt_users u ON u.tt_user_id = a.tt_user_id AND u.member_kind = 'youth'
         JOIN tt_events e ON e.tt_event_id = a.tt_event_id
         LEFT JOIN campout_invoices i ON i.tt_event_id = a.tt_event_id AND i.tt_user_id = a.tt_user_id
         WHERE a.attended = 1
           AND substr(e.activity_at, 1, 10) BETWEEN ?2 AND ?3
           AND NOT EXISTS(SELECT 1 FROM campout_unbillable ub WHERE ub.tt_event_id = e.tt_event_id)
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
                qbo_batch_id: r.get(13)?,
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
                 amount_cents = excluded.amount_cents, recorded_by = excluded.recorded_by, recorded_at = excluded.recorded_at,
                 qbo_batch_id = NULL, qbo_customer = NULL, qbo_product = NULL",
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

// ---- Unbillable campouts and surcharges -------------------------------------------------------------

/// A synced event a youth attended in a scouting year, with the treasurer's flags.
#[derive(Debug, Clone, PartialEq)]
pub struct YearCampout {
    pub tt_event_id: i64,
    pub title: String,
    pub activity_at: Option<String>,
    /// Set when the treasurer marked the event unbillable (the reason may be empty).
    pub unbillable: Option<String>,
    pub attendees: i64,
    /// Fee or surcharge invoice rows exist for it.
    pub has_invoices: bool,
}

/// Events dated `start_on`..=`end_on` that at least one youth member attended, by date.
pub fn year_campouts(conn: &Connection, start_on: &str, end_on: &str) -> rusqlite::Result<Vec<YearCampout>> {
    conn.prepare(
        "SELECT e.tt_event_id, e.title, e.activity_at, ub.reason,
                (SELECT COUNT(*) FROM tt_attendance a JOIN tt_users u ON u.tt_user_id = a.tt_user_id AND u.member_kind = 'youth'
                  WHERE a.tt_event_id = e.tt_event_id AND a.attended = 1),
                EXISTS(SELECT 1 FROM campout_invoices i WHERE i.tt_event_id = e.tt_event_id)
                 OR EXISTS(SELECT 1 FROM surcharge_invoices si JOIN campout_surcharges s ON s.id = si.surcharge_id
                            WHERE s.tt_event_id = e.tt_event_id)
         FROM tt_events e LEFT JOIN campout_unbillable ub ON ub.tt_event_id = e.tt_event_id
         WHERE substr(e.activity_at, 1, 10) BETWEEN ?1 AND ?2
           AND EXISTS(SELECT 1 FROM tt_attendance a JOIN tt_users u ON u.tt_user_id = a.tt_user_id AND u.member_kind = 'youth'
                       WHERE a.tt_event_id = e.tt_event_id AND a.attended = 1)
         ORDER BY e.activity_at, e.tt_event_id",
    )?
    .query_map(params![start_on, end_on], |r| {
        Ok(YearCampout {
            tt_event_id: r.get(0)?,
            title: r.get(1)?,
            activity_at: r.get(2)?,
            unbillable: r.get(3)?,
            attendees: r.get(4)?,
            has_invoices: r.get(5)?,
        })
    })?
    .collect()
}

/// Mark an event unbillable (replacing any earlier reason). False if the event does not exist or
/// already has invoice rows: void the batch first.
pub fn set_campout_unbillable(conn: &Connection, tt_event_id: i64, reason: &str, by: &str, now: &str) -> rusqlite::Result<bool> {
    let blocked: bool = conn.query_row(
        "SELECT NOT EXISTS(SELECT 1 FROM tt_events WHERE tt_event_id = ?1)
             OR EXISTS(SELECT 1 FROM campout_invoices WHERE tt_event_id = ?1)
             OR EXISTS(SELECT 1 FROM surcharge_invoices si JOIN campout_surcharges s ON s.id = si.surcharge_id WHERE s.tt_event_id = ?1)",
        [tt_event_id],
        |r| r.get(0),
    )?;
    if blocked {
        return Ok(false);
    }
    conn.execute(
        "INSERT INTO campout_unbillable (tt_event_id, reason, set_by, set_at) VALUES (?1, ?2, ?3, ?4)
         ON CONFLICT (tt_event_id) DO UPDATE SET reason = excluded.reason, set_by = excluded.set_by, set_at = excluded.set_at",
        params![tt_event_id, reason, by, now],
    )?;
    Ok(true)
}

/// Make an event billable again. False if it was not marked.
pub fn clear_campout_unbillable(conn: &Connection, tt_event_id: i64) -> rusqlite::Result<bool> {
    Ok(conn.execute("DELETE FROM campout_unbillable WHERE tt_event_id = ?1", [tt_event_id])? == 1)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Surcharge {
    pub id: i64,
    pub tt_event_id: i64,
    pub label: String,
    pub amount_cents: i64,
    pub created_by: String,
    /// Scouts already invoiced for it.
    pub billed: i64,
}

pub fn list_surcharges(conn: &Connection) -> rusqlite::Result<Vec<Surcharge>> {
    conn.prepare(
        "SELECT s.id, s.tt_event_id, s.label, s.amount_cents, s.created_by,
                (SELECT COUNT(*) FROM surcharge_invoices si WHERE si.surcharge_id = s.id)
         FROM campout_surcharges s ORDER BY s.tt_event_id, s.id",
    )?
    .query_map([], |r| {
        Ok(Surcharge { id: r.get(0)?, tt_event_id: r.get(1)?, label: r.get(2)?, amount_cents: r.get(3)?, created_by: r.get(4)?, billed: r.get(5)? })
    })?
    .collect()
}

/// Add a surcharge to an event. Errors on an unknown event, an empty label or a non-positive amount.
pub fn add_surcharge(conn: &Connection, tt_event_id: i64, label: &str, amount_cents: i64, by: &str, now: &str) -> rusqlite::Result<i64> {
    conn.execute(
        "INSERT INTO campout_surcharges (tt_event_id, label, amount_cents, created_by, created_at) VALUES (?1, ?2, ?3, ?4, ?5)",
        params![tt_event_id, label, amount_cents, by, now],
    )?;
    Ok(conn.last_insert_rowid())
}

/// Delete a surcharge nobody has been invoiced for. False if it is missing or already billed.
pub fn delete_surcharge(conn: &Connection, id: i64) -> rusqlite::Result<bool> {
    Ok(conn.execute(
        "DELETE FROM campout_surcharges WHERE id = ?1 AND NOT EXISTS(SELECT 1 FROM surcharge_invoices WHERE surcharge_id = ?1)",
        [id],
    )? == 1)
}

/// One scout owing one surcharge, whether or not they paid the annual fee.
#[derive(Debug, Clone, PartialEq)]
pub struct DueSurcharge {
    pub scout: TtUser,
    pub active: bool,
    pub fee_in_review: bool,
    pub surcharge_id: i64,
    pub label: String,
    pub amount_cents: i64,
    pub tt_event_id: i64,
    pub title: String,
    pub activity_at: Option<String>,
}

/// Surcharges of events dated `start_on`..=`end_on` owed by youth who attended and are not yet
/// invoiced for them. Unbillable events owe nothing.
pub fn due_surcharges(conn: &Connection, year: &str, start_on: &str, end_on: &str) -> rusqlite::Result<Vec<DueSurcharge>> {
    conn.prepare(
        "SELECT u.tt_user_id, u.first_name, u.last_name, u.member_kind, u.active,
                EXISTS(SELECT 1 FROM scout_links l JOIN annual_fees f ON f.id = l.annual_fee_id
                       WHERE l.tt_user_id = u.tt_user_id AND f.scouting_year = ?1 AND f.status = 'needs_review'),
                s.id, s.label, s.amount_cents, e.tt_event_id, e.title, e.activity_at
         FROM campout_surcharges s
         JOIN tt_events e ON e.tt_event_id = s.tt_event_id
         JOIN tt_attendance a ON a.tt_event_id = e.tt_event_id AND a.attended = 1
         JOIN tt_users u ON u.tt_user_id = a.tt_user_id AND u.member_kind = 'youth'
         WHERE substr(e.activity_at, 1, 10) BETWEEN ?2 AND ?3
           AND NOT EXISTS(SELECT 1 FROM campout_unbillable ub WHERE ub.tt_event_id = e.tt_event_id)
           AND NOT EXISTS(SELECT 1 FROM surcharge_invoices si WHERE si.surcharge_id = s.id AND si.tt_user_id = u.tt_user_id)
         ORDER BY u.last_name COLLATE NOCASE, u.first_name COLLATE NOCASE, u.tt_user_id, e.activity_at, e.tt_event_id, s.id",
    )?
    .query_map(params![year, start_on, end_on], |r| {
        Ok(DueSurcharge {
            scout: row_to_user(r, 0)?,
            active: r.get(4)?,
            fee_in_review: r.get(5)?,
            surcharge_id: r.get(6)?,
            label: r.get(7)?,
            amount_cents: r.get(8)?,
            tt_event_id: r.get(9)?,
            title: r.get(10)?,
            activity_at: r.get(11)?,
        })
    })?
    .collect()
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

// ---------------------------------------------------------------------------------------------
// QuickBooks invoice export (prompts/qbo_invoice_import.prompt.md)
// ---------------------------------------------------------------------------------------------

/// A TroopTrack household as the sync sees it. Address fields are often empty strings.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TtHousehold {
    pub tt_household_id: i64,
    pub name: String,
    pub line1: String,
    pub line2: String,
    pub city: String,
    pub state: String,
    pub zip_code: String,
}

/// What `replace_household_memberships` changed beyond the memberships themselves.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MembershipUpdate {
    /// The scout's billing-household choice pointed at a household they are no longer in, so it
    /// was removed (the caller flags this to the treasurer).
    pub cleared_billing_choice: bool,
}

/// Set the TroopTrack email shown as matching evidence (None clears it). False if no such user.
pub fn set_tt_user_email(conn: &Connection, tt_user_id: i64, email: Option<&str>) -> rusqlite::Result<bool> {
    Ok(conn.execute("UPDATE tt_users SET email = ?2 WHERE tt_user_id = ?1", params![tt_user_id, email])? == 1)
}

/// Replace one user's household memberships with `households` (their full current list, empty
/// for none), upserting each household's name and address. Call it only for users whose detail
/// was fetched successfully, so a failed fetch keeps the old memberships. Households left with
/// no members stay in the table. A billing choice for a household the user has left is removed.
/// The user must already exist in `tt_users`.
pub fn replace_household_memberships(
    conn: &mut Connection,
    tt_user_id: i64,
    households: &[TtHousehold],
    now: &str,
) -> rusqlite::Result<MembershipUpdate> {
    let tx = conn.transaction()?;
    tx.execute("DELETE FROM tt_household_members WHERE tt_user_id = ?1", [tt_user_id])?;
    for h in households {
        tx.execute(
            "INSERT INTO tt_households (tt_household_id, name, line1, line2, city, state, zip_code, synced_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
             ON CONFLICT (tt_household_id) DO UPDATE SET name = excluded.name, line1 = excluded.line1,
                 line2 = excluded.line2, city = excluded.city, state = excluded.state,
                 zip_code = excluded.zip_code, synced_at = excluded.synced_at",
            params![h.tt_household_id, h.name, h.line1, h.line2, h.city, h.state, h.zip_code, now],
        )?;
        tx.execute(
            "INSERT OR IGNORE INTO tt_household_members (tt_household_id, tt_user_id) VALUES (?1, ?2)",
            params![h.tt_household_id, tt_user_id],
        )?;
    }
    let cleared = tx.execute(
        "DELETE FROM scout_billing_household WHERE tt_user_id = ?1
           AND tt_household_id NOT IN (SELECT tt_household_id FROM tt_household_members WHERE tt_user_id = ?1)",
        [tt_user_id],
    )? > 0;
    tx.commit()?;
    Ok(MembershipUpdate { cleared_billing_choice: cleared })
}

/// A household's stored record and the ids of its members, by id.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HouseholdMembers {
    pub household: TtHousehold,
    pub member_ids: Vec<i64>,
}

/// Every stored household with its member ids, by household id.
pub fn list_households(conn: &Connection) -> rusqlite::Result<Vec<HouseholdMembers>> {
    let mut out: Vec<HouseholdMembers> = conn
        .prepare("SELECT tt_household_id, name, line1, line2, city, state, zip_code FROM tt_households ORDER BY tt_household_id")?
        .query_map([], |r| {
            Ok(HouseholdMembers {
                household: TtHousehold {
                    tt_household_id: r.get(0)?,
                    name: r.get(1)?,
                    line1: r.get(2)?,
                    line2: r.get(3)?,
                    city: r.get(4)?,
                    state: r.get(5)?,
                    zip_code: r.get(6)?,
                },
                member_ids: Vec::new(),
            })
        })?
        .collect::<rusqlite::Result<_>>()?;
    let mut stmt = conn.prepare("SELECT tt_household_id, tt_user_id FROM tt_household_members ORDER BY tt_household_id, tt_user_id")?;
    let pairs = stmt.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)))?.collect::<rusqlite::Result<Vec<_>>>()?;
    for (hid, uid) in pairs {
        if let Some(h) = out.iter_mut().find(|h| h.household.tt_household_id == hid) {
            h.member_ids.push(uid);
        }
    }
    Ok(out)
}

/// The household ids a user belongs to, ascending.
pub fn household_ids_of_user(conn: &Connection, tt_user_id: i64) -> rusqlite::Result<Vec<i64>> {
    conn.prepare("SELECT tt_household_id FROM tt_household_members WHERE tt_user_id = ?1 ORDER BY tt_household_id")?
        .query_map([tt_user_id], |r| r.get(0))?
        .collect()
}

/// The treasurer's choice of which household bills a scout who is in several.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BillingChoice {
    pub tt_user_id: i64,
    pub tt_household_id: i64,
    pub chosen_by: String,
    pub chosen_at: String,
}

pub fn get_billing_household(conn: &Connection, tt_user_id: i64) -> rusqlite::Result<Option<BillingChoice>> {
    conn.query_row(
        "SELECT tt_user_id, tt_household_id, chosen_by, chosen_at FROM scout_billing_household WHERE tt_user_id = ?1",
        [tt_user_id],
        |r| Ok(BillingChoice { tt_user_id: r.get(0)?, tt_household_id: r.get(1)?, chosen_by: r.get(2)?, chosen_at: r.get(3)? }),
    )
    .optional()
}

/// Choose the billing household for a scout. Only a household the scout is a member of is
/// accepted; false (nothing stored) otherwise.
pub fn set_billing_household(conn: &Connection, tt_user_id: i64, tt_household_id: i64, by: &str, now: &str) -> rusqlite::Result<bool> {
    Ok(conn.execute(
        "INSERT INTO scout_billing_household (tt_user_id, tt_household_id, chosen_by, chosen_at)
         SELECT ?1, ?2, ?3, ?4
         WHERE EXISTS(SELECT 1 FROM tt_household_members WHERE tt_user_id = ?1 AND tt_household_id = ?2)
         ON CONFLICT (tt_user_id) DO UPDATE SET tt_household_id = excluded.tt_household_id,
             chosen_by = excluded.chosen_by, chosen_at = excluded.chosen_at",
        params![tt_user_id, tt_household_id, by, now],
    )? == 1)
}

pub fn clear_billing_household(conn: &Connection, tt_user_id: i64) -> rusqlite::Result<bool> {
    Ok(conn.execute("DELETE FROM scout_billing_household WHERE tt_user_id = ?1", [tt_user_id])? == 1)
}

/// Issue `count` consecutive invoice numbers (prefix plus sequence) in one transaction. The
/// counter holds the highest number ever issued and never decreases, so numbers of voided
/// batches are not reused. The first number ever issued is `first_number`; later, one more than
/// the highest issued (a larger `first_number` configured later does jump ahead). Callers that
/// must issue numbers inside a larger transaction should do so on a `Transaction` and call
/// [`issue_invoice_numbers`].
pub fn next_invoice_numbers(conn: &mut Connection, count: u32, prefix: &str, first_number: i64) -> rusqlite::Result<Vec<String>> {
    let tx = conn.transaction()?;
    let numbers = issue_invoice_numbers(&tx, count, prefix, first_number)?;
    tx.commit()?;
    Ok(numbers)
}

/// [`next_invoice_numbers`] without its own transaction: atomic only as part of the caller's.
pub fn issue_invoice_numbers(conn: &Connection, count: u32, prefix: &str, first_number: i64) -> rusqlite::Result<Vec<String>> {
    if count == 0 {
        return Ok(Vec::new());
    }
    let last: i64 = conn.query_row("SELECT last_number FROM invoice_counter WHERE id = 1", [], |r| r.get(0))?;
    let mut n = (last + 1).max(first_number.max(1));
    // Skip numbers the treasurer already recorded by hand (they exist in QuickBooks too). The
    // counter moves past skipped values, so they are never offered again either.
    let mut taken = conn.prepare(
        "SELECT 1 FROM campout_invoices WHERE invoice_number = ?1 COLLATE NOCASE
         UNION ALL SELECT 1 FROM surcharge_invoices WHERE invoice_number = ?1 COLLATE NOCASE",
    )?;
    let mut numbers = Vec::with_capacity(count as usize);
    while numbers.len() < count as usize {
        let candidate = format!("{prefix}{n}");
        if !taken.exists([&candidate])? {
            numbers.push(candidate);
        }
        n += 1;
    }
    drop(taken);
    conn.execute("UPDATE invoice_counter SET last_number = ?1 WHERE id = 1", [n - 1])?;
    Ok(numbers)
}

/// How a household's billing customer was settled.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LinkState {
    /// The treasurer confirmed an existing QBO customer.
    Linked,
    /// The treasurer chose to have QBO create a customer with this display name.
    New,
}

impl LinkState {
    pub fn as_str(self) -> &'static str {
        match self {
            LinkState::Linked => "linked",
            LinkState::New => "new",
        }
    }

    fn parse(s: &str) -> Self {
        if s == "new" { LinkState::New } else { LinkState::Linked }
    }
}

/// The confirmed customer for a household. "Broken" (linked customer missing from the latest
/// snapshot) is derived by comparing with `qbo_customers`, not stored.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HouseholdCustomer {
    pub tt_household_id: i64,
    /// The QBO display name, verbatim.
    pub display_name: String,
    /// The customer's email cell when linked: the secondary key for rename detection.
    pub email_at_link: String,
    pub state: LinkState,
    pub confirmed_by: String,
    pub confirmed_at: String,
    /// The household's member ids at confirmation, ascending and comma-separated.
    pub members_at_link: String,
}

fn row_to_household_customer(r: &rusqlite::Row) -> rusqlite::Result<HouseholdCustomer> {
    Ok(HouseholdCustomer {
        tt_household_id: r.get(0)?,
        display_name: r.get(1)?,
        email_at_link: r.get(2)?,
        state: LinkState::parse(&r.get::<_, String>(3)?),
        confirmed_by: r.get(4)?,
        confirmed_at: r.get(5)?,
        members_at_link: r.get(6)?,
    })
}

const HOUSEHOLD_CUSTOMER_COLS: &str =
    "tt_household_id, display_name, email_at_link, state, confirmed_by, confirmed_at, members_at_link";

pub fn get_household_customer(conn: &Connection, tt_household_id: i64) -> rusqlite::Result<Option<HouseholdCustomer>> {
    conn.query_row(
        &format!("SELECT {HOUSEHOLD_CUSTOMER_COLS} FROM household_customers WHERE tt_household_id = ?1"),
        [tt_household_id],
        row_to_household_customer,
    )
    .optional()
}

pub fn list_household_customers(conn: &Connection) -> rusqlite::Result<Vec<HouseholdCustomer>> {
    conn.prepare(&format!("SELECT {HOUSEHOLD_CUSTOMER_COLS} FROM household_customers ORDER BY tt_household_id"))?
        .query_map([], row_to_household_customer)?
        .collect()
}

/// Store (replace) a household's customer. The household must exist in `tt_households`.
pub fn set_household_customer(conn: &Connection, c: &HouseholdCustomer) -> rusqlite::Result<()> {
    conn.execute(
        "INSERT INTO household_customers
             (tt_household_id, display_name, email_at_link, state, confirmed_by, confirmed_at, members_at_link)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
         ON CONFLICT (tt_household_id) DO UPDATE SET display_name = excluded.display_name,
             email_at_link = excluded.email_at_link, state = excluded.state, confirmed_by = excluded.confirmed_by,
             confirmed_at = excluded.confirmed_at, members_at_link = excluded.members_at_link",
        params![c.tt_household_id, c.display_name, c.email_at_link, c.state.as_str(), c.confirmed_by, c.confirmed_at, c.members_at_link],
    )?;
    Ok(())
}

/// Remove a household's customer (unlink). False if it had none. Exported invoices are untouched.
pub fn clear_household_customer(conn: &Connection, tt_household_id: i64) -> rusqlite::Result<bool> {
    Ok(conn.execute("DELETE FROM household_customers WHERE tt_household_id = ?1", [tt_household_id])? == 1)
}

/// The households whose customer has exactly this display name.
pub fn households_with_customer(conn: &Connection, display_name: &str) -> rusqlite::Result<Vec<i64>> {
    conn.prepare("SELECT tt_household_id FROM household_customers WHERE display_name = ?1 ORDER BY tt_household_id")?
        .query_map([display_name], |r| r.get(0))?
        .collect()
}

/// A household's billing-customer status (plan section 6).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LinkStatus {
    Unlinked,
    /// Confirmed customer, present in the latest snapshot.
    Linked,
    /// The treasurer chose to have QBO create a customer; not seen in a snapshot yet.
    New,
    /// Linked, but the customer is missing from the latest snapshot or no longer exists.
    Broken,
}

impl LinkStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            LinkStatus::Unlinked => "unlinked",
            LinkStatus::Linked => "linked",
            LinkStatus::New => "new",
            LinkStatus::Broken => "broken",
        }
    }
}

/// Status from the stored link and the snapshot row with the link's display name (if any).
pub fn link_status(link: Option<&HouseholdCustomer>, customer: Option<&QboCustomer>) -> LinkStatus {
    match link {
        None => LinkStatus::Unlinked,
        Some(l) if l.state == LinkState::New => LinkStatus::New,
        Some(_) => match customer {
            Some(c) if c.missing_since.is_none() => LinkStatus::Linked,
            _ => LinkStatus::Broken,
        },
    }
}

/// Whether the invoice import should find the customer already in QBO or create it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CustomerKind {
    /// Goes in the "existing customers" file.
    Existing,
    /// Goes in the separate "add new customers" file.
    New,
}

/// Why a household can't be exported.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NotExportable {
    /// No customer decision yet (or the household is unknown).
    Unlinked,
    /// Linked customer is missing from the latest snapshot (or there is no snapshot).
    Broken,
}

/// The one question the export asks: under which customer name, and of which kind, is this
/// household billed? A `New` household whose exact name is already present in the latest
/// snapshot (the upload hook should have promoted it) is reported as `Existing`, so a duplicate
/// customer can't be created. A "membership changed" flag does not block export.
pub fn exportable_customer(
    conn: &Connection,
    tt_household_id: i64,
) -> rusqlite::Result<Result<(String, CustomerKind), NotExportable>> {
    let Some(link) = get_household_customer(conn, tt_household_id)? else {
        return Ok(Err(NotExportable::Unlinked));
    };
    let customer = get_qbo_customer(conn, &link.display_name)?;
    let present = customer.as_ref().is_some_and(|c| c.missing_since.is_none());
    Ok(match (link_status(Some(&link), customer.as_ref()), present) {
        (LinkStatus::Linked, _) | (LinkStatus::New, true) => Ok((link.display_name, CustomerKind::Existing)),
        (LinkStatus::New, false) => Ok((link.display_name, CustomerKind::New)),
        _ => Err(NotExportable::Broken),
    })
}

/// The one automatic link transition: households in state `new` whose exact display name now
/// appears in the latest snapshot become `linked` (confirmed_by/at and members_at_link are kept;
/// `email_at_link` takes the customer's email cell). Returns the household ids promoted.
pub fn promote_new_households(conn: &Connection) -> rusqlite::Result<Vec<i64>> {
    let ids: Vec<(i64, String)> = conn
        .prepare(
            "SELECT h.tt_household_id, c.emails FROM household_customers h
             JOIN qbo_customers c ON c.display_name = h.display_name AND c.missing_since IS NULL
             WHERE h.state = 'new' ORDER BY h.tt_household_id",
        )?
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?;
    for (id, emails) in &ids {
        conn.execute(
            "UPDATE household_customers SET state = 'linked', email_at_link = ?2 WHERE tt_household_id = ?1",
            params![id, emails],
        )?;
    }
    Ok(ids.into_iter().map(|(id, _)| id).collect())
}

/// TroopTrack email per user id, for users that have a non-empty one.
pub fn tt_user_emails(conn: &Connection) -> rusqlite::Result<std::collections::HashMap<i64, String>> {
    conn.prepare("SELECT tt_user_id, email FROM tt_users WHERE email IS NOT NULL AND TRIM(email) <> ''")?
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect()
}

/// The product the treasurer picked for a campout.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CampoutProduct {
    pub tt_event_id: i64,
    /// The QBO product name, verbatim.
    pub product_name: String,
    pub set_by: String,
    pub set_at: String,
}

pub fn get_campout_product(conn: &Connection, tt_event_id: i64) -> rusqlite::Result<Option<CampoutProduct>> {
    conn.query_row(
        "SELECT tt_event_id, product_name, set_by, set_at FROM campout_products WHERE tt_event_id = ?1",
        [tt_event_id],
        |r| Ok(CampoutProduct { tt_event_id: r.get(0)?, product_name: r.get(1)?, set_by: r.get(2)?, set_at: r.get(3)? }),
    )
    .optional()
}

pub fn list_campout_products(conn: &Connection) -> rusqlite::Result<Vec<CampoutProduct>> {
    conn.prepare("SELECT tt_event_id, product_name, set_by, set_at FROM campout_products ORDER BY tt_event_id")?
        .query_map([], |r| Ok(CampoutProduct { tt_event_id: r.get(0)?, product_name: r.get(1)?, set_by: r.get(2)?, set_at: r.get(3)? }))?
        .collect()
}

/// Set (replace) a campout's product. The event must exist in `tt_events`.
pub fn set_campout_product(conn: &Connection, tt_event_id: i64, product_name: &str, by: &str, now: &str) -> rusqlite::Result<()> {
    conn.execute(
        "INSERT INTO campout_products (tt_event_id, product_name, set_by, set_at) VALUES (?1, ?2, ?3, ?4)
         ON CONFLICT (tt_event_id) DO UPDATE SET product_name = excluded.product_name,
             set_by = excluded.set_by, set_at = excluded.set_at",
        params![tt_event_id, product_name, by, now],
    )?;
    Ok(())
}

pub fn clear_campout_product(conn: &Connection, tt_event_id: i64) -> rusqlite::Result<bool> {
    Ok(conn.execute("DELETE FROM campout_products WHERE tt_event_id = ?1", [tt_event_id])? == 1)
}

/// The record of one snapshot upload (customers or products). `sha256` is of the uploaded file;
/// the file itself is never stored.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UploadRecord {
    pub uploaded_by: String,
    pub uploaded_at: String,
    /// The report's own timestamp footer, when it has one.
    pub report_stamp: Option<String>,
    pub sha256: String,
}

/// A stored upload with its id and the number of rows it held.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredUpload {
    pub id: i64,
    pub record: UploadRecord,
    pub row_count: i64,
}

fn latest_upload(conn: &Connection, table: &str) -> rusqlite::Result<Option<StoredUpload>> {
    conn.query_row(
        &format!("SELECT id, uploaded_by, uploaded_at, report_stamp, sha256, row_count FROM {table} ORDER BY id DESC LIMIT 1"),
        [],
        |r| {
            Ok(StoredUpload {
                id: r.get(0)?,
                record: UploadRecord { uploaded_by: r.get(1)?, uploaded_at: r.get(2)?, report_stamp: r.get(3)?, sha256: r.get(4)? },
                row_count: r.get(5)?,
            })
        },
    )
    .optional()
}

fn insert_upload(tx: &rusqlite::Transaction, table: &str, up: &UploadRecord, row_count: usize) -> rusqlite::Result<i64> {
    tx.execute(
        &format!("INSERT INTO {table} (uploaded_by, uploaded_at, report_stamp, row_count, sha256) VALUES (?1, ?2, ?3, ?4, ?5)"),
        params![up.uploaded_by, up.uploaded_at, up.report_stamp, row_count as i64, up.sha256],
    )?;
    Ok(tx.last_insert_rowid())
}

/// Mark rows of `table` that the upload did not contain as missing and return their ids.
/// Rows already missing keep their original `missing_since`.
fn mark_unseen_missing(tx: &rusqlite::Transaction, table: &str, upload_id: i64) -> rusqlite::Result<Vec<i64>> {
    let ids: Vec<i64> = tx
        .prepare(&format!("SELECT id FROM {table} WHERE last_seen_upload <> ?1 AND missing_since IS NULL ORDER BY id"))?
        .query_map([upload_id], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    tx.execute(
        &format!("UPDATE {table} SET missing_since = ?1 WHERE last_seen_upload <> ?1 AND missing_since IS NULL"),
        [upload_id],
    )?;
    Ok(ids)
}

/// What an upload changed. `gone` rows were present before and absent now (now marked missing);
/// `returned` rows were missing and are present again; `added` rows are new names.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SnapshotDiff<T> {
    pub upload_id: i64,
    pub added: Vec<T>,
    pub gone: Vec<T>,
    pub returned: Vec<T>,
}

/// One row of a parsed QBO customer export.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QboCustomerRow {
    /// Verbatim; the only key QBO gives us.
    pub display_name: String,
    /// The email cell as exported (may hold several comma-separated addresses).
    pub emails: String,
    pub full_name: String,
    pub phone: String,
    pub billing_address: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QboCustomer {
    pub id: i64,
    pub display_name: String,
    pub emails: String,
    pub full_name: String,
    pub phone: String,
    pub billing_address: String,
    pub first_seen_upload: i64,
    pub last_seen_upload: i64,
    /// Id of the first upload that lacked this customer; None while present.
    pub missing_since: Option<i64>,
}

const QBO_CUSTOMER_COLS: &str =
    "id, display_name, emails, full_name, phone, billing_address, first_seen_upload, last_seen_upload, missing_since";

fn row_to_qbo_customer(r: &rusqlite::Row) -> rusqlite::Result<QboCustomer> {
    Ok(QboCustomer {
        id: r.get(0)?,
        display_name: r.get(1)?,
        emails: r.get(2)?,
        full_name: r.get(3)?,
        phone: r.get(4)?,
        billing_address: r.get(5)?,
        first_seen_upload: r.get(6)?,
        last_seen_upload: r.get(7)?,
        missing_since: r.get(8)?,
    })
}

fn qbo_customers_by_ids(conn: &Connection, ids: &[i64]) -> rusqlite::Result<Vec<QboCustomer>> {
    ids.iter()
        .map(|id| conn.query_row(&format!("SELECT {QBO_CUSTOMER_COLS} FROM qbo_customers WHERE id = ?1"), [id], row_to_qbo_customer))
        .collect()
}

/// Apply a parsed customer export in one transaction: record the upload, upsert every row by
/// exact display name (updating its details and clearing `missing_since`), and mark customers
/// absent from `rows` as missing. Nothing is deleted. `rows` must not repeat a display name
/// (the parser rejects that); if one does, the last wins and it is reported once.
pub fn upsert_qbo_customers(
    conn: &mut Connection,
    rows: &[QboCustomerRow],
    up: &UploadRecord,
) -> rusqlite::Result<SnapshotDiff<QboCustomer>> {
    let tx = conn.transaction()?;
    let upload_id = insert_upload(&tx, "qbo_customer_uploads", up, rows.len())?;
    let (mut added, mut returned) = (Vec::new(), Vec::new());
    for row in rows {
        let existing: Option<(i64, Option<i64>, i64)> = tx
            .query_row(
                "SELECT id, missing_since, last_seen_upload FROM qbo_customers WHERE display_name = ?1",
                [&row.display_name],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?;
        match existing {
            Some((id, missing, last_seen)) => {
                if missing.is_some() && last_seen != upload_id {
                    returned.push(id);
                }
                tx.execute(
                    "UPDATE qbo_customers SET emails = ?2, full_name = ?3, phone = ?4, billing_address = ?5,
                         last_seen_upload = ?6, missing_since = NULL WHERE id = ?1",
                    params![id, row.emails, row.full_name, row.phone, row.billing_address, upload_id],
                )?;
            }
            None => {
                tx.execute(
                    "INSERT INTO qbo_customers (display_name, emails, full_name, phone, billing_address, first_seen_upload, last_seen_upload)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?6)",
                    params![row.display_name, row.emails, row.full_name, row.phone, row.billing_address, upload_id],
                )?;
                added.push(tx.last_insert_rowid());
            }
        }
    }
    let gone = mark_unseen_missing(&tx, "qbo_customers", upload_id)?;
    tx.commit()?;
    Ok(SnapshotDiff {
        upload_id,
        added: qbo_customers_by_ids(conn, &added)?,
        gone: qbo_customers_by_ids(conn, &gone)?,
        returned: qbo_customers_by_ids(conn, &returned)?,
    })
}

pub fn latest_qbo_customer_upload(conn: &Connection) -> rusqlite::Result<Option<StoredUpload>> {
    latest_upload(conn, "qbo_customer_uploads")
}

/// Every customer ever seen, by display name (byte order); check `missing_since` for presence.
pub fn list_qbo_customers(conn: &Connection) -> rusqlite::Result<Vec<QboCustomer>> {
    conn.prepare(&format!("SELECT {QBO_CUSTOMER_COLS} FROM qbo_customers ORDER BY display_name"))?
        .query_map([], row_to_qbo_customer)?
        .collect()
}

/// Exact, case-sensitive lookup by display name.
pub fn get_qbo_customer(conn: &Connection, display_name: &str) -> rusqlite::Result<Option<QboCustomer>> {
    conn.query_row(
        &format!("SELECT {QBO_CUSTOMER_COLS} FROM qbo_customers WHERE display_name = ?1"),
        [display_name],
        row_to_qbo_customer,
    )
    .optional()
}

/// One row of a parsed QBO product/service list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QboProductRow {
    /// `Product/Service full name`, byte for byte (may have surrounding spaces or a `:`).
    pub full_name: String,
    /// `Service`, `Non-inventory`, ...
    pub product_type: String,
    pub description: String,
    /// The list price as exported; informational only.
    pub sales_price: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QboProduct {
    pub id: i64,
    pub full_name: String,
    pub product_type: String,
    pub description: String,
    pub sales_price: Option<String>,
    pub first_seen_upload: i64,
    pub last_seen_upload: i64,
    /// Id of the first upload that lacked this product; None while present.
    pub missing_since: Option<i64>,
}

const QBO_PRODUCT_COLS: &str =
    "id, full_name, product_type, description, sales_price, first_seen_upload, last_seen_upload, missing_since";

fn row_to_qbo_product(r: &rusqlite::Row) -> rusqlite::Result<QboProduct> {
    Ok(QboProduct {
        id: r.get(0)?,
        full_name: r.get(1)?,
        product_type: r.get(2)?,
        description: r.get(3)?,
        sales_price: r.get(4)?,
        first_seen_upload: r.get(5)?,
        last_seen_upload: r.get(6)?,
        missing_since: r.get(7)?,
    })
}

fn qbo_products_by_ids(conn: &Connection, ids: &[i64]) -> rusqlite::Result<Vec<QboProduct>> {
    ids.iter()
        .map(|id| conn.query_row(&format!("SELECT {QBO_PRODUCT_COLS} FROM qbo_products WHERE id = ?1"), [id], row_to_qbo_product))
        .collect()
}

/// Product counterpart of [`upsert_qbo_customers`], keyed by the exact full name.
pub fn upsert_qbo_products(
    conn: &mut Connection,
    rows: &[QboProductRow],
    up: &UploadRecord,
) -> rusqlite::Result<SnapshotDiff<QboProduct>> {
    let tx = conn.transaction()?;
    let upload_id = insert_upload(&tx, "qbo_product_uploads", up, rows.len())?;
    let (mut added, mut returned) = (Vec::new(), Vec::new());
    for row in rows {
        let existing: Option<(i64, Option<i64>, i64)> = tx
            .query_row(
                "SELECT id, missing_since, last_seen_upload FROM qbo_products WHERE full_name = ?1",
                [&row.full_name],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?;
        match existing {
            Some((id, missing, last_seen)) => {
                if missing.is_some() && last_seen != upload_id {
                    returned.push(id);
                }
                tx.execute(
                    "UPDATE qbo_products SET product_type = ?2, description = ?3, sales_price = ?4,
                         last_seen_upload = ?5, missing_since = NULL WHERE id = ?1",
                    params![id, row.product_type, row.description, row.sales_price, upload_id],
                )?;
            }
            None => {
                tx.execute(
                    "INSERT INTO qbo_products (full_name, product_type, description, sales_price, first_seen_upload, last_seen_upload)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?5)",
                    params![row.full_name, row.product_type, row.description, row.sales_price, upload_id],
                )?;
                added.push(tx.last_insert_rowid());
            }
        }
    }
    let gone = mark_unseen_missing(&tx, "qbo_products", upload_id)?;
    tx.commit()?;
    Ok(SnapshotDiff {
        upload_id,
        added: qbo_products_by_ids(conn, &added)?,
        gone: qbo_products_by_ids(conn, &gone)?,
        returned: qbo_products_by_ids(conn, &returned)?,
    })
}

pub fn latest_qbo_product_upload(conn: &Connection) -> rusqlite::Result<Option<StoredUpload>> {
    latest_upload(conn, "qbo_product_uploads")
}

/// Every product ever seen, by full name (byte order); check `missing_since` for presence.
pub fn list_qbo_products(conn: &Connection) -> rusqlite::Result<Vec<QboProduct>> {
    conn.prepare(&format!("SELECT {QBO_PRODUCT_COLS} FROM qbo_products ORDER BY full_name"))?
        .query_map([], row_to_qbo_product)?
        .collect()
}

/// Exact, case-sensitive lookup by full name.
pub fn get_qbo_product(conn: &Connection, full_name: &str) -> rusqlite::Result<Option<QboProduct>> {
    conn.query_row(
        &format!("SELECT {QBO_PRODUCT_COLS} FROM qbo_products WHERE full_name = ?1"),
        [full_name],
        row_to_qbo_product,
    )
    .optional()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fresh_database_gets_every_version() {
        let conn = Connection::open_in_memory().unwrap();
        migrate(&conn).unwrap();
        let v: i64 = conn.query_row("PRAGMA user_version", [], |r| r.get(0)).unwrap();
        assert_eq!(v, 12);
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
        assert_eq!(v, 12);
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
        assert_eq!(v, 12);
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
        assert_eq!(v, 12);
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

    // ---- QuickBooks invoice export (schema v8) ----

    fn migrated() -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch("PRAGMA foreign_keys = ON;").unwrap();
        migrate(&conn).unwrap();
        conn
    }

    fn add_user(conn: &Connection, id: i64, first: &str, kind: &str) {
        conn.execute(
            "INSERT INTO tt_users (tt_user_id, first_name, last_name, member_kind, synced_at) VALUES (?1, ?2, 'Smith', ?3, 'then')",
            params![id, first, kind],
        )
        .unwrap();
    }

    fn hh(id: i64, name: &str) -> TtHousehold {
        TtHousehold {
            tt_household_id: id,
            name: name.into(),
            line1: "1 Main St".into(),
            line2: String::new(),
            city: "Anytown".into(),
            state: "OH".into(),
            zip_code: "44000".into(),
        }
    }

    fn up(by: &str) -> UploadRecord {
        UploadRecord { uploaded_by: by.into(), uploaded_at: "2026-11-01T00:00:00Z".into(), report_stamp: None, sha256: "ab".into() }
    }

    fn cust(name: &str, email: &str) -> QboCustomerRow {
        QboCustomerRow {
            display_name: name.into(),
            emails: email.into(),
            full_name: String::new(),
            phone: String::new(),
            billing_address: String::new(),
        }
    }

    fn prod(name: &str) -> QboProductRow {
        QboProductRow { full_name: name.into(), product_type: "Service".into(), description: String::new(), sales_price: None }
    }

    fn names<T, F: Fn(&T) -> &str>(v: &[T], f: F) -> Vec<String> {
        v.iter().map(|x| f(x).to_string()).collect()
    }

    #[test]
    fn v7_database_with_invoices_migrates_to_v8() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(&format!(
            "{SCHEMA} {SCHEMA_V2} {SCHEMA_V3} {SCHEMA_V4} {SCHEMA_V5} {SCHEMA_V6} {SCHEMA_V7} PRAGMA user_version = 7;"
        ))
        .unwrap();
        conn.execute_batch(
            "INSERT INTO tt_users (tt_user_id, first_name, last_name, member_kind, synced_at) VALUES (7, 'Alex', 'Smith', 'youth', 'then');
             INSERT INTO tt_events (tt_event_id, title, event_type, activity_at, end_at, synced_at)
                 VALUES (101, 'Fall Campout', 'Campout', '2026-09-18T18:00:00-04:00', NULL, 'then');
             INSERT INTO tt_attendance (tt_event_id, tt_user_id, name, rsvp_status, attended) VALUES (101, 7, 'Alex Smith', 'yes', 1);
             INSERT INTO campout_invoices (tt_event_id, tt_user_id, invoice_number, amount_cents, recorded_by, recorded_at)
                 VALUES (101, 7, 'INV-9', 4000, 't@x', 'then');",
        )
        .unwrap();
        migrate(&conn).unwrap();
        let v: i64 = conn.query_row("PRAGMA user_version", [], |r| r.get(0)).unwrap();
        assert_eq!(v, 12);
        // The hand-recorded invoice survives with null QBO columns.
        let row: (String, Option<i64>, Option<String>, Option<String>) = conn
            .query_row("SELECT invoice_number, qbo_batch_id, qbo_customer, qbo_product FROM campout_invoices", [], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
            })
            .unwrap();
        assert_eq!(row, ("INV-9".to_string(), None, None, None));
        let email: Option<String> = conn.query_row("SELECT email FROM tt_users WHERE tt_user_id = 7", [], |r| r.get(0)).unwrap();
        assert_eq!(email, None);
        for t in [
            "tt_households", "tt_household_members", "scout_billing_household", "qbo_customer_uploads", "qbo_customers",
            "household_customers", "qbo_product_uploads", "qbo_products", "campout_products", "qbo_export_batches",
            "qbo_export_files", "invoice_counter",
        ] {
            conn.query_row(&format!("SELECT COUNT(*) FROM {t}"), [], |r| r.get::<_, i64>(0)).unwrap();
        }
        migrate(&conn).unwrap(); // idempotent
    }

    #[test]
    fn v8_constraints_hold() {
        let conn = migrated();
        // The counter is a single row that cannot be lowered or removed.
        assert!(conn.execute("INSERT INTO invoice_counter (id, last_number) VALUES (2, 0)", []).is_err());
        conn.execute("UPDATE invoice_counter SET last_number = 5", []).unwrap();
        assert!(conn.execute("UPDATE invoice_counter SET last_number = 4", []).is_err());
        assert!(conn.execute("DELETE FROM invoice_counter", []).is_err());
        // Batches are voided by a pair of columns; files have a known kind.
        conn.execute("INSERT INTO qbo_export_batches (scouting_year, invoice_date, created_by, created_at) VALUES ('y', 'd', 'a', 'n')", [])
            .unwrap();
        assert!(conn.execute("UPDATE qbo_export_batches SET voided_by = 'a'", []).is_err());
        assert!(conn
            .execute("INSERT INTO qbo_export_files VALUES (1, 1, 'bogus', 'f.csv', '', 0, 0)", [])
            .is_err());
        conn.execute("INSERT INTO qbo_export_files VALUES (1, 1, 'new', 'f.csv', 'x', 1, 4000)", []).unwrap();
        // Household links need a household, and a state from the list.
        assert!(set_household_customer(
            &conn,
            &HouseholdCustomer {
                tt_household_id: 99,
                display_name: "X".into(),
                email_at_link: String::new(),
                state: LinkState::New,
                confirmed_by: "a".into(),
                confirmed_at: "n".into(),
                members_at_link: String::new()
            }
        )
        .is_err());
        // Customer names are unique, and case-sensitively so.
        let mut c = conn;
        upsert_qbo_customers(&mut c, &[cust("Pat Smith", ""), cust("pat smith", "")], &up("a")).unwrap();
        assert_eq!(list_qbo_customers(&c).unwrap().len(), 2);
    }

    #[test]
    fn invoice_numbers_start_at_first_and_never_repeat() {
        let mut conn = migrated();
        assert_eq!(next_invoice_numbers(&mut conn, 0, "C", 1001).unwrap(), Vec::<String>::new());
        assert_eq!(next_invoice_numbers(&mut conn, 3, "C", 1001).unwrap(), ["C1001", "C1002", "C1003"]);
        assert_eq!(next_invoice_numbers(&mut conn, 2, "C", 1001).unwrap(), ["C1004", "C1005"]);
        // A changed prefix continues the same sequence; a lower first_number never goes back.
        assert_eq!(next_invoice_numbers(&mut conn, 1, "", 1).unwrap(), ["1006"]);
        // A later, higher first_number jumps ahead.
        assert_eq!(next_invoice_numbers(&mut conn, 1, "C", 2000).unwrap(), ["C2000"]);
    }

    #[test]
    fn invoice_numbers_are_not_reused_after_a_void() {
        let mut conn = migrated();
        conn.execute_batch(
            "INSERT INTO tt_events (tt_event_id, title, event_type, synced_at) VALUES (1, 'Camp', 'Campout', 'then');
             INSERT INTO qbo_export_batches (id, scouting_year, invoice_date, created_by, created_at) VALUES (1, 'y', 'd', 'a', 'n');",
        )
        .unwrap();
        add_user(&conn, 7, "Alex", "youth");
        conn.execute("INSERT INTO tt_attendance VALUES (1, 7, 'Alex Smith', 'yes', 1)", []).unwrap();
        let first = next_invoice_numbers(&mut conn, 2, "C", 1001).unwrap();
        assert_eq!(first, ["C1001", "C1002"]);
        conn.execute(
            "INSERT INTO campout_invoices (tt_event_id, tt_user_id, invoice_number, amount_cents, recorded_by, recorded_at, qbo_batch_id, qbo_customer, qbo_product)
             VALUES (1, 7, 'C1002', 4000, 'a', 'n', 1, 'Pat Smith (Alex)', 'adkdep')",
            [],
        )
        .unwrap();
        // Void: the invoice rows go away, the numbers must stay spent.
        assert!(clear_campout_invoice(&conn, 7, 1).unwrap());
        assert_eq!(next_invoice_numbers(&mut conn, 2, "C", 1001).unwrap(), ["C1003", "C1004"]);
        // A hand-recorded number replaces a batch row and drops its QBO columns.
        conn.execute(
            "INSERT INTO campout_invoices (tt_event_id, tt_user_id, invoice_number, amount_cents, recorded_by, recorded_at, qbo_batch_id, qbo_customer, qbo_product)
             VALUES (1, 7, 'C1003', 4000, 'a', 'n', 1, 'Pat Smith (Alex)', 'adkdep')",
            [],
        )
        .unwrap();
        assert_eq!(record_campout_invoice(&mut conn, 7, &[1], "HAND-1", None, "a", "n2").unwrap(), 1);
        let row: (String, Option<i64>, Option<String>, Option<String>) = conn
            .query_row("SELECT invoice_number, qbo_batch_id, qbo_customer, qbo_product FROM campout_invoices", [], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
            })
            .unwrap();
        assert_eq!(row, ("HAND-1".to_string(), None, None, None));
    }

    #[test]
    fn invoice_numbers_skip_numbers_already_recorded_by_hand() {
        let mut conn = migrated();
        conn.execute_batch(
            "INSERT INTO tt_events (tt_event_id, title, event_type, synced_at) VALUES (1, 'Camp', 'Campout', 'then');",
        )
        .unwrap();
        for (uid, no) in [(7, "C1001"), (8, "c1002"), (9, "C1003"), (10, "C1006")] {
            add_user(&conn, uid, "Alex", "youth");
            conn.execute("INSERT INTO tt_attendance VALUES (1, ?1, 'Alex Smith', 'yes', 1)", [uid]).unwrap();
            assert_eq!(record_campout_invoice(&mut conn, uid, &[1], no, None, "a", "n").unwrap(), 1);
        }
        assert_eq!(next_invoice_numbers(&mut conn, 3, "C", 1001).unwrap(), ["C1004", "C1005", "C1007"]);
        // Skipped values are behind the counter and never come back.
        assert_eq!(next_invoice_numbers(&mut conn, 1, "C", 1001).unwrap(), ["C1008"]);
    }

    #[test]
    fn invoice_numbers_roll_back_with_the_callers_transaction() {
        let mut conn = migrated();
        {
            let tx = conn.transaction().unwrap();
            assert_eq!(issue_invoice_numbers(&tx, 2, "C", 10).unwrap(), ["C10", "C11"]);
            drop(tx); // rolled back
        }
        assert_eq!(next_invoice_numbers(&mut conn, 1, "C", 10).unwrap(), ["C10"]);
    }

    #[test]
    fn household_memberships_are_replaced_per_user() {
        let mut conn = migrated();
        add_user(&conn, 1, "Alex", "youth");
        add_user(&conn, 2, "Pat", "adult");
        let a = hh(10, "Smith");
        let b = hh(20, "Smith-Jones");
        replace_household_memberships(&mut conn, 1, &[a.clone(), b.clone()], "t1").unwrap();
        replace_household_memberships(&mut conn, 2, std::slice::from_ref(&a), "t1").unwrap();
        assert_eq!(household_ids_of_user(&conn, 1).unwrap(), [10, 20]);
        let all = list_households(&conn).unwrap();
        assert_eq!(all.len(), 2);
        assert_eq!((all[0].household.clone(), all[0].member_ids.clone()), (a.clone(), vec![1, 2]));
        assert_eq!(all[1].member_ids, [1]);
        // A new list replaces the old one and refreshes the address.
        let moved = TtHousehold { city: "Elsewhere".into(), ..a.clone() };
        replace_household_memberships(&mut conn, 1, std::slice::from_ref(&moved), "t2").unwrap();
        assert_eq!(household_ids_of_user(&conn, 1).unwrap(), [10]);
        let all = list_households(&conn).unwrap();
        assert_eq!(all[0].household.city, "Elsewhere");
        assert_eq!(all[1].member_ids, Vec::<i64>::new(), "an emptied household stays, memberless");
        // Another user's memberships are untouched; none at all empties the user.
        assert_eq!(household_ids_of_user(&conn, 2).unwrap(), [10]);
        replace_household_memberships(&mut conn, 2, &[], "t3").unwrap();
        assert_eq!(household_ids_of_user(&conn, 2).unwrap(), Vec::<i64>::new());
        // Duplicates in the input are harmless.
        replace_household_memberships(&mut conn, 2, &[a.clone(), a], "t4").unwrap();
        assert_eq!(household_ids_of_user(&conn, 2).unwrap(), [10]);
        assert!(replace_household_memberships(&mut conn, 99, &[b], "t5").is_err(), "unknown user");
    }

    #[test]
    fn billing_choice_survives_resync_and_clears_when_the_scout_leaves() {
        let mut conn = migrated();
        add_user(&conn, 1, "Alex", "youth");
        let (a, b) = (hh(10, "A"), hh(20, "B"));
        replace_household_memberships(&mut conn, 1, &[a.clone(), b.clone()], "t1").unwrap();
        assert_eq!(get_billing_household(&conn, 1).unwrap(), None);
        assert!(!set_billing_household(&conn, 1, 30, "t@x", "n").unwrap(), "not a member");
        assert!(set_billing_household(&conn, 1, 20, "t@x", "n1").unwrap());
        assert!(set_billing_household(&conn, 1, 10, "u@x", "n2").unwrap());
        assert_eq!(
            get_billing_household(&conn, 1).unwrap(),
            Some(BillingChoice { tt_user_id: 1, tt_household_id: 10, chosen_by: "u@x".into(), chosen_at: "n2".into() })
        );
        // Re-sync with the same households keeps it.
        let u = replace_household_memberships(&mut conn, 1, &[a.clone(), b.clone()], "t2").unwrap();
        assert!(!u.cleared_billing_choice);
        assert_eq!(get_billing_household(&conn, 1).unwrap().unwrap().tt_household_id, 10);
        // Leaving a different household keeps it; leaving the chosen one clears and flags it.
        assert!(!replace_household_memberships(&mut conn, 1, std::slice::from_ref(&a), "t3").unwrap().cleared_billing_choice);
        assert!(get_billing_household(&conn, 1).unwrap().is_some());
        assert!(replace_household_memberships(&mut conn, 1, &[b], "t4").unwrap().cleared_billing_choice);
        assert_eq!(get_billing_household(&conn, 1).unwrap(), None);
        assert!(!clear_billing_household(&conn, 1).unwrap());
    }

    #[test]
    fn household_customer_get_set_clear() {
        let mut conn = migrated();
        add_user(&conn, 1, "Alex", "youth");
        replace_household_memberships(&mut conn, 1, &[hh(10, "A"), hh(20, "B")], "t").unwrap();
        assert_eq!(get_household_customer(&conn, 10).unwrap(), None);
        let mut c = HouseholdCustomer {
            tt_household_id: 10,
            display_name: "Smith, Pat".into(),
            email_at_link: "pat@example.org".into(),
            state: LinkState::Linked,
            confirmed_by: "t@x".into(),
            confirmed_at: "n1".into(),
            members_at_link: "1,2".into(),
        };
        set_household_customer(&conn, &c).unwrap();
        assert_eq!(get_household_customer(&conn, 10).unwrap(), Some(c.clone()));
        c.display_name = "Pat Smith (Alex)".into();
        c.state = LinkState::New;
        set_household_customer(&conn, &c).unwrap();
        assert_eq!(get_household_customer(&conn, 10).unwrap(), Some(c.clone()));
        set_household_customer(&conn, &HouseholdCustomer { tt_household_id: 20, ..c.clone() }).unwrap();
        assert_eq!(households_with_customer(&conn, "Pat Smith (Alex)").unwrap(), [10, 20]);
        assert_eq!(households_with_customer(&conn, "pat smith (alex)").unwrap(), Vec::<i64>::new());
        assert_eq!(list_household_customers(&conn).unwrap().len(), 2);
        assert!(clear_household_customer(&conn, 10).unwrap());
        assert!(!clear_household_customer(&conn, 10).unwrap());
        assert_eq!(get_household_customer(&conn, 10).unwrap(), None);
    }

    #[test]
    fn campout_products_get_set_clear_and_survive_resync() {
        let mut conn = migrated();
        conn.execute("INSERT INTO tt_events (tt_event_id, title, event_type, synced_at) VALUES (5, 'Camp', 'Campout', 'then')", []).unwrap();
        assert_eq!(get_campout_product(&conn, 5).unwrap(), None);
        set_campout_product(&conn, 5, "August Outing", "t@x", "n1").unwrap();
        set_campout_product(&conn, 5, " adkdep", "u@x", "n2").unwrap();
        let want = CampoutProduct { tt_event_id: 5, product_name: " adkdep".into(), set_by: "u@x".into(), set_at: "n2".into() };
        assert_eq!(get_campout_product(&conn, 5).unwrap(), Some(want.clone()));
        assert_eq!(list_campout_products(&conn).unwrap(), [want]);
        assert!(set_campout_product(&conn, 6, "x", "a", "n").is_err(), "unknown event");
        assert!(set_campout_product(&conn, 5, "", "a", "n").is_err(), "empty name");
        // A sync that rewrites the event keeps the assignment.
        let snap = TtSnapshot {
            events: vec![TtEvent { tt_event_id: 5, title: "Camp 2".into(), event_type: "Campout".into(), activity_at: None, end_at: None }],
            ..Default::default()
        };
        let run = TtSyncRun {
            synced_by: "t@x".into(),
            synced_at: "now".into(),
            start_on: "a".into(),
            end_on: "b".into(),
            event_types: "Campout".into(),
            users: 0,
            events: 1,
            attendees: 0,
        };
        store_tt_snapshot(&mut conn, &snap, &run).unwrap();
        assert_eq!(get_campout_product(&conn, 5).unwrap().unwrap().product_name, " adkdep");
        assert!(clear_campout_product(&conn, 5).unwrap());
        assert!(!clear_campout_product(&conn, 5).unwrap());
    }

    #[test]
    fn tt_user_email_can_be_set_and_cleared() {
        let conn = migrated();
        add_user(&conn, 1, "Alex", "youth");
        assert!(set_tt_user_email(&conn, 1, Some("a@example.org")).unwrap());
        let e: Option<String> = conn.query_row("SELECT email FROM tt_users WHERE tt_user_id = 1", [], |r| r.get(0)).unwrap();
        assert_eq!(e.as_deref(), Some("a@example.org"));
        assert!(set_tt_user_email(&conn, 1, None).unwrap());
        assert!(!set_tt_user_email(&conn, 2, Some("x@example.org")).unwrap());
    }

    #[test]
    fn customer_upsert_is_exact_and_marks_missing_and_returning() {
        let mut conn = migrated();
        assert_eq!(latest_qbo_customer_upload(&conn).unwrap(), None);
        let d1 = upsert_qbo_customers(
            &mut conn,
            &[cust("Smith, Pat", "pat@example.org"), cust("Pat/Sam Jones (Alex)", ""), cust("O'Neil  Kim", "")],
            &up("t@x"),
        )
        .unwrap();
        assert_eq!(names(&d1.added, |c| &c.display_name), ["Smith, Pat", "Pat/Sam Jones (Alex)", "O'Neil  Kim"]);
        assert!(d1.gone.is_empty() && d1.returned.is_empty());
        let l = latest_qbo_customer_upload(&conn).unwrap().unwrap();
        assert_eq!((l.id, l.row_count, l.record.uploaded_by.as_str()), (d1.upload_id, 3, "t@x"));

        // Second upload: one stays (with new details), one vanishes, one differs only by case
        // (so is a different, new customer), and the double space is preserved.
        let d2 = upsert_qbo_customers(
            &mut conn,
            &[cust("Smith, Pat", "new@example.org"), cust("o'neil  kim", ""), cust("O'Neil  Kim", "")],
            &up("t@x"),
        )
        .unwrap();
        assert_eq!(names(&d2.added, |c| &c.display_name), ["o'neil  kim"]);
        assert_eq!(names(&d2.gone, |c| &c.display_name), ["Pat/Sam Jones (Alex)"]);
        assert!(d2.returned.is_empty());
        let gone = get_qbo_customer(&conn, "Pat/Sam Jones (Alex)").unwrap().unwrap();
        assert_eq!((gone.missing_since, gone.last_seen_upload, gone.first_seen_upload), (Some(d2.upload_id), d1.upload_id, d1.upload_id));
        let stayed = get_qbo_customer(&conn, "Smith, Pat").unwrap().unwrap();
        assert_eq!((stayed.emails.as_str(), stayed.missing_since, stayed.last_seen_upload), ("new@example.org", None, d2.upload_id));
        assert_eq!(get_qbo_customer(&conn, "smith, pat").unwrap(), None, "lookup is exact");

        // Third upload: the missing one is still missing (its marker doesn't move, and it is not
        // reported gone again); then it comes back in a fourth.
        let d3 = upsert_qbo_customers(&mut conn, &[cust("Smith, Pat", "new@example.org")], &up("t@x")).unwrap();
        assert_eq!(names(&d3.gone, |c| &c.display_name), ["O'Neil  Kim", "o'neil  kim"]);
        assert_eq!(get_qbo_customer(&conn, "Pat/Sam Jones (Alex)").unwrap().unwrap().missing_since, Some(d2.upload_id));
        let d4 = upsert_qbo_customers(&mut conn, &[cust("Smith, Pat", ""), cust("Pat/Sam Jones (Alex)", "")], &up("t@x")).unwrap();
        assert_eq!(names(&d4.returned, |c| &c.display_name), ["Pat/Sam Jones (Alex)"]);
        assert!(d4.added.is_empty());
        assert_eq!(get_qbo_customer(&conn, "Pat/Sam Jones (Alex)").unwrap().unwrap().missing_since, None);
        // Nothing was ever deleted.
        assert_eq!(list_qbo_customers(&conn).unwrap().len(), 4);
        assert_eq!(latest_qbo_customer_upload(&conn).unwrap().unwrap().id, d4.upload_id);
    }

    #[test]
    fn product_upsert_keeps_names_verbatim_and_tracks_missing() {
        let mut conn = migrated();
        let mut rows = vec![prod("adkdep"), prod(" padded "), prod("Camps:Spring")];
        rows[0].sales_price = Some("40.00".into());
        rows[0].description = "line one\nline two".into();
        let d1 = upsert_qbo_products(&mut conn, &rows, &up("t@x")).unwrap();
        assert_eq!(d1.added.len(), 3);
        let p = get_qbo_product(&conn, "adkdep").unwrap().unwrap();
        assert_eq!((p.sales_price.as_deref(), p.description.as_str(), p.product_type.as_str()), (Some("40.00"), "line one\nline two", "Service"));
        assert!(get_qbo_product(&conn, "padded").unwrap().is_none(), "no trimming on lookup");
        assert!(get_qbo_product(&conn, " padded ").unwrap().is_some());

        let d2 = upsert_qbo_products(&mut conn, &[prod("adkdep"), prod("Camps:Spring"), prod("April")], &up("t@x")).unwrap();
        assert_eq!(names(&d2.added, |p| &p.full_name), ["April"]);
        assert_eq!(names(&d2.gone, |p| &p.full_name), [" padded "]);
        assert_eq!(get_qbo_product(&conn, " padded ").unwrap().unwrap().missing_since, Some(d2.upload_id));
        let d3 = upsert_qbo_products(&mut conn, &[prod(" padded ")], &up("t@x")).unwrap();
        assert_eq!(names(&d3.returned, |p| &p.full_name), [" padded "]);
        assert_eq!(names(&d3.gone, |p| &p.full_name), ["adkdep", "Camps:Spring", "April"]);
        assert_eq!(list_qbo_products(&conn).unwrap().len(), 4);
        assert_eq!(latest_qbo_product_upload(&conn).unwrap().unwrap().row_count, 1);
    }

    #[test]
    fn failed_upload_changes_nothing() {
        let mut conn = migrated();
        upsert_qbo_customers(&mut conn, &[cust("A", "")], &up("t@x")).unwrap();
        // An empty display name violates the CHECK; the whole upload rolls back.
        assert!(upsert_qbo_customers(&mut conn, &[cust("B", ""), cust("", "")], &up("t@x")).is_err());
        assert_eq!(names(&list_qbo_customers(&conn).unwrap(), |c| &c.display_name), ["A"]);
        assert_eq!(get_qbo_customer(&conn, "A").unwrap().unwrap().missing_since, None);
        let n: i64 = conn.query_row("SELECT COUNT(*) FROM qbo_customer_uploads", [], |r| r.get(0)).unwrap();
        assert_eq!(n, 1);
    }
}
