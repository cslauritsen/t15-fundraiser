//! Pure builder for QuickBooks Online invoice-import CSV files (spec: prompts/qbo_invoice_import
//! §2 and §7). No database, HTTP or clock: the caller supplies typed invoices already sorted.
//!
//! Output is UTF-8 without a byte-order mark (unlike the app's other CSV exports), LF line ends
//! like QBO's sample, and every line repeats the invoice-level cells.

use chrono::NaiveDate;
use std::collections::BTreeSet;

/// Exact header row of QBO's sample import file.
pub const HEADER: [&str; 14] = [
    "*InvoiceNo",
    "*Customer",
    "*InvoiceDate",
    "*DueDate",
    "Terms",
    "Location",
    "Memo",
    "Item(Product/Service)",
    "ItemDescription",
    "ItemQuantity",
    "ItemRate",
    "*ItemAmount",
    "Service Date",
    "Note to customer",
];

/// QBO's per-file limits.
pub const MAX_INVOICES_PER_FILE: usize = 100;
pub const MAX_ROWS_PER_FILE: usize = 1000;

/// Whether the invoice bills a customer already in QBO or one the import must create.
/// Variant order is the file order: existing-customer files come first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum CustomerKind {
    Existing,
    New,
}

impl CustomerKind {
    pub fn as_str(self) -> &'static str {
        match self {
            CustomerKind::Existing => "existing",
            CustomerKind::New => "new",
        }
    }
}

/// Cells shared by every invoice in one export.
#[derive(Debug, Clone)]
pub struct BatchInfo {
    /// Written as both invoice date and due date.
    pub invoice_date: NaiveDate,
    /// `Terms` cell (may be empty).
    pub terms: String,
    /// `Note to customer` cell (may be empty).
    pub note_to_customer: String,
    /// `Memo` cell, e.g. `Campouts 2026-2027`.
    pub memo: String,
}

/// One billed scout-campout.
#[derive(Debug, Clone)]
pub struct InvoiceLine {
    pub scout_name: String,
    pub campout_title: String,
    pub campout_date: NaiveDate,
    /// QBO product/service name, written verbatim.
    pub product_name: String,
    /// Must be positive.
    pub amount_cents: i64,
    /// Set for a surcharge line: its label, shown in the line description.
    pub surcharge: Option<String>,
}

#[derive(Debug, Clone)]
pub struct Invoice {
    pub invoice_no: String,
    /// QBO display name, written verbatim.
    pub customer: String,
    pub kind: CustomerKind,
    pub lines: Vec<InvoiceLine>,
}

/// One generated CSV file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QboFile {
    pub kind: CustomerKind,
    /// 1-based, counted across all files of the batch (existing files first).
    pub seq: u32,
    pub filename: String,
    pub bytes: Vec<u8>,
    pub invoice_count: usize,
    pub total_cents: i64,
    /// Sorted, distinct.
    pub product_names: Vec<String>,
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum QboCsvError {
    #[error("invoice {0:?} has an empty customer name")]
    EmptyCustomer(String),
    #[error("an invoice has an empty invoice number")]
    EmptyInvoiceNo,
    #[error("invoice {0:?} has a line with an empty product name")]
    EmptyProduct(String),
    #[error("duplicate invoice number {0:?}")]
    DuplicateInvoiceNo(String),
    #[error("invoice {invoice_no:?}: {field} contains a tab or line break")]
    ControlCharacter { invoice_no: String, field: &'static str },
    #[error("invoice {0:?} has no lines")]
    NoLines(String),
    #[error("invoice {invoice_no:?} has a non-positive amount ({amount_cents} cents)")]
    NonPositiveAmount { invoice_no: String, amount_cents: i64 },
    #[error("invoice {invoice_no:?} has {rows} lines; a file holds at most {MAX_ROWS_PER_FILE}")]
    TooManyRows { invoice_no: String, rows: usize },
    #[error("batch {0} contains a line break")]
    BatchFieldLineBreak(&'static str),
}

fn has_tab_or_break(s: &str) -> bool {
    s.contains(['\t', '\n', '\r'])
}

/// Replace each run of line breaks by one space.
fn collapse_breaks(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut in_break = false;
    for c in s.chars() {
        if c == '\n' || c == '\r' {
            if !in_break {
                out.push(' ');
            }
            in_break = true;
        } else {
            in_break = false;
            out.push(c);
        }
    }
    out
}

fn mdy(d: NaiveDate) -> String {
    d.format("%m/%d/%Y").to_string()
}

fn money(cents: i64) -> String {
    format!("{}.{:02}", cents / 100, cents % 100)
}

fn validate(batch: &BatchInfo, invoices: &[Invoice]) -> Result<(), QboCsvError> {
    for (name, v) in [("terms", &batch.terms), ("note to customer", &batch.note_to_customer), ("memo", &batch.memo)] {
        if v.contains(['\n', '\r']) {
            return Err(QboCsvError::BatchFieldLineBreak(name));
        }
    }
    let mut seen = BTreeSet::new();
    for inv in invoices {
        let no = inv.invoice_no.clone();
        if inv.invoice_no.trim().is_empty() {
            return Err(QboCsvError::EmptyInvoiceNo);
        }
        if has_tab_or_break(&inv.invoice_no) {
            return Err(QboCsvError::ControlCharacter { invoice_no: no, field: "invoice number" });
        }
        if !seen.insert(inv.invoice_no.as_str()) {
            return Err(QboCsvError::DuplicateInvoiceNo(no));
        }
        if inv.customer.trim().is_empty() {
            return Err(QboCsvError::EmptyCustomer(no));
        }
        if has_tab_or_break(&inv.customer) {
            return Err(QboCsvError::ControlCharacter { invoice_no: no, field: "customer" });
        }
        if inv.lines.is_empty() {
            return Err(QboCsvError::NoLines(no));
        }
        if inv.lines.len() > MAX_ROWS_PER_FILE {
            return Err(QboCsvError::TooManyRows { invoice_no: no, rows: inv.lines.len() });
        }
        for l in &inv.lines {
            if l.product_name.trim().is_empty() {
                return Err(QboCsvError::EmptyProduct(no));
            }
            if has_tab_or_break(&l.product_name) {
                return Err(QboCsvError::ControlCharacter { invoice_no: no, field: "product name" });
            }
            if l.amount_cents <= 0 {
                return Err(QboCsvError::NonPositiveAmount { invoice_no: no, amount_cents: l.amount_cents });
            }
        }
    }
    Ok(())
}

/// Build the import files. Invoice and line order are preserved; existing-customer invoices are
/// written first, in files that never contain new-customer invoices. Returns no files for no
/// invoices.
pub fn build_files(batch: &BatchInfo, invoices: &[Invoice]) -> Result<Vec<QboFile>, QboCsvError> {
    validate(batch, invoices)?;
    let mut files = Vec::new();
    for kind in [CustomerKind::Existing, CustomerKind::New] {
        let mut chunk: Vec<&Invoice> = Vec::new();
        let mut rows = 0;
        for inv in invoices.iter().filter(|i| i.kind == kind) {
            if chunk.len() == MAX_INVOICES_PER_FILE || rows + inv.lines.len() > MAX_ROWS_PER_FILE {
                let seq = files.len() as u32 + 1;
                files.push(render(batch, kind, seq, &chunk));
                chunk.clear();
                rows = 0;
            }
            rows += inv.lines.len();
            chunk.push(inv);
        }
        if !chunk.is_empty() {
            let seq = files.len() as u32 + 1;
            files.push(render(batch, kind, seq, &chunk));
        }
    }
    Ok(files)
}

fn render(batch: &BatchInfo, kind: CustomerKind, seq: u32, invoices: &[&Invoice]) -> QboFile {
    let date = mdy(batch.invoice_date);
    let mut w = csv::Writer::from_writer(Vec::new());
    w.write_record(HEADER).expect("write to Vec");
    let mut total_cents = 0;
    let mut products = BTreeSet::new();
    for inv in invoices {
        for l in &inv.lines {
            total_cents += l.amount_cents;
            products.insert(l.product_name.clone());
            let mut desc = format!(
                "{}: {} ({})",
                collapse_breaks(&l.scout_name),
                collapse_breaks(&l.campout_title),
                l.campout_date.format("%-m/%-d/%Y")
            );
            if let Some(label) = &l.surcharge {
                desc += &format!(" - surcharge: {}", collapse_breaks(label));
            }
            let amount = money(l.amount_cents);
            w.write_record([
                inv.invoice_no.as_str(),
                &inv.customer,
                &date,
                &date,
                &batch.terms,
                "",
                &batch.memo,
                &l.product_name,
                &desc,
                "1",
                &amount,
                &amount,
                &mdy(l.campout_date),
                &batch.note_to_customer,
            ])
            .expect("write to Vec");
        }
    }
    QboFile {
        kind,
        seq,
        filename: format!("qbo-invoices-{}-{seq}.csv", kind.as_str()),
        bytes: w.into_inner().expect("flush to Vec"),
        invoice_count: invoices.len(),
        total_cents,
        product_names: products.into_iter().collect(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn d(y: i32, m: u32, day: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(y, m, day).unwrap()
    }

    fn batch() -> BatchInfo {
        BatchInfo {
            invoice_date: d(2026, 12, 5),
            terms: "Net 30".into(),
            note_to_customer: "Thank you, Troop 15".into(),
            memo: "Campouts 2026-2027".into(),
        }
    }

    fn line(scout: &str, title: &str, date: NaiveDate, product: &str, cents: i64) -> InvoiceLine {
        InvoiceLine {
            scout_name: scout.into(),
            campout_title: title.into(),
            campout_date: date,
            product_name: product.into(),
            amount_cents: cents,
            surcharge: None,
        }
    }

    fn inv(no: &str, customer: &str, kind: CustomerKind, lines: Vec<InvoiceLine>) -> Invoice {
        Invoice { invoice_no: no.into(), customer: customer.into(), kind, lines }
    }

    fn simple(no: usize, kind: CustomerKind, nlines: usize) -> Invoice {
        let lines = (0..nlines).map(|i| line("Alex Doe", "Camp", d(2026, 10, 1 + i as u32 % 28), "oct", 4000)).collect();
        inv(&format!("T{no}"), &format!("Family {no}"), kind, lines)
    }

    fn parse(f: &QboFile) -> Vec<Vec<String>> {
        csv::ReaderBuilder::new()
            .has_headers(false)
            .from_reader(f.bytes.as_slice())
            .records()
            .map(|r| r.unwrap().iter().map(String::from).collect())
            .collect()
    }

    #[test]
    fn golden_file() {
        let invoices = vec![
            inv(
                "1001",
                "Smith, Pat",
                CustomerKind::Existing,
                vec![
                    line("Sam Smith", "Fall \"Rendezvous\"", d(2026, 10, 3), "October Outing", 4000),
                    line("Kim Smith", "Lake\nTrip", d(2026, 11, 14), "November Outing", 4500),
                ],
            ),
            inv(
                "1002",
                "O'Neil/Sam (Alex)",
                CustomerKind::Existing,
                vec![line("Alex O'Neil", "Café Hike", d(2026, 10, 3), "October Outing", 4000)],
            ),
            inv(
                "1003",
                "Zoë  Müller 2",
                CustomerKind::New,
                vec![line("Zoë Müller", "Fall Rendezvous", d(2026, 10, 3), "October Outing", 4000)],
            ),
        ];
        let files = build_files(&batch(), &invoices).unwrap();
        assert_eq!(files.len(), 2);
        let expected_existing = include_bytes!("../tests/fixtures/qbo_invoices_existing_golden.csv");
        let expected_new = include_bytes!("../tests/fixtures/qbo_invoices_new_golden.csv");
        assert_eq!(files[0].bytes, expected_existing, "{}", String::from_utf8_lossy(&files[0].bytes));
        assert_eq!(files[1].bytes, expected_new, "{}", String::from_utf8_lossy(&files[1].bytes));
        assert_eq!(files[0].filename, "qbo-invoices-existing-1.csv");
        assert_eq!(files[1].filename, "qbo-invoices-new-2.csv");
        assert_eq!(files[0].total_cents, 12500);
        assert_eq!(files[0].invoice_count, 2);
        assert_eq!(files[0].product_names, vec!["November Outing", "October Outing"]);
    }

    #[test]
    fn header_matches_sample_and_no_bom() {
        let sample = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/../samples/sample_invoice_import.csv")).unwrap();
        let first = sample.lines().next().unwrap();
        let files = build_files(&batch(), &[simple(1, CustomerKind::Existing, 1)]).unwrap();
        let bytes = &files[0].bytes;
        assert!(!bytes.starts_with(&[0xEF, 0xBB, 0xBF]));
        let got = std::str::from_utf8(bytes).unwrap().lines().next().unwrap();
        assert_eq!(got, first);
        assert_eq!(HEADER.join(","), first);
    }

    #[test]
    fn invoice_cells_repeat_on_every_line() {
        let i = inv(
            "7",
            "Fam",
            CustomerKind::Existing,
            vec![
                line("A B", "One", d(2026, 1, 2), "p1", 4000),
                line("A B", "Two", d(2026, 2, 3), "p2", 4000),
                line("C D", "Two", d(2026, 2, 3), "p2", 4000),
            ],
        );
        let rows = parse(&build_files(&batch(), &[i]).unwrap()[0]);
        assert_eq!(rows.len(), 4);
        for r in &rows[1..] {
            assert_eq!(&r[..5], ["7", "Fam", "12/05/2026", "12/05/2026", "Net 30"]);
            assert_eq!(r[5], "");
            assert_eq!(r[6], "Campouts 2026-2027");
            assert_eq!(r[9], "1");
            assert_eq!(r[13], "Thank you, Troop 15");
        }
        assert_eq!(rows[1][8], "A B: One (1/2/2026)");
        assert_eq!(rows[1][12], "01/02/2026");
        assert_eq!(rows[3][7], "p2");
    }

    #[test]
    fn splits_at_100_invoices() {
        let invs: Vec<_> = (1..=101).map(|n| simple(n, CustomerKind::Existing, 1)).collect();
        let files = build_files(&batch(), &invs).unwrap();
        assert_eq!(files.len(), 2);
        assert_eq!((files[0].invoice_count, files[1].invoice_count), (100, 1));
        assert_eq!((files[0].seq, files[1].seq), (1, 2));
        assert_eq!(files[1].filename, "qbo-invoices-existing-2.csv");
    }

    #[test]
    fn row_boundary_never_splits_invoice() {
        // 9 invoices of 100 rows = 900; a 150-row invoice would make 1050, so it starts file 2.
        let mut invs: Vec<_> = (1..=9).map(|n| simple(n, CustomerKind::Existing, 100)).collect();
        invs.push(simple(10, CustomerKind::Existing, 150));
        invs.push(simple(11, CustomerKind::Existing, 1));
        let files = build_files(&batch(), &invs).unwrap();
        assert_eq!(files.len(), 2);
        assert_eq!(parse(&files[0]).len() - 1, 900);
        assert_eq!(parse(&files[1]).len() - 1, 151);
        // Exactly 1,000 rows fits in one file.
        let invs: Vec<_> = (1..=10).map(|n| simple(n, CustomerKind::Existing, 100)).collect();
        let files = build_files(&batch(), &invs).unwrap();
        assert_eq!(files.len(), 1);
        assert_eq!(parse(&files[0]).len() - 1, 1000);
        // Each invoice number appears in exactly one file.
        let invs: Vec<_> = (1..=30).map(|n| simple(n, CustomerKind::Existing, 70)).collect();
        let files = build_files(&batch(), &invs).unwrap();
        let mut owners = std::collections::HashMap::new();
        for (fi, f) in files.iter().enumerate() {
            assert!(parse(f).len() - 1 <= 1000);
            for r in &parse(f)[1..] {
                assert_eq!(*owners.entry(r[0].clone()).or_insert(fi), fi);
            }
        }
    }

    #[test]
    fn oversized_invoice_is_an_error() {
        let r = build_files(&batch(), &[simple(1, CustomerKind::Existing, 1001)]);
        assert!(matches!(r, Err(QboCsvError::TooManyRows { rows: 1001, .. })));
    }

    #[test]
    fn kinds_never_share_a_file() {
        let invs = vec![
            simple(1, CustomerKind::New, 1),
            simple(2, CustomerKind::Existing, 1),
            simple(3, CustomerKind::New, 1),
        ];
        let files = build_files(&batch(), &invs).unwrap();
        assert_eq!(files.len(), 2);
        assert_eq!(files[0].kind, CustomerKind::Existing);
        assert_eq!(files[1].kind, CustomerKind::New);
        assert_eq!(files[1].invoice_count, 2);
        let nums: Vec<_> = parse(&files[1])[1..].iter().map(|r| r[0].clone()).collect();
        assert_eq!(nums, ["T1", "T3"]);
    }

    #[test]
    fn tricky_names_round_trip() {
        let names = ["Smith, Pat", "O'Neil/Sam (Alex)", "Zoë Müller", "Jo  Lee", "Pat \"PJ\" Kim", "Family 2", " Lead Space"];
        let invs: Vec<_> = names
            .iter()
            .enumerate()
            .map(|(i, n)| inv(&format!("{i}"), n, CustomerKind::Existing, vec![line("S T", "Camp", d(2026, 5, 5), "p", 100)]))
            .collect();
        let rows = parse(&build_files(&batch(), &invs).unwrap()[0]);
        for (i, n) in names.iter().enumerate() {
            assert_eq!(rows[i + 1][1], *n);
        }
    }

    #[test]
    fn amounts_totals_and_products() {
        let i = inv(
            "1",
            "F",
            CustomerKind::Existing,
            vec![
                line("A B", "C", d(2026, 5, 5), "zed", 4000),
                line("A B", "D", d(2026, 5, 6), "abc", 5),
                line("A B", "E", d(2026, 5, 7), "zed", 12345),
            ],
        );
        let f = &build_files(&batch(), &[i]).unwrap()[0];
        let rows = parse(f);
        let amts: Vec<_> = rows[1..].iter().map(|r| (r[10].clone(), r[11].clone())).collect();
        assert_eq!(amts[0], ("40.00".into(), "40.00".into()));
        assert_eq!(amts[1].1, "0.05");
        assert_eq!(amts[2].1, "123.45");
        assert_eq!(f.total_cents, 16350);
        assert_eq!(f.product_names, ["abc", "zed"]);
    }

    #[test]
    fn defensive_errors() {
        let ok = || simple(1, CustomerKind::Existing, 1);
        let run = |i: Invoice| build_files(&batch(), &[i]).unwrap_err();
        let mut i = ok();
        i.customer = " ".into();
        assert!(matches!(run(i), QboCsvError::EmptyCustomer(_)));
        let mut i = ok();
        i.invoice_no = "".into();
        assert_eq!(run(i), QboCsvError::EmptyInvoiceNo);
        let mut i = ok();
        i.lines[0].product_name = "".into();
        assert!(matches!(run(i), QboCsvError::EmptyProduct(_)));
        let mut i = ok();
        i.customer = "A\tB".into();
        assert!(matches!(run(i), QboCsvError::ControlCharacter { field: "customer", .. }));
        let mut i = ok();
        i.lines[0].product_name = "A\nB".into();
        assert!(matches!(run(i), QboCsvError::ControlCharacter { field: "product name", .. }));
        let mut i = ok();
        i.lines.clear();
        assert!(matches!(run(i), QboCsvError::NoLines(_)));
        for bad in [0, -4000] {
            let mut i = ok();
            i.lines[0].amount_cents = bad;
            assert!(matches!(run(i), QboCsvError::NonPositiveAmount { .. }));
        }
        assert_eq!(build_files(&batch(), &[ok(), ok()]).unwrap_err(), QboCsvError::DuplicateInvoiceNo("T1".into()));
        assert!(build_files(&batch(), &[]).unwrap().is_empty());
    }
}
