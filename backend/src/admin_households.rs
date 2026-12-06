//! `/admin/households`: TroopTrack households and which one bills a scout who is in several.
//!
//!   GET /admin/households   -> households with their members; scouts in several households with
//!                              no billing choice; scouts in no household.
//!   POST /admin/households  -> choose (or clear) a scout's billing household.
//!
//! Households come from the TroopTrack sync (`trooptrack::sync`) and are not edited here; the
//! only thing this page stores is the billing choice (see `prompts/qbo_invoice_import.prompt.md`
//! section 4). The customer link per household (section 6) is added to the household table
//! in the last column of `households_html`, implemented in `admin_links`.

use crate::admin::{foreign_origin, html_escape, page, private_page};
use crate::auth::AdminSession;
use crate::trooptrack::HouseholdData;
use crate::{AppState, db};
use axum::{
    Form,
    extract::{Query, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Redirect, Response},
};
use rusqlite::Connection;
use serde::Deserialize;
use std::collections::HashMap;

/// What a sync did to households, for the sync notice.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct HouseholdSyncSummary {
    /// Households with at least one member after the sync.
    pub households: usize,
    /// Users whose detail request failed (their memberships were kept).
    pub failed: usize,
    /// Scouts whose billing choice was removed because they left that household.
    pub cleared_billing: usize,
}

/// Store the households of one sync: emails for every listed user, memberships only for users
/// whose detail was fetched. A user whose detail failed keeps what they had.
pub fn store_sync_households(conn: &mut Connection, data: &HouseholdData, now: &str) -> rusqlite::Result<HouseholdSyncSummary> {
    for (id, email) in &data.emails {
        db::set_tt_user_email(conn, *id, email.as_deref())?;
    }
    let mut cleared = 0;
    for u in &data.fetched {
        if db::replace_household_memberships(conn, u.tt_user_id, &u.households, now)?.cleared_billing_choice {
            cleared += 1;
        }
    }
    let households = db::list_households(conn)?.iter().filter(|h| !h.member_ids.is_empty()).count();
    Ok(HouseholdSyncSummary { households, failed: data.failed.len(), cleared_billing: cleared })
}

#[derive(Deserialize)]
pub(crate) struct HouseholdsQuery {
    notice: Option<String>,
    /// Household whose customer search is open, and the search text (see `admin_links`).
    find: Option<i64>,
    q: Option<String>,
}

fn notice_for(code: &str) -> Option<(bool, &'static str)> {
    Some(match code {
        "set" => (false, "Saved the billing household."),
        "cleared" => (false, "Cleared the billing household; that scout is not billed until one is chosen."),
        "not-member" => (true, "That scout is not in that household (TroopTrack may have changed); the page has been refreshed."),
        "not-needed" => (true, "That scout is in fewer than two households, so there is nothing to choose."),
        "not-found" => (true, "That scout had no billing choice to clear."),
        other => return crate::admin_links::notice_for(other),
    })
}

pub(crate) async fn households_page(
    State(st): State<AppState>,
    AdminSession { email, .. }: AdminSession,
    Query(q): Query<HouseholdsQuery>,
) -> Response {
    let loaded = st
        .db
        .call(|c| {
            let households = db::list_households(c)?;
            let members = db::list_members(c)?;
            let mut choices = HashMap::new();
            for m in &members {
                if let Some(ch) = db::get_billing_household(c, m.user.tt_user_id)? {
                    choices.insert(ch.tt_user_id, ch.tt_household_id);
                }
            }
            Ok((households, members, choices, db::last_tt_sync(c)?.is_some(), crate::admin_links::load(c)?))
        })
        .await;
    let (households, members, choices, synced, links) = match loaded {
        Ok(r) => r,
        Err(e) => {
            tracing::error!("admin: loading households failed: {e:#}");
            return page(StatusCode::INTERNAL_SERVER_ERROR, "Could not load households.");
        }
    };
    tracing::info!(email, households = households.len(), "admin viewed households");
    let notice = q.notice.as_deref().and_then(notice_for);
    let search = q.find.map(|h| (h, q.q.clone().unwrap_or_default()));
    let view = crate::admin_links::LinkView::new(&links, &households, &members, search);
    private_page("Households", &households_html(&households, &members, &choices, synced, notice, &view))
}

#[derive(Deserialize)]
pub(crate) struct HouseholdsForm {
    action: String,
    tt_user_id: i64,
    tt_household_id: Option<i64>,
}

pub(crate) async fn households_action(
    State(st): State<AppState>,
    AdminSession { email, .. }: AdminSession,
    headers: HeaderMap,
    Form(form): Form<HouseholdsForm>,
) -> Response {
    if foreign_origin(&st, &headers) {
        tracing::warn!(email, "households action rejected: foreign origin");
        return page(StatusCode::FORBIDDEN, "Request refused.");
    }
    let back = |notice: &str, user: i64| Redirect::to(&format!("/admin/households?notice={notice}#s{user}")).into_response();
    let user = form.tt_user_id;
    let (by, now) = (email.clone(), db::ts((st.now)()));
    let failed = |e: anyhow::Error| {
        tracing::error!(email, "households action failed: {e:#}");
        page(StatusCode::INTERNAL_SERVER_ERROR, "Could not save that change.")
    };
    match (form.action.as_str(), form.tt_household_id) {
        ("set", Some(hid)) => {
            let outcome = st
                .db
                .call(move |c| {
                    if db::household_ids_of_user(c, user)?.len() < 2 {
                        return Ok("not-needed");
                    }
                    Ok(if db::set_billing_household(c, user, hid, &by, &now)? { "set" } else { "not-member" })
                })
                .await;
            match outcome {
                Ok(code) => {
                    if code == "set" {
                        tracing::info!(email, tt_user_id = user, tt_household_id = hid, "billing household chosen");
                    }
                    back(code, user)
                }
                Err(e) => failed(e),
            }
        }
        ("clear", _) => match st.db.call(move |c| db::clear_billing_household(c, user)).await {
            Ok(true) => {
                tracing::info!(email, tt_user_id = user, "billing household cleared");
                back("cleared", user)
            }
            Ok(false) => back("not-found", user),
            Err(e) => failed(e),
        },
        _ => page(StatusCode::BAD_REQUEST, "Unknown action."),
    }
}

fn address(h: &db::TtHousehold) -> String {
    [h.line1.as_str(), h.line2.as_str(), h.city.as_str(), h.state.as_str(), h.zip_code.as_str()]
        .iter()
        .filter(|s| !s.is_empty())
        .copied()
        .collect::<Vec<_>>()
        .join(", ")
}

fn household_name(h: &db::TtHousehold) -> String {
    if h.name.is_empty() { format!("Household {}", h.tt_household_id) } else { h.name.clone() }
}

fn households_html(
    households: &[db::HouseholdMembers],
    members: &[db::MemberRow],
    choices: &HashMap<i64, i64>,
    synced: bool,
    notice: Option<(bool, &str)>,
    links: &crate::admin_links::LinkView,
) -> String {
    let esc = |s: &str| html_escape(s);
    let by_id: HashMap<i64, &db::MemberRow> = members.iter().map(|m| (m.user.tt_user_id, m)).collect();
    let name_of = |id: i64| match by_id.get(&id) {
        Some(m) => format!("{} {}", m.user.first_name, m.user.last_name).trim().to_string(),
        None => format!("user {id}"),
    };
    let is_youth = |id: i64| by_id.get(&id).is_some_and(|m| m.user.kind == db::MemberKind::Youth);
    let mut hh_of: HashMap<i64, Vec<i64>> = HashMap::new();
    for h in households {
        for m in &h.member_ids {
            hh_of.entry(*m).or_default().push(h.household.tt_household_id);
        }
    }
    let hh_by_id: HashMap<i64, &db::HouseholdMembers> = households.iter().map(|h| (h.household.tt_household_id, h)).collect();

    let mut h = String::from("<h1>Households</h1>");
    match notice {
        Some((true, m)) => h += &format!("<p class=\"alert\">{}</p>", esc(m)),
        Some((false, m)) => h += &format!("<p class=\"notice\"><strong>{}</strong></p>", esc(m)),
        None => {}
    }
    if households.is_empty() {
        h += if synced {
            "<p class=\"alert\">TroopTrack returned no households. <a href=\"/admin/trooptrack\">Sync again</a>; \
             if it persists, check that households are set up in TroopTrack.</p>"
        } else {
            "<p class=\"alert\">No households yet. <a href=\"/admin/trooptrack\">Sync from TroopTrack</a> first.</p>"
        };
    }
    h += "<p>Households come from TroopTrack and are fixed there. A scout in exactly one household is billed to it. \
          A scout in several is not billed until you choose the household that pays; the choice is kept \
          across syncs while the scout stays in that household.</p>";

    // Scouts in several households: undecided first, so they can't be missed.
    let mut multi: Vec<&db::MemberRow> = members
        .iter()
        .filter(|m| m.user.kind == db::MemberKind::Youth && hh_of.get(&m.user.tt_user_id).is_some_and(|l| l.len() > 1))
        .collect();
    multi.sort_by_key(|m| choices.contains_key(&m.user.tt_user_id));
    if !multi.is_empty() {
        let undecided = multi.iter().filter(|m| !choices.contains_key(&m.user.tt_user_id)).count();
        h += &if undecided > 0 {
            format!("<h2 class=\"alert\">Scouts in several households ({undecided} need a billing choice)</h2>")
        } else {
            "<h2>Scouts in several households</h2>".to_string()
        };
        h += "<div class=\"scroll\"><table><tr><th>Scout</th><th>Bill to</th><th></th></tr>";
        for m in multi {
            let id = m.user.tt_user_id;
            let chosen = choices.get(&id).copied();
            let mut radios = String::new();
            for hid in &hh_of[&id] {
                let hm = hh_by_id[hid];
                let addr = address(&hm.household);
                radios += &format!(
                    "<div><label><input type=\"radio\" name=\"tt_household_id\" value=\"{hid}\"{} required> {}{}</label></div>",
                    if chosen == Some(*hid) { " checked" } else { "" },
                    esc(&household_name(&hm.household)),
                    if addr.is_empty() { String::new() } else { format!(" <small>({})</small>", esc(&addr)) },
                );
            }
            let state = if chosen.is_some() { "" } else { " <span class=\"alert\">(not billed until chosen)</span>" };
            let clear = if chosen.is_some() {
                format!(
                    "<form method=\"post\" action=\"/admin/households\"><input type=\"hidden\" name=\"tt_user_id\" value=\"{id}\">\
                     <input type=\"hidden\" name=\"action\" value=\"clear\"><button class=\"btn-subtle\" type=\"submit\">Clear</button></form>"
                )
            } else {
                String::new()
            };
            h += &format!(
                "<tr id=\"s{id}\"><td>{}{}{state}</td><td><form method=\"post\" action=\"/admin/households\">\
                 <input type=\"hidden\" name=\"tt_user_id\" value=\"{id}\"><input type=\"hidden\" name=\"action\" value=\"set\">\
                 {radios}<button class=\"btn-primary\" type=\"submit\">Save</button></form></td><td>{clear}</td></tr>",
                esc(&name_of(id)),
                if m.active { "" } else { " (inactive)" },
            );
        }
        h += "</table></div>";
    }

    // Youth in no household.
    let none: Vec<&db::MemberRow> = members
        .iter()
        .filter(|m| m.user.kind == db::MemberKind::Youth && !hh_of.contains_key(&m.user.tt_user_id))
        .collect();
    if !none.is_empty() && !households.is_empty() {
        h += &format!(
            "<h2 class=\"alert\">Scouts in no household ({})</h2><p>These scouts are held back from invoicing. \
             Add them to a household in TroopTrack, then sync again. If the last sync reported failed fetches, \
             another sync may be all that is needed.</p><ul>",
            none.len()
        );
        for m in none {
            h += &format!("<li>{}{}</li>", esc(&name_of(m.user.tt_user_id)), if m.active { "" } else { " (inactive)" });
        }
        h += "</ul>";
    }

    // Households with a youth member.
    let with_youth: Vec<&db::HouseholdMembers> =
        households.iter().filter(|hm| hm.member_ids.iter().any(|m| is_youth(*m))).collect();
    let adult_only = households.iter().filter(|hm| !hm.member_ids.is_empty()).count() - with_youth.len();
    h += &format!("<h2>Households with a youth member ({})</h2>", with_youth.len());
    if !with_youth.is_empty() {
        h += &format!(
            "<div class=\"scroll\"><table><tr><th>Household</th><th>Address</th><th>Members</th>{}</tr>",
            crate::admin_links::HEADER
        );
        for hm in with_youth {
            let hid = hm.household.tt_household_id;
            let mut cell = String::new();
            for id in &hm.member_ids {
                let kind = match by_id.get(id).map(|m| m.user.kind) {
                    Some(db::MemberKind::Youth) => "youth",
                    Some(db::MemberKind::Adult) => "adult",
                    _ => "unclassified",
                };
                let inactive = by_id.get(id).is_some_and(|m| !m.active);
                let billing = match (choices.get(id), hh_of.get(id).map_or(0, Vec::len)) {
                    (Some(c), _) if *c == hid => " <strong>(billed here)</strong>",
                    (Some(_), _) => " (billed elsewhere)",
                    (None, n) if n > 1 && is_youth(*id) => " <span class=\"alert\">(no billing household chosen)</span>",
                    _ => "",
                };
                cell += &format!(
                    "<div>{} <small>{kind}{}</small>{billing}</div>",
                    esc(&name_of(*id)),
                    if inactive { ", inactive" } else { "" }
                );
            }
            h += &format!(
                "<tr id=\"h{hid}\"><td>{}</td><td>{}</td><td>{cell}</td><td>{}</td></tr>",
                esc(&household_name(&hm.household)),
                esc(&address(&hm.household)),
                links.cell(hm),
            );
        }
        h += "</table></div>";
    }
    if adult_only > 0 {
        h += &format!("<p><small>{adult_only} more households have no youth member and are not shown.</small></p>");
    }
    h += "<p><a href=\"/admin/trooptrack\">TroopTrack sync</a> · <a href=\"/admin/members\">Members</a> · <a href=\"/admin\">Back to admin</a></p>";
    h
}
