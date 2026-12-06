//! Reader for QuickBooks Online report exports (Customer Contact List, Product/Service List),
//! saved as `.xlsx` or `.csv`, plus the customer and product parsers on top of it.
//!
//! The reports share a layout: title rows, a blank row, a header row, data, then a timestamp
//! row. The header is found by its labels (not by position), so the extra empty column A of the
//! customer export does not matter. Cells are returned verbatim: a display name or product name
//! is the key QBO matches on, so it is never trimmed or normalised.
//! See prompts/qbo_invoice_import.prompt.md sections 5 and 7a.

use crate::db::{QboCustomerRow, QboProductRow};
use std::collections::{BTreeMap, HashSet};
use std::io::Cursor;

/// QBO's display name limit.
pub const MAX_NAME_CHARS: usize = 100;

/// One data row, keyed by header label.
pub type Row = BTreeMap<String, String>;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Report {
    pub rows: Vec<Row>,
    /// The report's trailing timestamp row (trimmed), when it has one.
    pub stamp: Option<String>,
}

/// A user-facing reason a file was refused.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct ReportError(pub String);

fn err<T>(msg: impl Into<String>) -> Result<T, ReportError> {
    Err(ReportError(msg.into()))
}

/// Read `bytes` (xlsx or csv, told apart by content, not file name) and return the data rows under
/// the first row that contains every label in `required`.
pub fn read_report(bytes: &[u8], required: &[&str]) -> Result<Report, ReportError> {
    let grid = if bytes.starts_with(b"PK\x03\x04") {
        read_xlsx(bytes)?
    } else if bytes.starts_with(&[0xD0, 0xCF, 0x11, 0xE0]) {
        return err("This is an old-style .xls file. Export the report as .xlsx or .csv instead.");
    } else {
        read_csv(bytes)?
    };
    parse_grid(grid, required)
}

/// An .xlsx is a zip: refuse one that declares more than this much unpacked data, or this many
/// entries, before calamine inflates it (a 5 MB upload can otherwise expand to gigabytes).
const MAX_XLSX_UNPACKED_BYTES: u64 = 50 * 1024 * 1024;
const MAX_XLSX_ENTRIES: usize = 200;

fn check_zip_limits(bytes: &[u8]) -> Result<(), ReportError> {
    let mut zip = zip::ZipArchive::new(Cursor::new(bytes)).map_err(|e| ReportError(format!("Could not read the .xlsx file: {e}")))?;
    if zip.len() > MAX_XLSX_ENTRIES {
        return err(format!("The .xlsx file has too many parts ({}; the limit is {MAX_XLSX_ENTRIES}).", zip.len()));
    }
    let mut total: u64 = 0;
    for i in 0..zip.len() {
        let entry = zip.by_index_raw(i).map_err(|e| ReportError(format!("Could not read the .xlsx file: {e}")))?;
        total = total.saturating_add(entry.size());
        if total > MAX_XLSX_UNPACKED_BYTES {
            return err("The .xlsx file is too large once unpacked (the limit is 50 MB). Export the report again.");
        }
    }
    Ok(())
}

fn read_xlsx(bytes: &[u8]) -> Result<Vec<Vec<String>>, ReportError> {
    use calamine::{Reader, Xlsx};
    check_zip_limits(bytes)?;
    let mut wb: Xlsx<_> =
        Xlsx::new(Cursor::new(bytes)).map_err(|e| ReportError(format!("Could not read the .xlsx file: {e}")))?;
    let Some(sheet) = wb.sheet_names().first().cloned() else {
        return err("The workbook has no sheets.");
    };
    let range = wb.worksheet_range(&sheet).map_err(|e| ReportError(format!("Could not read the first sheet: {e}")))?;
    // Cell positions are relative to the used range, so leading empty rows/columns do not matter.
    Ok(range.rows().map(|r| r.iter().map(cell_text).collect()).collect())
}

fn cell_text(d: &calamine::Data) -> String {
    use calamine::Data;
    match d {
        Data::Empty => String::new(),
        Data::String(s) => s.clone(),
        Data::Int(i) => i.to_string(),
        Data::Float(f) if f.fract() == 0.0 && f.abs() < 1e15 => format!("{}", *f as i64),
        Data::Float(f) => f.to_string(),
        Data::Bool(b) => b.to_string(),
        other => other.to_string(),
    }
}

fn read_csv(bytes: &[u8]) -> Result<Vec<Vec<String>>, ReportError> {
    let bytes = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF][..]).unwrap_or(bytes);
    let text = std::str::from_utf8(bytes).map_err(|_| ReportError("The file is not valid UTF-8 text.".into()))?;
    let mut rdr = csv::ReaderBuilder::new().has_headers(false).flexible(true).from_reader(text.as_bytes());
    let mut grid = Vec::new();
    for rec in rdr.records() {
        let rec = rec.map_err(|e| ReportError(format!("Could not read the CSV file: {e}")))?;
        grid.push(rec.iter().map(str::to_string).collect());
    }
    Ok(grid)
}

fn is_blank(row: &[String]) -> bool {
    row.iter().all(|c| c.trim().is_empty())
}

/// A QBO timestamp footer such as ` Saturday, December 05, 2026 08:46 PM GMT-05:00`.
fn looks_like_stamp(s: &str) -> bool {
    let s = s.trim();
    const DAYS: [&str; 7] = ["Monday", "Tuesday", "Wednesday", "Thursday", "Friday", "Saturday", "Sunday"];
    (DAYS.iter().any(|d| s.starts_with(d)) || s.contains("GMT") || s.contains("UTC")) && s.chars().any(|c| c.is_ascii_digit())
}

fn parse_grid(mut grid: Vec<Vec<String>>, required: &[&str]) -> Result<Report, ReportError> {
    let header_at = grid.iter().position(|row| {
        let labels: HashSet<&str> = row.iter().map(|c| c.trim()).collect();
        required.iter().all(|r| labels.contains(r))
    });
    let Some(h) = header_at else {
        return err(format!(
            "No header row found. This does not look like the expected QuickBooks report: it needs a row with the columns {}.",
            required.join(", ")
        ));
    };
    let header: Vec<String> = grid[h].iter().map(|c| c.trim().to_string()).collect();
    let mut data = grid.split_off(h + 1);
    // The timestamp footer: the last non-blank row, when it is a single timestamp-looking cell.
    let mut stamp = None;
    while data.last().is_some_and(|r| is_blank(r)) {
        data.pop();
    }
    if let Some(last) = data.last() {
        let filled: Vec<&String> = last.iter().filter(|c| !c.trim().is_empty()).collect();
        if filled.len() == 1 && looks_like_stamp(filled[0]) {
            stamp = Some(filled[0].trim().to_string());
            data.pop();
        }
    }
    let mut rows = Vec::new();
    for cells in data {
        let mut row = Row::new();
        for (label, cell) in header.iter().zip(cells.iter()) {
            if !label.is_empty() {
                // Line breaks inside cells are normalised so csv and xlsx agree.
                row.insert(label.clone(), cell.replace("\r\n", "\n").replace('\r', "\n"));
            }
        }
        // Rows with nothing under a known column (blank rows, a stray footer in column A) are skipped.
        if row.values().any(|v| !v.trim().is_empty()) {
            rows.push(row);
        }
    }
    Ok(Report { rows, stamp })
}

/// A name that is stored and later written to the invoice CSV: at most 100 characters, no control
/// characters at all (line breaks included).
fn check_name(kind: &str, name: &str) -> Result<(), ReportError> {
    if name.trim().is_empty() {
        return err(format!("A {kind} row has no name."));
    }
    if name.chars().count() > MAX_NAME_CHARS {
        let shown: String = name.chars().take(40).collect();
        return err(format!("The {kind} name \"{shown}...\" is longer than {MAX_NAME_CHARS} characters."));
    }
    if let Some(c) = name.chars().find(|c| c.is_control()) {
        return err(format!("The {kind} name {name:?} contains a control character (U+{:04X}).", c as u32));
    }
    Ok(())
}

fn reject_duplicates<'a>(kind: &str, names: impl Iterator<Item = &'a str>) -> Result<(), ReportError> {
    let mut seen = HashSet::new();
    for n in names {
        if !seen.insert(n.trim()) {
            return err(format!("The {kind} name {n:?} appears more than once."));
        }
    }
    Ok(())
}

fn get(row: &Row, label: &str) -> String {
    row.get(label).cloned().unwrap_or_default()
}

/// Parse the QBO Customer Contact List export.
pub fn parse_customers(bytes: &[u8]) -> Result<(Vec<QboCustomerRow>, Option<String>), ReportError> {
    let report = read_report(bytes, &["Customer", "Email"])?;
    let mut out = Vec::new();
    for row in &report.rows {
        let name = get(row, "Customer");
        check_name("customer", &name)?;
        out.push(QboCustomerRow {
            display_name: name,
            emails: get(row, "Email"),
            full_name: get(row, "Full Name"),
            phone: get(row, "Phone Numbers"),
            billing_address: get(row, "Billing Address"),
        });
    }
    if out.is_empty() {
        return err("The file has a header row but no customers.");
    }
    reject_duplicates("customer", out.iter().map(|r| r.display_name.as_str()))?;
    Ok((out, report.stamp))
}

/// Parse the QBO Product/Service List export.
pub fn parse_products(bytes: &[u8]) -> Result<(Vec<QboProductRow>, Option<String>), ReportError> {
    let report = read_report(bytes, &["Product/Service full name", "Type"])?;
    let mut out = Vec::new();
    for row in &report.rows {
        let name = get(row, "Product/Service full name");
        check_name("product", &name)?;
        let price = get(row, "Sales price");
        out.push(QboProductRow {
            full_name: name,
            product_type: get(row, "Type"),
            description: get(row, "Memo/Description"),
            sales_price: Some(price).filter(|p| !p.trim().is_empty()),
        });
    }
    if out.is_empty() {
        return err("The file has a header row but no products.");
    }
    reject_duplicates("product", out.iter().map(|r| r.full_name.as_str()))?;
    Ok((out, report.stamp))
}

#[cfg(test)]
mod tests {
    use super::*;
    use rust_xlsxwriter::Workbook;

    pub const PRODUCT_SAMPLE: &[u8] = include_bytes!("../../samples/Troop 15_Product_Service List.csv");

    /// Invented customers laid out like the real export: titles, blank row, header in B-G with an
    /// empty column A, data, timestamp footer in column A.
    const CUSTOMERS: &[[&str; 6]] = &[
        ["Pat Smith (Alex)", "555-0100", "pat@example.org", "Pat Smith", "1 Main St\nExampleville OH 44000", ""],
        ["Smith, Pat", "", "pat@example.org, alex@example.org", "", "", "2 Elm St"],
        ["Pat/Sam Smith (Alex)", "", "", "Pat Smith", "", ""],
        ["Pat O'Neil (Jo)", "", "oneil@example.org", "", "", ""],
        ["Zoë  Müller 2", "", "", "", "", ""],
    ];

    pub fn customers_xlsx() -> Vec<u8> {
        let mut wb = Workbook::new();
        let ws = wb.add_worksheet();
        ws.write_string(0, 0, "Troop 99").unwrap();
        ws.write_string(1, 0, "Customer Contact List").unwrap();
        let labels = ["Customer", "Phone Numbers", "Email", "Full Name", "Billing Address", "Shipping Address"];
        for (c, l) in labels.iter().enumerate() {
            ws.write_string(3, c as u16 + 1, *l).unwrap();
        }
        for (r, row) in CUSTOMERS.iter().enumerate() {
            for (c, v) in row.iter().enumerate() {
                if !v.is_empty() {
                    ws.write_string(r as u32 + 4, c as u16 + 1, *v).unwrap();
                }
            }
        }
        ws.write_string(CUSTOMERS.len() as u32 + 4, 0, " Saturday, December 05, 2026 08:46 PM GMT-05:00").unwrap();
        wb.save_to_buffer().unwrap()
    }

    pub fn customers_csv() -> Vec<u8> {
        let mut s = String::from("\u{feff}Troop 99,,,,,,\r\nCustomer Contact List,,,,,,\r\n,,,,,,\r\n");
        s += ",Customer,Phone Numbers,Email,Full Name,Billing Address,Shipping Address\r\n";
        for row in CUSTOMERS {
            s += ",";
            s += &row.iter().map(|v| format!("\"{}\"", v.replace('"', "\"\"").replace('\n', "\r\n"))).collect::<Vec<_>>().join(",");
            s += "\r\n";
        }
        s += "\r\n\" Saturday, December 05, 2026 08:46 PM GMT-05:00\",,,,,,\r\n";
        s.into_bytes()
    }

    #[test]
    fn xlsx_with_an_inflated_declared_size_or_too_many_entries_is_refused() {
        // Patch the central directory's uncompressed-size field (offset 24 of each PK\x01\x02 record).
        let mut bytes = customers_xlsx();
        assert!(parse_customers(&bytes).is_ok());
        let mut patched = 0;
        let mut i = 0;
        while i + 28 < bytes.len() {
            if &bytes[i..i + 4] == b"PK\x01\x02" {
                bytes[i + 24..i + 28].copy_from_slice(&(60u32 * 1024 * 1024).to_le_bytes());
                patched += 1;
                i += 46;
            } else {
                i += 1;
            }
        }
        assert!(patched > 0);
        let e = parse_customers(&bytes).unwrap_err();
        assert!(e.0.contains("too large once unpacked"), "{e}");

        let mut buf = Cursor::new(Vec::new());
        {
            let mut w = zip::ZipWriter::new(&mut buf);
            for n in 0..=MAX_XLSX_ENTRIES {
                w.start_file(format!("f{n}.xml"), zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored)).unwrap();
            }
            w.finish().unwrap();
        }
        let e = parse_customers(&buf.into_inner()).unwrap_err();
        assert!(e.0.contains("too many parts"), "{e}");
    }

    #[test]
    fn xlsx_and_csv_customers_parse_to_the_same_rows() {
        let (x, xs) = parse_customers(&customers_xlsx()).unwrap();
        let (c, cs) = parse_customers(&customers_csv()).unwrap();
        assert_eq!(x, c);
        assert_eq!(xs, cs);
        assert_eq!(xs.as_deref(), Some("Saturday, December 05, 2026 08:46 PM GMT-05:00"));
        assert_eq!(x.len(), CUSTOMERS.len());
        assert_eq!(x[0].display_name, "Pat Smith (Alex)");
        assert_eq!(x[0].billing_address, "1 Main St\nExampleville OH 44000");
        assert_eq!(x[1].emails, "pat@example.org, alex@example.org");
        assert_eq!(x[4].display_name, "Zoë  Müller 2", "double space and non-ASCII kept");
        assert_eq!(x[3].display_name, "Pat O'Neil (Jo)");
    }

    #[test]
    fn header_is_found_by_label_not_position() {
        let csv = "junk\nmore junk,x\n\nnothing\nEmail,Customer\na@example.org,Zed Zee\n";
        let (rows, stamp) = parse_customers(csv.as_bytes()).unwrap();
        assert_eq!((rows.len(), rows[0].display_name.as_str(), rows[0].emails.as_str()), (1, "Zed Zee", "a@example.org"));
        assert_eq!(stamp, None);
    }

    #[test]
    fn unrecognisable_and_empty_files_are_rejected() {
        let e = parse_customers(b"a,b\n1,2\n").unwrap_err().to_string();
        assert!(e.contains("No header row"), "{e}");
        assert!(parse_customers(b"Customer,Email\n").unwrap_err().to_string().contains("no customers"));
        assert!(parse_customers(b"").is_err());
        assert!(parse_customers(&[0xff, 0xfe, 0x00]).unwrap_err().to_string().contains("UTF-8"));
        assert!(parse_customers(b"PK\x03\x04garbage").unwrap_err().to_string().contains(".xlsx"));
        assert!(parse_customers(&[0xD0, 0xCF, 0x11, 0xE0, 0]).unwrap_err().to_string().contains(".xls"));
    }

    #[test]
    fn duplicate_and_bad_names_are_rejected_naming_the_value() {
        let e = parse_customers(b"Customer,Email\nPat Smith,\nPat Smith,\n").unwrap_err().to_string();
        assert!(e.contains("\"Pat Smith\"") && e.contains("more than once"), "{e}");
        // Only a trimmed duplicate is detected as such; case differences are distinct names.
        assert!(parse_customers(b"Customer,Email\nPat Smith,\n Pat Smith,\n").is_err());
        assert!(parse_customers(b"Customer,Email\nPat Smith,\npat smith,\n").is_ok());
        let long = format!("Customer,Email\n{},\n", "x".repeat(101));
        assert!(parse_customers(long.as_bytes()).unwrap_err().to_string().contains("longer than 100"));
        assert!(parse_customers(format!("Customer,Email\n{},\n", "x".repeat(100)).as_bytes()).is_ok());
        let e = parse_customers(b"Customer,Email\n\"Pat\nSmith\",\n").unwrap_err().to_string();
        assert!(e.contains("control character") && e.contains("Pat\\nSmith"), "{e}");
        assert!(parse_customers(b"Customer,Email\n\"Pat\x07\",\n").unwrap_err().to_string().contains("U+0007"));
        let e = parse_customers(b"Customer,Email\n,a@example.org\n").unwrap_err().to_string();
        assert!(e.contains("no name"), "{e}");
    }

    #[test]
    fn product_sample_parses_to_112_products() {
        let (rows, stamp) = parse_products(PRODUCT_SAMPLE).unwrap();
        assert_eq!(rows.len(), 112);
        assert!(stamp.unwrap().contains("2026"));
        assert!(rows.iter().any(|r| r.description.contains('\n')), "multi-line description cells");
        let adk = rows.iter().find(|r| r.full_name == "adkdep").unwrap();
        assert_eq!((adk.product_type.as_str(), adk.sales_price.as_deref()), ("Non-inventory", Some("100.00")));
        let aug = rows.iter().find(|r| r.full_name == "August Outing").unwrap();
        assert_eq!((aug.description.as_str(), aug.sales_price.clone()), ("", None));
    }

    #[test]
    fn products_from_xlsx_match_csv() {
        let (rows, _) = parse_products(PRODUCT_SAMPLE).unwrap();
        let mut wb = Workbook::new();
        let ws = wb.add_worksheet();
        ws.write_string(0, 0, "Troop 99").unwrap();
        for (c, l) in ["Product/Service full name", "Type", "Memo/Description", "Sales price", "Purchase price"].iter().enumerate() {
            ws.write_string(3, c as u16, *l).unwrap();
        }
        for (i, r) in rows.iter().enumerate() {
            let i = i as u32 + 4;
            ws.write_string(i, 0, &r.full_name).unwrap();
            ws.write_string(i, 1, &r.product_type).unwrap();
            if !r.description.is_empty() {
                ws.write_string(i, 2, &r.description).unwrap();
            }
            if let Some(p) = &r.sales_price {
                ws.write_number(i, 3, p.parse::<f64>().unwrap()).unwrap();
            }
        }
        ws.write_string(rows.len() as u32 + 5, 0, "Saturday, December 05, 2026 08:46 PM GMT-05:00").unwrap();
        let (x, _) = parse_products(&wb.save_to_buffer().unwrap()).unwrap();
        assert_eq!(x.len(), rows.len());
        for (a, b) in x.iter().zip(&rows) {
            assert_eq!((&a.full_name, &a.product_type, &a.description), (&b.full_name, &b.product_type, &b.description));
            // Numbers lose the trailing zeros ("40" for "40.00"); compare values.
            let v = |s: &Option<String>| s.as_ref().map(|p| p.parse::<f64>().unwrap());
            assert_eq!(v(&a.sales_price), v(&b.sales_price));
        }
    }

    #[test]
    fn padded_names_and_multiline_descriptions_are_kept_verbatim() {
        // The shipped sample has neither a colon nor a padded name, so check both here.
        let csv = "T,,\r\n\r\nProduct/Service full name,Type,Memo/Description\r\n Padded ,Service,\"a\r\nb\"\r\n";
        let (rows, _) = parse_products(csv.as_bytes()).unwrap();
        assert_eq!((rows[0].full_name.as_str(), rows[0].description.as_str()), (" Padded ", "a\nb"));
    }

    #[test]
    fn colons_are_legal_in_product_names_but_duplicates_are_not() {
        let ok = "Product/Service full name,Type\nCamps:Spring,Service\n";
        assert_eq!(parse_products(ok.as_bytes()).unwrap().0[0].full_name, "Camps:Spring");
        let dup = "Product/Service full name,Type\nApril,Service\n April ,Service\n";
        assert!(parse_products(dup.as_bytes()).unwrap_err().to_string().contains("more than once"));
    }
}
