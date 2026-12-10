//! Database access for the `admin_*` tables (schema V7 in `db.rs`).
//!
//! Every function takes a plain `&Connection` so callers run them inside `Db::call`, and can
//! group several into one transaction (`conn.transaction()` derefs to `&Connection`). Timestamps
//! are `db::ts` strings, which sort lexicographically, so "expired" is a string comparison done
//! in SQL. Tokens and codes are never stored or logged: only their SHA-256 hex digest.

use crate::auth::roles::Roles;
use crate::db::ts;
use base64::Engine;
use chrono::{DateTime, Duration, Utc};
use rusqlite::{Connection, OptionalExtension, Row, params};
use sha2::{Digest, Sha256};

/// A challenge (an in-flight WebAuthn ceremony) lives this long.
pub const CHALLENGE_TTL: Duration = Duration::minutes(5);
/// Recovery-code failures older than this stop counting against an email.
pub const RECOVERY_FAILURE_WINDOW: Duration = Duration::minutes(15);
/// `last_seen_at` is rewritten at most this often per session.
pub const TOUCH_INTERVAL: Duration = Duration::hours(1);
/// Invitations that ended (used, revoked or expired) this long ago are deleted.
const INVITATION_RETENTION: Duration = Duration::days(30);

// ---------------------------------------------------------------------------------------------
// Tokens and codes
// ---------------------------------------------------------------------------------------------

fn random_bytes<const N: usize>() -> [u8; N] {
    let mut buf = [0u8; N];
    // The OS random source failing means nothing secret can be generated safely.
    getrandom::fill(&mut buf).expect("operating system random number generator unavailable");
    buf
}

/// A fresh 256-bit random token, url-safe base64 without padding (43 characters). Used for
/// session cookies, invitation links and challenge ids.
pub fn new_token() -> String {
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(random_bytes::<32>())
}

/// SHA-256 hex digest of a token or normalized recovery code; the only form that is stored.
pub fn hash_token(token: &str) -> String {
    hex::encode(Sha256::digest(token.as_bytes()))
}

const BASE32: &[u8; 32] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZ234567";

/// A fresh recovery code: 80 random bits as four groups of four base32 characters
/// (`ABCD-EFGH-JKLM-NPQR`).
pub fn new_recovery_code() -> String {
    let bytes = random_bytes::<10>();
    // 10 bytes = 80 bits = exactly sixteen 5-bit symbols.
    let mut bits = 0u128;
    for b in bytes {
        bits = (bits << 8) | u128::from(b);
    }
    let mut out = String::with_capacity(19);
    for i in 0..16 {
        if i > 0 && i % 4 == 0 {
            out.push('-');
        }
        let shift = 75 - 5 * i;
        out.push(BASE32[((bits >> shift) & 31) as usize] as char);
    }
    out
}

/// Strips case, spaces and dashes so a code typed by hand matches the stored hash.
pub fn normalize_recovery_code(code: &str) -> String {
    code.chars().filter(|c| c.is_ascii_alphanumeric()).map(|c| c.to_ascii_uppercase()).collect()
}

/// The stored form of a recovery code, whatever formatting it was typed with.
pub fn hash_recovery_code(code: &str) -> String {
    hash_token(&normalize_recovery_code(code))
}

// ---------------------------------------------------------------------------------------------
// Users
// ---------------------------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AdminUser {
    pub id: i64,
    pub webauthn_id: String,
    pub email: String,
    pub display_name: String,
    pub created_at: String,
    pub disabled_at: Option<String>,
    pub disabled_by: Option<String>,
    pub roles: Roles,
}

impl AdminUser {
    pub fn is_disabled(&self) -> bool {
        self.disabled_at.is_some()
    }
}

const USER_COLS: &str = "id, webauthn_id, email, display_name, created_at, disabled_at, disabled_by, roles";

fn user_from_row(r: &Row) -> rusqlite::Result<AdminUser> {
    Ok(AdminUser {
        id: r.get(0)?,
        webauthn_id: r.get(1)?,
        email: r.get(2)?,
        display_name: r.get(3)?,
        created_at: r.get(4)?,
        disabled_at: r.get(5)?,
        disabled_by: r.get(6)?,
        roles: Roles::parse(&r.get::<_, String>(7)?),
    })
}

/// Creates an admin. `email` must already be lowercased; the unique index rejects a duplicate.
pub fn create_user(conn: &Connection, webauthn_id: &str, email: &str, display_name: &str, now: DateTime<Utc>) -> rusqlite::Result<i64> {
    conn.execute(
        "INSERT INTO admin_users (webauthn_id, email, display_name, created_at) VALUES (?1, ?2, ?3, ?4)",
        params![webauthn_id, email, display_name, ts(now)],
    )?;
    Ok(conn.last_insert_rowid())
}

pub fn find_user(conn: &Connection, id: i64) -> rusqlite::Result<Option<AdminUser>> {
    conn.query_row(&format!("SELECT {USER_COLS} FROM admin_users WHERE id = ?1"), [id], user_from_row).optional()
}

/// Looks an admin up by (already lowercased) email, disabled or not.
pub fn find_user_by_email(conn: &Connection, email: &str) -> rusqlite::Result<Option<AdminUser>> {
    conn.query_row(&format!("SELECT {USER_COLS} FROM admin_users WHERE email = ?1"), [email], user_from_row).optional()
}

/// Looks an admin up by the WebAuthn user handle (UUID string) a passkey presented.
pub fn find_user_by_webauthn_id(conn: &Connection, webauthn_id: &str) -> rusqlite::Result<Option<AdminUser>> {
    conn.query_row(&format!("SELECT {USER_COLS} FROM admin_users WHERE webauthn_id = ?1"), [webauthn_id], user_from_row)
        .optional()
}

#[derive(Debug, Clone)]
pub struct UserSummary {
    pub user: AdminUser,
    pub passkey_count: i64,
    /// Most recent session start, if the admin has ever signed in.
    pub last_sign_in: Option<String>,
}

/// All admins, oldest first, for the users page.
pub fn list_users(conn: &Connection) -> rusqlite::Result<Vec<UserSummary>> {
    let mut stmt = conn.prepare(
        "SELECT u.id, u.webauthn_id, u.email, u.display_name, u.created_at, u.disabled_at, u.disabled_by, u.roles,
                (SELECT COUNT(*) FROM admin_passkeys p WHERE p.user_id = u.id),
                (SELECT MAX(s.created_at) FROM admin_sessions s WHERE s.user_id = u.id)
         FROM admin_users u ORDER BY u.id",
    )?;
    stmt.query_map([], |r| Ok(UserSummary { user: user_from_row(r)?, passkey_count: r.get(8)?, last_sign_in: r.get(9)? }))?
        .collect()
}

/// Disables an admin and revokes all their sessions, atomically. Returns false if the admin
/// does not exist or was already disabled.
pub fn disable_user(conn: &mut Connection, user_id: i64, by: &str, now: DateTime<Utc>) -> rusqlite::Result<bool> {
    let tx = conn.transaction()?;
    let changed = tx.execute(
        "UPDATE admin_users SET disabled_at = ?2, disabled_by = ?3 WHERE id = ?1 AND disabled_at IS NULL",
        params![user_id, ts(now), by],
    )?;
    if changed == 1 {
        revoke_all_sessions(&tx, user_id, now)?;
    }
    tx.commit()?;
    Ok(changed == 1)
}

/// Re-enables a disabled admin. Passkeys and recovery codes are untouched.
pub fn enable_user(conn: &Connection, user_id: i64) -> rusqlite::Result<bool> {
    let n = conn.execute(
        "UPDATE admin_users SET disabled_at = NULL, disabled_by = NULL WHERE id = ?1 AND disabled_at IS NOT NULL",
        [user_id],
    )?;
    Ok(n == 1)
}

/// Replaces an admin's roles. False if there is no such admin.
pub fn set_roles(conn: &Connection, user_id: i64, roles: Roles) -> rusqlite::Result<bool> {
    Ok(conn.execute("UPDATE admin_users SET roles = ?2 WHERE id = ?1", params![user_id, roles.as_db_str()])? == 1)
}

/// An admin's roles (none for an unknown id).
pub fn user_roles(conn: &Connection, user_id: i64) -> rusqlite::Result<Roles> {
    let r: Option<String> = conn.query_row("SELECT roles FROM admin_users WHERE id = ?1", [user_id], |r| r.get(0)).optional()?;
    Ok(r.map(|r| Roles::parse(&r)).unwrap_or_default())
}

/// The roles an invitation will give.
pub fn invitation_roles(conn: &Connection, invitation_id: i64) -> rusqlite::Result<Roles> {
    Ok(find_invitation(conn, invitation_id)?.map(|i| i.roles).unwrap_or_default())
}

/// Wipes an existing admin's credentials and sessions, for accepting a recovery invitation
/// (spec 6.3). The caller adds the replacement passkey and codes in the same transaction.
pub fn reset_user_credentials(conn: &Connection, user_id: i64, now: DateTime<Utc>) -> rusqlite::Result<()> {
    conn.execute("DELETE FROM admin_passkeys WHERE user_id = ?1", [user_id])?;
    conn.execute("DELETE FROM admin_recovery_codes WHERE user_id = ?1", [user_id])?;
    revoke_all_sessions(conn, user_id, now)?;
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// Passkeys
// ---------------------------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PasskeyRow {
    pub id: i64,
    pub user_id: i64,
    /// base64url, no padding, as the browser reports it.
    pub credential_id: String,
    /// The serialized webauthn-rs `Passkey` (contains the public key, never a secret).
    pub passkey_json: String,
    pub nickname: String,
    pub created_at: String,
    pub last_used_at: Option<String>,
}

fn passkey_from_row(r: &Row) -> rusqlite::Result<PasskeyRow> {
    Ok(PasskeyRow {
        id: r.get(0)?,
        user_id: r.get(1)?,
        credential_id: r.get(2)?,
        passkey_json: r.get(3)?,
        nickname: r.get(4)?,
        created_at: r.get(5)?,
        last_used_at: r.get(6)?,
    })
}

const PASSKEY_COLS: &str = "id, user_id, credential_id, passkey_json, nickname, created_at, last_used_at";

/// Stores a newly registered passkey. The unique `credential_id` stops one authenticator being
/// attached to two admins.
pub fn add_passkey(
    conn: &Connection,
    user_id: i64,
    credential_id: &str,
    passkey_json: &str,
    nickname: &str,
    now: DateTime<Utc>,
) -> rusqlite::Result<i64> {
    conn.execute(
        "INSERT INTO admin_passkeys (user_id, credential_id, passkey_json, nickname, created_at)
         VALUES (?1, ?2, ?3, ?4, ?5)",
        params![user_id, credential_id, passkey_json, nickname, ts(now)],
    )?;
    Ok(conn.last_insert_rowid())
}

/// One admin's passkeys, oldest first.
pub fn list_passkeys(conn: &Connection, user_id: i64) -> rusqlite::Result<Vec<PasskeyRow>> {
    let mut stmt = conn.prepare(&format!("SELECT {PASSKEY_COLS} FROM admin_passkeys WHERE user_id = ?1 ORDER BY id"))?;
    stmt.query_map([user_id], passkey_from_row)?.collect()
}

pub fn rename_passkey(conn: &Connection, user_id: i64, passkey_id: i64, nickname: &str) -> rusqlite::Result<bool> {
    let n = conn.execute(
        "UPDATE admin_passkeys SET nickname = ?3 WHERE id = ?2 AND user_id = ?1",
        params![user_id, passkey_id, nickname],
    )?;
    Ok(n == 1)
}

#[derive(Debug, PartialEq, Eq)]
pub enum RemovePasskey {
    Removed,
    /// Refused: it is the admin's only passkey.
    LastPasskey,
    NotFound,
}

/// Removes one passkey unless it is the admin's last. The count check and the delete are one
/// statement, so two concurrent removals cannot both succeed.
pub fn remove_passkey(conn: &Connection, user_id: i64, passkey_id: i64) -> rusqlite::Result<RemovePasskey> {
    let n = conn.execute(
        "DELETE FROM admin_passkeys WHERE id = ?2 AND user_id = ?1
           AND (SELECT COUNT(*) FROM admin_passkeys WHERE user_id = ?1) > 1",
        params![user_id, passkey_id],
    )?;
    if n == 1 {
        return Ok(RemovePasskey::Removed);
    }
    let exists: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM admin_passkeys WHERE id = ?2 AND user_id = ?1)",
        params![user_id, passkey_id],
        |r| r.get(0),
    )?;
    Ok(if exists { RemovePasskey::LastPasskey } else { RemovePasskey::NotFound })
}

/// After a successful sign-in: stamps `last_used_at` and, when the library says the credential
/// changed (signature counter, backup flags), stores the updated serialized passkey.
pub fn update_passkey(conn: &Connection, credential_id: &str, updated_passkey_json: Option<&str>, now: DateTime<Utc>) -> rusqlite::Result<()> {
    conn.execute(
        "UPDATE admin_passkeys SET last_used_at = ?2, passkey_json = COALESCE(?3, passkey_json) WHERE credential_id = ?1",
        params![credential_id, ts(now), updated_passkey_json],
    )?;
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// Recovery codes
// ---------------------------------------------------------------------------------------------

/// Replaces all of an admin's recovery codes (used and unused) with `code_hashes`. Callers pass
/// `hash_recovery_code` digests, never the codes themselves.
pub fn replace_recovery_codes(conn: &mut Connection, user_id: i64, code_hashes: &[String], now: DateTime<Utc>) -> rusqlite::Result<()> {
    let tx = conn.transaction()?;
    replace_recovery_codes_in(&tx, user_id, code_hashes, now)?;
    tx.commit()
}

/// `replace_recovery_codes` for a caller that already holds a transaction (SQLite cannot nest
/// one), such as accepting an invitation, where the codes must commit together with the user.
pub fn replace_recovery_codes_in(conn: &Connection, user_id: i64, code_hashes: &[String], now: DateTime<Utc>) -> rusqlite::Result<()> {
    conn.execute("DELETE FROM admin_recovery_codes WHERE user_id = ?1", [user_id])?;
    for h in code_hashes {
        conn.execute(
            "INSERT INTO admin_recovery_codes (user_id, code_hash, created_at) VALUES (?1, ?2, ?3)",
            params![user_id, h, ts(now)],
        )?;
    }
    Ok(())
}

/// Spends a recovery code for the (lowercased) email. Returns the admin's id only if the code
/// was unused and the admin is not disabled; the single `UPDATE` makes a second use fail. An
/// unknown email, a wrong code, a used code and a disabled admin are indistinguishable.
pub fn consume_recovery_code(conn: &Connection, email: &str, code_hash: &str, now: DateTime<Utc>) -> rusqlite::Result<Option<i64>> {
    conn.query_row(
        "UPDATE admin_recovery_codes SET used_at = ?3
         WHERE code_hash = ?2 AND used_at IS NULL
           AND user_id IN (SELECT id FROM admin_users WHERE email = ?1 AND disabled_at IS NULL)
         RETURNING user_id",
        params![email, code_hash, ts(now)],
        |r| r.get(0),
    )
    .optional()
}

pub fn count_unused_recovery_codes(conn: &Connection, user_id: i64) -> rusqlite::Result<i64> {
    conn.query_row("SELECT COUNT(*) FROM admin_recovery_codes WHERE user_id = ?1 AND used_at IS NULL", [user_id], |r| r.get(0))
}

// ---------------------------------------------------------------------------------------------
// Invitations
// ---------------------------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Invitation {
    pub id: i64,
    pub email: String,
    pub display_name: String,
    pub created_by: String,
    pub created_at: String,
    pub expires_at: String,
    pub used_at: Option<String>,
    pub revoked_at: Option<String>,
    pub revoked_by: Option<String>,
    pub roles: Roles,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InvitationStatus {
    Pending,
    Used,
    Revoked,
    Expired,
}

impl Invitation {
    pub fn status(&self, now: DateTime<Utc>) -> InvitationStatus {
        if self.used_at.is_some() {
            InvitationStatus::Used
        } else if self.revoked_at.is_some() {
            InvitationStatus::Revoked
        } else if self.expires_at <= ts(now) {
            InvitationStatus::Expired
        } else {
            InvitationStatus::Pending
        }
    }
}

const INVITATION_COLS: &str = "id, email, display_name, created_by, created_at, expires_at, used_at, revoked_at, revoked_by, roles";

fn invitation_from_row(r: &Row) -> rusqlite::Result<Invitation> {
    Ok(Invitation {
        id: r.get(0)?,
        email: r.get(1)?,
        display_name: r.get(2)?,
        created_by: r.get(3)?,
        created_at: r.get(4)?,
        expires_at: r.get(5)?,
        used_at: r.get(6)?,
        revoked_at: r.get(7)?,
        revoked_by: r.get(8)?,
        roles: Roles::parse(&r.get::<_, String>(9)?),
    })
}

/// Creates an invitation and revokes any earlier pending one for the same email (revoked by
/// `created_by`), so only the newest link works. `token_hash` is `hash_token` of the link token.
#[allow(clippy::too_many_arguments)]
pub fn create_invitation(
    conn: &mut Connection,
    token_hash: &str,
    email: &str,
    display_name: &str,
    created_by: &str,
    now: DateTime<Utc>,
    ttl: Duration,
    roles: Roles,
) -> rusqlite::Result<i64> {
    let tx = conn.transaction()?;
    tx.execute(
        "UPDATE admin_invitations SET revoked_at = ?2, revoked_by = ?3
         WHERE email = ?1 AND used_at IS NULL AND revoked_at IS NULL AND expires_at > ?2",
        params![email, ts(now), created_by],
    )?;
    tx.execute(
        "INSERT INTO admin_invitations (token_hash, email, display_name, created_by, created_at, expires_at, roles)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        params![token_hash, email, display_name, created_by, ts(now), ts(now + ttl), roles.as_db_str()],
    )?;
    let id = tx.last_insert_rowid();
    tx.commit()?;
    Ok(id)
}

pub fn find_invitation(conn: &Connection, id: i64) -> rusqlite::Result<Option<Invitation>> {
    conn.query_row(&format!("SELECT {INVITATION_COLS} FROM admin_invitations WHERE id = ?1"), [id], invitation_from_row)
        .optional()
}

/// The invitation for a link token (looked up by hash), whatever its state.
pub fn find_invitation_by_hash(conn: &Connection, token_hash: &str) -> rusqlite::Result<Option<Invitation>> {
    conn.query_row(
        &format!("SELECT {INVITATION_COLS} FROM admin_invitations WHERE token_hash = ?1"),
        [token_hash],
        invitation_from_row,
    )
    .optional()
}

/// The invitation for a link token, only if it can still be accepted right now.
pub fn find_pending_invitation(conn: &Connection, token_hash: &str, now: DateTime<Utc>) -> rusqlite::Result<Option<Invitation>> {
    Ok(find_invitation_by_hash(conn, token_hash)?.filter(|i| i.status(now) == InvitationStatus::Pending))
}

/// Marks an invitation used. Returns false if it was already used, revoked or expired, so of two
/// concurrent accepts exactly one gets `true`. Call inside the same transaction that creates
/// the admin and passkey, and roll back on `false`.
pub fn consume_invitation(conn: &Connection, id: i64, now: DateTime<Utc>) -> rusqlite::Result<bool> {
    let n = conn.execute(
        "UPDATE admin_invitations SET used_at = ?2
         WHERE id = ?1 AND used_at IS NULL AND revoked_at IS NULL AND expires_at > ?2",
        params![id, ts(now)],
    )?;
    Ok(n == 1)
}

/// Revokes a pending invitation. Returns false if it was not pending.
pub fn revoke_invitation(conn: &Connection, id: i64, by: &str, now: DateTime<Utc>) -> rusqlite::Result<bool> {
    let n = conn.execute(
        "UPDATE admin_invitations SET revoked_at = ?2, revoked_by = ?3
         WHERE id = ?1 AND used_at IS NULL AND revoked_at IS NULL",
        params![id, ts(now), by],
    )?;
    Ok(n == 1)
}

/// All invitations, newest first (the page splits them by `Invitation::status`).
pub fn list_invitations(conn: &Connection) -> rusqlite::Result<Vec<Invitation>> {
    let mut stmt = conn.prepare(&format!("SELECT {INVITATION_COLS} FROM admin_invitations ORDER BY id DESC"))?;
    stmt.query_map([], invitation_from_row)?.collect()
}

// ---------------------------------------------------------------------------------------------
// Sessions
// ---------------------------------------------------------------------------------------------

/// A signed-in admin as the extractor sees them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActiveSession {
    pub session_id: i64,
    pub user_id: i64,
    pub email: String,
    pub display_name: String,
    pub last_verified_at: String,
    pub roles: Roles,
    /// True when `last_seen_at` was just rewritten, so the cookie should be reissued.
    pub touched: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionRow {
    pub id: i64,
    pub created_at: String,
    pub last_seen_at: String,
    pub last_verified_at: String,
    pub signed_in_with: String,
    pub user_agent: String,
}

/// Starts a session. `signed_in_with` is `passkey`, `recovery_code` or `invitation`; all of
/// them count as a fresh verification, so `last_verified_at` starts at `now`.
pub fn create_session(conn: &Connection, token_hash: &str, user_id: i64, signed_in_with: &str, user_agent: &str, now: DateTime<Utc>) -> rusqlite::Result<i64> {
    let t = ts(now);
    conn.execute(
        "INSERT INTO admin_sessions (token_hash, user_id, created_at, last_seen_at, last_verified_at, signed_in_with, user_agent)
         VALUES (?1, ?2, ?3, ?3, ?3, ?4, ?5)",
        params![token_hash, user_id, t, signed_in_with, user_agent],
    )?;
    Ok(conn.last_insert_rowid())
}

/// The session for a cookie token hash, valid only if it is not revoked and its admin is not
/// disabled. Rewrites `last_seen_at` if it is more than `TOUCH_INTERVAL` old.
pub fn lookup_session(conn: &Connection, token_hash: &str, now: DateTime<Utc>) -> rusqlite::Result<Option<ActiveSession>> {
    let row = conn
        .query_row(
            "SELECT s.id, s.user_id, u.email, u.display_name, s.last_seen_at, s.last_verified_at, u.roles
             FROM admin_sessions s JOIN admin_users u ON u.id = s.user_id
             WHERE s.token_hash = ?1 AND s.revoked_at IS NULL AND u.disabled_at IS NULL",
            [token_hash],
            |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?, r.get::<_, String>(2)?, r.get::<_, String>(3)?, r.get::<_, String>(4)?, r.get::<_, String>(5)?, r.get::<_, String>(6)?)),
        )
        .optional()?;
    let Some((session_id, user_id, email, display_name, last_seen_at, last_verified_at, roles)) = row else {
        return Ok(None);
    };
    let touched = last_seen_at < ts(now - TOUCH_INTERVAL)
        && conn.execute("UPDATE admin_sessions SET last_seen_at = ?2 WHERE id = ?1 AND revoked_at IS NULL", params![session_id, ts(now)])? == 1;
    Ok(Some(ActiveSession { session_id, user_id, email, display_name, last_verified_at, roles: Roles::parse(&roles), touched }))
}

/// Records a fresh passkey check (step-up) on a session.
pub fn set_last_verified(conn: &Connection, session_id: i64, now: DateTime<Utc>) -> rusqlite::Result<()> {
    conn.execute("UPDATE admin_sessions SET last_verified_at = ?2 WHERE id = ?1 AND revoked_at IS NULL", params![session_id, ts(now)])?;
    Ok(())
}

/// Revokes the session for a cookie token hash (logout). Idempotent.
pub fn revoke_session_by_hash(conn: &Connection, token_hash: &str, now: DateTime<Utc>) -> rusqlite::Result<bool> {
    let n = conn.execute(
        "UPDATE admin_sessions SET revoked_at = ?2 WHERE token_hash = ?1 AND revoked_at IS NULL",
        params![token_hash, ts(now)],
    )?;
    Ok(n == 1)
}

/// Revokes one of an admin's own sessions (the account page). Scoped by `user_id` so an admin
/// cannot revoke someone else's session by guessing an id.
pub fn revoke_session(conn: &Connection, user_id: i64, session_id: i64, now: DateTime<Utc>) -> rusqlite::Result<bool> {
    let n = conn.execute(
        "UPDATE admin_sessions SET revoked_at = ?3 WHERE id = ?2 AND user_id = ?1 AND revoked_at IS NULL",
        params![user_id, session_id, ts(now)],
    )?;
    Ok(n == 1)
}

/// "Sign out everywhere else": revokes all of an admin's sessions except `keep_session_id`.
pub fn revoke_other_sessions(conn: &Connection, user_id: i64, keep_session_id: i64, now: DateTime<Utc>) -> rusqlite::Result<usize> {
    conn.execute(
        "UPDATE admin_sessions SET revoked_at = ?3 WHERE user_id = ?1 AND id <> ?2 AND revoked_at IS NULL",
        params![user_id, keep_session_id, ts(now)],
    )
}

fn revoke_all_sessions(conn: &Connection, user_id: i64, now: DateTime<Utc>) -> rusqlite::Result<usize> {
    conn.execute("UPDATE admin_sessions SET revoked_at = ?2 WHERE user_id = ?1 AND revoked_at IS NULL", params![user_id, ts(now)])
}

/// An admin's live (not revoked) sessions, newest first.
pub fn list_sessions(conn: &Connection, user_id: i64) -> rusqlite::Result<Vec<SessionRow>> {
    let mut stmt = conn.prepare(
        "SELECT id, created_at, last_seen_at, last_verified_at, signed_in_with, user_agent
         FROM admin_sessions WHERE user_id = ?1 AND revoked_at IS NULL ORDER BY id DESC",
    )?;
    stmt.query_map([user_id], |r| {
        Ok(SessionRow {
            id: r.get(0)?,
            created_at: r.get(1)?,
            last_seen_at: r.get(2)?,
            last_verified_at: r.get(3)?,
            signed_in_with: r.get(4)?,
            user_agent: r.get(5)?,
        })
    })?
    .collect()
}

// ---------------------------------------------------------------------------------------------
// WebAuthn challenges
// ---------------------------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Challenge {
    pub id: String,
    /// `register` or `authenticate`.
    pub kind: String,
    pub user_id: Option<i64>,
    pub invitation_id: Option<i64>,
    pub state_json: String,
}

/// Stores a ceremony's state for `CHALLENGE_TTL` and returns its random id (to be carried in a
/// short-lived cookie). Also deletes whatever has expired, so no background job is needed.
pub fn create_challenge(
    conn: &Connection,
    kind: &str,
    user_id: Option<i64>,
    invitation_id: Option<i64>,
    state_json: &str,
    now: DateTime<Utc>,
) -> rusqlite::Result<String> {
    cleanup_expired(conn, now)?;
    let id = new_token();
    conn.execute(
        "INSERT INTO admin_webauthn_challenges (id, kind, user_id, invitation_id, state_json, expires_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        params![id, kind, user_id, invitation_id, state_json, ts(now + CHALLENGE_TTL)],
    )?;
    Ok(id)
}

/// Loads and deletes a challenge in one statement, so a ceremony can be finished at most once.
/// Expired challenges are consumed too but come back as `None`.
pub fn take_challenge(conn: &Connection, id: &str, now: DateTime<Utc>) -> rusqlite::Result<Option<Challenge>> {
    let row = conn
        .query_row(
            "DELETE FROM admin_webauthn_challenges WHERE id = ?1
             RETURNING id, kind, user_id, invitation_id, state_json, expires_at",
            [id],
            |r| {
                Ok((
                    Challenge { id: r.get(0)?, kind: r.get(1)?, user_id: r.get(2)?, invitation_id: r.get(3)?, state_json: r.get(4)? },
                    r.get::<_, String>(5)?,
                ))
            },
        )
        .optional()?;
    Ok(row.filter(|(_, expires_at)| *expires_at > ts(now)).map(|(c, _)| c))
}

/// Deletes expired challenges, recovery failures outside their window, and invitations that
/// ended long ago. Runs whenever a new challenge is created.
pub fn cleanup_expired(conn: &Connection, now: DateTime<Utc>) -> rusqlite::Result<()> {
    conn.execute("DELETE FROM admin_webauthn_challenges WHERE expires_at <= ?1", [ts(now)])?;
    conn.execute("DELETE FROM admin_recovery_failures WHERE failed_at <= ?1", [ts(now - RECOVERY_FAILURE_WINDOW)])?;
    let cutoff = ts(now - INVITATION_RETENTION);
    conn.execute(
        "DELETE FROM admin_invitations
         WHERE COALESCE(used_at, revoked_at, expires_at) <= ?1",
        [cutoff],
    )?;
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// Recovery failures
// ---------------------------------------------------------------------------------------------

/// Counts one failed recovery attempt against `email` (lowercased, as typed; need not be a
/// real admin, so the response never reveals whether it is).
pub fn record_recovery_failure(conn: &Connection, email: &str, now: DateTime<Utc>) -> rusqlite::Result<()> {
    conn.execute("INSERT INTO admin_recovery_failures (email, failed_at) VALUES (?1, ?2)", params![email, ts(now)])?;
    Ok(())
}

/// Failures for `email` within `RECOVERY_FAILURE_WINDOW`.
pub fn count_recovery_failures(conn: &Connection, email: &str, now: DateTime<Utc>) -> rusqlite::Result<i64> {
    conn.query_row(
        "SELECT COUNT(*) FROM admin_recovery_failures WHERE email = ?1 AND failed_at > ?2",
        params![email, ts(now - RECOVERY_FAILURE_WINDOW)],
        |r| r.get(0),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::{self, Db};
    use chrono::TimeZone;
    use std::sync::Arc;

    fn conn() -> Connection {
        let c = Connection::open_in_memory().unwrap();
        c.execute_batch("PRAGMA foreign_keys = ON;").unwrap();
        db::migrate(&c).unwrap();
        c
    }

    fn t0() -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 10, 1, 12, 0, 0).unwrap()
    }

    fn user(c: &Connection, email: &str) -> i64 {
        create_user(c, &format!("w-{email}"), email, "Name", t0()).unwrap()
    }

    #[test]
    fn tokens_are_distinct_url_safe_and_hash_stably() {
        let (a, b) = (new_token(), new_token());
        assert_ne!(a, b);
        assert_eq!(a.len(), 43);
        assert!(a.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_'), "{a}");
        assert_eq!(hash_token(&a), hash_token(&a));
        assert_ne!(hash_token(&a), hash_token(&b));
        assert_eq!(hash_token("abc").len(), 64);
    }

    #[test]
    fn recovery_codes_are_four_groups_of_four_base32_and_normalize() {
        let code = new_recovery_code();
        let groups: Vec<&str> = code.split('-').collect();
        assert_eq!(groups.len(), 4, "{code}");
        assert!(groups.iter().all(|g| g.len() == 4 && g.bytes().all(|b| BASE32.contains(&b))), "{code}");
        assert_eq!(hash_recovery_code(&code), hash_recovery_code(&code.to_lowercase().replace('-', " ")));
        assert_ne!(new_recovery_code(), new_recovery_code());
    }

    #[test]
    fn users_are_found_by_email_and_webauthn_id() {
        let c = conn();
        let id = user(&c, "a@x");
        assert_eq!(find_user_by_email(&c, "a@x").unwrap().unwrap().id, id);
        assert_eq!(find_user_by_webauthn_id(&c, "w-a@x").unwrap().unwrap().id, id);
        assert!(find_user_by_email(&c, "b@x").unwrap().is_none());
        assert!(create_user(&c, "other", "a@x", "Dup", t0()).is_err(), "email is unique");
        add_passkey(&c, id, "cred", "{}", "key", t0()).unwrap();
        let list = list_users(&c).unwrap();
        assert_eq!((list.len(), list[0].passkey_count, list[0].last_sign_in.clone()), (1, 1, None));
    }

    #[test]
    fn disabling_revokes_sessions_and_enabling_does_not_revive_them() {
        let mut c = conn();
        let id = user(&c, "a@x");
        create_session(&c, "h1", id, "passkey", "ua", t0()).unwrap();
        create_session(&c, "h2", id, "passkey", "ua", t0()).unwrap();
        assert!(lookup_session(&c, "h1", t0()).unwrap().is_some());
        assert!(disable_user(&mut c, id, "boss@x", t0()).unwrap());
        assert!(!disable_user(&mut c, id, "boss@x", t0()).unwrap(), "already disabled");
        assert!(lookup_session(&c, "h1", t0()).unwrap().is_none());
        assert!(lookup_session(&c, "h2", t0()).unwrap().is_none());
        let u = find_user(&c, id).unwrap().unwrap();
        assert_eq!((u.disabled_by.as_deref(), u.is_disabled()), (Some("boss@x"), true));
        assert!(enable_user(&c, id).unwrap());
        assert!(lookup_session(&c, "h1", t0()).unwrap().is_none(), "revoked sessions stay revoked");
        assert!(list_sessions(&c, id).unwrap().is_empty());
    }

    #[test]
    fn a_disabled_admins_session_is_not_valid_even_if_not_revoked() {
        let c = conn();
        let id = user(&c, "a@x");
        create_session(&c, "h1", id, "passkey", "ua", t0()).unwrap();
        c.execute("UPDATE admin_users SET disabled_at = 'x' WHERE id = ?1", [id]).unwrap();
        assert!(lookup_session(&c, "h1", t0()).unwrap().is_none());
    }

    #[test]
    fn last_seen_is_touched_at_most_hourly() {
        let c = conn();
        let id = user(&c, "a@x");
        create_session(&c, "h1", id, "passkey", "ua", t0()).unwrap();
        assert!(!lookup_session(&c, "h1", t0() + Duration::minutes(30)).unwrap().unwrap().touched);
        let later = t0() + Duration::minutes(90);
        assert!(lookup_session(&c, "h1", later).unwrap().unwrap().touched);
        assert!(!lookup_session(&c, "h1", later + Duration::minutes(5)).unwrap().unwrap().touched);
        assert_eq!(list_sessions(&c, id).unwrap()[0].last_seen_at, ts(later));
    }

    #[test]
    fn sessions_revoke_individually_and_all_others() {
        let c = conn();
        let (a, b) = (user(&c, "a@x"), user(&c, "b@x"));
        let s1 = create_session(&c, "h1", a, "passkey", "ua", t0()).unwrap();
        let s2 = create_session(&c, "h2", a, "recovery_code", "ua", t0()).unwrap();
        let s3 = create_session(&c, "h3", a, "invitation", "ua", t0()).unwrap();
        let sb = create_session(&c, "hb", b, "passkey", "ua", t0()).unwrap();
        assert!(!revoke_session(&c, a, sb, t0()).unwrap(), "not someone else's session");
        assert!(revoke_session(&c, a, s2, t0()).unwrap());
        assert_eq!(revoke_other_sessions(&c, a, s1, t0()).unwrap(), 1);
        assert!(lookup_session(&c, "h1", t0()).unwrap().is_some());
        assert!(lookup_session(&c, "h3", t0()).unwrap().is_none());
        assert!(lookup_session(&c, "hb", t0()).unwrap().is_some());
        assert!(revoke_session_by_hash(&c, "h1", t0()).unwrap());
        assert!(!revoke_session_by_hash(&c, "h1", t0()).unwrap(), "idempotent");
        let _ = s3;
    }

    #[test]
    fn set_last_verified_updates_the_session() {
        let c = conn();
        let id = user(&c, "a@x");
        let s = create_session(&c, "h1", id, "passkey", "ua", t0()).unwrap();
        let later = t0() + Duration::minutes(20);
        set_last_verified(&c, s, later).unwrap();
        assert_eq!(lookup_session(&c, "h1", later).unwrap().unwrap().last_verified_at, ts(later));
    }

    #[test]
    fn passkeys_rename_update_and_keep_the_last_one() {
        let c = conn();
        let id = user(&c, "a@x");
        let p1 = add_passkey(&c, id, "c1", "{\"v\":1}", "one", t0()).unwrap();
        let p2 = add_passkey(&c, id, "c2", "{}", "two", t0()).unwrap();
        assert!(add_passkey(&c, id, "c1", "{}", "dup", t0()).is_err(), "credential ids are unique");
        assert!(rename_passkey(&c, id, p1, "laptop").unwrap());
        assert!(!rename_passkey(&c, id + 1, p1, "x").unwrap());
        update_passkey(&c, "c1", Some("{\"v\":2}"), t0()).unwrap();
        update_passkey(&c, "c2", None, t0()).unwrap();
        let list = list_passkeys(&c, id).unwrap();
        assert_eq!((list[0].nickname.as_str(), list[0].passkey_json.as_str()), ("laptop", "{\"v\":2}"));
        assert_eq!((list[1].passkey_json.as_str(), list[1].last_used_at.clone()), ("{}", Some(ts(t0()))));
        assert_eq!(remove_passkey(&c, id, p2).unwrap(), RemovePasskey::Removed);
        assert_eq!(remove_passkey(&c, id, p1).unwrap(), RemovePasskey::LastPasskey);
        assert_eq!(remove_passkey(&c, id, 999).unwrap(), RemovePasskey::NotFound);
        assert_eq!(list_passkeys(&c, id).unwrap().len(), 1);
    }

    #[test]
    fn a_recovery_code_works_once_and_only_for_its_email() {
        let mut c = conn();
        let id = user(&c, "a@x");
        user(&c, "b@x");
        let hashes: Vec<String> = ["AAAA-BBBB-CCCC-DDDD", "EEEE-FFFF-GGGG-HHHH"].iter().map(|s| hash_recovery_code(s)).collect();
        replace_recovery_codes(&mut c, id, &hashes, t0()).unwrap();
        assert_eq!(count_unused_recovery_codes(&c, id).unwrap(), 2);
        let h = hash_recovery_code("aaaa bbbb cccc dddd");
        assert_eq!(consume_recovery_code(&c, "b@x", &h, t0()).unwrap(), None, "wrong email");
        assert_eq!(consume_recovery_code(&c, "a@x", &h, t0()).unwrap(), Some(id));
        assert_eq!(consume_recovery_code(&c, "a@x", &h, t0()).unwrap(), None, "second use");
        assert_eq!(count_unused_recovery_codes(&c, id).unwrap(), 1);
        // Replacing wipes used and unused codes alike.
        replace_recovery_codes(&mut c, id, &hashes, t0()).unwrap();
        assert_eq!(count_unused_recovery_codes(&c, id).unwrap(), 2);
        // A disabled admin cannot use one.
        disable_user(&mut c, id, "boss@x", t0()).unwrap();
        assert_eq!(consume_recovery_code(&c, "a@x", &h, t0()).unwrap(), None);
    }

    #[test]
    fn invitations_expire_revoke_and_supersede() {
        let mut c = conn();
        let ttl = Duration::hours(72);
        let i1 = create_invitation(&mut c, "t1", "n@x", "New", "cli", t0(), ttl, Roles::default()).unwrap();
        let inv = find_pending_invitation(&c, "t1", t0()).unwrap().unwrap();
        assert_eq!((inv.id, inv.email.as_str(), inv.status(t0())), (i1, "n@x", InvitationStatus::Pending));
        // A newer invitation for the same email supersedes it.
        let i2 = create_invitation(&mut c, "t2", "n@x", "New", "boss@x", t0(), ttl, Roles::default()).unwrap();
        let old = find_invitation(&c, i1).unwrap().unwrap();
        assert_eq!((old.status(t0()), old.revoked_by.as_deref()), (InvitationStatus::Revoked, Some("boss@x")));
        assert!(find_pending_invitation(&c, "t1", t0()).unwrap().is_none());
        // Other emails are unaffected.
        let i3 = create_invitation(&mut c, "t3", "m@x", "M", "cli", t0(), ttl, Roles::default()).unwrap();
        assert!(find_pending_invitation(&c, "t3", t0()).unwrap().is_some());
        assert!(revoke_invitation(&c, i3, "boss@x", t0()).unwrap());
        assert!(!revoke_invitation(&c, i3, "boss@x", t0()).unwrap());
        assert!(!consume_invitation(&c, i3, t0()).unwrap(), "revoked");
        // Expiry.
        let late = t0() + ttl + Duration::seconds(1);
        assert_eq!(find_invitation(&c, i2).unwrap().unwrap().status(late), InvitationStatus::Expired);
        assert!(!consume_invitation(&c, i2, late).unwrap(), "expired");
        assert!(find_pending_invitation(&c, "t2", late).unwrap().is_none());
        assert!(find_pending_invitation(&c, "nope", t0()).unwrap().is_none());
        assert_eq!(list_invitations(&c).unwrap().len(), 3);
    }

    #[test]
    fn an_invitation_is_consumed_exactly_once() {
        let mut c = conn();
        let id = create_invitation(&mut c, "t1", "n@x", "New", "cli", t0(), Duration::hours(1), Roles::default()).unwrap();
        assert!(consume_invitation(&c, id, t0()).unwrap());
        assert!(!consume_invitation(&c, id, t0()).unwrap());
        assert_eq!(find_invitation(&c, id).unwrap().unwrap().status(t0()), InvitationStatus::Used);
        assert!(!revoke_invitation(&c, id, "boss@x", t0()).unwrap(), "used invitations cannot be revoked");
    }

    #[tokio::test]
    async fn two_concurrent_accepts_of_one_invitation_cannot_both_win() {
        let db = Db::open_in_memory().unwrap();
        let id = db
            .call(|c| create_invitation(c, "t1", "n@x", "New", "cli", t0(), Duration::hours(1), Roles::default()))
            .await
            .unwrap();
        let db = Arc::new(db);
        let tasks: Vec<_> = (0..8)
            .map(|_| {
                let db = db.clone();
                tokio::spawn(async move { db.call(move |c| consume_invitation(c, id, t0())).await.unwrap() })
            })
            .collect();
        let mut wins = 0;
        for t in tasks {
            wins += usize::from(t.await.unwrap());
        }
        assert_eq!(wins, 1);
    }

    #[test]
    fn resetting_credentials_clears_passkeys_codes_and_sessions() {
        let mut c = conn();
        let id = user(&c, "a@x");
        add_passkey(&c, id, "c1", "{}", "one", t0()).unwrap();
        replace_recovery_codes(&mut c, id, &[hash_recovery_code("AAAA")], t0()).unwrap();
        create_session(&c, "h1", id, "passkey", "ua", t0()).unwrap();
        reset_user_credentials(&c, id, t0()).unwrap();
        assert!(list_passkeys(&c, id).unwrap().is_empty());
        assert_eq!(count_unused_recovery_codes(&c, id).unwrap(), 0);
        assert!(lookup_session(&c, "h1", t0()).unwrap().is_none());
        assert!(find_user(&c, id).unwrap().is_some(), "the account itself stays");
    }

    #[test]
    fn challenges_are_taken_once_and_expire() {
        let c = conn();
        let id = create_challenge(&c, "authenticate", None, None, "{\"s\":1}", t0()).unwrap();
        let got = take_challenge(&c, &id, t0() + Duration::minutes(1)).unwrap().unwrap();
        assert_eq!((got.kind.as_str(), got.state_json.as_str(), got.user_id), ("authenticate", "{\"s\":1}", None));
        assert!(take_challenge(&c, &id, t0()).unwrap().is_none(), "single use");
        let id2 = create_challenge(&c, "register", Some(1), Some(2), "{}", t0()).unwrap();
        assert!(take_challenge(&c, &id2, t0() + CHALLENGE_TTL).unwrap().is_none(), "expired");
        assert!(take_challenge(&c, &id2, t0()).unwrap().is_none(), "and gone");
        assert!(take_challenge(&c, "unknown", t0()).unwrap().is_none());
    }

    #[test]
    fn creating_a_challenge_cleans_up_what_has_expired() {
        let mut c = conn();
        let stale = create_challenge(&c, "register", None, None, "{}", t0()).unwrap();
        record_recovery_failure(&c, "a@x", t0()).unwrap();
        let ttl = Duration::hours(1);
        let used = create_invitation(&mut c, "t1", "n@x", "N", "cli", t0(), ttl, Roles::default()).unwrap();
        consume_invitation(&c, used, t0()).unwrap();
        let fresh_inv = create_invitation(&mut c, "t2", "m@x", "M", "cli", t0() + Duration::days(29), ttl, Roles::default()).unwrap();
        let later = t0() + Duration::days(31);
        create_challenge(&c, "register", None, None, "{}", later).unwrap();
        let count = |sql: &str| c.query_row(sql, [], |r| r.get::<_, i64>(0)).unwrap();
        assert_eq!(count(&format!("SELECT COUNT(*) FROM admin_webauthn_challenges WHERE id = '{stale}'")), 0);
        assert_eq!(count("SELECT COUNT(*) FROM admin_recovery_failures"), 0);
        assert!(find_invitation(&c, used).unwrap().is_none(), "long-dead invitation deleted");
        assert!(find_invitation(&c, fresh_inv).unwrap().is_some(), "recent one kept");
    }

    #[test]
    fn recovery_failures_count_within_the_window_only() {
        let c = conn();
        for i in 0..3 {
            record_recovery_failure(&c, "a@x", t0() + Duration::minutes(i)).unwrap();
        }
        record_recovery_failure(&c, "b@x", t0()).unwrap();
        assert_eq!(count_recovery_failures(&c, "a@x", t0() + Duration::minutes(3)).unwrap(), 3);
        assert_eq!(count_recovery_failures(&c, "a@x", t0() + Duration::minutes(15)).unwrap(), 2, "the first aged out");
        assert_eq!(count_recovery_failures(&c, "a@x", t0() + Duration::minutes(30)).unwrap(), 0);
        assert_eq!(count_recovery_failures(&c, "b@x", t0()).unwrap(), 1);
        cleanup_expired(&c, t0() + Duration::minutes(30)).unwrap();
        let rows: i64 = c.query_row("SELECT COUNT(*) FROM admin_recovery_failures", [], |r| r.get(0)).unwrap();
        assert_eq!(rows, 0, "cleanup drops rows outside the window");
    }
}
