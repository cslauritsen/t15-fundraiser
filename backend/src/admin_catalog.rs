//! `/admin/catalog` and `/admin/settings`: edit the shop catalog stored in the database
//! (`catalog_store`), which replaced catalog.yaml.
//!
//!   GET  /admin/catalog              -> the items in display order with their status right now
//!                                       (upcoming, shown, ended), CSV import and export, images.
//!   GET  /admin/catalog/items.csv    -> every item as CSV, in the format the import reads.
//!   POST /admin/catalog/import       -> multipart CSV upload (`file`, `mode` = merge | replace).
//!   GET/POST /admin/catalog/new      -> add one item.
//!   GET/POST /admin/catalog/item/{id} -> edit one item (the id itself cannot change).
//!   POST /admin/catalog/item/{id}/delete -> remove one item (`confirm` must be checked).
//!   POST /admin/catalog/images       -> multipart image upload (`file`, optional `name`).
//!   POST /admin/catalog/images/delete -> remove an uploaded image no item uses.
//!   GET/POST /admin/settings         -> the shop-wide settings: order cutoff, notes, local ZIPs,
//!                                       support contact, annual fee and QuickBooks invoices.
//!
//! Every change is validated with the whole catalog and is all-or-nothing; a refused change shows
//! the problems and keeps what was typed. Changes take effect at once, without a restart.

use crate::admin::{foreign_origin, html_escape, page, private_page, query_escape};
use crate::admin_export::parse_dollars;
use crate::catalog::{
    AnnualFeeSettings, DEFAULT_MAX_QTY, FulfillmentSettings, ItemRecord, QboInvoicesSettings, Settings, blank_to_none,
    default_first_number, default_snapshot_warn_days, valid_image_name, valid_item_id,
};
use crate::catalog_store::{self, Draft};
use crate::auth::roles::{Perm, Roles};
use crate::{AppState, auth::AdminSession};
use axum::{
    Form, Router,
    extract::{DefaultBodyLimit, Multipart, Path, Query, State},
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Redirect, Response},
    routing::{get, post},
};
use serde::Deserialize;
use shared::{Fulfillment, Support};
use std::collections::HashMap;

/// Largest accepted upload (CSV or image).
const MAX_UPLOAD_BYTES: usize = 5 * 1024 * 1024;

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/admin/catalog", get(catalog_page))
        .route("/admin/catalog/items.csv", get(items_csv))
        .route("/admin/catalog/import", post(import_csv))
        .route("/admin/catalog/new", get(new_item_page).post(create_item))
        .route("/admin/catalog/item/{id}", get(edit_item_page).post(save_item))
        .route("/admin/catalog/item/{id}/delete", post(delete_item))
        .route("/admin/catalog/images", post(upload_image))
        .route("/admin/catalog/images/delete", post(delete_image))
        .route("/admin/settings", get(settings_page).post(save_settings))
        // The multipart envelope adds a little to the file itself.
        .layer(DefaultBodyLimit::max(MAX_UPLOAD_BYTES + 64 * 1024))
}

fn refused(email: &str, what: &str) -> Response {
    tracing::warn!(email, "{what} rejected: foreign origin");
    page(StatusCode::FORBIDDEN, "Request refused.")
}

fn internal(email: &str, what: &str, e: anyhow::Error) -> Response {
    tracing::error!(email, "{what} failed: {e:#}");
    page(StatusCode::INTERNAL_SERVER_ERROR, "Could not save that change.")
}

fn problems_html(problems: &[String]) -> String {
    if problems.is_empty() {
        return String::new();
    }
    let items: String = problems.iter().map(|p| format!("<li>{}</li>", html_escape(p))).collect();
    format!("<div class=\"alert\"><p><strong>Nothing was saved.</strong> Please fix:</p><ul>{items}</ul></div>")
}

/// `3500` -> `"35.00"`: dollars without the sign, as the CSV and the forms take them.
fn plain_dollars(cents: i64) -> String {
    format!("{}.{:02}", cents / 100, cents % 100)
}

fn fulfillment_label(f: Fulfillment) -> &'static str {
    match f {
        Fulfillment::ScoutDelivery => "Scout delivery",
        Fulfillment::DirectShip => "Direct ship",
    }
}

/// `scout_delivery`, `Scout delivery`, `direct-ship`, ...
fn parse_fulfillment(s: &str) -> Option<Fulfillment> {
    Fulfillment::parse(&s.trim().to_lowercase().replace([' ', '-'], "_"))
}

// ---- Catalog page --------------------------------------------------------------------------------

#[derive(Deserialize)]
struct NoticeQuery {
    notice: Option<String>,
}

fn notice_text(code: &str) -> Option<String> {
    let (kind, rest) = code.split_once(':').unwrap_or((code, ""));
    Some(match kind {
        "created" => format!("Added {rest}."),
        "saved" => format!("Saved {rest}."),
        "deleted" => format!("Deleted {rest}."),
        "image" => format!("Uploaded image {rest}."),
        "image-deleted" => format!("Deleted image {rest}."),
        "settings" => "Shop settings saved.".into(),
        "imported" => {
            let n: Vec<usize> = rest.split(':').map(|p| p.parse().unwrap_or(0)).collect();
            let get = |i: usize| n.get(i).copied().unwrap_or(0);
            format!("Imported: {} added, {} updated, {} removed.", get(0), get(1), get(2))
        }
        _ => return None,
    })
}

fn notice_html(code: Option<&str>) -> String {
    code.and_then(notice_text).map(|m| format!("<p class=\"notice\"><strong>{}</strong></p>", html_escape(&m))).unwrap_or_default()
}

/// Uploaded images plus the files in `static/images/`, sorted, without duplicates.
async fn available_images(st: &AppState) -> anyhow::Result<(Vec<catalog_store::StoredImage>, Vec<String>)> {
    let uploaded = st.db.call(|c| catalog_store::list_images(c)).await?;
    let mut names: Vec<String> = uploaded.iter().map(|i| i.name.clone()).collect();
    if let Some(entries) = st.catalog.images_dir().and_then(|dir| std::fs::read_dir(dir).ok()) {
        names.extend(
            entries
                .flatten()
                .filter(|e| e.file_type().is_ok_and(|t| t.is_file()))
                .filter_map(|e| e.file_name().into_string().ok())
                .filter(|n| valid_image_name(n)),
        );
    }
    names.sort();
    names.dedup();
    Ok((uploaded, names))
}

async fn catalog_page(State(st): State<AppState>, AdminSession { email, .. }: AdminSession, Query(q): Query<NoticeQuery>) -> Response {
    render_catalog(&st, &email, q.notice.as_deref(), &[], StatusCode::OK).await
}

async fn render_catalog(st: &AppState, email: &str, notice: Option<&str>, problems: &[String], status: StatusCode) -> Response {
    let loaded = async {
        let images = available_images(st).await?;
        let changed = st.db.call(|c| catalog_store::last_change(c)).await?;
        anyhow::Ok((images, changed))
    }
    .await;
    let ((uploaded, _), changed) = match loaded {
        Ok(v) => v,
        Err(e) => {
            tracing::error!(email, "admin: loading the catalog page failed: {e:#}");
            return page(StatusCode::INTERNAL_SERVER_ERROR, "Could not load the catalog.");
        }
    };
    tracing::info!(email, "admin viewed the catalog");
    let catalog = st.catalog();
    let now = (st.now)();
    let mut h = String::from("<h1>Catalog</h1>");
    h += &notice_html(notice);
    h += &problems_html(problems);
    if !catalog.is_configured() {
        h += "<p class=\"alert\">The shop is closed until the <a href=\"/admin/settings\">shop settings</a> are saved. \
              Save them first, then add items.</p>";
    } else {
        let when = shared::format_local_datetime(&catalog.closes_at.to_rfc3339()).unwrap_or_else(|| catalog.closes_at.to_rfc3339());
        h += &format!(
            "<p>Orders {} {}. <a href=\"/admin/settings\">Shop settings</a></p>",
            if catalog.is_open(now) { "close" } else { "closed" },
            html_escape(&when)
        );
    }
    if let Some((at, by)) = changed {
        let at = shared::format_local_datetime(&at).unwrap_or(at);
        h += &format!("<p><small>Last changed {} by {}.</small></p>", html_escape(&at), html_escape(&by));
    }
    h += "<p>An item is offered from its <em>not before</em> through its <em>not after</em>, inclusive. \
          Leave either empty for no limit on that side; with both empty the item is always offered. \
          A date (YYYY-MM-DD) means the whole day in the shop's time zone (the offset of the order cutoff); \
          a time needs an offset, e.g. 2026-11-01T09:00:00-04:00.</p>";
    h += "<p><a class=\"btn btn-primary\" href=\"/admin/catalog/new\">Add an item</a> \
          <a class=\"btn\" href=\"/admin/catalog/items.csv\">Download CSV</a></p>";

    let shown = catalog.items.iter().filter(|i| i.is_shown(now)).count();
    h += &format!("<h2>Items ({} total, {shown} offered now)</h2>", catalog.items.len());
    if catalog.items.is_empty() {
        h += "<p>No items yet.</p>";
    } else {
        let mut rows = String::new();
        for (i, it) in catalog.items.iter().enumerate() {
            let r = &it.record;
            let window = match (&r.not_before, &r.not_after) {
                (None, None) => "always".to_string(),
                (Some(a), None) => format!("from {}", html_escape(a)),
                (None, Some(b)) => format!("through {}", html_escape(b)),
                (Some(a), Some(b)) => format!("{} to {}", html_escape(a), html_escape(b)),
            };
            let id_q = query_escape(&r.id);
            rows += &format!(
                "<tr><td class=\"n\">{}</td><td><img src=\"/images/{}\" alt=\"\" width=\"48\" height=\"48\" style=\"object-fit:cover\"></td>\
                 <td><code>{}</code></td><td>{}</td><td class=\"n\">{}</td><td>{}</td><td class=\"n\">{}</td><td>{window}</td><td>{}</td>\
                 <td><a class=\"btn btn-sm\" href=\"/admin/catalog/item/{id_q}\">Edit</a></td></tr>",
                i + 1,
                query_escape(&r.image),
                html_escape(&r.id),
                html_escape(&r.name),
                shared::format_cents(r.price_cents),
                fulfillment_label(r.fulfillment),
                r.max_qty,
                it.status(now).label(),
            );
        }
        h += &format!(
            "<div class=\"scroll\"><table><tr><th>#</th><th>Image</th><th>ID</th><th>Name</th><th>Price</th><th>Fulfillment</th>\
             <th>Max qty</th><th>Offered</th><th>Now</th><th></th></tr>{rows}</table></div>"
        );
    }

    h += "<h2>Import items from CSV</h2>\
          <p>Columns (header row required, any order): <code>id</code>, <code>name</code>, <code>description</code>, \
          <code>price</code> (dollars, e.g. 35.00; or <code>price_cents</code>), <code>fulfillment</code> \
          (scout_delivery or direct_ship), <code>max_qty</code> (default 20), <code>image</code>, <code>image_alt</code>, \
          <code>not_before</code>, <code>not_after</code>. Only id, name, price, fulfillment, image and image_alt are required. \
          The download above is in this format. The import is all or nothing.</p>\
          <form method=\"post\" action=\"/admin/catalog/import\" enctype=\"multipart/form-data\">\
          <p><input type=\"file\" name=\"file\" accept=\".csv,text/csv\" required></p>\
          <p><label><input type=\"radio\" name=\"mode\" value=\"merge\" checked> Add and update: items not in the file stay as they are</label><br>\
          <label><input type=\"radio\" name=\"mode\" value=\"replace\"> Replace: the file becomes the whole item list, in its order</label></p>\
          <p><button class=\"btn-primary\" type=\"submit\">Import</button></p></form>";

    h += "<h2>Images</h2><p>Upload a PNG, JPEG, GIF or WebP photo (up to 5 MB), then name it in an item's <em>image</em>. \
          An upload with the name of an existing image replaces it. Files in <code>static/images/</code> can be used too.</p>\
          <form method=\"post\" action=\"/admin/catalog/images\" enctype=\"multipart/form-data\">\
          <p><input type=\"file\" name=\"file\" accept=\"image/png,image/jpeg,image/gif,image/webp\" required> \
          <label>Save as <input name=\"name\" placeholder=\"(the file's own name)\"></label> \
          <button class=\"btn-primary\" type=\"submit\">Upload</button></p></form>";
    if uploaded.is_empty() {
        h += "<p>No uploaded images.</p>";
    } else {
        let mut rows = String::new();
        for img in &uploaded {
            let users: Vec<&str> =
                catalog.items.iter().filter(|i| i.record.image == img.name).map(|i| i.record.id.as_str()).collect();
            let action = if users.is_empty() {
                format!(
                    "<form method=\"post\" action=\"/admin/catalog/images/delete\"><input type=\"hidden\" name=\"name\" value=\"{}\">\
                     <button class=\"btn-danger\" type=\"submit\">Delete</button></form>",
                    html_escape(&img.name)
                )
            } else {
                format!("used by {}", html_escape(&users.join(", ")))
            };
            rows += &format!(
                "<tr><td><img src=\"/images/{}\" alt=\"\" width=\"48\" height=\"48\" style=\"object-fit:cover\"></td><td><code>{}</code></td>\
                 <td class=\"n\">{} KB</td><td>{}</td><td>{action}</td></tr>",
                query_escape(&img.name),
                html_escape(&img.name),
                (img.size + 1023) / 1024,
                html_escape(&img.uploaded_by),
            );
        }
        h += &format!(
            "<div class=\"scroll\"><table><tr><th></th><th>Name</th><th>Size</th><th>Uploaded by</th><th></th></tr>{rows}</table></div>"
        );
    }
    let mut resp = private_page("Catalog", &h);
    *resp.status_mut() = status;
    resp
}

// ---- One item ------------------------------------------------------------------------------------

#[derive(Deserialize, Default, Clone)]
#[serde(default)]
struct ItemForm {
    id: String,
    name: String,
    description: String,
    price: String,
    fulfillment: String,
    max_qty: String,
    image: String,
    image_alt: String,
    not_before: String,
    not_after: String,
    /// 1-based place in the list; empty keeps the current place (or appends a new item).
    position: String,
}

impl ItemForm {
    fn from_record(r: &ItemRecord, position: usize) -> Self {
        ItemForm {
            id: r.id.clone(),
            name: r.name.clone(),
            description: r.description.clone(),
            price: plain_dollars(r.price_cents),
            fulfillment: r.fulfillment.as_str().into(),
            max_qty: r.max_qty.to_string(),
            image: r.image.clone(),
            image_alt: r.image_alt.clone(),
            not_before: r.not_before.clone().unwrap_or_default(),
            not_after: r.not_after.clone().unwrap_or_default(),
            position: position.to_string(),
        }
    }

    /// The record and the requested position, or what is wrong with the fields themselves.
    fn to_record(&self) -> Result<(ItemRecord, Option<usize>), Vec<String>> {
        let mut problems = Vec::new();
        let price_cents = parse_dollars(&self.price).unwrap_or_else(|| {
            problems.push("Price must be a dollar amount, e.g. 35.00".into());
            0
        });
        let fulfillment = parse_fulfillment(&self.fulfillment).unwrap_or_else(|| {
            problems.push("Choose a fulfillment".into());
            Fulfillment::ScoutDelivery
        });
        let max_qty = match self.max_qty.trim() {
            "" => DEFAULT_MAX_QTY,
            s => s.parse().unwrap_or_else(|_| {
                problems.push("Max quantity must be a whole number from 1 to 100".into());
                0
            }),
        };
        let position = match self.position.trim() {
            "" => None,
            s => match s.parse::<usize>() {
                Ok(p) if p >= 1 => Some(p),
                _ => {
                    problems.push("Position must be a whole number, 1 or more".into());
                    None
                }
            },
        };
        if !problems.is_empty() {
            return Err(problems);
        }
        Ok((
            ItemRecord {
                id: self.id.trim().to_string(),
                name: self.name.trim().to_string(),
                description: self.description.trim().to_string(),
                price_cents,
                fulfillment,
                max_qty,
                image: self.image.trim().to_string(),
                image_alt: self.image_alt.trim().to_string(),
                not_before: blank_to_none(Some(self.not_before.clone())),
                not_after: blank_to_none(Some(self.not_after.clone())),
            },
            position,
        ))
    }
}

fn item_form_html(f: &ItemForm, existing: Option<&str>, images: &[String], problems: &[String]) -> String {
    let e = |s: &str| html_escape(s);
    let (title, action) = match existing {
        None => ("Add an item".to_string(), "/admin/catalog/new".to_string()),
        Some(id) => (format!("Edit {id}"), format!("/admin/catalog/item/{}", query_escape(id))),
    };
    let id_field = match existing {
        None => format!(
            "<p><label>ID<br><input name=\"id\" value=\"{}\" required pattern=\"[a-z0-9-]+\" maxlength=\"64\"></label><br>\
             <small>Lowercase letters, digits and '-', e.g. the vendor item number. It names the column in the orders export \
             and cannot be changed later.</small></p>",
            e(&f.id)
        ),
        Some(id) => format!("<p>ID: <code>{}</code></p>", e(id)),
    };
    let option = |v: &str, label: &str| {
        format!("<option value=\"{v}\"{}>{label}</option>", if parse_fulfillment(&f.fulfillment).map(|x| x.as_str()) == Some(v) { " selected" } else { "" })
    };
    let datalist: String = images.iter().map(|n| format!("<option value=\"{}\">", e(n))).collect();
    let mut h = format!("<p><a href=\"/admin/catalog\">Catalog</a></p><h1>{}</h1>", e(&title));
    h += &problems_html(problems);
    h += &format!(
        "<form method=\"post\" action=\"{action}\">{id_field}\
         <p><label>Name<br><input name=\"name\" value=\"{}\" required size=\"50\"></label></p>\
         <p><label>Description<br><textarea name=\"description\" rows=\"4\" cols=\"60\">{}</textarea></label></p>\
         <p><label>Price (dollars, all-in: shipping and any tax included)<br><input name=\"price\" value=\"{}\" required inputmode=\"decimal\" size=\"10\"></label></p>\
         <p><label>Fulfillment<br><select name=\"fulfillment\" required><option value=\"\"></option>{}{}</select></label></p>\
         <p><label>Max quantity per order<br><input name=\"max_qty\" value=\"{}\" inputmode=\"numeric\" size=\"5\" placeholder=\"{DEFAULT_MAX_QTY}\"></label></p>\
         <p><label>Image<br><input name=\"image\" value=\"{}\" required list=\"images\" size=\"30\"></label>\
         <datalist id=\"images\">{datalist}</datalist><br><small>The file name of an uploaded image (see the catalog page) \
         or a file in static/images/.</small></p>\
         <p><label>Image description (alt text)<br><input name=\"image_alt\" value=\"{}\" required size=\"60\"></label></p>\
         <p><label>Not before<br><input name=\"not_before\" value=\"{}\" placeholder=\"YYYY-MM-DD\" size=\"28\"></label></p>\
         <p><label>Not after<br><input name=\"not_after\" value=\"{}\" placeholder=\"YYYY-MM-DD\" size=\"28\"></label><br>\
         <small>Offered from not before through not after, inclusive. Empty means no limit on that side.</small></p>\
         <p><label>Position in the list<br><input name=\"position\" value=\"{}\" inputmode=\"numeric\" size=\"5\" placeholder=\"last\"></label></p>\
         <p><button class=\"btn-primary\" type=\"submit\">Save</button> <a href=\"/admin/catalog\">Cancel</a></p></form>",
        e(&f.name),
        e(&f.description),
        e(&f.price),
        option("scout_delivery", "Scout delivery (local)"),
        option("direct_ship", "Direct ship (gift)"),
        e(&f.max_qty),
        e(&f.image),
        e(&f.image_alt),
        e(&f.not_before),
        e(&f.not_after),
        e(&f.position),
    );
    if let Some(id) = existing {
        h += &format!(
            "<h2>Delete</h2><p>Past orders keep their item names and prices. To stop offering an item for now, \
             set <em>not after</em> instead.</p>\
             <form method=\"post\" action=\"/admin/catalog/item/{}/delete\"><label><input type=\"checkbox\" name=\"confirm\" value=\"1\" required> \
             Yes, delete {}</label> <button class=\"btn-danger\" type=\"submit\">Delete</button></form>",
            query_escape(id),
            e(id)
        );
    }
    h
}

async fn render_item_form(st: &AppState, f: &ItemForm, existing: Option<&str>, problems: &[String], status: StatusCode) -> Response {
    let images = available_images(st).await.map(|(_, n)| n).unwrap_or_default();
    let title = if existing.is_some() { "Edit item" } else { "Add an item" };
    let mut resp = private_page(title, &item_form_html(f, existing, &images, problems));
    *resp.status_mut() = status;
    resp
}

async fn new_item_page(State(st): State<AppState>, AdminSession { .. }: AdminSession) -> Response {
    let f = ItemForm { max_qty: DEFAULT_MAX_QTY.to_string(), ..Default::default() };
    render_item_form(&st, &f, None, &[], StatusCode::OK).await
}

async fn edit_item_page(State(st): State<AppState>, AdminSession { email, .. }: AdminSession, Path(id): Path<String>) -> Response {
    let catalog = st.catalog();
    let Some((i, it)) = catalog.items.iter().enumerate().find(|(_, it)| it.record.id == id) else {
        return page(StatusCode::NOT_FOUND, "No such item.");
    };
    tracing::info!(email, item = id, "admin opened catalog item");
    render_item_form(&st, &ItemForm::from_record(&it.record, i + 1), Some(&id), &[], StatusCode::OK).await
}

/// Puts `item` at the 1-based `position` (clamped), or at the end.
fn place(items: &mut Vec<ItemRecord>, item: ItemRecord, position: Option<usize>) {
    let at = position.map(|p| (p - 1).min(items.len())).unwrap_or(items.len());
    items.insert(at, item);
}

async fn create_item(State(st): State<AppState>, AdminSession { email, .. }: AdminSession, headers: HeaderMap, Form(f): Form<ItemForm>) -> Response {
    if foreign_origin(&st, &headers) {
        return refused(&email, "catalog item create");
    }
    let (record, position) = match f.to_record() {
        Ok(v) => v,
        Err(p) => return render_item_form(&st, &f, None, &p, StatusCode::UNPROCESSABLE_ENTITY).await,
    };
    let id = record.id.clone();
    let result = st
        .catalog
        .update(&st.db, &email, (st.now)(), move |d: &mut Draft| {
            if d.items.iter().any(|i| i.id == record.id) {
                return Err(vec![format!("An item with id {:?} already exists.", record.id)]);
            }
            place(&mut d.items, record, position);
            Ok(())
        })
        .await;
    match result {
        Ok(Ok(())) => {
            tracing::info!(email, item = id, "catalog item added");
            Redirect::to(&format!("/admin/catalog?notice=created:{}", query_escape(&id))).into_response()
        }
        Ok(Err(p)) => render_item_form(&st, &f, None, &p, StatusCode::UNPROCESSABLE_ENTITY).await,
        Err(e) => internal(&email, "catalog item create", e),
    }
}

async fn save_item(
    State(st): State<AppState>,
    AdminSession { email, .. }: AdminSession,
    headers: HeaderMap,
    Path(id): Path<String>,
    Form(f): Form<ItemForm>,
) -> Response {
    if foreign_origin(&st, &headers) {
        return refused(&email, "catalog item save");
    }
    let (mut record, position) = match f.to_record() {
        Ok(v) => v,
        Err(p) => return render_item_form(&st, &f, Some(&id), &p, StatusCode::UNPROCESSABLE_ENTITY).await,
    };
    record.id = id.clone();
    let result = st
        .catalog
        .update(&st.db, &email, (st.now)(), move |d: &mut Draft| {
            let Some(at) = d.items.iter().position(|i| i.id == record.id) else {
                return Err(vec!["That item no longer exists.".into()]);
            };
            d.items.remove(at);
            place(&mut d.items, record, position.or(Some(at + 1)));
            Ok(())
        })
        .await;
    match result {
        Ok(Ok(())) => {
            tracing::info!(email, item = id, "catalog item saved");
            Redirect::to(&format!("/admin/catalog?notice=saved:{}", query_escape(&id))).into_response()
        }
        Ok(Err(p)) => render_item_form(&st, &f, Some(&id), &p, StatusCode::UNPROCESSABLE_ENTITY).await,
        Err(e) => internal(&email, "catalog item save", e),
    }
}

#[derive(Deserialize)]
struct DeleteForm {
    #[serde(default)]
    confirm: String,
}

async fn delete_item(
    State(st): State<AppState>,
    AdminSession { email, .. }: AdminSession,
    headers: HeaderMap,
    Path(id): Path<String>,
    Form(f): Form<DeleteForm>,
) -> Response {
    if foreign_origin(&st, &headers) {
        return refused(&email, "catalog item delete");
    }
    if f.confirm != "1" {
        return page(StatusCode::BAD_REQUEST, "Check the box to confirm the delete.");
    }
    let target = id.clone();
    let result = st
        .catalog
        .update(&st.db, &email, (st.now)(), move |d: &mut Draft| {
            let before = d.items.len();
            d.items.retain(|i| i.id != target);
            if d.items.len() == before { Err(vec!["That item no longer exists.".into()]) } else { Ok(()) }
        })
        .await;
    match result {
        Ok(Ok(())) => {
            tracing::info!(email, item = id, "catalog item deleted");
            Redirect::to(&format!("/admin/catalog?notice=deleted:{}", query_escape(&id))).into_response()
        }
        Ok(Err(p)) => render_catalog(&st, &email, None, &p, StatusCode::UNPROCESSABLE_ENTITY).await,
        Err(e) => internal(&email, "catalog item delete", e),
    }
}

// ---- CSV -----------------------------------------------------------------------------------------

const CSV_COLUMNS: [&str; 10] =
    ["id", "name", "description", "price", "fulfillment", "max_qty", "image", "image_alt", "not_before", "not_after"];

/// Every item as CSV (with a byte-order mark so Excel reads it as UTF-8), in the import format.
pub fn items_to_csv(items: &[ItemRecord]) -> anyhow::Result<Vec<u8>> {
    let mut out = csv::Writer::from_writer(b"\xEF\xBB\xBF".to_vec());
    out.write_record(CSV_COLUMNS)?;
    for r in items {
        out.write_record([
            r.id.as_str(),
            &r.name,
            &r.description,
            &plain_dollars(r.price_cents),
            r.fulfillment.as_str(),
            &r.max_qty.to_string(),
            &r.image,
            &r.image_alt,
            r.not_before.as_deref().unwrap_or(""),
            r.not_after.as_deref().unwrap_or(""),
        ])?;
    }
    out.into_inner().map_err(|e| anyhow::anyhow!("{e}"))
}

/// Reads items from CSV with a header row. Column order is free; `price` is dollars and
/// `price_cents` cents (exactly one of them); `description`, `max_qty`, `not_before` and
/// `not_after` may be left out. Blank lines are skipped. Reports every problem with its line.
/// The items are checked against the rest of the catalog afterwards.
pub fn parse_items_csv(bytes: &[u8]) -> Result<Vec<ItemRecord>, Vec<String>> {
    let bytes = bytes.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(bytes);
    let mut rdr = csv::ReaderBuilder::new().trim(csv::Trim::All).flexible(true).from_reader(bytes);
    let headers: Vec<String> = match rdr.headers() {
        Ok(h) => h.iter().map(|c| c.trim().to_lowercase()).collect(),
        Err(_) => return Err(vec!["The file is not readable CSV (it must be UTF-8 text).".into()]),
    };
    let mut problems = Vec::new();
    let mut col: HashMap<&str, usize> = HashMap::new();
    for (i, h) in headers.iter().enumerate() {
        match CSV_COLUMNS.iter().chain(&["price_cents"]).find(|c| **c == h) {
            Some(c) if col.insert(c, i).is_some() => problems.push(format!("Column {h:?} appears twice.")),
            Some(_) => {}
            None if h.is_empty() => problems.push(format!("Column {} has no name.", i + 1)),
            None => problems.push(format!("Unknown column {h:?}.")),
        }
    }
    for need in ["id", "name", "fulfillment", "image", "image_alt"] {
        if !col.contains_key(need) {
            problems.push(format!("Missing column {need:?}."));
        }
    }
    match (col.contains_key("price"), col.contains_key("price_cents")) {
        (false, false) => problems.push("Missing column \"price\" (or \"price_cents\").".into()),
        (true, true) => problems.push("Use either \"price\" or \"price_cents\", not both.".into()),
        _ => {}
    }
    if !problems.is_empty() {
        return Err(problems);
    }
    let mut items = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for (n, rec) in rdr.records().enumerate() {
        let line = n + 2;
        let rec = match rec {
            Ok(r) => r,
            Err(_) => {
                problems.push(format!("Line {line}: not readable CSV."));
                continue;
            }
        };
        if rec.iter().all(|c| c.trim().is_empty()) {
            continue;
        }
        let get = |name: &str| col.get(name).and_then(|&i| rec.get(i)).unwrap_or("").trim().to_string();
        let id = get("id");
        let at = if id.is_empty() { format!("Line {line}") } else { format!("Line {line} ({id})") };
        if !valid_item_id(&id) {
            problems.push(format!("{at}: id must be lowercase letters, digits and '-'."));
        } else if !seen.insert(id.clone()) {
            problems.push(format!("{at}: the id appears more than once in the file."));
        }
        let price_cents = if col.contains_key("price") {
            parse_dollars(&get("price"))
        } else {
            get("price_cents").parse::<i64>().ok().filter(|c| *c > 0)
        };
        if price_cents.is_none() {
            problems.push(format!("{at}: price must be a positive amount."));
        }
        let fulfillment = parse_fulfillment(&get("fulfillment"));
        if fulfillment.is_none() {
            problems.push(format!("{at}: fulfillment must be scout_delivery or direct_ship."));
        }
        let max_qty = match get("max_qty").as_str() {
            "" => Some(DEFAULT_MAX_QTY),
            s => s.parse::<u32>().ok(),
        };
        if max_qty.is_none() {
            problems.push(format!("{at}: max_qty must be a whole number."));
        }
        if let (Some(price_cents), Some(fulfillment), Some(max_qty)) = (price_cents, fulfillment, max_qty) {
            items.push(ItemRecord {
                id,
                name: get("name"),
                description: get("description"),
                price_cents,
                fulfillment,
                max_qty,
                image: get("image"),
                image_alt: get("image_alt"),
                not_before: blank_to_none(Some(get("not_before"))),
                not_after: blank_to_none(Some(get("not_after"))),
            });
        }
    }
    if items.is_empty() && problems.is_empty() {
        problems.push("The file has no items.".into());
    }
    if problems.is_empty() { Ok(items) } else { Err(problems) }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImportMode {
    /// Listed items are added or updated in place; the others are left alone.
    Merge,
    /// The file becomes the whole item list, in its order.
    Replace,
}

/// `(added, updated, removed)`.
pub fn apply_import(items: &mut Vec<ItemRecord>, rows: Vec<ItemRecord>, mode: ImportMode) -> (usize, usize, usize) {
    let (mut added, mut updated) = (0, 0);
    match mode {
        ImportMode::Merge => {
            for row in rows {
                match items.iter_mut().find(|i| i.id == row.id) {
                    Some(existing) => {
                        *existing = row;
                        updated += 1;
                    }
                    None => {
                        items.push(row);
                        added += 1;
                    }
                }
            }
            (added, updated, 0)
        }
        ImportMode::Replace => {
            for row in &rows {
                if items.iter().any(|i| i.id == row.id) {
                    updated += 1;
                } else {
                    added += 1;
                }
            }
            let removed = items.iter().filter(|i| !rows.iter().any(|r| r.id == i.id)).count();
            *items = rows;
            (added, updated, removed)
        }
    }
}

async fn items_csv(State(st): State<AppState>, AdminSession { email, .. }: AdminSession) -> Response {
    match items_to_csv(&st.catalog().item_records()) {
        Ok(bytes) => {
            tracing::info!(email, "admin downloaded the catalog CSV");
            (
                [
                    (header::CONTENT_TYPE, "text/csv; charset=utf-8"),
                    (header::CONTENT_DISPOSITION, "attachment; filename=\"catalog-items.csv\""),
                    (header::CACHE_CONTROL, "no-store"),
                ],
                bytes,
            )
                .into_response()
        }
        Err(e) => internal(&email, "catalog CSV", e),
    }
}

/// One uploaded multipart field.
struct Part {
    file_name: Option<String>,
    bytes: Vec<u8>,
}

/// Reads every field of a multipart form. Errors carry the status and message to show.
async fn read_parts(mut mp: Multipart) -> Result<HashMap<String, Part>, (StatusCode, String)> {
    let too_large = || (StatusCode::PAYLOAD_TOO_LARGE, "That file is larger than 5 MB.".to_string());
    let unreadable = || (StatusCode::BAD_REQUEST, "The upload could not be read.".to_string());
    let mut parts = HashMap::new();
    loop {
        match mp.next_field().await {
            Ok(Some(field)) => {
                let name = field.name().unwrap_or("").to_string();
                let file_name = field.file_name().map(str::to_string);
                let bytes = match field.bytes().await {
                    Ok(b) if b.len() > MAX_UPLOAD_BYTES => return Err(too_large()),
                    Ok(b) => b.to_vec(),
                    Err(e) if e.status() == StatusCode::PAYLOAD_TOO_LARGE => return Err(too_large()),
                    Err(_) => return Err(unreadable()),
                };
                parts.insert(name, Part { file_name, bytes });
            }
            Ok(None) => return Ok(parts),
            Err(e) if e.status() == StatusCode::PAYLOAD_TOO_LARGE => return Err(too_large()),
            Err(_) => return Err(unreadable()),
        }
    }
}

fn text_part(parts: &HashMap<String, Part>, name: &str) -> String {
    parts.get(name).map(|p| String::from_utf8_lossy(&p.bytes).trim().to_string()).unwrap_or_default()
}

async fn import_csv(State(st): State<AppState>, AdminSession { email, .. }: AdminSession, headers: HeaderMap, mp: Multipart) -> Response {
    if foreign_origin(&st, &headers) {
        return refused(&email, "catalog import");
    }
    let parts = match read_parts(mp).await {
        Ok(p) => p,
        Err((status, msg)) => return render_catalog(&st, &email, None, &[msg], status).await,
    };
    let Some(file) = parts.get("file").filter(|p| !p.bytes.is_empty()) else {
        return render_catalog(&st, &email, None, &["Choose a CSV file to import.".into()], StatusCode::BAD_REQUEST).await;
    };
    let mode = if text_part(&parts, "mode") == "replace" { ImportMode::Replace } else { ImportMode::Merge };
    let rows = match parse_items_csv(&file.bytes) {
        Ok(r) => r,
        Err(p) => {
            tracing::warn!(email, problems = p.len(), "catalog import refused: invalid CSV");
            return render_catalog(&st, &email, None, &p, StatusCode::UNPROCESSABLE_ENTITY).await;
        }
    };
    let result = st.catalog.update(&st.db, &email, (st.now)(), move |d: &mut Draft| Ok(apply_import(&mut d.items, rows, mode))).await;
    match result {
        Ok(Ok((a, u, r))) => {
            tracing::info!(email, ?mode, added = a, updated = u, removed = r, "catalog imported from CSV");
            Redirect::to(&format!("/admin/catalog?notice=imported:{a}:{u}:{r}")).into_response()
        }
        Ok(Err(p)) => {
            tracing::warn!(email, problems = p.len(), "catalog import refused: invalid catalog");
            render_catalog(&st, &email, None, &p, StatusCode::UNPROCESSABLE_ENTITY).await
        }
        Err(e) => internal(&email, "catalog import", e),
    }
}

// ---- Images --------------------------------------------------------------------------------------

/// A safe image file name with an image extension, or why not.
fn check_image_name(name: &str) -> Result<(), String> {
    let ok_chars = name.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'));
    let ext = name.rsplit_once('.').map(|(_, e)| e.to_ascii_lowercase());
    if name.len() > 100 || !ok_chars || !valid_image_name(name) {
        return Err("The image name may use only letters, digits, '.', '_' and '-' (up to 100).".into());
    }
    if !matches!(ext.as_deref(), Some("png" | "jpg" | "jpeg" | "gif" | "webp")) {
        return Err("The image name must end in .png, .jpg, .jpeg, .gif or .webp.".into());
    }
    Ok(())
}

async fn upload_image(State(st): State<AppState>, AdminSession { email, .. }: AdminSession, headers: HeaderMap, mp: Multipart) -> Response {
    if foreign_origin(&st, &headers) {
        return refused(&email, "image upload");
    }
    let parts = match read_parts(mp).await {
        Ok(p) => p,
        Err((status, msg)) => return render_catalog(&st, &email, None, &[msg], status).await,
    };
    let Some(file) = parts.get("file").filter(|p| !p.bytes.is_empty()) else {
        return render_catalog(&st, &email, None, &["Choose an image to upload.".into()], StatusCode::BAD_REQUEST).await;
    };
    let name = match text_part(&parts, "name") {
        n if n.is_empty() => file.file_name.clone().unwrap_or_default(),
        n => n,
    };
    // Browsers may send a path on some systems; keep the last part.
    let name = name.rsplit(['/', '\\']).next().unwrap_or("").trim().to_string();
    if let Err(msg) = check_image_name(&name) {
        return render_catalog(&st, &email, None, &[msg], StatusCode::UNPROCESSABLE_ENTITY).await;
    }
    let Some(content_type) = catalog_store::sniff_image(&file.bytes) else {
        return render_catalog(
            &st,
            &email,
            None,
            &["That file is not a PNG, JPEG, GIF or WebP image.".into()],
            StatusCode::UNPROCESSABLE_ENTITY,
        )
        .await;
    };
    let (n, bytes, by, now) = (name.clone(), file.bytes.clone(), email.clone(), crate::db::ts((st.now)()));
    match st.db.call(move |c| catalog_store::put_image(c, &n, content_type, &bytes, &by, &now)).await {
        Ok(()) => {
            tracing::info!(email, image = name, bytes = file.bytes.len(), "catalog image uploaded");
            Redirect::to(&format!("/admin/catalog?notice=image:{}", query_escape(&name))).into_response()
        }
        Err(e) => internal(&email, "image upload", e),
    }
}

#[derive(Deserialize)]
struct ImageDeleteForm {
    name: String,
}

async fn delete_image(
    State(st): State<AppState>,
    AdminSession { email, .. }: AdminSession,
    headers: HeaderMap,
    Form(f): Form<ImageDeleteForm>,
) -> Response {
    if foreign_origin(&st, &headers) {
        return refused(&email, "image delete");
    }
    let name = f.name.clone();
    match st.db.call(move |c| catalog_store::delete_image(c, &name)).await {
        Ok(Ok(_)) => {
            tracing::info!(email, image = f.name, "catalog image deleted");
            Redirect::to(&format!("/admin/catalog?notice=image-deleted:{}", query_escape(&f.name))).into_response()
        }
        Ok(Err(users)) => {
            let msg = format!("{} is used by {}; change those items first.", f.name, users.join(", "));
            render_catalog(&st, &email, None, &[msg], StatusCode::CONFLICT).await
        }
        Err(e) => internal(&email, "image delete", e),
    }
}

// ---- Settings ------------------------------------------------------------------------------------

#[derive(Deserialize, Default, Clone)]
#[serde(default)]
struct SettingsForm {
    closes_at: String,
    delivery_note: String,
    shipping_note: String,
    support_email: String,
    support_phone: String,
    local_zip_prefixes: String,
    local_zips: String,
    fee_enabled: Option<String>,
    fee_scouting_year: String,
    fee_amount: String,
    fee_closes_at: String,
    fee_max_scouts: String,
    fee_note: String,
    fee_campout_rate: String,
    qbo_enabled: Option<String>,
    qbo_terms: String,
    qbo_number_prefix: String,
    qbo_first_number: String,
    qbo_note_to_customer: String,
    qbo_snapshot_warn_days: String,
}

fn list_field(s: &str) -> Vec<String> {
    s.split(|c: char| c == ',' || c.is_whitespace()).filter(|p| !p.is_empty()).map(str::to_string).collect()
}

impl SettingsForm {
    fn from_settings(s: Option<&Settings>) -> Self {
        let Some(s) = s else {
            return SettingsForm {
                support_email: Support::default().email,
                support_phone: Support::default().phone,
                qbo_first_number: default_first_number().to_string(),
                qbo_snapshot_warn_days: default_snapshot_warn_days().to_string(),
                ..Default::default()
            };
        };
        let mut f = SettingsForm {
            closes_at: s.closes_at.clone(),
            delivery_note: s.delivery_note.clone(),
            shipping_note: s.shipping_note.clone(),
            support_email: s.support.email.clone(),
            support_phone: s.support.phone.clone(),
            local_zip_prefixes: s.fulfillment.local_zip_prefixes.join(", "),
            local_zips: s.fulfillment.local_zips.join(", "),
            qbo_first_number: default_first_number().to_string(),
            qbo_snapshot_warn_days: default_snapshot_warn_days().to_string(),
            ..Default::default()
        };
        if let Some(a) = &s.annual_fee {
            f.fee_enabled = Some("1".into());
            f.fee_scouting_year = a.scouting_year.clone();
            f.fee_amount = plain_dollars(a.amount_cents);
            f.fee_closes_at = a.closes_at.clone();
            f.fee_max_scouts = a.max_scouts.to_string();
            f.fee_note = a.note.clone().unwrap_or_default();
            f.fee_campout_rate = a.campout_rate_cents.map(plain_dollars).unwrap_or_default();
        }
        if let Some(q) = &s.qbo_invoices {
            f.qbo_enabled = Some("1".into());
            f.qbo_terms = q.terms.clone();
            f.qbo_number_prefix = q.number_prefix.clone();
            f.qbo_first_number = q.first_number.to_string();
            f.qbo_note_to_customer = q.note_to_customer.clone();
            f.qbo_snapshot_warn_days = q.snapshot_warn_days.to_string();
        }
        f
    }

    /// The settings, or what is wrong with the fields themselves (the rest is checked by
    /// `Catalog::build`).
    fn to_settings(&self) -> Result<Settings, Vec<String>> {
        let mut problems = Vec::new();
        let mut dollars = |label: &str, v: &str| {
            parse_dollars(v).or_else(|| {
                problems.push(format!("{label} must be a dollar amount, e.g. 250.00"));
                None
            })
        };
        let fee_amount = self.fee_enabled.as_ref().and_then(|_| dollars("Annual fee amount", &self.fee_amount));
        let fee_rate = match (&self.fee_enabled, self.fee_campout_rate.trim()) {
            (Some(_), r) if !r.is_empty() => dollars("Campout rate", r),
            _ => None,
        };
        let mut whole = |label: &str, v: &str, default: i64| -> i64 {
            match v.trim() {
                "" => default,
                s => s.parse().unwrap_or_else(|_| {
                    problems.push(format!("{label} must be a whole number"));
                    default
                }),
            }
        };
        let fee_max_scouts = self.fee_enabled.as_ref().map(|_| whole("Scouts per checkout", &self.fee_max_scouts, 0));
        let qbo_first = self.qbo_enabled.as_ref().map(|_| whole("First invoice number", &self.qbo_first_number, default_first_number()));
        let qbo_warn =
            self.qbo_enabled.as_ref().map(|_| whole("Snapshot warning days", &self.qbo_snapshot_warn_days, default_snapshot_warn_days()));
        if !problems.is_empty() {
            return Err(problems);
        }
        let annual_fee = self.fee_enabled.as_ref().map(|_| AnnualFeeSettings {
            scouting_year: self.fee_scouting_year.trim().to_string(),
            amount_cents: fee_amount.unwrap_or(0),
            closes_at: self.fee_closes_at.trim().to_string(),
            max_scouts: u32::try_from(fee_max_scouts.unwrap_or(0)).unwrap_or(0),
            note: blank_to_none(Some(self.fee_note.clone())),
            campout_rate_cents: fee_rate,
        });
        let qbo_invoices = self.qbo_enabled.as_ref().map(|_| QboInvoicesSettings {
            terms: self.qbo_terms.trim().to_string(),
            number_prefix: self.qbo_number_prefix.trim().to_string(),
            first_number: qbo_first.unwrap_or(default_first_number()),
            note_to_customer: self.qbo_note_to_customer.trim().to_string(),
            snapshot_warn_days: qbo_warn.unwrap_or(default_snapshot_warn_days()),
        });
        Ok(Settings {
            closes_at: self.closes_at.trim().to_string(),
            delivery_note: self.delivery_note.trim().to_string(),
            shipping_note: self.shipping_note.trim().to_string(),
            support: Support { email: self.support_email.trim().to_string(), phone: self.support_phone.trim().to_string() },
            fulfillment: FulfillmentSettings {
                local_zip_prefixes: list_field(&self.local_zip_prefixes),
                local_zips: list_field(&self.local_zips),
            },
            annual_fee,
            qbo_invoices,
        })
    }
}

/// Which parts of the settings page an admin may see and save: the shop section is the shop
/// manager's, the annual fee and QuickBooks sections the treasurer's; a superuser has both.
#[derive(Clone, Copy)]
struct Sections {
    shop: bool,
    money: bool,
}

impl Sections {
    fn for_roles(r: Roles) -> Self {
        Sections { shop: r.can(Perm::Catalog), money: r.can(Perm::Finance) }
    }
}

impl SettingsForm {
    /// `self` with the sections the admin may not change taken from `current` instead, so a
    /// field slipped into the POST for another role's section is ignored.
    fn merged_over(mut self, current: &SettingsForm, sections: Sections) -> Self {
        if !sections.shop {
            self.closes_at = current.closes_at.clone();
            self.delivery_note = current.delivery_note.clone();
            self.shipping_note = current.shipping_note.clone();
            self.support_email = current.support_email.clone();
            self.support_phone = current.support_phone.clone();
            self.local_zip_prefixes = current.local_zip_prefixes.clone();
            self.local_zips = current.local_zips.clone();
        }
        if !sections.money {
            self.fee_enabled = current.fee_enabled.clone();
            self.fee_scouting_year = current.fee_scouting_year.clone();
            self.fee_amount = current.fee_amount.clone();
            self.fee_closes_at = current.fee_closes_at.clone();
            self.fee_max_scouts = current.fee_max_scouts.clone();
            self.fee_note = current.fee_note.clone();
            self.fee_campout_rate = current.fee_campout_rate.clone();
            self.qbo_enabled = current.qbo_enabled.clone();
            self.qbo_terms = current.qbo_terms.clone();
            self.qbo_number_prefix = current.qbo_number_prefix.clone();
            self.qbo_first_number = current.qbo_first_number.clone();
            self.qbo_note_to_customer = current.qbo_note_to_customer.clone();
            self.qbo_snapshot_warn_days = current.qbo_snapshot_warn_days.clone();
        }
        self
    }
}

fn settings_html(f: &SettingsForm, sections: Sections, problems: &[String], notice: Option<&str>) -> String {
    let e = |s: &str| html_escape(s);
    let checked = |o: &Option<String>| if o.is_some() { " checked" } else { "" };
    let mut h = String::new();
    if sections.shop {
        h += "<p><a href=\"/admin/catalog\">Catalog</a></p>";
    }
    h += "<h1>Settings</h1>";
    h += &notice_html(notice);
    h += &problems_html(problems);
    h += "<form method=\"post\" action=\"/admin/settings\">";
    if sections.shop {
        h += &format!(
        "<h2>Greenery sale</h2>\
         <p><label>Orders close at<br><input name=\"closes_at\" value=\"{}\" required size=\"30\" placeholder=\"2026-10-30T23:59:59-04:00\"></label><br>\
         <small>Orders are refused after this moment. Write it with the local offset (EDT is -04:00, EST -05:00): \
         that offset is also the shop's time zone for item dates.</small></p>\
         <p><label>Delivery note (scout-delivered items)<br><textarea name=\"delivery_note\" rows=\"2\" cols=\"70\">{}</textarea></label></p>\
         <p><label>Shipping note (direct-ship items)<br><textarea name=\"shipping_note\" rows=\"3\" cols=\"70\">{}</textarea></label></p>\
         <p><label>Local ZIP prefixes<br><input name=\"local_zip_prefixes\" value=\"{}\" size=\"40\" placeholder=\"441, 440\"></label></p>\
         <p><label>Local ZIP codes<br><input name=\"local_zips\" value=\"{}\" size=\"40\" placeholder=\"44012\"></label><br>\
         <small>A delivery address is local if its ZIP starts with a prefix or is one of the codes; separate with commas. \
         Needed when any item is scout-delivered.</small></p>\
         <p><label>Support email<br><input name=\"support_email\" value=\"{}\" size=\"30\"></label></p>\
         <p><label>Support phone<br><input name=\"support_phone\" value=\"{}\" size=\"20\"></label></p>",
        e(&f.closes_at),
        e(&f.delivery_note),
        e(&f.shipping_note),
        e(&f.local_zip_prefixes),
        e(&f.local_zips),
        e(&f.support_email),
        e(&f.support_phone),
        );
    }
    if sections.money {
        h += &format!(
        "<h2>Annual camping fee</h2>\
         <p><label><input type=\"checkbox\" name=\"fee_enabled\" value=\"1\"{}> Offer the annual fee page (/annual-fee)</label></p>\
         <p><label>Scouting year<br><input name=\"fee_scouting_year\" value=\"{}\" size=\"12\" placeholder=\"2026-2027\"></label></p>\
         <p><label>Amount per scout ($)<br><input name=\"fee_amount\" value=\"{}\" size=\"10\" inputmode=\"decimal\"></label></p>\
         <p><label>Scouts per checkout (1-10)<br><input name=\"fee_max_scouts\" value=\"{}\" size=\"4\" inputmode=\"numeric\"></label></p>\
         <p><label>Payments close at<br><input name=\"fee_closes_at\" value=\"{}\" size=\"30\" placeholder=\"2026-10-31T23:59:59-04:00\"></label></p>\
         <p><label>Note shown on the page (optional)<br><input name=\"fee_note\" value=\"{}\" size=\"70\"></label></p>\
         <p><label>Campout rate ($, optional)<br><input name=\"fee_campout_rate\" value=\"{}\" size=\"10\" inputmode=\"decimal\"></label><br>\
         <small>Billed per campout attended to scouts who didn't pay the annual fee.</small></p>\
         <h2>QuickBooks invoices</h2>\
         <p><label><input type=\"checkbox\" name=\"qbo_enabled\" value=\"1\"{}> Enable the QuickBooks invoice export</label></p>\
         <p><label>Payment terms<br><input name=\"qbo_terms\" value=\"{}\" size=\"25\" placeholder=\"Due on receipt\"></label><br>\
         <small>Must match a payment term that already exists in QuickBooks.</small></p>\
         <p><label>Invoice number prefix<br><input name=\"qbo_number_prefix\" value=\"{}\" size=\"8\"></label></p>\
         <p><label>First invoice number<br><input name=\"qbo_first_number\" value=\"{}\" size=\"10\" inputmode=\"numeric\"></label><br>\
         <small>The first number is used only while no invoice number has been issued yet.</small></p>\
         <p><label>Note to customer (optional)<br><input name=\"qbo_note_to_customer\" value=\"{}\" size=\"70\"></label></p>\
         <p><label>Warn when the customer snapshot is older than (days)<br><input name=\"qbo_snapshot_warn_days\" value=\"{}\" size=\"5\" inputmode=\"numeric\"></label></p>",
        checked(&f.fee_enabled),
        e(&f.fee_scouting_year),
        e(&f.fee_amount),
        e(&f.fee_max_scouts),
        e(&f.fee_closes_at),
        e(&f.fee_note),
        e(&f.fee_campout_rate),
        checked(&f.qbo_enabled),
        e(&f.qbo_terms),
        e(&f.qbo_number_prefix),
        e(&f.qbo_first_number),
        e(&f.qbo_note_to_customer),
        e(&f.qbo_snapshot_warn_days),
        );
    }
    h += "<p><button class=\"btn-primary\" type=\"submit\">Save settings</button></p></form>";
    h
}

async fn settings_page(
    State(st): State<AppState>,
    AdminSession { email, roles, .. }: AdminSession,
    Query(q): Query<NoticeQuery>,
) -> Response {
    tracing::info!(email, "admin viewed settings");
    let catalog = st.catalog();
    let form = SettingsForm::from_settings(catalog.settings.as_ref());
    private_page("Settings", &settings_html(&form, Sections::for_roles(roles), &[], q.notice.as_deref()))
}

async fn save_settings(
    State(st): State<AppState>,
    AdminSession { email, roles, .. }: AdminSession,
    headers: HeaderMap,
    Form(f): Form<SettingsForm>,
) -> Response {
    if foreign_origin(&st, &headers) {
        return refused(&email, "settings save");
    }
    let sections = Sections::for_roles(roles);
    let invalid = |p: Vec<String>| {
        let mut resp = private_page("Settings", &settings_html(&f, sections, &p, None));
        *resp.status_mut() = StatusCode::UNPROCESSABLE_ENTITY;
        resp
    };
    let submitted = f.clone();
    let result = st
        .catalog
        .update(&st.db, &email, (st.now)(), move |d: &mut Draft| {
            if d.settings.is_none() && !sections.shop {
                return Err(vec!["The shop settings have not been filled in yet. A shop manager or superuser does that first.".into()]);
            }
            // Merged with what is stored at the moment of saving, under the catalog lock.
            let merged = submitted.merged_over(&SettingsForm::from_settings(d.settings.as_ref()), sections);
            d.settings = Some(merged.to_settings()?);
            Ok(())
        })
        .await;
    match result {
        Ok(Ok(())) => {
            tracing::info!(email, "shop settings saved");
            Redirect::to("/admin/settings?notice=settings").into_response()
        }
        Ok(Err(p)) => invalid(p),
        Err(e) => internal(&email, "settings save", e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn csv_round_trips_and_reads_loose_input() {
        let items = vec![ItemRecord {
            id: "w2".into(),
            name: "Noble Fir 22\u{201d} Wreath".into(),
            description: "Fresh, fragrant".into(),
            price_cents: 3500,
            fulfillment: Fulfillment::ScoutDelivery,
            max_qty: 20,
            image: "w2.jpg".into(),
            image_alt: "A wreath".into(),
            not_before: Some("2026-11-01".into()),
            not_after: None,
        }];
        let csv = items_to_csv(&items).unwrap();
        assert_eq!(parse_items_csv(&csv).unwrap(), items);

        // Column order is free, headers are case-insensitive, price_cents works, optional columns may go.
        let loose = "IMAGE_ALT,Id,Name,Price_Cents,Fulfillment,Image\nA box,box,Box,5500,Direct Ship,box.jpg\n,,,,,\n";
        let got = parse_items_csv(loose.as_bytes()).unwrap();
        assert_eq!(got.len(), 1);
        assert_eq!((got[0].price_cents, got[0].fulfillment, got[0].max_qty), (5500, Fulfillment::DirectShip, DEFAULT_MAX_QTY));
        assert_eq!((got[0].not_before.clone(), got[0].description.as_str()), (None, ""));
    }

    #[test]
    fn csv_reports_every_problem_with_its_line() {
        let err = parse_items_csv(b"id,name,price\n").unwrap_err();
        assert!(err.iter().any(|p| p.contains("\"fulfillment\"")) && err.iter().any(|p| p.contains("\"image_alt\"")), "{err:?}");
        assert!(parse_items_csv(b"id,name,price,price_cents,fulfillment,image,image_alt,colour\n").unwrap_err().len() == 2);
        let bad = "id,name,price,fulfillment,image,image_alt,max_qty\n\
                   Bad!,X,35,scout_delivery,a.jpg,a,\n\
                   ok,X,free,by mule,a.jpg,a,lots\n\
                   ok,X,35,direct_ship,a.jpg,a,\n";
        let err = parse_items_csv(bad.as_bytes()).unwrap_err();
        let joined = err.join("\n");
        for want in ["Line 2 (Bad!): id", "Line 3 (ok): price", "Line 3 (ok): fulfillment", "Line 3 (ok): max_qty", "Line 4 (ok): the id appears more"] {
            assert!(joined.contains(want), "{want}: {joined}");
        }
        assert_eq!(parse_items_csv(b"id,name,price,fulfillment,image,image_alt\n").unwrap_err(), vec!["The file has no items."]);
    }

    fn rec(id: &str, name: &str) -> ItemRecord {
        ItemRecord {
            id: id.into(),
            name: name.into(),
            description: String::new(),
            price_cents: 100,
            fulfillment: Fulfillment::DirectShip,
            max_qty: 1,
            image: "a.jpg".into(),
            image_alt: "a".into(),
            not_before: None,
            not_after: None,
        }
    }

    #[test]
    fn import_merges_or_replaces() {
        let start = vec![rec("a", "A"), rec("b", "B")];
        let mut items = start.clone();
        assert_eq!(apply_import(&mut items, vec![rec("c", "C"), rec("a", "A2")], ImportMode::Merge), (1, 1, 0));
        assert_eq!(items.iter().map(|i| (i.id.as_str(), i.name.as_str())).collect::<Vec<_>>(), [("a", "A2"), ("b", "B"), ("c", "C")]);
        let mut items = start;
        assert_eq!(apply_import(&mut items, vec![rec("c", "C"), rec("a", "A2")], ImportMode::Replace), (1, 1, 1));
        assert_eq!(items.iter().map(|i| i.id.as_str()).collect::<Vec<_>>(), ["c", "a"]);
    }

    #[test]
    fn placing_an_item_clamps_its_position() {
        let mut items = vec![rec("a", "A"), rec("b", "B")];
        place(&mut items, rec("c", "C"), Some(1));
        place(&mut items, rec("d", "D"), Some(99));
        place(&mut items, rec("e", "E"), None);
        assert_eq!(items.iter().map(|i| i.id.as_str()).collect::<Vec<_>>(), ["c", "a", "b", "d", "e"]);
    }

    #[test]
    fn settings_form_round_trips() {
        let (settings, _) = crate::catalog::parse_yaml(include_str!("../../catalog.yaml")).unwrap();
        let form = SettingsForm::from_settings(Some(&settings));
        assert_eq!(form.to_settings().unwrap(), settings);
        // Turning a block off drops it.
        let off = SettingsForm { fee_enabled: None, qbo_enabled: None, ..form };
        let s = off.to_settings().unwrap();
        assert!(s.annual_fee.is_none() && s.qbo_invoices.is_none());
    }

    #[test]
    fn image_names_are_checked() {
        assert!(check_image_name("w2.jpg").is_ok() && check_image_name("Gift_Box-2.WEBP").is_ok());
        for bad in ["", "a b.jpg", "../x.jpg", ".hidden.png", "x.svg", "noext", "x.html"] {
            assert!(check_image_name(bad).is_err(), "{bad}");
        }
    }
}
