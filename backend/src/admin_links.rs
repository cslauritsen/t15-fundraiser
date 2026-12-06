//! Household -> QuickBooks customer links on `/admin/households`
//! (prompts/qbo_invoice_import.prompt.md section 6).
//!
//!   GET  /admin/households?find=<household id>&q=<text>  -> the household table with a customer
//!        column: state, ranked candidates with reasons, a search over all customers, and a
//!        "create new customer in QBO" form. (The page itself is in `admin_households`.)
//!   POST /admin/households/link  -> `action` = confirm | new | unlink | ack.
//!
//! The treasurer confirms every link: nothing here links by itself. The one automatic change is
//! `db::promote_new_households`, run after a customer upload (see `admin_qbo`). Exports ask
//! `db::exportable_customer`.
//!
//! Display names are stored verbatim from the snapshot. Log lines carry the admin's email and ids,
//! never customer names.

use crate::admin::{foreign_origin, html_escape, page, private_page};
use crate::admin_qbo::name_similarity;
use crate::auth::AdminSession;
use crate::db::{self, HouseholdCustomer, HouseholdMembers, LinkState, LinkStatus, MemberKind, MemberRow, QboCustomer};
use crate::name_match::{Candidate, CustomerIndex, EvidenceMember, HouseholdEvidence};
use crate::AppState;
use axum::{
    Form,
    extract::State,
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Redirect, Response},
};
use rusqlite::Connection;
use serde::Deserialize;
use std::collections::HashMap;

/// QBO's display name limit.
pub const MAX_NAME_CHARS: usize = 100;
/// Ranked candidates shown per household.
const TOP_CANDIDATES: usize = 4;
/// Search results shown.
const MAX_SEARCH_RESULTS: usize = 25;
/// A new name this alike an existing one gets a warning.
const SIMILAR_NAME: f64 = 0.9;

/// What the households page needs beyond the households themselves.
pub(crate) struct LinkData {
    customers: Vec<QboCustomer>,
    links: HashMap<i64, HouseholdCustomer>,
    emails: HashMap<i64, String>,
}

pub(crate) fn load(conn: &Connection) -> rusqlite::Result<LinkData> {
    Ok(LinkData {
        customers: db::list_qbo_customers(conn)?,
        links: db::list_household_customers(conn)?.into_iter().map(|l| (l.tt_household_id, l)).collect(),
        emails: db::tt_user_emails(conn)?,
    })
}

/// A household's `members_at_link` text for its current members.
fn members_key(ids: &[i64]) -> String {
    let mut v = ids.to_vec();
    v.sort_unstable();
    v.iter().map(i64::to_string).collect::<Vec<_>>().join(",")
}

// ---- New-customer naming (pure) -----------------------------------------------------------------

/// `Parent First Last (Scout, Scout)`: the first adult by name (first name, then last name) and
/// the youth first names in order. Without an adult the household name stands in for the parent.
pub fn suggest_new_name(household_name: &str, members: &[(String, String, MemberKind)]) -> String {
    let key = |m: &&(String, String, MemberKind)| (m.0.to_lowercase(), m.1.to_lowercase());
    let mut adults: Vec<&(String, String, MemberKind)> = members.iter().filter(|m| m.2 == MemberKind::Adult).collect();
    adults.sort_by_key(key);
    let mut youth: Vec<&str> = members.iter().filter(|m| m.2 == MemberKind::Youth).map(|m| m.0.trim()).collect();
    youth.sort_by_key(|s| s.to_lowercase());
    let parent = match adults.first() {
        Some(a) => format!("{} {}", a.0.trim(), a.1.trim()),
        None => household_name.trim().to_string(),
    };
    let parent = parent.split_whitespace().collect::<Vec<_>>().join(" ");
    if youth.is_empty() { parent } else { format!("{parent} ({})", youth.join(", ")) }
}

/// An accepted new name: trimmed with runs of spaces collapsed, plus existing names it merely
/// resembles (a warning, not an error).
#[derive(Debug, Clone, PartialEq)]
pub struct NewName {
    pub name: String,
    pub similar: Vec<String>,
}

fn collapse(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Validate a typed new-customer name against every display name QBO is known to have.
/// Rejects: empty, over 100 characters, `:` (QBO's sub-customer separator), tabs, line breaks and
/// other control characters, and a name equal to an existing one after trimming, collapsing
/// spaces and lowercasing.
pub fn check_new_name(input: &str, existing: &[String]) -> Result<NewName, String> {
    if input.chars().any(char::is_control) {
        return Err("The name may not contain tabs, line breaks or other control characters.".into());
    }
    let name = collapse(input);
    if name.is_empty() {
        return Err("Enter a name for the new customer.".into());
    }
    if name.chars().count() > MAX_NAME_CHARS {
        return Err(format!("The name is longer than {MAX_NAME_CHARS} characters."));
    }
    if name.contains(':') {
        return Err("The name may not contain a colon (QuickBooks uses it to separate sub-customers).".into());
    }
    let key = name.to_lowercase();
    if let Some(same) = existing.iter().find(|e| collapse(e).to_lowercase() == key) {
        return Err(format!("A customer named “{same}” already exists in QuickBooks. Link to it instead of creating a new one."));
    }
    let mut similar: Vec<String> = existing.iter().filter(|e| name_similarity(&name, e) >= SIMILAR_NAME).cloned().collect();
    similar.sort();
    similar.truncate(5);
    Ok(NewName { name, similar })
}

// ---- Page pieces --------------------------------------------------------------------------------

/// The customer column's header cell.
pub(crate) const HEADER: &str = "<th>QuickBooks customer</th>";

/// Everything needed to draw the customer cell of each household row.
pub(crate) struct LinkView<'a> {
    data: &'a LinkData,
    index: CustomerIndex,
    members: HashMap<i64, &'a MemberRow>,
    hh_names: HashMap<i64, String>,
    by_name: HashMap<&'a str, &'a QboCustomer>,
    /// (household id, search text) from the query string.
    search: Option<(i64, String)>,
}

impl<'a> LinkView<'a> {
    pub(crate) fn new(
        data: &'a LinkData,
        households: &[HouseholdMembers],
        members: &'a [MemberRow],
        search: Option<(i64, String)>,
    ) -> Self {
        LinkView {
            data,
            index: CustomerIndex::new(&data.customers),
            members: members.iter().map(|m| (m.user.tt_user_id, m)).collect(),
            hh_names: households.iter().map(|h| (h.household.tt_household_id, household_label(h))).collect(),
            by_name: data.customers.iter().map(|c| (c.display_name.as_str(), c)).collect(),
            search,
        }
    }

    fn evidence(&self, hm: &HouseholdMembers) -> HouseholdEvidence {
        HouseholdEvidence {
            household: hm.household.clone(),
            members: hm
                .member_ids
                .iter()
                .filter_map(|id| self.members.get(id))
                .map(|m| EvidenceMember {
                    first_name: m.user.first_name.clone(),
                    last_name: m.user.last_name.clone(),
                    kind: m.user.kind,
                    email: self.data.emails.get(&m.user.tt_user_id).cloned(),
                })
                .collect(),
        }
    }

    /// Other households that use the customer with this display name.
    fn shared_with(&self, hid: i64, name: &str) -> Vec<i64> {
        let mut v: Vec<i64> =
            self.data.links.values().filter(|l| l.display_name == name && l.tt_household_id != hid).map(|l| l.tt_household_id).collect();
        v.sort_unstable();
        v
    }

    fn household_links(&self, ids: &[i64]) -> String {
        ids.iter()
            .map(|i| format!("<a href=\"#h{i}\">{}</a>", html_escape(self.hh_names.get(i).map_or("another household", String::as_str))))
            .collect::<Vec<_>>()
            .join(", ")
    }

    /// A "Confirm" form for one customer; a shared one carries the confirmation checkbox.
    fn confirm_form(&self, hid: i64, c: &QboCustomer) -> String {
        let shared = self.shared_with(hid, &c.display_name);
        let check = if shared.is_empty() {
            String::new()
        } else {
            format!(
                "<div class=\"alert\">Already the customer of {}. <label><input type=\"checkbox\" name=\"confirm_shared\" value=\"1\"> \
                 I confirm both households bill this one customer</label></div>",
                self.household_links(&shared)
            )
        };
        format!(
            "<form method=\"post\" action=\"/admin/households/link\"><input type=\"hidden\" name=\"action\" value=\"confirm\">\
             <input type=\"hidden\" name=\"tt_household_id\" value=\"{hid}\"><input type=\"hidden\" name=\"customer_id\" value=\"{}\">\
             {check}<button class=\"btn-primary\" type=\"submit\">Confirm this customer</button></form>",
            c.id
        )
    }

    fn candidate_html(&self, hid: i64, cand: &Candidate) -> String {
        let Some(c) = self.data.customers.iter().find(|c| c.id == cand.customer_id) else { return String::new() };
        let reasons: String = cand.reasons.iter().map(|r| format!("<li>{}</li>", html_escape(r))).collect();
        format!(
            "<div class=\"cand\"><strong>{}</strong> <small>({} confidence)</small><ul>{reasons}</ul>{}</div>",
            html_escape(&c.display_name),
            cand.confidence.as_str(),
            self.confirm_form(hid, c)
        )
    }

    fn search_html(&self, hid: i64) -> String {
        let q = match &self.search {
            Some((h, q)) if *h == hid => q.as_str(),
            _ => "",
        };
        let mut out = format!(
            "<form method=\"get\" action=\"/admin/households#h{hid}\"><input type=\"hidden\" name=\"find\" value=\"{hid}\">\
             <label>Find any customer <input type=\"search\" name=\"q\" value=\"{}\" placeholder=\"name, email or address\"></label> \
             <button type=\"submit\">Search</button></form>",
            html_escape(q)
        );
        if matches!(&self.search, Some((h, _)) if *h == hid) {
            let needle = q.trim().to_lowercase();
            let hits: Vec<&QboCustomer> = if needle.is_empty() {
                Vec::new()
            } else {
                self.data
                    .customers
                    .iter()
                    .filter(|c| c.missing_since.is_none())
                    .filter(|c| {
                        [&c.display_name, &c.emails, &c.full_name, &c.billing_address].iter().any(|f| f.to_lowercase().contains(&needle))
                    })
                    .collect()
            };
            if needle.is_empty() {
                out += "<p><small>Type part of a name, email address or street.</small></p>";
            } else if hits.is_empty() {
                out += "<p>No customer in the latest snapshot matches that.</p>";
            } else {
                out += &format!("<p><small>{} found{}</small></p>", hits.len(), if hits.len() > MAX_SEARCH_RESULTS { ", showing the first few" } else { "" });
                for c in hits.into_iter().take(MAX_SEARCH_RESULTS) {
                    out += &format!("<div class=\"cand\"><strong>{}</strong>{}</div>", html_escape(&c.display_name), self.confirm_form(hid, c));
                }
            }
        }
        out
    }

    /// The customer cell for one household row.
    pub(crate) fn cell(&self, hm: &HouseholdMembers) -> String {
        let hid = hm.household.tt_household_id;
        let link = self.data.links.get(&hid);
        let customer = link.and_then(|l| self.by_name.get(l.display_name.as_str()).copied());
        let status = db::link_status(link, customer);
        let mut h = String::new();
        let (class, label) = match status {
            LinkStatus::Unlinked => ("alert", "unlinked: not billed until linked"),
            LinkStatus::Linked => ("", "linked"),
            LinkStatus::New => ("", "new: to be created in QuickBooks"),
            LinkStatus::Broken => ("alert", "broken: customer not in the latest snapshot, not billed"),
        };
        h += &format!("<div class=\"{class}\"><strong>{}</strong></div>", html_escape(label));
        if let Some(l) = link {
            h += &format!(
                "<div>{}</div><small>confirmed by {} at {}</small>",
                html_escape(&l.display_name),
                html_escape(&l.confirmed_by),
                html_escape(&l.confirmed_at)
            );
            let shared = self.shared_with(hid, &l.display_name);
            if !shared.is_empty() {
                h += &format!("<div class=\"alert\">Shared customer: also used by {}.</div>", self.household_links(&shared));
            }
            if status == LinkStatus::New {
                h += "<div><small>Becomes linked when this exact name shows up in an uploaded customer export.</small></div>";
            }
            if status == LinkStatus::Broken {
                h += "<div><small>See <a href=\"/admin/qbo-customers\">QuickBooks customers</a> for a possible rename, then relink below.</small></div>";
            }
            if l.members_at_link != members_key(&hm.member_ids) {
                h += &format!(
                    "<div class=\"alert\">Membership changed since confirmed. Check that this customer still fits the household.\
                     <form method=\"post\" action=\"/admin/households/link\"><input type=\"hidden\" name=\"action\" value=\"ack\">\
                     <input type=\"hidden\" name=\"tt_household_id\" value=\"{hid}\"><button type=\"submit\">It is still right</button></form></div>"
                );
            }
            h += &format!(
                "<form method=\"post\" action=\"/admin/households/link\"><input type=\"hidden\" name=\"action\" value=\"unlink\">\
                 <input type=\"hidden\" name=\"tt_household_id\" value=\"{hid}\"><button class=\"btn-danger\" type=\"submit\">Unlink</button></form>"
            );
        }
        let open = matches!(status, LinkStatus::Unlinked | LinkStatus::Broken)
            || matches!(&self.search, Some((s, _)) if *s == hid);
        h += &format!("<details{}><summary>{}</summary>", if open { " open" } else { "" }, if link.is_some() { "Change customer" } else { "Choose customer" });
        if matches!(status, LinkStatus::Unlinked | LinkStatus::Broken) {
            let cands = self.index.rank(&self.evidence(hm), TOP_CANDIDATES);
            if cands.is_empty() {
                h += "<p><small>No likely customer found by name, email or address.</small></p>";
            }
            for c in &cands {
                h += &self.candidate_html(hid, c);
            }
        }
        h += &self.search_html(hid);
        h += &self.new_form(hm, link);
        h += "</details>";
        h
    }

    fn new_form(&self, hm: &HouseholdMembers, link: Option<&HouseholdCustomer>) -> String {
        let hid = hm.household.tt_household_id;
        let people: Vec<(String, String, MemberKind)> = hm
            .member_ids
            .iter()
            .filter_map(|id| self.members.get(id))
            .map(|m| (m.user.first_name.clone(), m.user.last_name.clone(), m.user.kind))
            .collect();
        let suggested = match link {
            Some(l) if l.state == LinkState::New => l.display_name.clone(),
            _ => suggest_new_name(&household_label(hm), &people),
        };
        new_form_html(hid, &suggested, false)
    }
}

fn household_label(h: &HouseholdMembers) -> String {
    if h.household.name.is_empty() { format!("Household {}", h.household.tt_household_id) } else { h.household.name.clone() }
}

fn new_form_html(hid: i64, name: &str, confirm_similar: bool) -> String {
    format!(
        "<form method=\"post\" action=\"/admin/households/link\"><input type=\"hidden\" name=\"action\" value=\"new\">\
         <input type=\"hidden\" name=\"tt_household_id\" value=\"{hid}\">{}\
         <label>Create new customer in QuickBooks, named <input type=\"text\" name=\"new_name\" value=\"{}\" size=\"40\"></label> \
         <button class=\"btn-primary\" type=\"submit\">Use this new name</button></form>",
        if confirm_similar { "<input type=\"hidden\" name=\"confirm_similar\" value=\"1\">" } else { "" },
        html_escape(name)
    )
}

pub(crate) fn notice_for(code: &str) -> Option<(bool, &'static str)> {
    Some(match code {
        "linked" => (false, "Linked the household to that customer."),
        "new" => (false, "Saved. The customer will be created by the next invoice import, and the link becomes confirmed when you upload an export that has it."),
        "unlinked" => (false, "Unlinked. Invoices already exported are not affected."),
        "acked" => (false, "Noted: the link stays as it is."),
        "shared-unconfirmed" => (true, "That customer already belongs to another household. Tick the confirmation box to share it."),
        "no-customer" => (true, "That customer is not in the latest snapshot; upload a fresh export or pick another."),
        "no-household" => (true, "That household no longer exists; the page has been refreshed."),
        "no-link" => (true, "That household had no customer link."),
        _ => return None,
    })
}

// ---- POST ---------------------------------------------------------------------------------------

#[derive(Deserialize)]
pub(crate) struct LinkForm {
    action: String,
    tt_household_id: i64,
    customer_id: Option<i64>,
    new_name: Option<String>,
    confirm_shared: Option<String>,
    confirm_similar: Option<String>,
}

/// Sets and clears are driven by the treasurer's click; each one is audited with the admin's email.
pub(crate) async fn link_action(
    State(st): State<AppState>,
    AdminSession { email, .. }: AdminSession,
    headers: HeaderMap,
    Form(form): Form<LinkForm>,
) -> Response {
    if foreign_origin(&st, &headers) {
        tracing::warn!(email, "household link action rejected: foreign origin");
        return page(StatusCode::FORBIDDEN, "Request refused.");
    }
    let hid = form.tt_household_id;
    let back = |code: &str| Redirect::to(&format!("/admin/households?notice={code}#h{hid}")).into_response();
    let failed = |e: anyhow::Error| {
        tracing::error!(email, tt_household_id = hid, "household link action failed: {e:#}");
        page(StatusCode::INTERNAL_SERVER_ERROR, "Could not save that change.")
    };
    let (by, now) = (email.clone(), db::ts((st.now)()));
    match form.action.as_str() {
        "confirm" => {
            let (cid, shared_ok) = (form.customer_id.unwrap_or(0), form.confirm_shared.is_some());
            let outcome = st
                .db
                .call(move |c| {
                    let Some(hm) = db::list_households(c)?.into_iter().find(|h| h.household.tt_household_id == hid) else {
                        return Ok("no-household");
                    };
                    let Some(cust) = db::list_qbo_customers(c)?.into_iter().find(|x| x.id == cid && x.missing_since.is_none()) else {
                        return Ok("no-customer");
                    };
                    let others = db::households_with_customer(c, &cust.display_name)?.into_iter().any(|h| h != hid);
                    if others && !shared_ok {
                        return Ok("shared-unconfirmed");
                    }
                    db::set_household_customer(
                        c,
                        &HouseholdCustomer {
                            tt_household_id: hid,
                            display_name: cust.display_name,
                            email_at_link: cust.emails,
                            state: LinkState::Linked,
                            confirmed_by: by,
                            confirmed_at: now,
                            members_at_link: members_key(&hm.member_ids),
                        },
                    )?;
                    Ok(if others { "linked-shared" } else { "linked" })
                })
                .await;
            match outcome {
                Ok(code) => {
                    if code.starts_with("linked") {
                        tracing::info!(email, tt_household_id = hid, customer_id = cid, shared = code == "linked-shared", "household linked to QBO customer");
                    } else {
                        tracing::warn!(email, tt_household_id = hid, customer_id = cid, outcome = code, "household link refused");
                    }
                    back(if code == "linked-shared" { "linked" } else { code })
                }
                Err(e) => failed(e),
            }
        }
        "new" => {
            let typed = form.new_name.unwrap_or_default();
            let similar_ok = form.confirm_similar.is_some();
            let t2 = typed.clone();
            let checked = st
                .db
                .call(move |c| {
                    let Some(hm) = db::list_households(c)?.into_iter().find(|h| h.household.tt_household_id == hid) else {
                        return Ok(Err("no-household".to_string()));
                    };
                    let mut existing: Vec<String> = db::list_qbo_customers(c)?.into_iter().map(|x| x.display_name).collect();
                    // Another household already waiting for a customer of that name would make QBO
                    // create it twice, so those names count as taken.
                    existing.extend(
                        db::list_household_customers(c)?
                            .into_iter()
                            .filter(|l| l.state == LinkState::New && l.tt_household_id != hid)
                            .map(|l| l.display_name),
                    );
                    let n = match check_new_name(&t2, &existing) {
                        Ok(n) => n,
                        Err(msg) => return Ok(Err(msg)),
                    };
                    if !n.similar.is_empty() && !similar_ok {
                        return Ok(Ok((n, true)));
                    }
                    db::set_household_customer(
                        c,
                        &HouseholdCustomer {
                            tt_household_id: hid,
                            display_name: n.name.clone(),
                            email_at_link: String::new(),
                            state: LinkState::New,
                            confirmed_by: by,
                            confirmed_at: now,
                            members_at_link: members_key(&hm.member_ids),
                        },
                    )?;
                    Ok(Ok((n, false)))
                })
                .await;
            match checked {
                Ok(Ok((_, false))) => {
                    tracing::info!(email, tt_household_id = hid, "household set to create a new QBO customer");
                    back("new")
                }
                Ok(Ok((n, true))) => {
                    tracing::info!(email, tt_household_id = hid, "new QBO customer name needs similar-name confirmation");
                    let list: String = n.similar.iter().map(|s| format!("<li>{}</li>", html_escape(s))).collect();
                    private_page(
                        "Similar customer",
                        &format!(
                            "<h1>Similar customer exists</h1><p>“{}” is very close to a customer already in QuickBooks. \
                             If this is the same family, link to the existing customer instead; a new one would be a duplicate.</p><ul>{list}</ul>\
                             {}<p><a href=\"/admin/households#h{hid}\">Back to households</a></p>",
                            html_escape(&n.name),
                            new_form_html(hid, &n.name, true)
                        ),
                    )
                }
                Ok(Err(msg)) if msg == "no-household" => back("no-household"),
                Ok(Err(msg)) => {
                    tracing::warn!(email, tt_household_id = hid, "new QBO customer name rejected");
                    let mut resp = private_page(
                        "Cannot use that name",
                        &format!(
                            "<h1>Cannot use that name</h1><p class=\"alert\">{}</p>{}<p><a href=\"/admin/households#h{hid}\">Back to households</a></p>",
                            html_escape(&msg),
                            new_form_html(hid, &typed, false)
                        ),
                    );
                    *resp.status_mut() = StatusCode::UNPROCESSABLE_ENTITY;
                    resp
                }
                Err(e) => failed(e),
            }
        }
        "unlink" => match st.db.call(move |c| db::clear_household_customer(c, hid)).await {
            Ok(true) => {
                tracing::info!(email, tt_household_id = hid, "household unlinked from QBO customer");
                back("unlinked")
            }
            Ok(false) => back("no-link"),
            Err(e) => failed(e),
        },
        "ack" => {
            let outcome = st
                .db
                .call(move |c| {
                    let (Some(mut link), Some(hm)) =
                        (db::get_household_customer(c, hid)?, db::list_households(c)?.into_iter().find(|h| h.household.tt_household_id == hid))
                    else {
                        return Ok(false);
                    };
                    link.members_at_link = members_key(&hm.member_ids);
                    db::set_household_customer(c, &link)?;
                    Ok(true)
                })
                .await;
            match outcome {
                Ok(true) => {
                    tracing::info!(email, tt_household_id = hid, "household membership change acknowledged");
                    back("acked")
                }
                Ok(false) => back("no-link"),
                Err(e) => failed(e),
            }
        }
        _ => page(StatusCode::BAD_REQUEST, "Unknown action."),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn people() -> Vec<(String, String, MemberKind)> {
        vec![
            ("Sam".into(), "Smith".into(), MemberKind::Youth),
            ("Pat".into(), "Smith".into(), MemberKind::Adult),
            ("Alex".into(), "Smith".into(), MemberKind::Youth),
            ("Chris".into(), "Smith".into(), MemberKind::Adult),
        ]
    }

    #[test]
    fn suggests_parent_and_scouts() {
        assert_eq!(suggest_new_name("Smith Home", &people()), "Chris Smith (Alex, Sam)");
        let youth_only = vec![("Alex".to_string(), "Smith".to_string(), MemberKind::Youth)];
        assert_eq!(suggest_new_name("Smith Home", &youth_only), "Smith Home (Alex)");
        assert_eq!(suggest_new_name("Smith Home", &[("Pat".into(), "Smith".into(), MemberKind::Adult)]), "Pat Smith");
    }

    fn existing() -> Vec<String> {
        vec!["Pat Smith (Alex)".into(), "Jo  Lee".into()]
    }

    #[test]
    fn new_name_rules() {
        let ok = check_new_name("  Pat   Jones (Robin) ", &existing()).unwrap();
        assert_eq!(ok, NewName { name: "Pat Jones (Robin)".into(), similar: vec![] });
        for bad in ["", "   ", "A: B", "Tab\there", "Line\nbreak", "Nul\u{0}l", "Bell\u{7}"] {
            assert!(check_new_name(bad, &existing()).is_err(), "{bad:?}");
        }
        assert!(check_new_name(&"x".repeat(100), &existing()).is_ok());
        assert!(check_new_name(&"x".repeat(101), &existing()).unwrap_err().contains("100"));
        // Equal after trimming, collapsing and lowercasing: rejected.
        assert!(check_new_name(" pat   SMITH (alex) ", &existing()).unwrap_err().contains("already exists"));
        assert!(check_new_name("jo lee", &existing()).is_err());
    }

    #[test]
    fn similar_names_warn_but_pass() {
        // Word order and punctuation differ, so it is not equal, only close.
        let n = check_new_name("Smith, Pat (Alex)", &existing()).unwrap();
        assert_eq!(n.similar, ["Pat Smith (Alex)"]);
    }
}
