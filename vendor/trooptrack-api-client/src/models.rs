use serde::{Deserialize, Serialize};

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
    pub event_id: Option<String>,
    pub title: Option<String>,
    pub event_type: Option<String>,
    pub activity_at: Option<String>,
    pub end_at: Option<String>,
    pub location: Option<String>,
    pub color: Option<String>,
    pub text_color: Option<String>,
    #[serde(rename = "is_registration_closed?")]
    pub is_registration_closed: Option<String>,
    pub payment_required_to_rsvp: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EventDetailsEntity {
    pub event_id: Option<i64>,
    pub title: Option<String>,
    pub event_type: Option<String>,
    pub location: Option<String>,
    pub activity_at: Option<String>,
    pub end_at: Option<String>,
    pub description: Option<String>,
    pub vcal: Option<String>,
    pub rsvp_deadline: Option<String>,
    pub guests_allowed: Option<String>,
    pub payment_required_to_rsvp: Option<bool>,
    #[serde(rename = "is_registration_closed?")]
    pub is_registration_closed: Option<bool>,
    pub adult_fee: Option<String>,
    pub dues: Option<String>,
    pub camping_nights: Option<String>,
    pub hiking_miles: Option<String>,
    pub service_hours: Option<String>,
    pub canoeing_miles: Option<String>,
}

/// An invitee/attendee entry returned by GET /v1/events/{id}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EventInvitee {
    pub event_tracker_id: Option<i64>,
    pub user_id: Option<i64>,
    pub name: Option<String>,
    pub number_of_adult_guests: Option<i64>,
    pub number_of_youth_guests: Option<i64>,
    pub rsvp_status: Option<String>,
    /// "yes" | "no"
    pub attended: Option<String>,
}

/// The caller's own RSVP/attendance status, returned by GET /v1/events/{id}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EventMyStatus {
    pub user_id: Option<i64>,
    pub name: Option<String>,
    pub rsvp_status: Option<String>,
    /// "yes" | "no"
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
    pub user_id: Option<i64>,
    pub troop: Option<String>,
    pub troop_id: Option<i64>,
    pub cache_scope: Option<String>,
    pub troop_number: Option<String>,
    pub troop_type: Option<String>,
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
