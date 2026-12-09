//! `/admin/qbo-export`: campout products, export preview, generation of QuickBooks invoice-import
//! CSV files, downloads, and voiding a batch. See prompts/qbo_invoice_import.prompt.md sections
//! 7, 7a and 8.
//!
//!   GET  /admin/qbo-export?year=         -> products per campout, preview (ready / held back),
//!                                           generate button, past batches with instructions.
//!   POST /admin/qbo-export               -> `action=` set_product | clear_product | generate | void.
//!   GET  /admin/qbo-export/file/{batch}/{seq} -> the stored CSV, byte for byte.
//!
//! Generation is one SQLite transaction: the preview query runs again inside it (the form is never
//! trusted), numbers are issued, files are built and stored, and every scout-campout on an invoice
//! gets a `campout_invoices` row. Any failure drops the transaction: no numbers consumed, nothing
//! recorded. A campout that already has a `campout_invoices` row is never in the preview.

use crate::admin::{campout_rate, default_fee_year, foreign_origin, html_escape, local_date, page, private_page, query_escape};
use crate::admin_qbo::{name_similarity, snapshot_line};
use crate::auth::AdminSession;
use crate::catalog::QboInvoicesConfig;
use crate::qbo_csv::{self, BatchInfo, Invoice, InvoiceLine};
use crate::{AppState, db, trooptrack};
use axum::{
    Form, Router,
    extract::{Path, Query, State},
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Redirect, Response},
    routing::get,
};
use chrono::{FixedOffset, NaiveDate};
use rusqlite::{Connection, OptionalExtension, params};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap, HashSet};

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/admin/qbo-export", get(export_page).post(export_action))
        .route("/admin/qbo-export/file/{batch}/{seq}", get(download_file))
}

/// Used for the age warning while no `qbo_invoices` block is configured.
const DEFAULT_WARN_DAYS: i64 = 7;
/// Past batches shown on the page.
const MAX_BATCHES: i64 = 50;

// ---- Preview (pure over a connection) ------------------------------------------------------------

/// Why a scout-campout is not on any invoice yet.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Reason {
    NoHousehold,
    SeveralNoChoice,
    Unlinked,
    Broken,
    FeeInReview,
    NoProduct,
    ProductMissing(String),
    NoRate,
    NoDate,
}

impl Reason {
    pub fn text(&self) -> String {
        match self {
            Reason::NoHousehold => "not in any TroopTrack household (fix it in TroopTrack, then sync)".into(),
            Reason::SeveralNoChoice => "in several households and no billing household chosen (choose on the households page)".into(),
            Reason::Unlinked => "household is not linked to a QBO customer yet".into(),
            Reason::Broken => "household's QBO customer is missing from the latest customer snapshot (relink or upload a fresh export)".into(),
            Reason::FeeInReview => "annual fee payment needs review".into(),
            Reason::NoProduct => "campout has no QBO product chosen".into(),
            Reason::ProductMissing(p) => format!("campout's product {p:?} is not in the latest product snapshot"),
            Reason::NoRate => "no campout rate is configured for this scouting year".into(),
            Reason::NoDate => "campout has no date".into(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct ReadyLine {
    pub active: bool,
    pub tt_user_id: i64,
    pub tt_event_id: i64,
    pub scout_name: String,
    pub title: String,
    pub date: NaiveDate,
    pub product: String,
    pub amount_cents: i64,
    /// `(surcharge id, label)` for a surcharge line; None for the campout fee itself.
    pub surcharge: Option<(i64, String)>,
}

#[derive(Debug, Clone)]
pub struct ReadyInvoice {
    pub household_id: i64,
    pub customer: String,
    pub kind: qbo_csv::CustomerKind,
    pub lines: Vec<ReadyLine>,
}

#[derive(Debug, Clone)]
pub struct HeldLine {
    pub tt_user_id: i64,
    pub scout_name: String,
    pub title: String,
    pub date: String,
    pub reason: Reason,
    /// The surcharge's label when the held line is a surcharge.
    pub surcharge: Option<String>,
}

/// One thing a scout owes for one campout: the fee, or one surcharge.
struct Item {
    uid: i64,
    scout_name: String,
    sort_name: (String, String),
    active: bool,
    fee_in_review: bool,
    event: i64,
    title: String,
    activity_at: Option<String>,
    /// `(id, label, amount)` for a surcharge; None for the campout fee.
    surcharge: Option<(i64, String, i64)>,
}

#[derive(Debug, Default)]
pub struct Preview {
    /// Sorted for numbering: existing-customer invoices, then new, then customer name.
    pub ready: Vec<ReadyInvoice>,
    pub held: Vec<HeldLine>,
}

fn product_usable(conn: &Connection, name: &str) -> rusqlite::Result<bool> {
    if name.trim().is_empty() || name.contains(['\t', '\n', '\r']) {
        return Ok(false);
    }
    Ok(db::get_qbo_product(conn, name)?.is_some_and(|p| p.missing_since.is_none()))
}

/// The not-yet-invoiced campouts and surcharges of `year`, split into invoices that can be
/// generated now and lines that must wait. Surcharges also apply to scouts who paid the annual fee,
/// and unbillable campouts produce nothing. Also returns all billable fee rows (invoiced or not)
/// for the campout list.
pub fn compute_preview(conn: &Connection, year: &str, rate: Option<i64>) -> rusqlite::Result<(Preview, Vec<db::BillableCampout>)> {
    let Some((start, end)) = trooptrack::scouting_year_range(year) else {
        return Ok((Preview::default(), Vec::new()));
    };
    let rows = db::billable_campouts(conn, year, &start.to_string(), &end.to_string())?;
    let products: HashMap<i64, String> = db::list_campout_products(conn)?.into_iter().map(|p| (p.tt_event_id, p.product_name)).collect();
    let mut product_ok: HashMap<String, bool> = HashMap::new();
    let mut household_of: HashMap<i64, Result<i64, Reason>> = HashMap::new();
    let mut customer_of: HashMap<i64, Result<(String, qbo_csv::CustomerKind), Reason>> = HashMap::new();
    let mut invoices: BTreeMap<i64, ReadyInvoice> = BTreeMap::new();
    let mut held = Vec::new();

    let mut items: Vec<Item> = rows
        .iter()
        .filter(|r| r.invoice.is_none())
        .map(|r| Item {
            uid: r.scout.tt_user_id,
            scout_name: format!("{} {}", r.scout.first_name, r.scout.last_name),
            sort_name: (r.scout.last_name.to_lowercase(), r.scout.first_name.to_lowercase()),
            active: r.active,
            fee_in_review: r.fee_in_review,
            event: r.tt_event_id,
            title: r.title.clone(),
            activity_at: r.activity_at.clone(),
            surcharge: None,
        })
        .collect();
    for d in db::due_surcharges(conn, year, &start.to_string(), &end.to_string())? {
        items.push(Item {
            uid: d.scout.tt_user_id,
            scout_name: format!("{} {}", d.scout.first_name, d.scout.last_name),
            sort_name: (d.scout.last_name.to_lowercase(), d.scout.first_name.to_lowercase()),
            active: d.active,
            fee_in_review: d.fee_in_review,
            event: d.tt_event_id,
            title: d.title,
            activity_at: d.activity_at,
            surcharge: Some((d.surcharge_id, d.label, d.amount_cents)),
        });
    }
    // The fee line comes before its campout's surcharges.
    items.sort_by(|a, b| {
        (&a.sort_name, a.uid, &a.activity_at, a.event, a.surcharge.as_ref().map(|s| s.0))
            .cmp(&(&b.sort_name, b.uid, &b.activity_at, b.event, b.surcharge.as_ref().map(|s| s.0)))
    });

    for r in &items {
        let uid = r.uid;
        let scout_name = r.scout_name.clone();
        let date_text = r.activity_at.as_deref().and_then(|t| t.get(..10)).unwrap_or("").to_string();

        let household = match household_of.get(&uid) {
            Some(h) => h.clone(),
            None => {
                let ids = db::household_ids_of_user(conn, uid)?;
                let h = match ids.as_slice() {
                    [] => Err(Reason::NoHousehold),
                    [one] => Ok(*one),
                    many => match db::get_billing_household(conn, uid)? {
                        Some(c) if many.contains(&c.tt_household_id) => Ok(c.tt_household_id),
                        _ => Err(Reason::SeveralNoChoice),
                    },
                };
                household_of.insert(uid, h.clone());
                h
            }
        };

        let classified: Result<(i64, String, qbo_csv::CustomerKind, String, NaiveDate), Reason> = (|| -> rusqlite::Result<_> {
            let hid = match household {
                Ok(h) => h,
                Err(r) => return Ok(Err(r)),
            };
            if r.fee_in_review {
                return Ok(Err(Reason::FeeInReview));
            }
            let customer = match customer_of.get(&hid) {
                Some(c) => c.clone(),
                None => {
                    let c = match db::exportable_customer(conn, hid)? {
                        Ok((name, kind)) => Ok((
                            name,
                            match kind {
                                db::CustomerKind::Existing => qbo_csv::CustomerKind::Existing,
                                db::CustomerKind::New => qbo_csv::CustomerKind::New,
                            },
                        )),
                        Err(db::NotExportable::Unlinked) => Err(Reason::Unlinked),
                        Err(db::NotExportable::Broken) => Err(Reason::Broken),
                    };
                    customer_of.insert(hid, c.clone());
                    c
                }
            };
            let (name, kind) = match customer {
                Ok(c) => c,
                Err(r) => return Ok(Err(r)),
            };
            if rate.is_none() && r.surcharge.is_none() {
                return Ok(Err(Reason::NoRate));
            }
            let Ok(date) = NaiveDate::parse_from_str(&date_text, "%Y-%m-%d") else {
                return Ok(Err(Reason::NoDate));
            };
            let Some(product) = products.get(&r.event) else {
                return Ok(Err(Reason::NoProduct));
            };
            let ok = match product_ok.get(product) {
                Some(ok) => *ok,
                None => {
                    let ok = product_usable(conn, product)?;
                    product_ok.insert(product.clone(), ok);
                    ok
                }
            };
            if !ok {
                return Ok(Err(Reason::ProductMissing(product.clone())));
            }
            Ok(Ok((hid, name, kind, product.clone(), date)))
        })()?;

        match classified {
            Ok((hid, customer, kind, product, date)) => {
                invoices.entry(hid).or_insert_with(|| ReadyInvoice { household_id: hid, customer, kind, lines: Vec::new() }).lines.push(ReadyLine {
                    active: r.active,
                    tt_user_id: uid,
                    tt_event_id: r.event,
                    scout_name,
                    title: r.title.clone(),
                    date,
                    product,
                    amount_cents: match &r.surcharge {
                        Some((_, _, cents)) => *cents,
                        None => rate.expect("checked above"),
                    },
                    surcharge: r.surcharge.as_ref().map(|(id, label, _)| (*id, label.clone())),
                });
            }
            Err(reason) => held.push(HeldLine {
                tt_user_id: uid,
                scout_name,
                title: r.title.clone(),
                date: date_text,
                reason,
                surcharge: r.surcharge.as_ref().map(|s| s.1.clone()),
            }),
        }
    }
    let mut ready: Vec<ReadyInvoice> = invoices.into_values().collect();
    ready.sort_by(|a, b| (a.kind, &a.customer, a.household_id).cmp(&(b.kind, &b.customer, b.household_id)));
    Ok((Preview { ready, held }, rows))
}

/// SHA-256 (hex) of what the treasurer reviews: for every ready invoice its customer and kind, and
/// every line's scout, campout, date, product and amount. Invoice numbers are not part of it.
pub fn preview_hash(ready: &[ReadyInvoice]) -> String {
    let mut h = Sha256::new();
    let mut put = |s: &str| {
        h.update((s.len() as u64).to_be_bytes());
        h.update(s.as_bytes());
    };
    for inv in ready {
        put("invoice");
        put(&inv.customer);
        put(match inv.kind {
            qbo_csv::CustomerKind::Existing => "existing",
            qbo_csv::CustomerKind::New => "new",
        });
        for l in &inv.lines {
            put(&l.tt_user_id.to_string());
            put(&l.tt_event_id.to_string());
            put(&l.scout_name);
            put(&l.title);
            put(&l.date.to_string());
            put(&l.product);
            put(&l.amount_cents.to_string());
            match &l.surcharge {
                Some((id, label)) => {
                    put(&id.to_string());
                    put(label);
                }
                None => put(""),
            }
        }
    }
    hex::encode(h.finalize())
}

fn to_invoices(ready: &[ReadyInvoice], numbers: &[String]) -> Vec<Invoice> {
    ready
        .iter()
        .zip(numbers)
        .map(|(inv, no)| Invoice {
            invoice_no: no.clone(),
            customer: inv.customer.clone(),
            kind: inv.kind,
            lines: inv
                .lines
                .iter()
                .map(|l| InvoiceLine {
                    scout_name: l.scout_name.clone(),
                    campout_title: l.title.clone(),
                    campout_date: l.date,
                    product_name: l.product.clone(),
                    amount_cents: l.amount_cents,
                    surcharge: l.surcharge.as_ref().map(|s| s.1.clone()),
                })
                .collect(),
        })
        .collect()
}

// ---- Generate ----------------------------------------------------------------------------------

#[derive(Debug)]
pub enum GenOutcome {
    /// Nothing is ready; nothing was written.
    Nothing,
    /// Refused with a reason shown to the treasurer; nothing was written.
    Refused(String),
    /// Paid annual fees of the year are not linked to any scout, and the override was not ticked.
    UnlinkedFees(i64),
    /// The ready invoices differ from the preview the treasurer saw; nothing was written.
    PreviewChanged,
    Done { batch_id: i64, invoices: usize, files: usize, lines: usize },
}

/// What the treasurer's form said when pressing Generate.
#[derive(Debug, Default)]
pub struct GenerateForm {
    /// [`preview_hash`] of the preview that was on screen.
    pub preview_hash: String,
    /// "I have checked these families": generate although paid fees are unlinked.
    pub override_unlinked: bool,
}

/// Generate one batch for `year` in a single transaction. See the module docs.
#[allow(clippy::too_many_arguments)]
pub fn generate(
    conn: &mut Connection,
    year: &str,
    rate: Option<i64>,
    cfg: &QboInvoicesConfig,
    today: NaiveDate,
    by: &str,
    now: &str,
    form: &GenerateForm,
) -> rusqlite::Result<GenOutcome> {
    let tx = conn.transaction()?;
    if db::latest_qbo_customer_upload(&tx)?.is_none() {
        return Ok(GenOutcome::Refused("There is no QBO customer snapshot yet.".into()));
    }
    if db::latest_qbo_product_upload(&tx)?.is_none() {
        return Ok(GenOutcome::Refused("There is no QBO product snapshot yet.".into()));
    }
    let unlinked = db::unlinked_paid_fee_count(&tx, year)?;
    if unlinked > 0 && !form.override_unlinked {
        return Ok(GenOutcome::UnlinkedFees(unlinked));
    }
    let (preview, _) = compute_preview(&tx, year, rate)?;
    if preview_hash(&preview.ready) != form.preview_hash {
        return Ok(GenOutcome::PreviewChanged);
    }
    if preview.ready.is_empty() {
        return Ok(GenOutcome::Nothing);
    }
    let numbers = db::issue_invoice_numbers(&tx, preview.ready.len() as u32, &cfg.number_prefix, cfg.first_number)?;
    let invoices = to_invoices(&preview.ready, &numbers);
    let info = BatchInfo {
        invoice_date: today,
        terms: cfg.terms.clone(),
        note_to_customer: cfg.note_to_customer.clone(),
        memo: format!("Campouts {year}"),
    };
    let files = match qbo_csv::build_files(&info, &invoices) {
        Ok(f) => f,
        Err(e) => return Ok(GenOutcome::Refused(format!("The CSV could not be built: {e}"))),
    };
    tx.execute(
        "INSERT INTO qbo_export_batches (scouting_year, invoice_date, created_by, created_at) VALUES (?1, ?2, ?3, ?4)",
        params![year, today.to_string(), by, now],
    )?;
    let batch_id = tx.last_insert_rowid();
    for f in &files {
        let body = String::from_utf8(f.bytes.clone()).expect("csv output is UTF-8");
        tx.execute(
            "INSERT INTO qbo_export_files (batch_id, seq, kind, filename, body, invoice_count, total_cents)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![batch_id, f.seq, f.kind.as_str(), format!("qbo-batch{batch_id}-{}", f.filename), body, f.invoice_count as i64, f.total_cents],
        )?;
    }
    let mut lines = 0;
    for (inv, no) in preview.ready.iter().zip(&numbers) {
        for l in &inv.lines {
            // Plain INSERT: the primary key refuses a campout that is somehow already invoiced.
            match &l.surcharge {
                None => tx.execute(
                    "INSERT INTO campout_invoices
                         (tt_event_id, tt_user_id, invoice_number, amount_cents, recorded_by, recorded_at, qbo_batch_id, qbo_customer, qbo_product)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
                    params![l.tt_event_id, l.tt_user_id, no, l.amount_cents, by, now, batch_id, inv.customer, l.product],
                )?,
                Some((sid, _)) => tx.execute(
                    "INSERT INTO surcharge_invoices
                         (surcharge_id, tt_user_id, invoice_number, amount_cents, recorded_by, recorded_at, qbo_batch_id, qbo_customer, qbo_product)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
                    params![sid, l.tt_user_id, no, l.amount_cents, by, now, batch_id, inv.customer, l.product],
                )?,
            };
            lines += 1;
        }
    }
    tx.commit()?;
    Ok(GenOutcome::Done { batch_id, invoices: invoices.len(), files: files.len(), lines })
}

// ---- Void --------------------------------------------------------------------------------------

#[derive(Debug, PartialEq, Eq)]
pub enum VoidOutcome {
    Done(usize),
    NotFound,
    AlreadyVoided,
}

fn file_invoice_numbers(body: &str) -> HashSet<String> {
    csv::ReaderBuilder::new()
        .from_reader(body.as_bytes())
        .records()
        .filter_map(|r| r.ok())
        .filter_map(|r| r.get(0).map(str::to_string))
        .collect()
}

/// Void a batch: its campouts are due again (rows still carrying the batch's own numbers are
/// removed), the batch and its files stay for audit, and its numbers are never reissued.
pub fn void_batch(conn: &mut Connection, batch_id: i64, by: &str, now: &str) -> rusqlite::Result<VoidOutcome> {
    let tx = conn.transaction()?;
    let voided: Option<Option<String>> =
        tx.query_row("SELECT voided_at FROM qbo_export_batches WHERE id = ?1", [batch_id], |r| r.get(0)).optional()?;
    match voided {
        None => return Ok(VoidOutcome::NotFound),
        Some(Some(_)) => return Ok(VoidOutcome::AlreadyVoided),
        Some(None) => {}
    }
    let mut numbers = HashSet::new();
    for body in tx
        .prepare("SELECT body FROM qbo_export_files WHERE batch_id = ?1")?
        .query_map([batch_id], |r| r.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?
    {
        numbers.extend(file_invoice_numbers(&body));
    }
    let rows: Vec<(i64, i64, String)> = tx
        .prepare("SELECT tt_event_id, tt_user_id, invoice_number FROM campout_invoices WHERE qbo_batch_id = ?1")?
        .query_map([batch_id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
        .collect::<rusqlite::Result<_>>()?;
    let mut cleared = 0;
    for (event, user, no) in rows.iter().filter(|(_, _, no)| numbers.contains(no)) {
        let _ = no;
        cleared += tx.execute(
            "DELETE FROM campout_invoices WHERE tt_event_id = ?1 AND tt_user_id = ?2 AND qbo_batch_id = ?3",
            params![event, user, batch_id],
        )?;
    }
    let sur: Vec<(i64, i64, String)> = tx
        .prepare("SELECT surcharge_id, tt_user_id, invoice_number FROM surcharge_invoices WHERE qbo_batch_id = ?1")?
        .query_map([batch_id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
        .collect::<rusqlite::Result<_>>()?;
    for (sid, user, _) in sur.iter().filter(|(_, _, no)| numbers.contains(no)) {
        cleared += tx.execute(
            "DELETE FROM surcharge_invoices WHERE surcharge_id = ?1 AND tt_user_id = ?2 AND qbo_batch_id = ?3",
            params![sid, user, batch_id],
        )?;
    }
    tx.execute("UPDATE qbo_export_batches SET voided_by = ?2, voided_at = ?3 WHERE id = ?1", params![batch_id, by, now])?;
    tx.commit()?;
    Ok(VoidOutcome::Done(cleared))
}

// ---- Batches for display -------------------------------------------------------------------------

#[derive(Debug)]
pub struct FileView {
    pub seq: i64,
    pub kind: String,
    pub filename: String,
    pub invoice_count: i64,
    pub total_cents: i64,
    pub products: Vec<String>,
    pub first_no: String,
    pub last_no: String,
}

#[derive(Debug)]
pub struct BatchView {
    pub id: i64,
    pub year: String,
    pub invoice_date: String,
    pub created_by: String,
    pub created_at: String,
    pub voided: Option<(String, String)>,
    pub files: Vec<FileView>,
}

fn list_batches(conn: &Connection) -> rusqlite::Result<Vec<BatchView>> {
    let mut batches: Vec<BatchView> = conn
        .prepare(
            "SELECT id, scouting_year, invoice_date, created_by, created_at, voided_by, voided_at
             FROM qbo_export_batches ORDER BY id DESC LIMIT ?1",
        )?
        .query_map([MAX_BATCHES], |r| {
            let by: Option<String> = r.get(5)?;
            let at: Option<String> = r.get(6)?;
            Ok(BatchView {
                id: r.get(0)?,
                year: r.get(1)?,
                invoice_date: r.get(2)?,
                created_by: r.get(3)?,
                created_at: r.get(4)?,
                voided: by.zip(at),
                files: Vec::new(),
            })
        })?
        .collect::<rusqlite::Result<_>>()?;
    for b in &mut batches {
        let rows: Vec<(i64, String, String, i64, i64, String)> = conn
            .prepare("SELECT seq, kind, filename, invoice_count, total_cents, body FROM qbo_export_files WHERE batch_id = ?1 ORDER BY seq")?
            .query_map([b.id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?)))?
            .collect::<rusqlite::Result<_>>()?;
        for (seq, kind, filename, invoice_count, total_cents, body) in rows {
            let mut products = std::collections::BTreeSet::new();
            let mut numbers: Vec<String> = Vec::new();
            for rec in csv::ReaderBuilder::new().from_reader(body.as_bytes()).records().flatten() {
                if let Some(p) = rec.get(7) {
                    products.insert(p.to_string());
                }
                if let Some(n) = rec.get(0).filter(|n| numbers.last().map(String::as_str) != Some(n)) {
                    numbers.push(n.to_string());
                }
            }
            b.files.push(FileView {
                seq,
                kind,
                filename,
                invoice_count,
                total_cents,
                products: products.into_iter().collect(),
                first_no: numbers.first().cloned().unwrap_or_default(),
                last_no: numbers.last().cloned().unwrap_or_default(),
            });
        }
    }
    Ok(batches)
}

// ---- Product suggestions ---------------------------------------------------------------------------

const MONTHS: [&str; 12] =
    ["january", "february", "march", "april", "may", "june", "july", "august", "september", "october", "november", "december"];
const GENERIC: [&str; 8] = ["campout", "camp", "trip", "outing", "the", "and", "of", "annual"];

fn tokens(s: &str) -> Vec<String> {
    s.to_lowercase().split(|c: char| !c.is_alphanumeric()).filter(|t| !t.is_empty()).map(str::to_string).collect()
}

/// Likely products for a campout, best first (at most `limit`). Advice only: the treasurer picks.
/// Scores month agreement (the campout's month name or its three-letter form among the product's
/// words), shared title words, and fuzzy similarity of the title to the product name.
pub fn rank_products(title: &str, date: &str, products: &[db::QboProduct], limit: usize) -> Vec<String> {
    let month = date.get(5..7).and_then(|m| m.parse::<usize>().ok()).filter(|m| (1..=12).contains(m)).map(|m| MONTHS[m - 1]);
    let title_words: Vec<String> = tokens(title).into_iter().filter(|t| t.len() >= 3 && !GENERIC.contains(&t.as_str())).collect();
    let mut scored: Vec<(f64, &str)> = Vec::new();
    for p in products {
        let name_words = tokens(&p.full_name);
        let desc_words = tokens(&p.description);
        let mut score = 0.0;
        if let Some(m) = month {
            let is_month = |w: &String| w == m || (w.len() == 3 && m.starts_with(w.as_str()));
            if name_words.iter().any(is_month) {
                score += 3.0;
            } else if desc_words.iter().any(is_month) {
                score += 1.0;
            }
        }
        for t in &title_words {
            if name_words.contains(t) {
                score += 2.0;
            } else if desc_words.contains(t) {
                score += 1.0;
            }
        }
        let sim = name_similarity(title, &p.full_name);
        if sim >= 0.85 {
            score += sim;
        }
        if score >= 1.0 {
            scored.push((score, &p.full_name));
        }
    }
    scored.sort_by(|a, b| b.0.total_cmp(&a.0).then_with(|| a.1.cmp(b.1)));
    scored.into_iter().take(limit).map(|(_, n)| n.to_string()).collect()
}

// ---- Page -----------------------------------------------------------------------------------------

#[derive(Deserialize)]
struct ExportQuery {
    year: Option<String>,
    notice: Option<String>,
}

fn export_url(year: &str, notice: Option<&str>) -> String {
    match notice {
        Some(n) => format!("/admin/qbo-export?year={}&notice={}", query_escape(year), query_escape(n)),
        None => format!("/admin/qbo-export?year={}", query_escape(year)),
    }
}

fn notice_for(code: &str) -> Option<(bool, String)> {
    let mut p = code.split(':');
    let kind = p.next()?;
    let n: Vec<usize> = p.map(|x| x.parse().unwrap_or(0)).collect();
    let n0 = n.first().copied().unwrap_or(0);
    Some(match kind {
        "generated" => (
            false,
            format!(
                "Generated batch {n0}: {} invoices in {} file(s), {} lines. Download each file below and import it in QuickBooks.",
                n.get(1).copied().unwrap_or(0),
                n.get(2).copied().unwrap_or(0),
                n.get(3).copied().unwrap_or(0)
            ),
        ),
        "nothing" => (false, "Nothing to export: every ready campout has already been invoiced and nothing else is ready.".into()),
        "voided" => (false, format!("Batch voided; {n0} campout line(s) are due again. Its invoice numbers will not be reused.")),
        "void-unconfirmed" => (true, "Tick the confirmation box to void a batch.".into()),
        "void-gone" => (true, "That batch does not exist.".into()),
        "already-voided" => (true, "That batch was already voided.".into()),
        "product-set" => (false, "Saved the campout's product.".into()),
        "product-set-colon" => (
            false,
            "Saved. The product name contains a colon (a QBO category:item name). Whether the import wants the full name or just the item name is \
             unconfirmed; check it in the manual import test before relying on it."
                .into(),
        ),
        "product-cleared" => (false, "Cleared the campout's product; its lines are held back until one is chosen.".into()),
        "product-shared" => (true, "Another campout already uses that product. Tick the confirmation box to share it.".into()),
        "bad-product" => (true, "Choose a product from the list; it must be in the latest product snapshot.".into()),
        "surcharge-added" => (false, "Added the surcharge: every scout who attended gets one extra line (annual fee payers too).".into()),
        "surcharge-removed" => (false, "Removed the surcharge.".into()),
        "surcharge-billed" => (true, "That surcharge is already on invoices. Void their batch first.".into()),
        "bad-surcharge" => (true, "A surcharge needs a short label (no line breaks) and a positive amount, like 25 or 12.50.".into()),
        "marked-unbillable" => (false, "Marked unbillable: no fee and no surcharges will be invoiced for it.".into()),
        "unbillable-invoiced" => (true, "That campout already has invoices. Void their batch before marking it unbillable.".into()),
        "unbillable-cleared" => (false, "The campout is billable again.".into()),
        "bad-event" => (true, "That campout is not one of this year's billable campouts.".into()),
        "refused" => (true, "Nothing was generated: the snapshots or configuration are not ready (see the notes at the top).".into()),
        "unlinked-fees" => (
            true,
            "Nothing was generated: some paid annual fees are not linked to a scout, so those families may be invoiced again. Link them, or \
             tick the box to say you have checked these families."
                .into(),
        ),
        "preview-changed" => (true, "Nothing was generated: the preview changed since you loaded it. Review it again and press Generate.".into()),
        "failed" => (true, "Generating failed; nothing was recorded and no invoice numbers were used.".into()),
        _ => return None,
    })
}

fn troop_offset(st: &AppState) -> FixedOffset {
    st.catalog().annual_fee.as_ref().map(|c| *c.closes_at.offset()).unwrap_or(*st.catalog().closes_at.offset())
}

struct PageData {
    preview: Preview,
    rows: Vec<db::BillableCampout>,
    campouts: Vec<db::YearCampout>,
    surcharges: Vec<db::Surcharge>,
    products: Vec<db::QboProduct>,
    campout_products: HashMap<i64, db::CampoutProduct>,
    customer_upload: Option<db::StoredUpload>,
    product_upload: Option<db::StoredUpload>,
    batches: Vec<BatchView>,
    unlinked_fees: i64,
}

fn load_page(conn: &Connection, year: &str, rate: Option<i64>) -> rusqlite::Result<PageData> {
    let (preview, rows) = compute_preview(conn, year, rate)?;
    let (start, end) = trooptrack::scouting_year_range(year).map(|(a, b)| (a.to_string(), b.to_string())).unwrap_or_default();
    Ok(PageData {
        preview,
        rows,
        campouts: db::year_campouts(conn, &start, &end)?,
        surcharges: db::list_surcharges(conn)?,
        products: db::list_qbo_products(conn)?,
        campout_products: db::list_campout_products(conn)?.into_iter().map(|p| (p.tt_event_id, p)).collect(),
        customer_upload: db::latest_qbo_customer_upload(conn)?,
        product_upload: db::latest_qbo_product_upload(conn)?,
        batches: list_batches(conn)?,
        unlinked_fees: db::unlinked_paid_fee_count(conn, year)?,
    })
}

async fn resolve_year(st: &AppState, q: Option<String>) -> String {
    match q.map(|y| y.trim().to_string()).filter(|y| !y.is_empty()) {
        Some(y) => y,
        None => default_fee_year(st).await,
    }
}

async fn export_page(State(st): State<AppState>, AdminSession { email, .. }: AdminSession, Query(q): Query<ExportQuery>) -> Response {
    let year = resolve_year(&st, q.year).await;
    if trooptrack::scouting_year_range(&year).is_none() {
        return page(StatusCode::BAD_REQUEST, "The scouting year should start with its first year, like 2026-2027.");
    }
    let rate = campout_rate(&st, &year);
    let y = year.clone();
    let data = match st.db.call(move |c| load_page(c, &y, rate)).await {
        Ok(d) => d,
        Err(e) => {
            tracing::error!("admin: loading the QBO export page failed: {e:#}");
            return page(StatusCode::INTERNAL_SERVER_ERROR, "Could not load the export page.");
        }
    };
    tracing::info!(email, year, ready = data.preview.ready.len(), held = data.preview.held.len(), "admin viewed QBO export");
    let years = st.db.call(|c| db::annual_fee_years(c)).await.unwrap_or_default();
    let notice = q.notice.as_deref().and_then(notice_for);
    private_page("QuickBooks invoice export", &export_html(&st, &year, &years, rate, &data, notice))
}

fn money(c: i64) -> String {
    shared::format_cents(c)
}

fn export_html(st: &AppState, year: &str, years: &[String], rate: Option<i64>, d: &PageData, notice: Option<(bool, String)>) -> String {
    let esc = html_escape;
    let offset = troop_offset(st);
    let now = (st.now)();
    let catalog = st.catalog();
    let cfg = catalog.qbo_invoices.as_ref();
    let warn = cfg.map(|c| c.snapshot_warn_days).unwrap_or(DEFAULT_WARN_DAYS);
    let mut h = format!("<h1>QuickBooks invoice export {}</h1>", esc(year));
    if years.len() > 1 {
        let links: Vec<String> = years
            .iter()
            .map(|y| if y == year { format!("<strong>{}</strong>", esc(y)) } else { format!("<a href=\"{}\">{}</a>", export_url(y, None), esc(y)) })
            .collect();
        h += &format!("<p>Scouting years: {}</p>", links.join(" · "));
    }
    if let Some((err, m)) = notice {
        h += &format!("<p{}>{}</p>", if err { " class=\"alert\"" } else { "" }, esc(&m));
    }

    // Blockers: everything that stops "Generate".
    let mut blockers: Vec<String> = Vec::new();
    if cfg.is_none() {
        blockers.push(
            "No <code>qbo_invoices</code> block: turn on QuickBooks invoices in the <a href=\"/admin/settings\">shop settings</a> \
             and set the payment terms."
                .into(),
        );
    }
    if d.customer_upload.is_none() {
        blockers.push("No QBO customer snapshot: <a href=\"/admin/qbo-customers\">upload the Customer Contact List</a>.".into());
    }
    if d.product_upload.is_none() {
        blockers.push("No QBO product snapshot: <a href=\"/admin/qbo-products\">upload the Product/Service List</a>.".into());
    }
    if rate.is_none() {
        blockers.push(
            "No campout rate for this year: set the campout rate under Annual camping fee in the \
             <a href=\"/admin/settings\">shop settings</a> (and view the configured scouting year)."
                .into(),
        );
    }
    h += &snapshot_line("customer", d.customer_upload.as_ref(), now, Some(warn));
    h += &snapshot_line("product", d.product_upload.as_ref(), now, Some(warn));

    // Campout products.
    h += "<h2>Campout products</h2><p>Each campout is its own QBO product. Pick it from the product snapshot (create it in QBO and upload \
          a fresh product list first if it is new). A campout with no product, or whose product is not in the latest snapshot, is held \
          back. Changing a product affects future exports only.</p>";
    let present: Vec<&db::QboProduct> = d.products.iter().filter(|p| p.missing_since.is_none()).collect();
    let mut events: Vec<(i64, String, String, usize, usize)> = Vec::new();
    for c in &d.campouts {
        let date = c.activity_at.as_deref().and_then(|t| t.get(..10)).unwrap_or("").to_string();
        let total = d.rows.iter().filter(|r| r.tt_event_id == c.tt_event_id).count();
        let pending = d.rows.iter().filter(|r| r.tt_event_id == c.tt_event_id && r.invoice.is_none()).count();
        events.push((c.tt_event_id, c.title.clone(), date, total, pending));
    }
    if events.is_empty() {
        h += "<p>No campouts with billable attendance this year. <a href=\"/admin/trooptrack\">Sync from TroopTrack</a> if that is unexpected.</p>";
    } else if present.is_empty() {
        h += "<p class=\"alert\">The product snapshot has no products yet, so none can be picked.</p>";
    } else {
        h += "<p><label>Filter the product lists: <input type=\"search\" oninput=\"var q=this.value.toLowerCase();\
              document.querySelectorAll('select.prod option').forEach(function(o){if(o.value){o.hidden=q&&o.text.toLowerCase().indexOf(q)<0;}})\" \
              placeholder=\"type to narrow\"></label></p>";
    }
    if !events.is_empty() {
        let used_by: HashMap<&str, usize> = d.campout_products.values().fold(HashMap::new(), |mut m, p| {
            *m.entry(p.product_name.as_str()).or_default() += 1;
            m
        });
        h += "<div class=\"scroll\"><table><tr><th>Campout</th><th>Date</th><th>Scouts</th><th>Product</th><th>Unbillable / surcharges</th></tr>";
        for (id, title, date, total, pending) in &events {
            let current = d.campout_products.get(id).map(|p| p.product_name.as_str());
            let camp = d.campouts.iter().find(|c| c.tt_event_id == *id);
            let adjust = adjust_cell(year, *id, camp, &d.surcharges);
            if let Some(reason) = camp.and_then(|c| c.unbillable.as_deref()) {
                h += &format!(
                    "<tr id=\"ev-{id}\"><td>{}</td><td>{}</td><td class=\"n\">{}</td><td><span class=\"dup\">Unbillable: no fee and no surcharges</span></td><td>{adjust}</td></tr>",
                    esc(title),
                    esc(date),
                    camp.map(|c| c.attendees).unwrap_or(0),
                );
                let _ = reason;
                continue;
            }
            let mut status = String::new();
            if let Some(c) = current {
                let ok = present.iter().any(|p| p.full_name == c);
                status += &format!("<br>Current: <strong>{}</strong>", esc(c));
                if !ok {
                    status += " <span class=\"alert\">not in the latest product snapshot: held back</span>";
                }
                if c.contains(':') {
                    status += " <span class=\"dup\">contains a colon: unconfirmed whether the import wants the full name</span>";
                }
                if used_by.get(c).copied().unwrap_or(0) > 1 {
                    status += " <span class=\"dup\">shared with another campout</span>";
                }
            } else {
                status += "<br><span class=\"alert\">No product: held back</span>";
            }
            let mut opts = String::from("<option value=\"\">(choose a product)</option>");
            let suggested = rank_products(title, date, &d.products.iter().filter(|p| p.missing_since.is_none()).cloned().collect::<Vec<_>>(), 3);
            if !suggested.is_empty() {
                opts += "<optgroup label=\"Suggested\">";
                for s in &suggested {
                    opts += &format!("<option value=\"{0}\"{1}>{0}</option>", esc(s), if current == Some(s.as_str()) { " selected" } else { "" });
                }
                opts += "</optgroup>";
            }
            opts += "<optgroup label=\"All products\">";
            for p in &present {
                opts += &format!(
                    "<option value=\"{0}\"{1}>{0}{2}</option>",
                    esc(&p.full_name),
                    if current == Some(p.full_name.as_str()) { " selected" } else { "" },
                    if p.description.is_empty() { String::new() } else { format!(" - {}", esc(&p.description.replace(['\n', '\r'], " "))) }
                );
            }
            opts += "</optgroup>";
            let form = if present.is_empty() {
                String::new()
            } else {
                format!(
                    "<form method=\"post\" action=\"/admin/qbo-export\"><input type=\"hidden\" name=\"year\" value=\"{y}\">\
                     <input type=\"hidden\" name=\"event_id\" value=\"{id}\">\
                     <select class=\"prod\" name=\"product\">{opts}</select> \
                     <label><input type=\"checkbox\" name=\"share_ok\" value=\"1\"> another campout may use the same product</label> \
                     <button class=\"btn-primary\" type=\"submit\" name=\"action\" value=\"set_product\">Save</button>{clear}</form>",
                    y = esc(year),
                    clear = if current.is_some() { " <button class=\"btn-subtle\" type=\"submit\" name=\"action\" value=\"clear_product\">Clear</button>" } else { "" },
                )
            };
            h += &format!(
                "<tr id=\"ev-{id}\"><td>{}</td><td>{}</td><td class=\"n\">{total} ({pending} not invoiced)</td><td>{form}{status}</td><td>{adjust}</td></tr>",
                esc(title),
                esc(date)
            );
        }
        h += "</table></div>";
    }

    // Preview.
    h += "<h2>Preview</h2>";
    if let Some(c) = rate {
        h += &format!("<p>Rate: {} per campout.</p>", money(c));
    }
    let numbers: Vec<String> = (1..=d.preview.ready.len()).map(|i| format!("P{i}")).collect();
    let plan = qbo_csv::build_files(
        &BatchInfo {
            invoice_date: now.with_timezone(&offset).date_naive(),
            terms: cfg.map(|c| c.terms.clone()).unwrap_or_default(),
            note_to_customer: String::new(),
            memo: format!("Campouts {year}"),
        },
        &to_invoices(&d.preview.ready, &numbers),
    );
    match &plan {
        Ok(files) if !files.is_empty() => {
            h += "<table><tr><th>File</th><th>Customers</th><th>Invoices</th><th>Total</th><th>Products</th></tr>";
            for f in files {
                h += &format!(
                    "<tr><td>{}</td><td>{}</td><td class=\"n\">{}</td><td class=\"n\">{}</td><td>{}</td></tr>",
                    f.seq,
                    if f.kind == qbo_csv::CustomerKind::New { "NEW customers (tick \"add new customers\")" } else { "existing customers" },
                    f.invoice_count,
                    money(f.total_cents),
                    esc(&f.product_names.join(", "))
                );
            }
            h += &format!(
                "<tr><th colspan=\"2\">Total</th><td class=\"n\">{}</td><td class=\"n\">{}</td><td></td></tr></table>",
                files.iter().map(|f| f.invoice_count).sum::<usize>(),
                money(files.iter().map(|f| f.total_cents).sum())
            );
        }
        Ok(_) => h += "<p>Nothing is ready to export.</p>",
        Err(e) => {
            blockers.push(format!("The files cannot be built: {}", esc(&e.to_string())));
        }
    }
    h += &format!("<h3>Ready ({} invoices)</h3>", d.preview.ready.len());
    if d.preview.ready.is_empty() {
        h += "<p>None.</p>";
    } else {
        h += "<div class=\"scroll\"><table><tr><th>Customer</th><th>Kind</th><th>Scout</th><th>Campout</th><th>Date</th><th>Product</th><th>Amount</th></tr>";
        for inv in &d.preview.ready {
            for (i, l) in inv.lines.iter().enumerate() {
                let first = if i == 0 {
                    format!(
                        "<td rowspan=\"{}\">{}</td><td rowspan=\"{}\">{}</td>",
                        inv.lines.len(),
                        esc(&inv.customer),
                        inv.lines.len(),
                        if inv.kind == qbo_csv::CustomerKind::New { "new" } else { "existing" }
                    )
                } else {
                    String::new()
                };
                h += &format!(
                    "<tr>{first}<td>{}{}</td><td>{}{}</td><td>{}</td><td>{}</td><td class=\"n\">{}</td></tr>",
                    esc(&l.scout_name),
                    if l.active { "" } else { " <span class=\"dup\">inactive</span>" },
                    esc(&l.title),
                    l.surcharge.as_ref().map(|(_, label)| format!(" <strong>+ surcharge: {}</strong>", esc(label))).unwrap_or_default(),
                    l.date,
                    esc(&l.product),
                    money(l.amount_cents)
                );
            }
        }
        h += "</table></div>";
    }
    h += &format!("<h3>Held back ({} lines)</h3>", d.preview.held.len());
    if d.preview.held.is_empty() {
        h += "<p>None.</p>";
    } else {
        h += "<p>These wait for a later export once fixed. A household's invoice carries only its ready lines.</p>\
              <div class=\"scroll\"><table><tr><th>Scout</th><th>Campout</th><th>Date</th><th>Reason</th></tr>";
        for l in &d.preview.held {
            h += &format!(
                "<tr><td>{}</td><td>{}{}</td><td>{}</td><td>{}</td></tr>",
                esc(&l.scout_name),
                esc(&l.title),
                l.surcharge.as_ref().map(|label| format!(" <strong>+ surcharge: {}</strong>", esc(label))).unwrap_or_default(),
                esc(&l.date),
                esc(&l.reason.text())
            );
        }
        h += "</table></div>";
    }

    // Generate.
    let can = blockers.is_empty() && !d.preview.ready.is_empty();
    if !blockers.is_empty() {
        h += &format!("<ul class=\"alert\">{}</ul>", blockers.iter().map(|b| format!("<li>{b}</li>")).collect::<String>());
    }
    if d.unlinked_fees > 0 {
        h += &format!(
            "<p class=\"alert\">{} paid annual fee payment(s) for {} are not linked to a TroopTrack scout yet. Those scouts look unpaid \
             here and their families would be invoiced again. <a href=\"/admin/scout-matching?year={}\">Link them first</a>.</p>",
            d.unlinked_fees,
            esc(year),
            query_escape(year)
        );
    }
    h += &format!(
        "<form method=\"post\" action=\"/admin/qbo-export\"><input type=\"hidden\" name=\"year\" value=\"{}\">\
         <input type=\"hidden\" name=\"action\" value=\"generate\"><input type=\"hidden\" name=\"preview_hash\" value=\"{}\">{}\
         <button class=\"btn-primary\" type=\"submit\"{}>Generate invoice files</button> Generating assigns invoice numbers and marks these campouts invoiced.</form>",
        esc(year),
        preview_hash(&d.preview.ready),
        if d.unlinked_fees > 0 {
            "<p><label><input type=\"checkbox\" name=\"override_unlinked\" value=\"1\"> I have checked these families (they have not paid \
             the annual fee through Stripe)</label></p>"
        } else {
            ""
        },
        if can { "" } else { " disabled" }
    );

    // Batches.
    h += "<h2>Past batches</h2>";
    if d.batches.is_empty() {
        h += "<p>No batches yet.</p>";
    }
    for b in &d.batches {
        let void_note = match &b.voided {
            Some((by, at)) => format!(" <strong class=\"alert\">VOIDED by {} on {}</strong>", esc(by), local_date(at, offset)),
            None => String::new(),
        };
        h += &format!(
            "<h3 id=\"batch-{id}\">Batch {id}: {} ({}), invoice date {}, generated {} by {}{void_note}</h3>",
            esc(&b.year),
            esc(&b.year),
            esc(&b.invoice_date),
            local_date(&b.created_at, offset),
            esc(&b.created_by),
            id = b.id,
        );
        h += "<table><tr><th>File</th><th>Kind</th><th>Invoices</th><th>Total</th><th>Invoice numbers</th><th>Products used</th></tr>";
        for f in &b.files {
            h += &format!(
                "<tr><td>{}{}</td><td>{}</td><td class=\"n\">{}</td><td class=\"n\">{}</td><td>{} to {}</td><td>{}</td></tr>",
                if b.voided.is_some() {
                    esc(&f.filename)
                } else {
                    format!("<a href=\"/admin/qbo-export/file/{}/{}\">{}</a>", b.id, f.seq, esc(&f.filename))
                },
                if b.voided.is_some() { " <strong class=\"alert\">VOIDED (not downloadable)</strong>" } else { "" },
                if f.kind == "new" { "new customers" } else { "existing customers" },
                f.invoice_count,
                money(f.total_cents),
                esc(&f.first_no),
                esc(&f.last_no),
                esc(&f.products.join(", ")),
            );
        }
        h += "</table>";
        if b.voided.is_none() {
            let new_files: Vec<String> = b.files.iter().filter(|f| f.kind == "new").map(|f| f.seq.to_string()).collect();
            h += &format!(
                "<p>To import each file: in QuickBooks choose <em>Settings &gt; Import data &gt; Invoices</em>, upload the file, and choose date \
                 format <strong>MM/DD/YYYY</strong>. {} Compare the invoice count and total with QuickBooks's import summary (above). \
                 <em>Custom transaction numbers</em> must be turned on in QuickBooks <em>Account and settings</em>, or QuickBooks replaces our \
                 invoice numbers. The product snapshot was last uploaded {}.</p>",
                if new_files.is_empty() {
                    "Leave \"add new customers\" unticked for every file in this batch.".to_string()
                } else {
                    format!(
                        "Tick \"add new customers\" ONLY for file {} (the new-customer file); leave it unticked for the others.",
                        new_files.join(", ")
                    )
                },
                d.product_upload.as_ref().map(|u| esc(&u.record.uploaded_at)).unwrap_or_else(|| "never".into()),
            );
            h += &format!(
                "<form method=\"post\" action=\"/admin/qbo-export\"><input type=\"hidden\" name=\"year\" value=\"{}\">\
                 <input type=\"hidden\" name=\"action\" value=\"void\"><input type=\"hidden\" name=\"batch_id\" value=\"{}\">\
                 <label><input type=\"checkbox\" name=\"confirm\" value=\"yes\"> I understand: this makes the batch's campouts due again; \
                 its invoice numbers are not reused</label> <button class=\"btn-danger\" type=\"submit\">Void batch {}</button></form>",
                esc(year),
                b.id,
                b.id
            );
        }
    }
    h += "<p><a href=\"/admin/invoices\">Campout invoices</a> · <a href=\"/admin/households\">Households</a> · \
          <a href=\"/admin/qbo-customers\">QBO customers</a> · <a href=\"/admin/qbo-products\">QBO products</a> · <a href=\"/admin\">Back to admin</a></p>";
    h
}

/// The "Unbillable / surcharges" cell of a campout row.
fn adjust_cell(year: &str, id: i64, camp: Option<&db::YearCampout>, surcharges: &[db::Surcharge]) -> String {
    let esc = html_escape;
    let y = esc(year);
    let mut c = String::new();
    let marked = camp.and_then(|c| c.unbillable.as_deref());
    if let Some(reason) = marked {
        c += &format!(
            "<p>Marked unbillable{}. <form method=\"post\" action=\"/admin/qbo-export\" style=\"display:inline\"><input type=\"hidden\" name=\"year\" value=\"{y}\">\
             <input type=\"hidden\" name=\"event_id\" value=\"{id}\"><button type=\"submit\" name=\"action\" value=\"clear_unbillable\">Make billable again</button></form></p>",
            if reason.is_empty() { String::new() } else { format!(": {}", esc(reason)) }
        );
        return c;
    }
    for s in surcharges.iter().filter(|s| s.tt_event_id == id) {
        c += &format!(
            "<p>Surcharge <strong>{}</strong>: {} per scout ({} billed) \
             <form method=\"post\" action=\"/admin/qbo-export\" style=\"display:inline\"><input type=\"hidden\" name=\"year\" value=\"{y}\">\
             <input type=\"hidden\" name=\"surcharge_id\" value=\"{}\"><button type=\"submit\" name=\"action\" value=\"delete_surcharge\"{}>Remove</button></form></p>",
            esc(&s.label),
            money(s.amount_cents),
            s.billed,
            s.id,
            if s.billed > 0 { " disabled title=\"already invoiced: void the batch first\"" } else { "" }
        );
    }
    c += &format!(
        "<form method=\"post\" action=\"/admin/qbo-export\"><input type=\"hidden\" name=\"year\" value=\"{y}\"><input type=\"hidden\" name=\"event_id\" value=\"{id}\">\
         <input name=\"label\" placeholder=\"surcharge, e.g. Lodging\" maxlength=\"80\" size=\"18\"> $<input name=\"amount\" placeholder=\"0.00\" size=\"6\" inputmode=\"decimal\"> \
         <button type=\"submit\" name=\"action\" value=\"add_surcharge\">Add surcharge</button></form>\
         <form method=\"post\" action=\"/admin/qbo-export\"><input type=\"hidden\" name=\"year\" value=\"{y}\"><input type=\"hidden\" name=\"event_id\" value=\"{id}\">\
         <input name=\"reason\" placeholder=\"reason (optional)\" maxlength=\"120\" size=\"18\"> \
         <button type=\"submit\" name=\"action\" value=\"mark_unbillable\">Mark unbillable</button></form>"
    );
    c
}

/// Dollars as typed ("12", "12.5", "$12.50") to cents; None unless positive, at most two decimals
/// and at most $10,000.
pub fn parse_dollars(text: &str) -> Option<i64> {
    let t = text.trim().trim_start_matches('$').trim();
    let (whole, frac) = t.split_once('.').unwrap_or((t, ""));
    if whole.is_empty() && frac.is_empty() || frac.len() > 2 || !whole.chars().chain(frac.chars()).all(|c| c.is_ascii_digit()) || whole.len() > 5 {
        return None;
    }
    let cents = whole.parse::<i64>().unwrap_or(0) * 100 + format!("{frac:0<2}").parse::<i64>().unwrap_or(0);
    (1..=1_000_000).contains(&cents).then_some(cents)
}

// ---- Actions ----------------------------------------------------------------------------------------

async fn export_action(
    State(st): State<AppState>,
    AdminSession { email, .. }: AdminSession,
    headers: HeaderMap,
    Form(form): Form<HashMap<String, String>>,
) -> Response {
    if foreign_origin(&st, &headers) {
        tracing::warn!(email, "QBO export action rejected: foreign origin");
        return page(StatusCode::FORBIDDEN, "Request refused.");
    }
    let field = |k: &str| form.get(k).map(|v| v.trim()).unwrap_or("");
    let year = field("year").to_string();
    if trooptrack::scouting_year_range(&year).is_none() {
        return page(StatusCode::BAD_REQUEST, "Unknown scouting year.");
    }
    let back = |notice: &str| Redirect::to(&export_url(&year, Some(notice))).into_response();
    let failed = |e: anyhow::Error| {
        tracing::error!(email, "QBO export action failed: {e:#}");
        page(StatusCode::INTERNAL_SERVER_ERROR, "Could not complete that action; nothing was changed.")
    };
    let now = db::ts((st.now)());
    let rate = campout_rate(&st, &year);
    match field("action") {
        "set_product" | "clear_product" => {
            let Ok(event) = field("event_id").parse::<i64>() else {
                return page(StatusCode::BAD_REQUEST, "Unknown action.");
            };
            let setting = field("action") == "set_product";
            let product = field("product").to_string();
            let share_ok = field("share_ok") == "1";
            let (y, by) = (year.clone(), email.clone());
            let r = st
                .db
                .call(move |c| {
                    let (_, rows) = compute_preview(c, &y, rate)?;
                    if !rows.iter().any(|r| r.tt_event_id == event) {
                        return Ok("bad-event");
                    }
                    if !setting {
                        db::clear_campout_product(c, event)?;
                        return Ok("product-cleared");
                    }
                    if product.is_empty() || !product_usable(c, &product)? {
                        return Ok("bad-product");
                    }
                    let shared = db::list_campout_products(c)?.iter().any(|p| p.product_name == product && p.tt_event_id != event);
                    if shared && !share_ok {
                        return Ok("product-shared");
                    }
                    db::set_campout_product(c, event, &product, &by, &now)?;
                    Ok(if product.contains(':') { "product-set-colon" } else { "product-set" })
                })
                .await;
            match r {
                Ok(code) => {
                    tracing::info!(email, tt_event_id = event, result = code, "QBO campout product {}", if setting { "set" } else { "cleared" });
                    back(code)
                }
                Err(e) => failed(e),
            }
        }
        "mark_unbillable" | "clear_unbillable" | "add_surcharge" | "delete_surcharge" => {
            let action = field("action").to_string();
            let (y, by) = (year.clone(), email.clone());
            let event = field("event_id").parse::<i64>().ok();
            let surcharge_id = field("surcharge_id").parse::<i64>().ok();
            let (reason, label, amount) = (field("reason").to_string(), field("label").to_string(), parse_dollars(field("amount")));
            let r = st
                .db
                .call(move |c| {
                    let bad = |s: &str| s.contains(|ch: char| ch.is_control());
                    if action == "delete_surcharge" {
                        let Some(id) = surcharge_id else { return Ok("bad-surcharge") };
                        return Ok(if db::delete_surcharge(c, id)? { "surcharge-removed" } else { "surcharge-billed" });
                    }
                    let Some(event) = event else { return Ok("bad-event") };
                    let known = match trooptrack::scouting_year_range(&y) {
                        Some((a, b)) => db::year_campouts(c, &a.to_string(), &b.to_string())?.iter().any(|e| e.tt_event_id == event),
                        None => false,
                    };
                    if !known {
                        return Ok("bad-event");
                    }
                    Ok(match action.as_str() {
                        "mark_unbillable" => {
                            if bad(&reason) || reason.chars().count() > 120 {
                                "bad-surcharge"
                            } else if db::set_campout_unbillable(c, event, &reason, &by, &now)? {
                                "marked-unbillable"
                            } else {
                                "unbillable-invoiced"
                            }
                        }
                        "clear_unbillable" => {
                            db::clear_campout_unbillable(c, event)?;
                            "unbillable-cleared"
                        }
                        _ => match amount {
                            Some(cents) if !label.is_empty() && label.chars().count() <= 80 && !bad(&label) => {
                                db::add_surcharge(c, event, &label, cents, &by, &now)?;
                                "surcharge-added"
                            }
                            _ => "bad-surcharge",
                        },
                    })
                })
                .await;
            match r {
                Ok(code) => {
                    tracing::info!(email, action = field("action"), result = code, "QBO campout adjustment");
                    back(code)
                }
                Err(e) => failed(e),
            }
        }
        "generate" => {
            let Some(cfg) = st.catalog().qbo_invoices.clone() else {
                tracing::warn!(email, year, "QBO export refused: no qbo_invoices config");
                return back("refused");
            };
            let today = (st.now)().with_timezone(&troop_offset(&st)).date_naive();
            let (y, by) = (year.clone(), email.clone());
            let gen_form = GenerateForm { preview_hash: field("preview_hash").to_string(), override_unlinked: field("override_unlinked") == "1" };
            match st.db.call(move |c| generate(c, &y, rate, &cfg, today, &by, &now, &gen_form)).await {
                Ok(GenOutcome::Done { batch_id, invoices, files, lines }) => {
                    tracing::info!(email, year, batch_id, invoices, files, lines, "QBO export batch generated");
                    back(&format!("generated:{batch_id}:{invoices}:{files}:{lines}"))
                }
                Ok(GenOutcome::Nothing) => {
                    tracing::info!(email, year, "QBO export generated nothing");
                    back("nothing")
                }
                Ok(GenOutcome::UnlinkedFees(n)) => {
                    tracing::warn!(email, year, unlinked = n, "QBO export refused: unlinked paid annual fees");
                    back("unlinked-fees")
                }
                Ok(GenOutcome::PreviewChanged) => {
                    tracing::warn!(email, year, "QBO export refused: preview changed since it was shown");
                    back("preview-changed")
                }
                Ok(GenOutcome::Refused(why)) => {
                    tracing::warn!(email, year, why, "QBO export refused");
                    back("refused")
                }
                Err(e) => {
                    tracing::error!(email, year, "QBO export generation failed: {e:#}");
                    let _ = e;
                    page(StatusCode::INTERNAL_SERVER_ERROR, "Generating failed. Nothing was recorded and no invoice numbers were used.")
                }
            }
        }
        "void" => {
            let Ok(batch) = field("batch_id").parse::<i64>() else {
                return page(StatusCode::BAD_REQUEST, "Unknown action.");
            };
            if field("confirm") != "yes" {
                return back("void-unconfirmed");
            }
            let by = email.clone();
            match st.db.call(move |c| void_batch(c, batch, &by, &now)).await {
                Ok(VoidOutcome::Done(n)) => {
                    tracing::info!(email, batch_id = batch, cleared = n, "QBO export batch voided");
                    back(&format!("voided:{n}"))
                }
                Ok(VoidOutcome::NotFound) => back("void-gone"),
                Ok(VoidOutcome::AlreadyVoided) => back("already-voided"),
                Err(e) => failed(e),
            }
        }
        _ => page(StatusCode::BAD_REQUEST, "Unknown action."),
    }
}

async fn download_file(
    State(st): State<AppState>,
    AdminSession { email, .. }: AdminSession,
    Path((batch, seq)): Path<(i64, i64)>,
) -> Response {
    let found = st
        .db
        .call(move |c| {
            c.query_row(
                "SELECT f.filename, f.body, b.voided_at IS NOT NULL FROM qbo_export_files f JOIN qbo_export_batches b ON b.id = f.batch_id
                 WHERE f.batch_id = ?1 AND f.seq = ?2",
                params![batch, seq],
                |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, bool>(2)?)),
            )
            .optional()
        })
        .await;
    match found {
        Ok(Some((_, _, true))) => {
            tracing::warn!(email, batch_id = batch, seq, "QBO export file download refused: batch voided");
            page(
                StatusCode::GONE,
                "This batch was voided, so its file is no longer offered: its campouts are due again and its invoice numbers are retired. \
                 Importing it into QuickBooks would bill those families twice.",
            )
        }
        Ok(Some((filename, body, false))) => {
            tracing::info!(email, batch_id = batch, seq, "QBO export file downloaded");
            let safe: String = filename.chars().filter(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.')).collect();
            (
                [
                    (header::CONTENT_TYPE, "text/csv; charset=utf-8".to_string()),
                    (header::CONTENT_DISPOSITION, format!("attachment; filename=\"{safe}\"")),
                    (header::CACHE_CONTROL, "no-store".to_string()),
                    (header::X_CONTENT_TYPE_OPTIONS, "nosniff".to_string()),
                ],
                body.into_bytes(),
            )
                .into_response()
        }
        Ok(None) => page(StatusCode::NOT_FOUND, "No such file."),
        Err(e) => {
            tracing::error!("QBO export download failed: {e:#}");
            page(StatusCode::INTERNAL_SERVER_ERROR, "Could not read the file.")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dollars_parse_to_positive_cents() {
        for (t, c) in [("15", 1500), ("$15", 1500), (" 12.5 ", 1250), ("12.50", 1250), ("0.05", 5), (".5", 50), ("10000", 1_000_000)] {
            assert_eq!(parse_dollars(t), Some(c), "{t}");
        }
        for t in ["", "0", "0.00", "-3", "1.234", "abc", "1,000", "10000.01", "$", ".", "1e3"] {
            assert_eq!(parse_dollars(t), None, "{t}");
        }
    }

    fn p(name: &str, desc: &str) -> db::QboProduct {
        db::QboProduct {
            id: 0,
            full_name: name.into(),
            product_type: "Service".into(),
            description: desc.into(),
            sales_price: None,
            first_seen_upload: 1,
            last_seen_upload: 1,
            missing_since: None,
        }
    }

    #[test]
    fn products_are_ranked_by_month_and_title_words() {
        let products = vec![p("adkdep", "Adirondack deposit"), p("October Outing", ""), p("Klondike", "Winter derby")];
        assert_eq!(rank_products("Fall Campout", "2026-10-16", &products, 3), vec!["October Outing".to_string()]);
        assert_eq!(rank_products("Klondike Derby", "2027-01-23", &products, 3), vec!["Klondike".to_string()]);
        assert!(rank_products("Nothing alike", "", &products, 3).is_empty());
    }
}
