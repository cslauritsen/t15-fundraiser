//! `/admin/account` (passkeys, recovery codes, sessions) and `/admin/users` (invite, list,
//! disable and enable admins), including the step-up checks. The account/users agent fills
//! this in; it is empty so parallel work touches disjoint files.

use crate::AppState;
use axum::Router;

pub fn routes() -> Router<AppState> {
    Router::new()
}
