//! Sign-in routes: `POST /admin/login/start` and `/finish` (discoverable passkey ceremony),
//! `/admin/verify/start` and `/finish` (step-up), and `/admin/webauthn.js`. The sign-in
//! ceremony agent fills this in; it is empty so parallel work touches disjoint files.

use crate::AppState;
use axum::Router;

pub fn routes() -> Router<AppState> {
    Router::new()
}
