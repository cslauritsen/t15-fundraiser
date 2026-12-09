//! The shop catalog: shop-wide settings plus the items, validated together.
//!
//! The catalog lives in the database (`catalog_store`) and is edited at /admin/catalog and
//! /admin/settings. `catalog.yaml` is only read to seed an empty database, and by
//! `t15-fundraiser check-catalog`.
//!
//! Each item may have a `not_before` and a `not_after`: it is offered from `not_before` through
//! `not_after`, inclusive. A missing (empty) bound means no limit on that side, so an item with
//! neither is always offered. A bound is a date (`YYYY-MM-DD`, the whole day in the shop's time
//! zone, which is the offset of `closes_at`) or an RFC 3339 time with an offset.

use anyhow::{Context, Result, bail};
use chrono::{DateTime, FixedOffset, NaiveDate, NaiveTime, TimeZone, Utc};
use serde::{Deserialize, Serialize};
use shared::{AnnualFeeInfo, CatalogItem, CatalogResponse, Fulfillment, Support};
use std::path::Path;

fn key_present<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<serde::de::IgnoredAny>, D::Error> {
    serde::de::IgnoredAny::deserialize(d).map(Some)
}

const ADMINS_REMOVED: &str = "catalog.yaml: `admins` is no longer supported. Admins now sign in with passkeys and are managed at \
/admin/users. Remove the `admins:` key. To create the first admin, run `t15-fundraiser invite-admin <email>`.";

/// catalog.yaml: the settings and the items in one file.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawCatalog {
    closes_at: String,
    #[serde(default)]
    delivery_note: String,
    #[serde(default)]
    shipping_note: String,
    #[serde(default)]
    support: Support,
    fulfillment: FulfillmentSettings,
    #[serde(default)]
    items: Vec<RawItem>,
    /// Recognised only to be rejected with a helpful message (admins moved to the database).
    /// The wrapper makes `admins:` with no value distinguishable from the key being absent.
    #[serde(default, deserialize_with = "key_present")]
    admins: Option<serde::de::IgnoredAny>,
    #[serde(default)]
    annual_fee: Option<AnnualFeeSettings>,
    #[serde(default)]
    qbo_invoices: Option<QboInvoicesSettings>,
}

/// Everything shop-wide: what catalog.yaml holds apart from the items. Stored as JSON in the
/// database and edited at /admin/settings. Unvalidated; [`Catalog::build`] checks it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Settings {
    /// Greenery orders are rejected after this moment (RFC 3339 with an offset). Its offset is
    /// also the shop's time zone for dates.
    pub closes_at: String,
    #[serde(default)]
    pub delivery_note: String,
    #[serde(default)]
    pub shipping_note: String,
    #[serde(default)]
    pub support: Support,
    pub fulfillment: FulfillmentSettings,
    /// Annual camping fee page; the feature is disabled when absent.
    #[serde(default)]
    pub annual_fee: Option<AnnualFeeSettings>,
    /// QuickBooks invoice CSV export; the feature is disabled when absent.
    #[serde(default)]
    pub qbo_invoices: Option<QboInvoicesSettings>,
}

#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FulfillmentSettings {
    /// A delivery ZIP is local if it starts with any prefix or exactly matches an entry of `local_zips`.
    #[serde(default)]
    pub local_zip_prefixes: Vec<String>,
    #[serde(default)]
    pub local_zips: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QboInvoicesSettings {
    pub terms: String,
    #[serde(default)]
    pub number_prefix: String,
    #[serde(default = "default_first_number")]
    pub first_number: i64,
    #[serde(default)]
    pub note_to_customer: String,
    #[serde(default = "default_snapshot_warn_days")]
    pub snapshot_warn_days: i64,
}

pub fn default_first_number() -> i64 {
    1
}

pub fn default_snapshot_warn_days() -> i64 {
    7
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AnnualFeeSettings {
    pub scouting_year: String,
    pub amount_cents: i64,
    pub closes_at: String,
    pub max_scouts: u32,
    #[serde(default)]
    pub note: Option<String>,
    #[serde(default)]
    pub campout_rate_cents: Option<i64>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawItem {
    id: String,
    name: String,
    #[serde(default)]
    description: String,
    price_cents: i64,
    fulfillment: Fulfillment,
    max_qty: Option<u32>,
    image: String,
    image_alt: String,
    #[serde(default)]
    not_before: Option<String>,
    #[serde(default)]
    not_after: Option<String>,
}

pub const DEFAULT_MAX_QTY: u32 = 20;
/// Stripe metadata allows 50 keys; each scout takes one, so keep well clear.
const MAX_FEE_SCOUTS: u32 = 10;

/// One catalog item as stored (and as edited). Unvalidated; [`Catalog::build`] checks it.
#[derive(Debug, Clone, PartialEq)]
pub struct ItemRecord {
    /// Lowercase letters, digits and '-'; usually the vendor item number.
    pub id: String,
    pub name: String,
    pub description: String,
    /// All-in (shipping and any tax included).
    pub price_cents: i64,
    pub fulfillment: Fulfillment,
    pub max_qty: u32,
    /// A plain filename, served at `/images/{image}` (uploaded, or in `static/images/`).
    pub image: String,
    pub image_alt: String,
    /// First moment the item is offered; `None` means no lower limit. See the module docs.
    pub not_before: Option<String>,
    /// Last moment the item is offered; `None` means no upper limit.
    pub not_after: Option<String>,
}

/// Trims, and turns an empty value into `None`.
pub fn blank_to_none(v: Option<String>) -> Option<String> {
    v.map(|s| s.trim().to_string()).filter(|s| !s.is_empty())
}

impl From<RawItem> for ItemRecord {
    fn from(it: RawItem) -> Self {
        ItemRecord {
            id: it.id,
            name: it.name,
            description: it.description,
            price_cents: it.price_cents,
            fulfillment: it.fulfillment,
            max_qty: it.max_qty.unwrap_or(DEFAULT_MAX_QTY),
            image: it.image,
            image_alt: it.image_alt,
            not_before: blank_to_none(it.not_before),
            not_after: blank_to_none(it.not_after),
        }
    }
}

/// A visibility bound: `YYYY-MM-DD` (the start of that day, or its last second when `end_of_day`,
/// at `offset`) or an RFC 3339 time with an offset.
pub fn parse_bound(s: &str, offset: FixedOffset, end_of_day: bool) -> Result<DateTime<FixedOffset>, String> {
    let s = s.trim();
    if let Ok(d) = NaiveDate::parse_from_str(s, "%Y-%m-%d") {
        let t = if end_of_day { NaiveTime::from_hms_opt(23, 59, 59).expect("valid time") } else { NaiveTime::MIN };
        return offset.from_local_datetime(&d.and_time(t)).single().ok_or_else(|| format!("{s:?} is not a usable date"));
    }
    DateTime::parse_from_rfc3339(s)
        .map_err(|_| format!("{s:?} must be a date (YYYY-MM-DD) or a time like 2026-11-01T09:00:00-04:00"))
}

/// Where an item stands at a given moment.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ItemStatus {
    /// Before its `not_before`.
    Upcoming,
    /// Offered.
    Shown,
    /// After its `not_after`.
    Ended,
}

impl ItemStatus {
    pub fn label(self) -> &'static str {
        match self {
            ItemStatus::Upcoming => "upcoming",
            ItemStatus::Shown => "shown",
            ItemStatus::Ended => "ended",
        }
    }
}

/// A validated item with its visibility window resolved.
#[derive(Debug, Clone)]
pub struct Item {
    pub record: ItemRecord,
    pub not_before: Option<DateTime<FixedOffset>>,
    pub not_after: Option<DateTime<FixedOffset>>,
}

impl Item {
    pub fn status(&self, now: DateTime<Utc>) -> ItemStatus {
        if self.not_before.is_some_and(|t| now < t) {
            ItemStatus::Upcoming
        } else if self.not_after.is_some_and(|t| now > t) {
            ItemStatus::Ended
        } else {
            ItemStatus::Shown
        }
    }

    pub fn is_shown(&self, now: DateTime<Utc>) -> bool {
        self.status(now) == ItemStatus::Shown
    }

    fn view(&self) -> CatalogItem {
        let r = &self.record;
        CatalogItem {
            id: r.id.clone(),
            name: r.name.clone(),
            description: r.description.clone(),
            price_cents: r.price_cents,
            fulfillment: r.fulfillment,
            max_qty: r.max_qty,
            image_url: format!("/images/{}", r.image),
            image_alt: r.image_alt.clone(),
        }
    }
}

/// An item id: lowercase letters, digits and '-'.
pub fn valid_item_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= 64 && id.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
}

/// An image name: a plain filename (no directories, not hidden).
pub fn valid_image_name(name: &str) -> bool {
    !name.is_empty() && !name.contains('/') && !name.contains('\\') && !name.contains("..") && !name.starts_with('.')
}

/// The validated `annual_fee` block. Its `closes_at` is independent of the greenery cutoff.
#[derive(Debug, Clone)]
pub struct AnnualFeeConfig {
    pub scouting_year: String,
    /// Per scout.
    pub amount_cents: i64,
    /// Written with the troop's local offset, which is also used to show local dates.
    pub closes_at: DateTime<FixedOffset>,
    pub max_scouts: u32,
    pub note: Option<String>,
    /// What a scout who didn't pay the annual fee is billed per campout attended; optional.
    pub campout_rate_cents: Option<i64>,
}

impl AnnualFeeConfig {
    pub fn is_open(&self, now: DateTime<Utc>) -> bool {
        now <= self.closes_at
    }

    pub fn view(&self, now: DateTime<Utc>) -> AnnualFeeInfo {
        AnnualFeeInfo {
            scouting_year: self.scouting_year.clone(),
            amount_cents: self.amount_cents,
            max_scouts: self.max_scouts,
            note: self.note.clone(),
            closes_at: self.closes_at.to_rfc3339(),
            open: self.is_open(now),
        }
    }

    fn parse(raw: &AnnualFeeSettings, problems: &mut Vec<String>) -> Option<Self> {
        let n = problems.len();
        let year = raw.scouting_year.trim().to_string();
        if !(1..=20).contains(&year.chars().count()) || year.chars().any(char::is_control) {
            problems.push("annual_fee.scouting_year must be 1-20 characters".into());
        }
        if raw.amount_cents <= 0 {
            problems.push("annual_fee.amount_cents must be > 0".into());
        }
        if !(1..=MAX_FEE_SCOUTS).contains(&raw.max_scouts) {
            problems.push(format!("annual_fee.max_scouts must be 1-{MAX_FEE_SCOUTS}"));
        }
        if raw.campout_rate_cents.is_some_and(|c| c <= 0) {
            problems.push("annual_fee.campout_rate_cents must be > 0 when set".into());
        }
        let closes_at = DateTime::parse_from_rfc3339(raw.closes_at.trim())
            .map_err(|e| {
                problems.push(format!("annual_fee.closes_at {:?} is not RFC 3339 with an offset: {e}", raw.closes_at))
            })
            .ok();
        let note = raw.note.as_ref().map(|t| t.trim().to_string()).filter(|t| !t.is_empty());
        (problems.len() == n).then(|| AnnualFeeConfig {
            scouting_year: year,
            amount_cents: raw.amount_cents,
            closes_at: closes_at.expect("checked above"),
            max_scouts: raw.max_scouts,
            note,
            campout_rate_cents: raw.campout_rate_cents,
        })
    }
}

/// QBO's invoice number limit.
const QBO_INVOICE_NUMBER_MAX_CHARS: usize = 21;
/// Digits of invoice number reserved beyond `first_number`'s own length when checking the limit.
const QBO_INVOICE_NUMBER_MIN_DIGITS: usize = 6;

/// The validated `qbo_invoices` block: settings for the QuickBooks invoice CSV export.
#[derive(Debug, Clone, PartialEq)]
pub struct QboInvoicesConfig {
    /// QBO payment terms written on every invoice; must already exist in QBO.
    pub terms: String,
    /// Invoice numbers are this prefix plus a sequence number; may be empty.
    pub number_prefix: String,
    /// The first sequence number, used only while none has been issued.
    pub first_number: i64,
    pub note_to_customer: String,
    /// Warn when the QBO customer snapshot is older than this many days.
    pub snapshot_warn_days: i64,
}

impl QboInvoicesConfig {
    fn parse(raw: &QboInvoicesSettings, problems: &mut Vec<String>) -> Option<Self> {
        let n = problems.len();
        let terms = raw.terms.trim().to_string();
        if terms.is_empty() || terms.chars().any(char::is_control) {
            problems.push("qbo_invoices.terms must be non-empty and contain no control characters".into());
        }
        if raw.number_prefix.chars().any(|c| c.is_control() || c.is_whitespace() || c == ',' || c == '"') {
            problems.push("qbo_invoices.number_prefix must not contain whitespace, control characters, commas or quotes".into());
        }
        if raw.note_to_customer.chars().any(char::is_control) {
            problems.push("qbo_invoices.note_to_customer must not contain control characters".into());
        }
        if raw.first_number < 1 || raw.first_number > 999_999_999_999 {
            problems.push("qbo_invoices.first_number must be between 1 and 999999999999".into());
        } else {
            let digits = raw.first_number.to_string().len().max(QBO_INVOICE_NUMBER_MIN_DIGITS);
            if raw.number_prefix.chars().count() + digits > QBO_INVOICE_NUMBER_MAX_CHARS {
                problems.push(format!(
                    "qbo_invoices.number_prefix {:?} is too long: prefix plus a {digits}-digit number must fit \
                     QBO's {QBO_INVOICE_NUMBER_MAX_CHARS}-character invoice number limit",
                    raw.number_prefix
                ));
            }
        }
        if !(1..=3650).contains(&raw.snapshot_warn_days) {
            problems.push("qbo_invoices.snapshot_warn_days must be 1-3650".into());
        }
        (problems.len() == n).then(|| QboInvoicesConfig {
            terms,
            number_prefix: raw.number_prefix.clone(),
            first_number: raw.first_number,
            note_to_customer: raw.note_to_customer.trim().to_string(),
            snapshot_warn_days: raw.snapshot_warn_days,
        })
    }
}

/// Turns a list of problems into the error `Catalog::parse` and the CLI report.
pub fn problems_error(problems: &[String]) -> anyhow::Error {
    anyhow::anyhow!("{} problem(s):\n  - {}", problems.len(), problems.join("\n  - "))
}

/// Parses catalog.yaml into settings and items, without validating them.
pub fn parse_yaml(yaml: &str) -> Result<(Settings, Vec<ItemRecord>)> {
    let raw: RawCatalog = serde_yaml::from_str(yaml).context("parsing YAML")?;
    if raw.admins.is_some() {
        bail!(ADMINS_REMOVED);
    }
    let settings = Settings {
        closes_at: raw.closes_at,
        delivery_note: raw.delivery_note,
        shipping_note: raw.shipping_note,
        support: raw.support,
        fulfillment: raw.fulfillment,
        annual_fee: raw.annual_fee,
        qbo_invoices: raw.qbo_invoices,
    };
    Ok((settings, raw.items.into_iter().map(ItemRecord::from).collect()))
}

/// Validated catalog: an immutable snapshot. An edit builds a new one (`catalog_store`).
#[derive(Debug)]
pub struct Catalog {
    /// `None` until the shop settings are saved for the first time; the shop is then closed.
    pub settings: Option<Settings>,
    pub closes_at: DateTime<FixedOffset>,
    /// Every item in display order, including those not currently offered.
    pub items: Vec<Item>,
    pub annual_fee: Option<AnnualFeeConfig>,
    pub qbo_invoices: Option<QboInvoicesConfig>,
    /// The public view without items or `open`.
    base: CatalogResponse,
}

impl Catalog {
    /// Load from a YAML file; `images_dir` is where each item's `image` must exist
    /// (skipped when `check_images` is false).
    pub fn load(path: &Path, images_dir: &Path, check_images: bool) -> Result<Self> {
        let text = std::fs::read_to_string(path)
            .with_context(|| format!("reading catalog {}", path.display()))?;
        Self::parse(&text, |name| !check_images || images_dir.join(name).is_file())
            .with_context(|| format!("invalid catalog {}", path.display()))
    }

    /// Parse and validate catalog.yaml.
    pub fn parse(yaml: &str, image_exists: impl Fn(&str) -> bool) -> Result<Self> {
        let (settings, items) = parse_yaml(yaml)?;
        Self::build(settings, items, image_exists).map_err(|p| problems_error(&p))
    }

    /// No settings yet: the shop is closed and offers nothing until /admin/settings is saved.
    pub fn unconfigured() -> Self {
        let epoch = DateTime::<Utc>::UNIX_EPOCH.fixed_offset();
        Catalog {
            settings: None,
            closes_at: epoch,
            items: Vec::new(),
            annual_fee: None,
            qbo_invoices: None,
            base: CatalogResponse {
                open: false,
                closes_at: epoch.to_rfc3339(),
                delivery_note: String::new(),
                shipping_note: String::new(),
                local_zip_prefixes: Vec::new(),
                local_zips: Vec::new(),
                support: Support::default(),
                items: Vec::new(),
            },
        }
    }

    pub fn is_configured(&self) -> bool {
        self.settings.is_some()
    }

    /// Validates settings and items together, reporting every problem at once.
    pub fn build(settings: Settings, items: Vec<ItemRecord>, image_exists: impl Fn(&str) -> bool) -> Result<Self, Vec<String>> {
        let mut problems: Vec<String> = Vec::new();

        let closes_at = match DateTime::parse_from_rfc3339(settings.closes_at.trim()) {
            Ok(t) => Some(t),
            Err(e) => {
                problems.push(format!("closes_at {:?} is not RFC 3339 with an offset: {e}", settings.closes_at));
                None
            }
        };
        // Dates in item windows are days in the shop's time zone.
        let offset = closes_at.map(|t| *t.offset()).unwrap_or_else(|| FixedOffset::east_opt(0).expect("UTC"));

        for p in &settings.fulfillment.local_zip_prefixes {
            if p.is_empty() || p.len() > 5 || !p.chars().all(|c| c.is_ascii_digit()) {
                problems.push(format!("local_zip_prefixes entry {p:?} must be 1-5 digits"));
            }
        }
        for z in &settings.fulfillment.local_zips {
            if z.len() != 5 || !z.chars().all(|c| c.is_ascii_digit()) {
                problems.push(format!("local_zips entry {z:?} must be exactly 5 digits"));
            }
        }
        let has_delivery = items.iter().any(|i| i.fulfillment == Fulfillment::ScoutDelivery);
        if has_delivery && settings.fulfillment.local_zip_prefixes.is_empty() && settings.fulfillment.local_zips.is_empty() {
            problems.push("scout_delivery items exist but no local_zip_prefixes or local_zips are configured".into());
        }

        let mut seen = std::collections::HashSet::new();
        let mut validated = Vec::new();
        for it in items {
            let who = format!("item {:?}", it.id);
            if !valid_item_id(&it.id) {
                problems.push(format!("{who}: id must be lowercase letters, digits and '-'"));
            }
            if !seen.insert(it.id.clone()) {
                problems.push(format!("{who}: duplicate id"));
            }
            if it.name.trim().is_empty() {
                problems.push(format!("{who}: name is empty"));
            }
            if it.price_cents <= 0 {
                problems.push(format!("{who}: price_cents must be > 0"));
            }
            if !(1..=100).contains(&it.max_qty) {
                problems.push(format!("{who}: max_qty must be 1-100"));
            }
            if !valid_image_name(&it.image) {
                problems.push(format!("{who}: image must be a plain filename"));
            } else if !image_exists(&it.image) {
                problems.push(format!("{who}: image file {:?} not found (upload it, or add it to static/images/)", it.image));
            }
            if it.image_alt.trim().is_empty() {
                problems.push(format!("{who}: image_alt is required"));
            }
            let mut bound = |field: &str, v: &Option<String>, end_of_day: bool| {
                v.as_deref().and_then(|s| {
                    parse_bound(s, offset, end_of_day).map_err(|e| problems.push(format!("{who}: {field} {e}"))).ok()
                })
            };
            let not_before = bound("not_before", &it.not_before, false);
            let not_after = bound("not_after", &it.not_after, true);
            if let (Some(a), Some(b)) = (not_before, not_after)
                && a > b
            {
                problems.push(format!("{who}: not_before is after not_after"));
            }
            validated.push(Item { record: it, not_before, not_after });
        }

        let annual_fee = settings.annual_fee.as_ref().and_then(|f| AnnualFeeConfig::parse(f, &mut problems));
        let qbo_invoices = settings.qbo_invoices.as_ref().and_then(|q| QboInvoicesConfig::parse(q, &mut problems));

        if !problems.is_empty() {
            return Err(problems);
        }
        let closes_at = closes_at.expect("checked above");
        let base = CatalogResponse {
            open: true,
            closes_at: closes_at.to_rfc3339(),
            delivery_note: settings.delivery_note.clone(),
            shipping_note: settings.shipping_note.clone(),
            local_zip_prefixes: settings.fulfillment.local_zip_prefixes.clone(),
            local_zips: settings.fulfillment.local_zips.clone(),
            support: settings.support.clone(),
            items: Vec::new(),
        };
        Ok(Catalog { settings: Some(settings), closes_at, items: validated, annual_fee, qbo_invoices, base })
    }

    pub fn is_open(&self, now: DateTime<Utc>) -> bool {
        self.is_configured() && now <= self.closes_at
    }

    /// The public view at `now`: `open` set, and only the items offered at `now`.
    pub fn view(&self, now: DateTime<Utc>) -> CatalogResponse {
        CatalogResponse {
            open: self.is_open(now),
            items: self.items.iter().filter(|i| i.is_shown(now)).map(Item::view).collect(),
            ..self.base.clone()
        }
    }

    /// Every item id in display order, offered now or not (export column order).
    pub fn item_ids(&self) -> Vec<String> {
        self.items.iter().map(|i| i.record.id.clone()).collect()
    }

    /// The records, in display order, for editing.
    pub fn item_records(&self) -> Vec<ItemRecord> {
        self.items.iter().map(|i| i.record.clone()).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const GOOD: &str = r#"
closes_at: "2026-10-30T23:59:59-04:00"
delivery_note: "d"
fulfillment:
  local_zip_prefixes: ["441"]
items:
  - id: wreath
    name: Wreath
    price_cents: 3500
    fulfillment: scout_delivery
    image: wreath.jpg
    image_alt: A wreath
"#;

    #[test]
    fn parses_good_catalog() {
        let c = Catalog::parse(GOOD, |_| true).unwrap();
        let v = c.view(Utc::now());
        assert_eq!(v.items[0].max_qty, 20);
        assert_eq!(v.items[0].image_url, "/images/wreath.jpg");
    }

    #[test]
    fn cutoff_is_inclusive_at_the_second() {
        let c = Catalog::parse(GOOD, |_| true).unwrap();
        let at = |s: &str| DateTime::parse_from_rfc3339(s).unwrap().with_timezone(&Utc);
        assert!(c.is_open(at("2026-10-30T23:59:59-04:00")));
        assert!(!c.is_open(at("2026-10-31T00:00:00-04:00")));
    }

    #[test]
    fn reports_all_problems_at_once() {
        let bad = GOOD
            .replace("2026-10-30T23:59:59-04:00", "tomorrow")
            .replace("price_cents: 3500", "price_cents: 0")
            .replace("id: wreath", "id: Wreath!");
        let err = Catalog::parse(&bad, |_| false).unwrap_err().to_string();
        assert!(err.contains("3 problem") || err.contains("4 problem"), "{err}");
        assert!(err.contains("closes_at") && err.contains("price_cents") && err.contains("id must be"));
    }

    #[test]
    fn missing_image_and_typos_are_errors() {
        let err = Catalog::parse(GOOD, |_| false).unwrap_err().to_string();
        assert!(err.contains("not found"), "{err}");
        let typo = GOOD.replace("image_alt", "image_atl");
        assert!(Catalog::parse(&typo, |_| true).is_err());
    }

    #[test]
    fn leftover_admins_key_is_rejected_with_instructions() {
        let want = "catalog.yaml: `admins` is no longer supported. Admins now sign in with passkeys and are managed at \
/admin/users. Remove the `admins:` key. To create the first admin, run `t15-fundraiser invite-admin <email>`.";
        for admins in ["admins: [\"a@example.com\"]\n", "admins: []\n", "admins:\n", "admins: ~\n"] {
            let yaml = GOOD.replacen("items:", &format!("{admins}items:"), 1);
            assert_eq!(Catalog::parse(&yaml, |_| true).unwrap_err().to_string(), want, "{admins:?}");
        }
        // Through `load`, the message is still part of the printed chain.
        let dir = std::env::temp_dir().join(format!("t15-admins-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("catalog.yaml");
        std::fs::write(&path, GOOD.replacen("items:", "admins:\nitems:", 1)).unwrap();
        let err = format!("{:#}", Catalog::load(&path, &dir, false).unwrap_err());
        std::fs::remove_dir_all(&dir).ok();
        assert!(err.contains(want), "{err}");
    }

    const FEE: &str = r#"
annual_fee:
  scouting_year: "2026-2027"
  amount_cents: 5000
  closes_at: "2027-01-31T23:59:59-05:00"
  max_scouts: 8
  note: "Covers campouts."
"#;

    #[test]
    fn annual_fee_is_optional() {
        assert!(Catalog::parse(GOOD, |_| true).unwrap().annual_fee.is_none());
    }

    #[test]
    fn parses_annual_fee_block_with_its_own_cutoff() {
        let c = Catalog::parse(&format!("{GOOD}{FEE}"), |_| true).unwrap();
        let f = c.annual_fee.clone().unwrap();
        assert_eq!((f.scouting_year.as_str(), f.amount_cents, f.max_scouts), ("2026-2027", 5000, 8));
        assert_eq!(f.campout_rate_cents, None);
        let with_rate = format!("{GOOD}{}", FEE.replace("max_scouts: 8", "max_scouts: 8\n  campout_rate_cents: 4000"));
        assert_eq!(Catalog::parse(&with_rate, |_| true).unwrap().annual_fee.unwrap().campout_rate_cents, Some(4000));
        let bad_rate = format!("{GOOD}{}", FEE.replace("max_scouts: 8", "max_scouts: 8\n  campout_rate_cents: 0"));
        assert!(format!("{:#}", Catalog::parse(&bad_rate, |_| true).unwrap_err()).contains("campout_rate_cents"));
        assert_eq!(f.note.as_deref(), Some("Covers campouts."));
        let at = |s: &str| DateTime::parse_from_rfc3339(s).unwrap().with_timezone(&Utc);
        // Greenery is closed by November, fees are still open.
        assert!(!c.is_open(at("2026-11-15T12:00:00Z")) && f.is_open(at("2026-11-15T12:00:00Z")));
        assert!(f.is_open(at("2027-01-31T23:59:59-05:00")));
        assert!(!f.is_open(at("2027-02-01T00:00:00-05:00")));
        let v = f.view(at("2027-02-01T00:00:00-05:00"));
        assert_eq!((v.open, v.closes_at.as_str()), (false, "2027-01-31T23:59:59-05:00"));
    }

    #[test]
    fn bad_annual_fee_block_is_rejected() {
        let bad = FEE
            .replace("2027-01-31T23:59:59-05:00", "2027-01-31 midnight")
            .replace("amount_cents: 5000", "amount_cents: 0")
            .replace("max_scouts: 8", "max_scouts: 11")
            .replace("2026-2027", "");
        let err = Catalog::parse(&format!("{GOOD}{bad}"), |_| true).unwrap_err().to_string();
        assert!(err.contains("4 problem"), "{err}");
        for want in ["annual_fee.closes_at", "amount_cents", "max_scouts", "scouting_year"] {
            assert!(err.contains(want), "{want}: {err}");
        }
        // closes_at is required.
        let missing = FEE.replace("  closes_at: \"2027-01-31T23:59:59-05:00\"\n", "");
        assert!(Catalog::parse(&format!("{GOOD}{missing}"), |_| true).is_err());
        // Typos are rejected like the rest of the catalog.
        let typo = FEE.replace("max_scouts", "max_scout");
        assert!(Catalog::parse(&format!("{GOOD}{typo}"), |_| true).is_err());
    }

    const QBO: &str = r#"
qbo_invoices:
  terms: "Due on receipt"
  number_prefix: "C"
  first_number: 1001
  note_to_customer: " Thank you. "
  snapshot_warn_days: 7
"#;

    #[test]
    fn qbo_invoices_is_optional_and_parses() {
        assert!(Catalog::parse(GOOD, |_| true).unwrap().qbo_invoices.is_none());
        let q = Catalog::parse(&format!("{GOOD}{QBO}"), |_| true).unwrap().qbo_invoices.unwrap();
        assert_eq!(
            q,
            QboInvoicesConfig {
                terms: "Due on receipt".into(),
                number_prefix: "C".into(),
                first_number: 1001,
                note_to_customer: "Thank you.".into(),
                snapshot_warn_days: 7,
            }
        );
        // Only terms is required.
        let min = "\nqbo_invoices:\n  terms: Net 15\n";
        let q = Catalog::parse(&format!("{GOOD}{min}"), |_| true).unwrap().qbo_invoices.unwrap();
        assert_eq!((q.number_prefix.as_str(), q.first_number, q.snapshot_warn_days, q.note_to_customer.as_str()), ("", 1, 7, ""));
    }

    #[test]
    fn bad_qbo_invoices_block_is_rejected() {
        let check = |from: &str, to: &str, want: &str| {
            let err = Catalog::parse(&format!("{GOOD}{}", QBO.replace(from, to)), |_| true).unwrap_err().to_string();
            assert!(err.contains(want), "{from} -> {to}: {err}");
        };
        check("\"Due on receipt\"", "\"  \"", "qbo_invoices.terms");
        check("\"Due on receipt\"", "\"a\\tb\"", "qbo_invoices.terms");
        check("first_number: 1001", "first_number: 0", "first_number");
        check("first_number: 1001", "first_number: -5", "first_number");
        check("snapshot_warn_days: 7", "snapshot_warn_days: 0", "snapshot_warn_days");
        check("number_prefix: \"C\"", "number_prefix: \"A B\"", "number_prefix");
        check("number_prefix: \"C\"", "number_prefix: \"ABCDEFGHIJKLMNOPQRSTUV\"", "too long");
        check("number_prefix: \"C\"", "number_prefix: \"ABCDEFGHIJKLMNOP\"", "too long"); // 16 + 6 > 21
        check("note_to_customer: \" Thank you. \"", "note_to_customer: \"a\\nb\"", "note_to_customer");
        // A 15-character prefix plus six digits is exactly 21.
        let ok = QBO.replace("number_prefix: \"C\"", "number_prefix: \"ABCDEFGHIJKLMNO\"");
        assert!(Catalog::parse(&format!("{GOOD}{ok}"), |_| true).is_ok());
        // Typos and a stray item field are rejected like the rest of the catalog.
        let typo = QBO.replace("terms:", "term:");
        assert!(Catalog::parse(&format!("{GOOD}{typo}"), |_| true).is_err());
        let item = QBO.replace("snapshot_warn_days: 7", "snapshot_warn_days: 7\n  item: Sales");
        assert!(Catalog::parse(&format!("{GOOD}{item}"), |_| true).is_err());
    }

    #[test]
    fn duplicate_ids_rejected() {
        let two = format!("{GOOD}  - id: wreath\n    name: W2\n    price_cents: 1\n    fulfillment: direct_ship\n    image: a.jpg\n    image_alt: a\n");
        assert!(Catalog::parse(&two, |_| true).unwrap_err().to_string().contains("duplicate id"));
    }

    #[test]
    fn item_windows_are_inclusive_and_either_bound_is_optional() {
        let yaml = GOOD.replace("    image_alt: A wreath\n", "    image_alt: A wreath\n    not_before: 2026-11-01\n    not_after: \"\"\n");
        let c = Catalog::parse(&yaml, |_| true).unwrap();
        let at = |s: &str| DateTime::parse_from_rfc3339(s).unwrap().with_timezone(&Utc);
        let it = &c.items[0];
        // An empty not_after is no limit; the date is the whole day at closes_at's offset (-04:00).
        assert_eq!(it.record.not_after, None);
        assert_eq!(it.status(at("2026-10-31T23:59:59-04:00")), ItemStatus::Upcoming);
        assert_eq!(it.status(at("2026-11-01T00:00:00-04:00")), ItemStatus::Shown);
        assert_eq!(it.status(at("2099-01-01T00:00:00Z")), ItemStatus::Shown);
        assert!(c.view(at("2026-10-31T12:00:00Z")).items.is_empty());
        assert_eq!(c.item_ids(), ["wreath"]);

        let until = GOOD.replace("    image_alt: A wreath\n", "    image_alt: A wreath\n    not_after: 2026-11-01\n");
        let it = &Catalog::parse(&until, |_| true).unwrap().items[0];
        assert_eq!(it.status(at("1999-01-01T00:00:00Z")), ItemStatus::Shown);
        assert_eq!(it.status(at("2026-11-01T23:59:59-04:00")), ItemStatus::Shown);
        assert_eq!(it.status(at("2026-11-02T00:00:00-04:00")), ItemStatus::Ended);

        let exact = GOOD.replace("    image_alt: A wreath\n", "    image_alt: A wreath\n    not_before: \"2026-11-01T09:30:00-05:00\"\n");
        let it = &Catalog::parse(&exact, |_| true).unwrap().items[0];
        assert_eq!(it.status(at("2026-11-01T14:29:59Z")), ItemStatus::Upcoming);
        assert_eq!(it.status(at("2026-11-01T14:30:00Z")), ItemStatus::Shown);
    }

    #[test]
    fn bad_item_windows_are_rejected() {
        let both = |a: &str, b: &str| GOOD.replace("    image_alt: A wreath\n", &format!("    image_alt: A wreath\n    not_before: \"{a}\"\n    not_after: \"{b}\"\n"));
        let err = format!("{:#}", Catalog::parse(&both("2026-12-01", "2026-11-01"), |_| true).unwrap_err());
        assert!(err.contains("not_before is after not_after"), "{err}");
        let err = format!("{:#}", Catalog::parse(&both("next week", "2026-13-01"), |_| true).unwrap_err());
        assert!(err.contains("not_before \"next week\"") && err.contains("not_after \"2026-13-01\""), "{err}");
        // The same day for both is one whole day.
        assert!(Catalog::parse(&both("2026-11-01", "2026-11-01"), |_| true).is_ok());
    }

    #[test]
    fn unconfigured_catalog_is_closed_and_empty() {
        let c = Catalog::unconfigured();
        assert!(!c.is_configured() && !c.is_open(Utc::now()));
        let v = c.view(Utc::now());
        assert!(!v.open && v.items.is_empty());
    }

    #[test]
    fn the_shipped_catalog_yaml_is_valid() {
        let c = Catalog::parse(include_str!("../../catalog.yaml"), |_| true).unwrap();
        assert!(!c.items.is_empty() && c.annual_fee.is_some() && c.qbo_invoices.is_some());
    }
}
