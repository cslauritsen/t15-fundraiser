//! Fetching members, campouts and attendance from TroopTrack, for the interactive sync on
//! `/admin/trooptrack`.
//!
//! A TroopTrack user token lasts about an hour, so there is no background job: the treasurer
//! types their TroopTrack username and password into the sync form, and that one request signs
//! in, fetches everything and stores it. The token and password live only for that request;
//! neither is stored or logged.
//!
//! TroopTrack's swagger leaves most response bodies undocumented, so the parsing here is
//! deliberately tolerant (a list may come bare or wrapped in an object, ids as numbers or
//! strings) and lives in pure functions that are unit-tested against sample bodies.

use crate::db::{MemberKind, TtAttendance, TtEvent, TtHousehold, TtSnapshot, TtUser};
use chrono::{Datelike, NaiveDate};
use secrecy::{ExposeSecret, SecretString};
use serde_json::Value;
use std::collections::BTreeSet;
use std::sync::Arc;
use trooptrack_api_client::{ApiClient, ApiClientConfig, ApiError};

/// Event and user details are fetched one request each; this many at a time.
const DETAIL_CONCURRENCY: usize = 4;

/// Server-side TroopTrack settings. Present only when `TT_PARTNER_TOKEN` is set.
pub struct TtConfig {
    pub base_url: String,
    pub partner_token: SecretString,
}

pub struct SyncRequest {
    pub username: String,
    pub password: SecretString,
    pub start_on: NaiveDate,
    pub end_on: NaiveDate,
    /// Case-insensitive substrings of TroopTrack's event type ("Campout"); empty means every type.
    pub event_types: Vec<String>,
}

/// One user's households, from a successfully fetched `GET /v1/users/{id}`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UserHouseholds {
    pub tt_user_id: i64,
    pub households: Vec<TtHousehold>,
}

/// What the per-user detail requests produced.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HouseholdData {
    /// Email from the user list, for every listed user (None when blank or absent).
    pub emails: Vec<(i64, Option<String>)>,
    /// Users whose detail was fetched; only these get their memberships replaced.
    pub fetched: Vec<UserHouseholds>,
    /// Users whose detail request failed; they keep their previous memberships.
    pub failed: Vec<i64>,
}

pub struct SyncResult {
    pub snapshot: TtSnapshot,
    pub households: HouseholdData,
    /// Every event type in the date range, matched or not, so the form can suggest them.
    pub event_types_seen: BTreeSet<String>,
}

#[derive(Debug, thiserror::Error)]
pub enum SyncError {
    #[error("TroopTrack rejected the username or password")]
    BadLogin,
    #[error("TroopTrack request failed: {0}")]
    Api(String),
}

impl From<ApiError> for SyncError {
    fn from(e: ApiError) -> Self {
        // The error text can include a response body but never the request's credentials.
        SyncError::Api(e.to_string())
    }
}

/// The default date range for a scouting year like "2026-2027" or "2026-27": August 1 of the
/// first year through July 31 of the next. `None` if the text doesn't start with a year.
pub fn scouting_year_range(year: &str) -> Option<(NaiveDate, NaiveDate)> {
    let first: i32 = year.trim().get(..4)?.parse().ok()?;
    Some((NaiveDate::from_ymd_opt(first, 8, 1)?, NaiveDate::from_ymd_opt(first + 1, 7, 31)?))
}

/// A sensible default when no scouting year is configured: the one containing `today`.
pub fn current_scouting_year_range(today: NaiveDate) -> (NaiveDate, NaiveDate) {
    let first = if today.month() >= 8 { today.year() } else { today.year() - 1 };
    (NaiveDate::from_ymd_opt(first, 8, 1).expect("valid"), NaiveDate::from_ymd_opt(first + 1, 7, 31).expect("valid"))
}

pub async fn sync(cfg: &TtConfig, req: SyncRequest) -> Result<SyncResult, SyncError> {
    let mut api_cfg = ApiClientConfig::new(cfg.partner_token.expose_secret());
    api_cfg.base_url = cfg.base_url.clone();
    let mut client = ApiClient::new(api_cfg)?;

    match client.authenticate(&req.username, req.password.expose_secret()).await {
        Ok(_) if client.user_token().is_some() => {}
        Ok(_) => return Err(SyncError::BadLogin),
        Err(ApiError::HttpStatus { status, .. }) if status.is_client_error() => return Err(SyncError::BadLogin),
        Err(e) => return Err(e.into()),
    }
    drop(req.password);

    let users_body = client.get_users().await?;
    let users = parse_users(&users_body);
    let emails = parse_user_emails(&users_body);
    let listed = parse_event_list(
        &client.get_events(&req.start_on.to_string(), &req.end_on.to_string()).await?,
    );
    let event_types_seen: BTreeSet<String> = listed.iter().map(|e| e.event_type.clone()).collect();
    let wanted: Vec<ListedEvent> = listed.into_iter().filter(|e| type_matches(&e.event_type, &req.event_types)).collect();

    // Fetch details a few at a time; results are put back in list order.
    let client = Arc::new(client);
    let sem = Arc::new(tokio::sync::Semaphore::new(DETAIL_CONCURRENCY));
    let mut set = tokio::task::JoinSet::new();
    for (i, e) in wanted.iter().enumerate() {
        let (client, sem, id) = (client.clone(), sem.clone(), e.id);
        set.spawn(async move {
            let _permit = sem.acquire_owned().await.expect("semaphore is never closed");
            (i, client.get_event(id).await)
        });
    }
    let mut details: Vec<Option<Value>> = vec![None; wanted.len()];
    while let Some(joined) = set.join_next().await {
        let (i, res) = joined.map_err(|e| SyncError::Api(format!("event fetch task failed: {e}")))?;
        details[i] = Some(res?);
    }

    // Then each user's households, same concurrency. A failed request is not fatal: that user
    // just keeps their stored memberships. The error text is not logged because a response body
    // can carry fields (money accounts) that must never reach the log.
    let mut set = tokio::task::JoinSet::new();
    for u in &users {
        let (client, sem, id) = (client.clone(), sem.clone(), u.tt_user_id);
        set.spawn(async move {
            let _permit = sem.acquire_owned().await.expect("semaphore is never closed");
            // An unexpected body counts as a failed request, like a transport error.
            (id, client.get_user(id).await.ok().and_then(|v| parse_user_households(&v)))
        });
    }
    let mut hh = HouseholdData { emails, ..Default::default() };
    while let Some(joined) = set.join_next().await {
        match joined {
            Ok((id, Some(households))) => hh.fetched.push(UserHouseholds { tt_user_id: id, households }),
            Ok((id, None)) => hh.failed.push(id),
            Err(e) => return Err(SyncError::Api(format!("user fetch task failed: {e}"))),
        }
    }
    hh.fetched.sort_by_key(|u| u.tt_user_id);
    hh.failed.sort_unstable();

    let mut snapshot = TtSnapshot { users, ..Default::default() };
    for (listed, body) in wanted.into_iter().zip(details) {
        let (event, attendance) = parse_event_details(&listed, &body.expect("every task reported"));
        snapshot.events.push(event);
        snapshot.attendance.extend(attendance);
    }
    Ok(SyncResult { snapshot, households: hh, event_types_seen })
}

fn type_matches(event_type: &str, wanted: &[String]) -> bool {
    let t = event_type.to_lowercase();
    wanted.is_empty() || wanted.iter().any(|w| t.contains(&w.to_lowercase()))
}

// ---------------------------------------------------------------------------------------------
// Response parsing
// ---------------------------------------------------------------------------------------------

/// The array in `v`: `v` itself, or the first array-valued field among `keys`.
fn list<'a>(v: &'a Value, keys: &[&str]) -> &'a [Value] {
    if let Some(a) = v.as_array() {
        return a;
    }
    keys.iter().find_map(|k| v.get(*k).and_then(Value::as_array)).map(Vec::as_slice).unwrap_or(&[])
}

/// An id that may be sent as a number or a numeric string.
fn id_field(v: &Value, keys: &[&str]) -> Option<i64> {
    keys.iter().find_map(|k| match v.get(*k)? {
        Value::Number(n) => n.as_i64(),
        Value::String(s) => s.trim().parse().ok(),
        _ => None,
    })
}

fn str_field(v: &Value, keys: &[&str]) -> Option<String> {
    keys.iter()
        .find_map(|k| v.get(*k).and_then(Value::as_str))
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

/// Whether a TroopTrack user is a youth or an adult, from the `scout` flag on each record of
/// `GET /v1/users` (true for youth members, false for parents and leaders). A record without it
/// is `Unknown` and listed on the sync page rather than guessed.
pub fn classify_member(u: &Value) -> MemberKind {
    match u.get("scout").and_then(Value::as_bool) {
        Some(true) => MemberKind::Youth,
        Some(false) => MemberKind::Adult,
        None => MemberKind::Unknown,
    }
}

pub fn parse_users(v: &Value) -> Vec<TtUser> {
    list(v, &["users", "members", "data"])
        .iter()
        .filter_map(|u| {
            let id = id_field(u, &["user_id", "id"])?;
            let (first, last) = match (str_field(u, &["first_name"]), str_field(u, &["last_name"])) {
                (Some(f), Some(l)) => (f, l),
                (f, l) => {
                    let (nf, nl) = split_name(&str_field(u, &["name", "full_name"]).unwrap_or_default());
                    (f.unwrap_or(nf), l.unwrap_or(nl))
                }
            };
            Some(TtUser { tt_user_id: id, first_name: first, last_name: last, kind: classify_member(u) })
        })
        .collect()
}

/// The `email` of each record of `GET /v1/users`, trimmed; blank or missing is `None`.
pub fn parse_user_emails(v: &Value) -> Vec<(i64, Option<String>)> {
    list(v, &["users", "members", "data"])
        .iter()
        .filter_map(|u| Some((id_field(u, &["user_id", "id"])?, str_field(u, &["email"]))))
        .collect()
}

/// The households in a `GET /v1/users/{id}` body (`{"user": {"households": [...]}}`). Reads only
/// the household fields: the rest of the record (money accounts, ranks, badges) is never
/// looked at. `None` means the body is not a user record at all (an error object, HTML, no
/// `user` object, or `households` that is present but not an array): the caller must treat that
/// as a failed fetch, never as "no households". A user object whose `households` is missing,
/// null or empty legitimately has none. An entry without an id is skipped, and a repeated id
/// keeps its first entry. A body without the `user` wrapper is read as the user itself if it
/// has a `households` key.
pub fn parse_user_households(v: &Value) -> Option<Vec<TtHousehold>> {
    let user = match v.get("user") {
        Some(u) if u.is_object() => u,
        Some(_) => return None,
        None if v.get("households").is_some() => v,
        None => return None,
    };
    let list: &[Value] = match user.get("households") {
        None | Some(Value::Null) => &[],
        Some(Value::Array(a)) => a,
        Some(_) => return None,
    };
    let mut out: Vec<TtHousehold> = Vec::new();
    for h in list {
        let Some(id) = id_field(h, &["household_id", "id"]) else { continue };
        if out.iter().any(|x| x.tt_household_id == id) {
            continue;
        }
        let s = |k: &str| str_field(h, &[k]).unwrap_or_default();
        out.push(TtHousehold {
            tt_household_id: id,
            name: s("name"),
            line1: s("line1"),
            line2: s("line2"),
            city: s("city"),
            state: s("state"),
            zip_code: s("zip_code"),
        });
    }
    Some(out)
}

/// "First Middle Last" -> ("First Middle", "Last"); "Last, First" -> ("First", "Last").
fn split_name(name: &str) -> (String, String) {
    let name = name.trim();
    if let Some((last, first)) = name.split_once(',') {
        return (first.trim().to_string(), last.trim().to_string());
    }
    match name.rsplit_once(char::is_whitespace) {
        Some((first, last)) => (first.trim().to_string(), last.to_string()),
        None => (name.to_string(), String::new()),
    }
}

/// An event as the list endpoint gives it; details come from a second request.
#[derive(Debug, Clone, PartialEq)]
pub struct ListedEvent {
    pub id: i64,
    pub title: String,
    pub event_type: String,
    pub activity_at: Option<String>,
    pub end_at: Option<String>,
}

pub fn parse_event_list(v: &Value) -> Vec<ListedEvent> {
    list(v, &["events", "data"])
        .iter()
        .filter_map(|e| {
            Some(ListedEvent {
                id: id_field(e, &["event_id", "id"])?,
                title: str_field(e, &["title", "name"]).unwrap_or_default(),
                event_type: str_field(e, &["event_type", "type"]).unwrap_or_default(),
                activity_at: str_field(e, &["activity_at", "start_at"]),
                end_at: str_field(e, &["end_at"]),
            })
        })
        .collect()
}

/// The event (list fields, overridden by any the details carry) and its invitees.
///
/// Read field by field rather than through the client's typed `EventDetailsResponse`: TroopTrack
/// sends some fields as numbers that the type declares as strings (`camping_nights: 2`), and one
/// mismatch made the whole response fail to parse, silently dropping every invitee.
pub fn parse_event_details(listed: &ListedEvent, v: &Value) -> (TtEvent, Vec<TtAttendance>) {
    let d = v.get("event").filter(|e| e.is_object()).unwrap_or(&Value::Null);
    let event = TtEvent {
        tt_event_id: listed.id,
        title: str_field(d, &["title"]).unwrap_or_else(|| listed.title.clone()),
        event_type: str_field(d, &["event_type"]).unwrap_or_else(|| listed.event_type.clone()),
        activity_at: str_field(d, &["activity_at"]).or_else(|| listed.activity_at.clone()),
        end_at: str_field(d, &["end_at"]).or_else(|| listed.end_at.clone()),
    };
    let attendance = list(v, &["invitees"])
        .iter()
        .filter_map(|i| {
            let attended = match i.get("attended") {
                Some(Value::String(a)) => a.trim().eq_ignore_ascii_case("yes"),
                Some(Value::Bool(b)) => *b,
                _ => false,
            };
            Some(TtAttendance {
                tt_event_id: listed.id,
                tt_user_id: id_field(i, &["user_id"])?,
                name: str_field(i, &["name"]).unwrap_or_default(),
                rsvp_status: str_field(i, &["rsvp_status"]),
                attended,
            })
        })
        .collect();
    (event, attendance)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn scouting_year_ranges() {
        let d = |y, m, d| NaiveDate::from_ymd_opt(y, m, d).unwrap();
        assert_eq!(scouting_year_range("2026-2027"), Some((d(2026, 8, 1), d(2027, 7, 31))));
        assert_eq!(scouting_year_range(" 2026-27"), Some((d(2026, 8, 1), d(2027, 7, 31))));
        assert_eq!(scouting_year_range("next year"), None);
        assert_eq!(current_scouting_year_range(d(2026, 12, 3)), (d(2026, 8, 1), d(2027, 7, 31)));
        assert_eq!(current_scouting_year_range(d(2027, 7, 31)), (d(2026, 8, 1), d(2027, 7, 31)));
    }

    #[test]
    fn event_type_filter() {
        let w = vec!["campout".to_string()];
        assert!(type_matches("Campout", &w));
        assert!(type_matches("Winter Campout", &w));
        assert!(!type_matches("Meeting", &w));
        assert!(type_matches("Meeting", &[]));
    }

    #[test]
    fn members_are_classified_by_the_scout_flag() {
        assert_eq!(classify_member(&json!({"scout": true})), MemberKind::Youth);
        assert_eq!(classify_member(&json!({"scout": false})), MemberKind::Adult);
        assert_eq!(classify_member(&json!({"scout": "true"})), MemberKind::Unknown);
        assert_eq!(classify_member(&json!({"first_name": "Pat"})), MemberKind::Unknown);
    }

    #[test]
    fn users_parse_bare_or_wrapped_with_names_split_when_needed() {
        let body = json!({"users": [
            {"user_id": 7, "first_name": "Alex", "last_name": "Smith", "scout": true},
            {"id": "8", "name": "Jordan Lee Brown"},
            {"user_id": 9, "name": "Doe, Sam", "scout": false},
            {"first_name": "no id"}
        ]});
        let u = parse_users(&body);
        assert_eq!(u.len(), 3);
        assert_eq!((u[0].tt_user_id, u[0].first_name.as_str(), u[0].kind), (7, "Alex", MemberKind::Youth));
        assert_eq!((u[1].tt_user_id, u[1].first_name.as_str(), u[1].last_name.as_str()), (8, "Jordan Lee", "Brown"));
        assert_eq!((u[2].first_name.as_str(), u[2].last_name.as_str(), u[2].kind), ("Sam", "Doe", MemberKind::Adult));
        assert_eq!(parse_users(&json!([{"user_id": 1, "first_name": "A", "last_name": "B"}])).len(), 1);
    }

    #[test]
    fn user_emails_are_trimmed_and_blank_means_none() {
        let body = json!({"users": [
            {"user_id": 1, "email": "  pat@example.com "},
            {"user_id": "2", "email": ""},
            {"user_id": 3, "email": "   "},
            {"user_id": 4},
            {"user_id": 5, "email": 7},
            {"email": "no-id@example.com"}
        ]});
        let e = parse_user_emails(&body);
        assert_eq!(
            e,
            vec![(1, Some("pat@example.com".into())), (2, None), (3, None), (4, None), (5, None)]
        );
    }

    #[test]
    fn user_households_parse_tolerantly_and_ignore_everything_else() {
        let body = json!({"user": {
            "user_id": 7,
            "money_accounts": [{"balance": "12.00"}],
            "ranks": [{"name": "Tenderfoot"}],
            "households": [
                {"household_id": 10, "name": " Smith Home ", "line1": "1 Main St", "line2": "", "city": "Anytown", "state": "OH", "zip_code": "44100"},
                {"household_id": "20", "name": "Smith Other", "line1": null, "zip_code": 44101},
                {"household_id": 10, "name": "duplicate id"},
                {"name": "no id"},
                "junk"
            ]
        }});
        let h = parse_user_households(&body).expect("a user record");
        assert_eq!(h.len(), 2);
        assert_eq!((h[0].tt_household_id, h[0].name.as_str(), h[0].line1.as_str(), h[0].zip_code.as_str()), (10, "Smith Home", "1 Main St", "44100"));
        assert_eq!((h[1].tt_household_id, h[1].line1.as_str(), h[1].zip_code.as_str()), (20, "", ""));

        // A user object with no households is legitimately empty.
        assert_eq!(parse_user_households(&json!({"user": {"households": []}})), Some(vec![]));
        assert_eq!(parse_user_households(&json!({"user": {"households": null}})), Some(vec![]));
        assert_eq!(parse_user_households(&json!({"user": {}})), Some(vec![]));
        // Anything else is an unexpected shape: a failed fetch, not "no households".
        assert_eq!(parse_user_households(&json!({"user": {"households": "none"}})), None);
        assert_eq!(parse_user_households(&json!({"user": {"households": {"household_id": 3}}})), None);
        assert_eq!(parse_user_households(&json!("<html>")), None);
        assert_eq!(parse_user_households(&json!({"error": "rate limited"})), None);
        assert_eq!(parse_user_households(&json!({"user": "x"})), None);
        assert_eq!(parse_user_households(&json!({"user": null})), None);
        assert_eq!(parse_user_households(&json!([])), None);
        assert_eq!(parse_user_households(&json!({})), None);
        // A body without the "user" wrapper is read as the user itself.
        assert_eq!(parse_user_households(&json!({"households": [{"household_id": 3}]})).map(|h| h.len()), Some(1));
    }

    #[test]
    fn event_list_and_details_parse() {
        let list = parse_event_list(&json!({"events": [
            {"event_id": "101", "title": "Fall Campout", "event_type": "Campout", "activity_at": "2026-09-18T18:00:00.000-04:00"},
            {"event_id": "102", "title": "PLC", "event_type": "Meeting"}
        ]}));
        assert_eq!(list.len(), 2);
        assert_eq!((list[0].id, list[0].event_type.as_str()), (101, "Campout"));

        // The shape TroopTrack really sends: numbers where the client's typed model expects
        // strings (camping_nights, hiking_miles), and a key with a question mark.
        let details = json!({
            "event": {"event_id": 101, "title": "Fall Campout at Beaumont", "dues": "40.0", "adult_fee": "0.00",
                      "camping_nights": 2, "hiking_miles": 0, "service_hours": 0, "canoeing_miles": 0,
                      "is_registration_closed?": true, "payment_required_to_rsvp": false},
            "family": [],
            "my_status": {"user_id": 1, "attended": "yes"},
            "invitees": [
                {"event_tracker_id": 1, "user_id": 7, "name": "Alex Smith", "rsvp_status": "yes", "attended": "yes"},
                {"event_tracker_id": 2, "user_id": 8, "name": "Jordan Brown", "rsvp_status": "no", "attended": "no"},
                {"event_tracker_id": 3, "user_id": 9, "name": "Sam Doe", "attended": null},
                {"event_tracker_id": 5, "user_id": "10", "name": "Lee Park", "number_of_adult_guests": 0, "attended": "Yes"},
                {"event_tracker_id": 4, "name": "no user id", "attended": "yes"}
            ]
        });
        let (ev, att) = parse_event_details(&list[0], &details);
        assert_eq!(ev.title, "Fall Campout at Beaumont");
        assert_eq!(ev.event_type, "Campout");
        assert_eq!(ev.activity_at.as_deref(), Some("2026-09-18T18:00:00.000-04:00"));
        assert_eq!(att.iter().map(|a| (a.tt_user_id, a.attended)).collect::<Vec<_>>(), vec![(7, true), (8, false), (9, false), (10, true)]);
    }

    #[test]
    fn unparseable_details_keep_the_list_fields() {
        let listed = ListedEvent { id: 5, title: "T".into(), event_type: "Campout".into(), activity_at: None, end_at: None };
        let (ev, att) = parse_event_details(&listed, &json!({"raw": "<html>"}));
        assert_eq!(ev.title, "T");
        assert!(att.is_empty());
    }
}
