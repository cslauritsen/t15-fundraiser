//! The catalog in the database, and the live, validated copy the server answers from.
//!
//! Tables (`db.rs`, schema v11): `catalog_settings` (one row of [`Settings`] as JSON),
//! `catalog_items` (display order in `position`) and `catalog_images` (product photos uploaded at
//! /admin/catalog, served at `/images/{name}` ahead of `static/images/`).
//!
//! Every edit goes through [`CatalogStore::update`]: it loads the stored catalog, applies the
//! change, validates the whole result with [`Catalog::build`], and only then writes it and swaps
//! the live copy, all under the database lock. A change that would leave the catalog invalid is
//! refused with the list of problems and nothing is written.
//!
//! On first start with an empty database the server seeds it from catalog.yaml (`CATALOG_PATH`);
//! after that the file is not read by the server.

use crate::catalog::{Catalog, ItemRecord, Settings, parse_yaml, problems_error};
use crate::db::{Db, ts};
use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use rusqlite::{Connection, OptionalExtension, params};
use shared::Fulfillment;
use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::{Arc, RwLock};

/// The stored catalog, unvalidated: what an edit changes.
#[derive(Debug, Clone, Default)]
pub struct Draft {
    /// `None` until the settings are saved for the first time.
    pub settings: Option<Settings>,
    /// In display order.
    pub items: Vec<ItemRecord>,
}

fn bad_column(col: usize, msg: String) -> rusqlite::Error {
    rusqlite::Error::FromSqlConversionFailure(col, rusqlite::types::Type::Text, msg.into())
}

pub fn load_draft(conn: &Connection) -> rusqlite::Result<Draft> {
    let settings = conn
        .query_row("SELECT json FROM catalog_settings WHERE id = 1", [], |r| r.get::<_, String>(0))
        .optional()?
        .map(|json| serde_json::from_str::<Settings>(&json).map_err(|e| bad_column(0, format!("catalog_settings.json: {e}"))))
        .transpose()?;
    let mut stmt = conn.prepare(
        "SELECT id, name, description, price_cents, fulfillment, max_qty, image, image_alt, not_before, not_after
         FROM catalog_items ORDER BY position, id",
    )?;
    let items = stmt
        .query_map([], |r| {
            let f: String = r.get(4)?;
            Ok(ItemRecord {
                id: r.get(0)?,
                name: r.get(1)?,
                description: r.get(2)?,
                price_cents: r.get(3)?,
                fulfillment: Fulfillment::parse(&f).ok_or_else(|| bad_column(4, format!("unknown fulfillment {f:?}")))?,
                max_qty: r.get(5)?,
                image: r.get(6)?,
                image_alt: r.get(7)?,
                not_before: r.get(8)?,
                not_after: r.get(9)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(Draft { settings, items })
}

/// Replaces the stored catalog with `draft` (which must have settings).
fn save_draft(conn: &Connection, draft: &Draft, by: &str, now: &str) -> rusqlite::Result<()> {
    if let Some(s) = &draft.settings {
        let json = serde_json::to_string(s).map_err(|e| bad_column(0, e.to_string()))?;
        conn.execute(
            "INSERT INTO catalog_settings (id, json, updated_at, updated_by) VALUES (1, ?1, ?2, ?3)
             ON CONFLICT(id) DO UPDATE SET json = excluded.json, updated_at = excluded.updated_at, updated_by = excluded.updated_by",
            params![json, now, by],
        )?;
    }
    conn.execute("DELETE FROM catalog_items", [])?;
    let mut stmt = conn.prepare(
        "INSERT INTO catalog_items (id, position, name, description, price_cents, fulfillment, max_qty, image, image_alt, not_before, not_after)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
    )?;
    for (i, it) in draft.items.iter().enumerate() {
        stmt.execute(params![
            it.id,
            i as i64 + 1,
            it.name,
            it.description,
            it.price_cents,
            it.fulfillment.as_str(),
            it.max_qty,
            it.image,
            it.image_alt,
            it.not_before,
            it.not_after,
        ])?;
    }
    Ok(())
}

/// When and by whom the catalog was last saved.
pub fn last_change(conn: &Connection) -> rusqlite::Result<Option<(String, String)>> {
    conn.query_row("SELECT updated_at, updated_by FROM catalog_settings WHERE id = 1", [], |r| Ok((r.get(0)?, r.get(1)?)))
        .optional()
}

// ---- Images ------------------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct StoredImage {
    pub name: String,
    pub content_type: String,
    pub size: i64,
    pub uploaded_at: String,
    pub uploaded_by: String,
}

/// The content type of a PNG, JPEG, GIF or WebP file, judged by its first bytes; `None` for
/// anything else (SVG is refused on purpose: it can carry script).
pub fn sniff_image(bytes: &[u8]) -> Option<&'static str> {
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some("image/png")
    } else if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        Some("image/jpeg")
    } else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        Some("image/gif")
    } else if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        Some("image/webp")
    } else {
        None
    }
}

pub fn put_image(conn: &Connection, name: &str, content_type: &str, bytes: &[u8], by: &str, now: &str) -> rusqlite::Result<()> {
    conn.execute(
        "INSERT INTO catalog_images (name, content_type, bytes, uploaded_at, uploaded_by) VALUES (?1, ?2, ?3, ?4, ?5)
         ON CONFLICT(name) DO UPDATE SET content_type = excluded.content_type, bytes = excluded.bytes,
             uploaded_at = excluded.uploaded_at, uploaded_by = excluded.uploaded_by",
        params![name, content_type, bytes, now, by],
    )?;
    Ok(())
}

/// `(content_type, bytes)` of an uploaded image.
pub fn get_image(conn: &Connection, name: &str) -> rusqlite::Result<Option<(String, Vec<u8>)>> {
    conn.query_row("SELECT content_type, bytes FROM catalog_images WHERE name = ?1", [name], |r| Ok((r.get(0)?, r.get(1)?)))
        .optional()
}

pub fn list_images(conn: &Connection) -> rusqlite::Result<Vec<StoredImage>> {
    let mut stmt = conn.prepare(
        "SELECT name, content_type, length(bytes), uploaded_at, uploaded_by FROM catalog_images ORDER BY name",
    )?;
    stmt.query_map([], |r| {
        Ok(StoredImage { name: r.get(0)?, content_type: r.get(1)?, size: r.get(2)?, uploaded_at: r.get(3)?, uploaded_by: r.get(4)? })
    })?
    .collect()
}

fn image_names(conn: &Connection) -> rusqlite::Result<HashSet<String>> {
    let mut stmt = conn.prepare("SELECT name FROM catalog_images")?;
    stmt.query_map([], |r| r.get(0))?.collect()
}

/// Deletes an uploaded image unless an item uses it. `Ok(Err(item ids))` when it is in use.
pub fn delete_image(conn: &Connection, name: &str) -> rusqlite::Result<Result<bool, Vec<String>>> {
    let mut stmt = conn.prepare("SELECT id FROM catalog_items WHERE image = ?1 ORDER BY position")?;
    let users: Vec<String> = stmt.query_map([name], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?;
    if !users.is_empty() {
        return Ok(Err(users));
    }
    Ok(Ok(conn.execute("DELETE FROM catalog_images WHERE name = ?1", [name])? > 0))
}

// ---- The live catalog --------------------------------------------------------------------------

/// What [`CatalogStore::open`] found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Opened {
    /// The database already held the catalog.
    Loaded,
    /// The database was empty and has been filled from the seed (catalog.yaml).
    Seeded,
    /// Neither: the shop is closed until the settings are saved at /admin/settings.
    Unconfigured,
}

/// The live catalog, shared by every request; replaced as a whole after each edit.
#[derive(Clone)]
pub struct CatalogStore {
    current: Arc<RwLock<Arc<Catalog>>>,
    /// `static/images/`, where image files may also live; `None` in tests.
    images_dir: Option<PathBuf>,
    /// Refuse items whose image is neither uploaded nor in `images_dir` (off with ALLOW_MISSING_IMAGES).
    check_images: bool,
}

impl CatalogStore {
    /// A store around a fixed catalog, for code that never edits it.
    pub fn fixed(catalog: Catalog) -> Self {
        CatalogStore { current: Arc::new(RwLock::new(Arc::new(catalog))), images_dir: None, check_images: false }
    }

    /// The catalog as of now. Cheap; hold it for the length of a request.
    pub fn get(&self) -> Arc<Catalog> {
        self.current.read().unwrap_or_else(|p| p.into_inner()).clone()
    }

    fn set(&self, catalog: Catalog) {
        *self.current.write().unwrap_or_else(|p| p.into_inner()) = Arc::new(catalog);
    }

    pub fn images_dir(&self) -> Option<&std::path::Path> {
        self.images_dir.as_deref()
    }

    fn image_ok(&self, uploaded: &HashSet<String>, name: &str) -> bool {
        !self.check_images || uploaded.contains(name) || self.images_dir.as_ref().is_some_and(|d| d.join(name).is_file())
    }

    /// Loads the catalog from the database. When the database has none and `seed` (the text of
    /// catalog.yaml) is given, validates it and stores it first. For startup and the CLI.
    pub fn open(db: &Db, seed: Option<&str>, images_dir: Option<PathBuf>, check_images: bool) -> Result<(Self, Opened)> {
        let store = CatalogStore { current: Arc::new(RwLock::new(Arc::new(Catalog::unconfigured()))), images_dir, check_images };
        let draft = db.call_blocking(|c| load_draft(c)).context("reading the catalog from the database")?;
        if draft.settings.is_none() {
            let Some(yaml) = seed else { return Ok((store, Opened::Unconfigured)) };
            let (settings, items) = parse_yaml(yaml)?;
            let uploaded = db.call_blocking(|c| image_names(c))?;
            let catalog =
                Catalog::build(settings, items, |n| store.image_ok(&uploaded, n)).map_err(|p| problems_error(&p))?;
            let draft = Draft { settings: catalog.settings.clone(), items: catalog.item_records() };
            let now = ts(Utc::now());
            db.call_blocking(|c| {
                let tx = c.transaction()?;
                save_draft(&tx, &draft, "catalog.yaml", &now)?;
                tx.commit()
            })?;
            store.set(catalog);
            return Ok((store, Opened::Seeded));
        }
        // What is stored was valid when saved. Images are not checked here: a missing photo
        // should not keep the shop down, so it is only reported.
        let settings = draft.settings.expect("checked above");
        let catalog = Catalog::build(settings, draft.items, |_| true)
            .map_err(|p| problems_error(&p).context("the catalog stored in the database is invalid"))?;
        if store.check_images {
            let uploaded = db.call_blocking(|c| image_names(c))?;
            for it in &catalog.items {
                if !store.image_ok(&uploaded, &it.record.image) {
                    tracing::warn!(item = it.record.id, image = it.record.image, "catalog item image not found");
                }
            }
        }
        store.set(catalog);
        Ok((store, Opened::Loaded))
    }

    /// Applies `edit` to the stored catalog, validates the result and, if it is valid, saves it
    /// and makes it live. `Ok(Err(problems))` when the edit itself refused or the result is
    /// invalid; nothing is changed then.
    pub async fn update<T: Send + 'static>(
        &self,
        db: &Db,
        by: &str,
        now: DateTime<Utc>,
        edit: impl FnOnce(&mut Draft) -> Result<T, Vec<String>> + Send + 'static,
    ) -> Result<Result<T, Vec<String>>> {
        let (store, by, now) = (self.clone(), by.to_string(), ts(now));
        db.call(move |c| {
            let tx = c.transaction()?;
            let mut draft = load_draft(&tx)?;
            let out = match edit(&mut draft) {
                Ok(v) => v,
                Err(problems) => return Ok(Err(problems)),
            };
            let Some(settings) = draft.settings.clone() else {
                return Ok(Err(vec!["Save the shop settings first (Shop settings page).".into()]));
            };
            let uploaded = image_names(&tx)?;
            let catalog = match Catalog::build(settings, draft.items.clone(), |n| store.image_ok(&uploaded, n)) {
                Ok(c) => c,
                Err(problems) => return Ok(Err(problems)),
            };
            save_draft(&tx, &draft, &by, &now)?;
            tx.commit()?;
            // Still under the database lock, so concurrent edits go live in the order they were saved.
            store.set(catalog);
            Ok(Ok(out))
        })
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const YAML: &str = r#"
closes_at: "2026-10-30T23:59:59-04:00"
fulfillment:
  local_zip_prefixes: ["441"]
items:
  - id: wreath
    name: Wreath
    price_cents: 3500
    fulfillment: scout_delivery
    image: wreath.jpg
    image_alt: A wreath
    not_after: 2026-10-15
  - id: box
    name: Box
    price_cents: 5500
    fulfillment: direct_ship
    image: box.png
    image_alt: A box
"#;

    fn now() -> DateTime<Utc> {
        DateTime::parse_from_rfc3339("2026-10-01T12:00:00Z").unwrap().with_timezone(&Utc)
    }

    #[test]
    fn seeds_once_then_loads_from_the_database() {
        let db = Db::open_in_memory().unwrap();
        let (_, how) = CatalogStore::open(&db, None, None, false).unwrap();
        assert_eq!(how, Opened::Unconfigured);
        let (s, how) = CatalogStore::open(&db, Some(YAML), None, false).unwrap();
        assert_eq!(how, Opened::Seeded);
        assert_eq!(s.get().item_ids(), ["wreath", "box"]);
        assert_eq!(s.get().items[0].record.not_after.as_deref(), Some("2026-10-15"));
        // A different seed is ignored once the database has a catalog.
        let (s, how) = CatalogStore::open(&db, Some(&YAML.replace("Wreath", "Other")), None, false).unwrap();
        assert_eq!(how, Opened::Loaded);
        assert_eq!(s.get().items[0].record.name, "Wreath");
    }

    #[test]
    fn seeding_checks_images_against_uploads() {
        let db = Db::open_in_memory().unwrap();
        let err = CatalogStore::open(&db, Some(YAML), None, true).err().unwrap().to_string();
        assert!(err.contains("wreath.jpg") && err.contains("box.png"), "{err}");
        db.call_blocking(|c| {
            put_image(c, "wreath.jpg", "image/jpeg", &[0xFF, 0xD8, 0xFF], "a", "t")?;
            put_image(c, "box.png", "image/png", b"\x89PNG\r\n\x1a\n", "a", "t")
        })
        .unwrap();
        assert_eq!(CatalogStore::open(&db, Some(YAML), None, true).unwrap().1, Opened::Seeded);
        // An image in use cannot be deleted.
        let r = db.call_blocking(|c| delete_image(c, "box.png")).unwrap();
        assert_eq!(r, Err(vec!["box".to_string()]));
    }

    #[tokio::test]
    async fn update_validates_the_whole_catalog_and_swaps_it_in() {
        let db = Db::open_in_memory().unwrap();
        let (s, _) = CatalogStore::open(&db, None, None, false).unwrap();
        // Items need settings first.
        let r = s.update(&db, "a@x", now(), |d| {
            d.items.clear();
            Ok(())
        }).await.unwrap();
        assert!(r.unwrap_err()[0].contains("settings first"));

        let (s, _) = CatalogStore::open(&db, Some(YAML), None, false).unwrap();
        let before = s.get();
        // An invalid edit changes nothing.
        let r = s.update(&db, "a@x", now(), |d| {
            d.items[0].price_cents = 0;
            Ok(())
        }).await.unwrap();
        assert!(r.unwrap_err().iter().any(|p| p.contains("price_cents")));
        assert!(Arc::ptr_eq(&before, &s.get()));
        assert_eq!(db.call_blocking(|c| load_draft(c)).unwrap().items[0].price_cents, 3500);
        // A valid one is stored and live.
        s.update(&db, "a@x", now(), |d| {
            d.items.swap(0, 1);
            Ok(())
        }).await.unwrap().unwrap();
        assert_eq!(s.get().item_ids(), ["box", "wreath"]);
        assert_eq!(db.call_blocking(|c| load_draft(c)).unwrap().items[0].id, "box");
        assert_eq!(db.call_blocking(|c| last_change(c)).unwrap().unwrap().1, "a@x");
    }

    #[test]
    fn sniffs_only_raster_images() {
        assert_eq!(sniff_image(b"\x89PNG\r\n\x1a\nrest"), Some("image/png"));
        assert_eq!(sniff_image(&[0xFF, 0xD8, 0xFF, 0xE0]), Some("image/jpeg"));
        assert_eq!(sniff_image(b"RIFF\0\0\0\0WEBPVP8 "), Some("image/webp"));
        assert_eq!(sniff_image(b"<svg xmlns=\"http://www.w3.org/2000/svg\"/>"), None);
        assert_eq!(sniff_image(b""), None);
    }
}
