//! Invitation and recovery-code routes: `/admin/invite/{token}` (display, start, finish) and
//! `/admin/recover`, plus recovery-code display. The invitations agent fills this in; it is
//! empty so parallel work touches disjoint files.

use crate::AppState;
use axum::Router;

pub fn routes() -> Router<AppState> {
    Router::new()
}
