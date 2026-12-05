use serde::{Deserialize, Serialize};

/// Lenient field decoders. TroopTrack's responses don't always match its swagger: numbers come
/// back where strings are documented (and the reverse), and booleans as `true`/`false` where
/// strings are documented. One mismatched field makes a whole typed response fail to decode, so
/// fields whose wire type isn't certain accept either form. Use with
/// `#[serde(default, deserialize_with = "lenient::...")]`.
pub mod lenient {
    use serde::{Deserialize, Deserializer};
    use serde_json::Value;

    fn value<'de, D: Deserializer<'de>>(d: D) -> Result<Option<Value>, D::Error> {
        Option::<Value>::deserialize(d)
    }

    /// A string, or a number/bool rendered as text. Empty strings become `None`.
    pub fn string<'de, D: Deserializer<'de>>(d: D) -> Result<Option<String>, D::Error> {
        Ok(match value(d)? {
            Some(Value::String(s)) if !s.trim().is_empty() => Some(s),
            Some(Value::Number(n)) => Some(n.to_string()),
            Some(Value::Bool(b)) => Some(b.to_string()),
            _ => None,
        })
    }

    /// An integer, or a string holding one.
    pub fn i64<'de, D: Deserializer<'de>>(d: D) -> Result<Option<i64>, D::Error> {
        Ok(match value(d)? {
            Some(Value::Number(n)) => n.as_i64().or_else(|| n.as_f64().map(|f| f as i64)),
            Some(Value::String(s)) => s.trim().parse().ok(),
            _ => None,
        })
    }

    /// A number, or a string holding one ("2.5").
    pub fn f64<'de, D: Deserializer<'de>>(d: D) -> Result<Option<f64>, D::Error> {
        Ok(match value(d)? {
            Some(Value::Number(n)) => n.as_f64(),
            Some(Value::String(s)) => s.trim().parse().ok(),
            _ => None,
        })
    }

    /// A boolean, or "true"/"false"/"yes"/"no"/"1"/"0".
    pub fn bool<'de, D: Deserializer<'de>>(d: D) -> Result<Option<bool>, D::Error> {
        Ok(match value(d)? {
            Some(Value::Bool(b)) => Some(b),
            Some(Value::Number(n)) => n.as_i64().map(|i| i != 0),
            Some(Value::String(s)) => match s.trim().to_ascii_lowercase().as_str() {
                "true" | "yes" | "1" => Some(true),
                "false" | "no" | "0" => Some(false),
                _ => None,
            },
            _ => None,
        })
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AchievementEntity {
    pub achievement_id: Option<i64>,
    pub name: Option<String>,
    pub description: Option<String>,
    pub children: Option<Vec<AchievementEntity>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AwardTypeEntity {
    pub award_type_id: Option<i64>,
    pub name: Option<String>,
    pub active_achievements: Option<Vec<AchievementEntity>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EventEntity {
    #[serde(default, deserialize_with = "lenient::i64")]
    pub event_id: Option<i64>,
    pub title: Option<String>,
    pub event_type: Option<String>,
    pub activity_at: Option<String>,
    pub end_at: Option<String>,
    pub location: Option<String>,
    pub color: Option<String>,
    pub text_color: Option<String>,
    #[serde(rename = "is_registration_closed?", default, deserialize_with = "lenient::bool")]
    pub is_registration_closed: Option<bool>,
    #[serde(default, deserialize_with = "lenient::bool")]
    pub payment_required_to_rsvp: Option<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EventDetailsEntity {
    #[serde(default, deserialize_with = "lenient::i64")]
    pub event_id: Option<i64>,
    pub title: Option<String>,
    pub event_type: Option<String>,
    pub location: Option<String>,
    pub activity_at: Option<String>,
    pub end_at: Option<String>,
    pub description: Option<String>,
    pub vcal: Option<String>,
    pub rsvp_deadline: Option<String>,
    #[serde(default, deserialize_with = "lenient::bool")]
    pub guests_allowed: Option<bool>,
    #[serde(default, deserialize_with = "lenient::bool")]
    pub payment_required_to_rsvp: Option<bool>,
    #[serde(rename = "is_registration_closed?", default, deserialize_with = "lenient::bool")]
    pub is_registration_closed: Option<bool>,
    /// Money as TroopTrack formats it ("0.00"); kept as text to avoid rounding.
    #[serde(default, deserialize_with = "lenient::string")]
    pub adult_fee: Option<String>,
    /// The per-youth fee, as text like `adult_fee`.
    #[serde(default, deserialize_with = "lenient::string")]
    pub dues: Option<String>,
    #[serde(default, deserialize_with = "lenient::i64")]
    pub camping_nights: Option<i64>,
    #[serde(default, deserialize_with = "lenient::f64")]
    pub hiking_miles: Option<f64>,
    #[serde(default, deserialize_with = "lenient::f64")]
    pub service_hours: Option<f64>,
    #[serde(default, deserialize_with = "lenient::f64")]
    pub canoeing_miles: Option<f64>,
}

/// An invitee/attendee entry returned by GET /v1/events/{id}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EventInvitee {
    #[serde(default, deserialize_with = "lenient::i64")]
    pub event_tracker_id: Option<i64>,
    #[serde(default, deserialize_with = "lenient::i64")]
    pub user_id: Option<i64>,
    pub name: Option<String>,
    #[serde(default, deserialize_with = "lenient::i64")]
    pub number_of_adult_guests: Option<i64>,
    #[serde(default, deserialize_with = "lenient::i64")]
    pub number_of_youth_guests: Option<i64>,
    pub rsvp_status: Option<String>,
    /// "yes" | "no"
    #[serde(default, deserialize_with = "lenient::string")]
    pub attended: Option<String>,
}

/// The caller's own RSVP/attendance status, returned by GET /v1/events/{id}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EventMyStatus {
    #[serde(default, deserialize_with = "lenient::i64")]
    pub user_id: Option<i64>,
    pub name: Option<String>,
    pub rsvp_status: Option<String>,
    /// "yes" | "no"
    #[serde(default, deserialize_with = "lenient::string")]
    pub attended: Option<String>,
}

/// Full response from GET /v1/events/{id}. The swagger only documents `event`
/// but the API also returns `invitees`, `family`, and `my_status` at the top level.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EventDetailsResponse {
    pub event: Option<EventDetailsEntity>,
    pub my_status: Option<EventMyStatus>,
    #[serde(default)]
    pub invitees: Vec<EventInvitee>,
    #[serde(default)]
    pub family: Vec<EventInvitee>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EventTypeEntity {
    pub event_type_id: Option<i64>,
    pub name: Option<String>,
    pub color: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MailingListEntity {
    pub name: Option<String>,
    pub mailing_list_id: Option<i64>,
    pub email: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TroopPhotoEntity {
    pub troop_photo_id: Option<i64>,
    pub photo: Option<String>,
    pub thumb: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PhotoAlbumEntity {
    pub name: Option<String>,
    pub photo_album_id: Option<i64>,
    pub photo_count: Option<i64>,
    pub taken_on: Option<String>,
    pub troop_photos: Option<Vec<TroopPhotoEntity>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UserPrivilegesEntity {
    pub token: Option<String>,
    #[serde(default, deserialize_with = "lenient::i64")]
    pub user_id: Option<i64>,
    pub troop: Option<String>,
    #[serde(default, deserialize_with = "lenient::i64")]
    pub troop_id: Option<i64>,
    pub cache_scope: Option<String>,
    #[serde(default, deserialize_with = "lenient::string")]
    pub troop_number: Option<String>,
    pub troop_type: Option<String>,
    #[serde(default, deserialize_with = "lenient::i64")]
    pub troop_type_id: Option<i64>,
    pub privileges: Option<Vec<String>>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct UserAchievementsQuery {
    pub award_type_id: Option<i64>,
    pub user_id: Option<i64>,
    pub patrol_id: Option<i64>,
    pub achievement_id: Option<i64>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// An event list entry as TroopTrack sends it (sample from the t15-camping app).
    #[test]
    fn event_list_entry_decodes() {
        let e: EventEntity = serde_json::from_value(json!({
            "event_id": 1419193,
            "title": "15G Weekly Meeting",
            "event_type": "Meeting",
            "activity_at": "2022-11-03T16:00:00.000-07:00",
            "end_at": "2022-11-03T17:30:00.000-07:00",
            "location": "Plymouth Church",
            "color": "purple",
            "text_color": "white",
            "is_registration_closed?": false,
            "payment_required_to_rsvp": false
        }))
        .unwrap();
        assert_eq!(e.event_id, Some(1419193));
        assert_eq!((e.is_registration_closed, e.payment_required_to_rsvp), (Some(false), Some(false)));
    }

    /// Event details as TroopTrack sends them: numbers for nights and miles, text for money.
    #[test]
    fn event_details_decode() {
        let r: EventDetailsResponse = serde_json::from_value(json!({
            "event": {
                "event_id": 101, "title": "Fall Campout", "event_type": "Campout",
                "guests_allowed": true, "payment_required_to_rsvp": false, "is_registration_closed?": true,
                "adult_fee": "0.00", "dues": "40.00",
                "camping_nights": 2, "hiking_miles": 0, "service_hours": 1.5, "canoeing_miles": 0
            },
            "my_status": {"user_id": 1, "name": "Me", "rsvp_status": "yes", "attended": "yes"},
            "invitees": [
                {"event_tracker_id": 71818324, "user_id": 609760, "name": "Kurt K",
                 "number_of_adult_guests": 0, "number_of_youth_guests": 0, "rsvp_status": "yes", "attended": "yes"},
                {"user_id": "609761", "name": "No tracker", "attended": null}
            ],
            "family": []
        }))
        .unwrap();
        let e = r.event.unwrap();
        assert_eq!((e.camping_nights, e.hiking_miles, e.service_hours), (Some(2), Some(0.0), Some(1.5)));
        assert_eq!((e.guests_allowed, e.is_registration_closed), (Some(true), Some(true)));
        assert_eq!((e.adult_fee.as_deref(), e.dues.as_deref()), (Some("0.00"), Some("40.00")));
        assert_eq!(r.invitees.len(), 2);
        assert_eq!((r.invitees[0].user_id, r.invitees[0].attended.as_deref()), (Some(609760), Some("yes")));
        assert_eq!((r.invitees[1].user_id, r.invitees[1].attended.as_deref()), (Some(609761), None));
    }

    /// The same fields in their swagger-documented (string) forms still decode.
    #[test]
    fn documented_string_forms_also_decode() {
        let e: EventDetailsEntity = serde_json::from_value(json!({
            "event_id": "101", "guests_allowed": "false", "camping_nights": "2", "hiking_miles": "3.5", "dues": 40
        }))
        .unwrap();
        assert_eq!((e.event_id, e.guests_allowed, e.camping_nights, e.hiking_miles), (Some(101), Some(false), Some(2), Some(3.5)));
        assert_eq!(e.dues.as_deref(), Some("40"));
        let missing: EventDetailsEntity = serde_json::from_value(json!({})).unwrap();
        assert_eq!(missing.camping_nights, None);
    }

    #[test]
    fn sign_in_response_decodes() {
        let u: UserPrivilegesEntity = serde_json::from_value(json!({
            "token": "t", "user_id": 5, "troop": "Troop 15", "troop_id": "77", "troop_number": 15,
            "troop_type_id": 1, "privileges": ["events"]
        }))
        .unwrap();
        assert_eq!((u.troop_id, u.troop_number.as_deref()), (Some(77), Some("15")));
    }
}
