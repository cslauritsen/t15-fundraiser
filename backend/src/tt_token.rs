//! Each admin's TroopTrack user token, kept after they sign in to TroopTrack so they can sync
//! again (or retry a sync) without typing their password. The password itself is never stored.
//!
//! A token is encrypted with XChaCha20-Poly1305 under `TT_TOKEN_KEY`, with a random nonce per
//! token. The admin's id is the associated data, so a row copied to another admin doesn't
//! decrypt. A row that doesn't decrypt (e.g. after the key changed) counts as no token.
//!
//! Tokens are kept for `TT_TOKEN_TTL_MINUTES`. There is no clean-up job: every read or write of
//! the table first deletes the rows that have expired.

use chacha20poly1305::aead::{Aead, KeyInit, Payload};
use chacha20poly1305::{XChaCha20Poly1305, XNonce};
use chrono::{DateTime, Utc};
use rusqlite::{Connection, OptionalExtension, params};
use secrecy::{ExposeSecret, SecretString};

const NONCE_LEN: usize = 24;

pub struct TokenCipher(XChaCha20Poly1305);

impl std::fmt::Debug for TokenCipher {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("TokenCipher(..)")
    }
}

impl TokenCipher {
    pub fn new(key: &[u8; 32]) -> Self {
        TokenCipher(XChaCha20Poly1305::new(key.into()))
    }

    /// A key given as base64 (standard alphabet, padding optional) of exactly 32 bytes.
    pub fn from_base64(s: &str) -> Result<Self, String> {
        use base64::Engine;
        let s = s.trim();
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(s)
            .or_else(|_| base64::engine::general_purpose::STANDARD_NO_PAD.decode(s))
            .map_err(|_| "not valid base64".to_string())?;
        let key: [u8; 32] =
            bytes.try_into().map_err(|b: Vec<u8>| format!("must be 32 bytes, got {}", b.len()))?;
        Ok(Self::new(&key))
    }

    fn aad(admin_user_id: i64) -> Vec<u8> {
        format!("t15-fundraiser tt_tokens v1 admin {admin_user_id}").into_bytes()
    }

    /// The nonce and the ciphertext.
    fn seal(&self, admin_user_id: i64, token: &str) -> (Vec<u8>, Vec<u8>) {
        let mut nonce = [0u8; NONCE_LEN];
        getrandom::fill(&mut nonce).expect("the OS random number generator works");
        let aad = Self::aad(admin_user_id);
        let ct = self
            .0
            .encrypt(XNonce::from_slice(&nonce), Payload { msg: token.as_bytes(), aad: &aad })
            .expect("encrypting a short token cannot fail");
        (nonce.to_vec(), ct)
    }

    fn open(&self, admin_user_id: i64, nonce: &[u8], ct: &[u8]) -> Option<SecretString> {
        if nonce.len() != NONCE_LEN {
            return None;
        }
        let aad = Self::aad(admin_user_id);
        let plain = self.0.decrypt(XNonce::from_slice(nonce), Payload { msg: ct, aad: &aad }).ok()?;
        String::from_utf8(plain).ok().map(SecretString::from)
    }
}

/// A stored token that hasn't expired, decrypted.
pub struct StoredToken {
    pub tt_username: String,
    pub token: SecretString,
    pub expires_at: DateTime<Utc>,
}

fn delete_expired(c: &Connection, now: DateTime<Utc>) -> rusqlite::Result<()> {
    c.execute("DELETE FROM tt_tokens WHERE expires_at <= ?1", [crate::db::ts(now)])?;
    Ok(())
}

/// Saves (or replaces) an admin's token, to expire `ttl` from `now`.
pub fn store(
    c: &Connection,
    cipher: &TokenCipher,
    admin_user_id: i64,
    tt_username: &str,
    token: &SecretString,
    now: DateTime<Utc>,
    ttl: chrono::Duration,
) -> rusqlite::Result<()> {
    delete_expired(c, now)?;
    let (nonce, ct) = cipher.seal(admin_user_id, token.expose_secret());
    c.execute(
        "INSERT INTO tt_tokens (admin_user_id, tt_username, nonce, ciphertext, created_at, expires_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)
         ON CONFLICT (admin_user_id) DO UPDATE SET tt_username = excluded.tt_username,
           nonce = excluded.nonce, ciphertext = excluded.ciphertext,
           created_at = excluded.created_at, expires_at = excluded.expires_at",
        params![admin_user_id, tt_username, nonce, ct, crate::db::ts(now), crate::db::ts(now + ttl)],
    )?;
    Ok(())
}

/// An admin's token, if they have one that hasn't expired and still decrypts. One that doesn't
/// decrypt is deleted.
pub fn load(
    c: &Connection,
    cipher: &TokenCipher,
    admin_user_id: i64,
    now: DateTime<Utc>,
) -> rusqlite::Result<Option<StoredToken>> {
    delete_expired(c, now)?;
    let row: Option<(String, Vec<u8>, Vec<u8>, String)> = c
        .query_row(
            "SELECT tt_username, nonce, ciphertext, expires_at FROM tt_tokens WHERE admin_user_id = ?1",
            [admin_user_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .optional()?;
    let Some((tt_username, nonce, ct, expires_at)) = row else { return Ok(None) };
    let expires_at = DateTime::parse_from_rfc3339(&expires_at).map(|t| t.with_timezone(&Utc));
    match (cipher.open(admin_user_id, &nonce, &ct), expires_at) {
        (Some(token), Ok(expires_at)) => Ok(Some(StoredToken { tt_username, token, expires_at })),
        _ => {
            tracing::warn!(admin_user_id, "stored TroopTrack token doesn't decrypt (TT_TOKEN_KEY changed?); deleting it");
            forget(c, admin_user_id)?;
            Ok(None)
        }
    }
}

/// Deletes an admin's token (sign-out, "forget", or TroopTrack refused it).
pub fn forget(c: &Connection, admin_user_id: i64) -> rusqlite::Result<()> {
    c.execute("DELETE FROM tt_tokens WHERE admin_user_id = ?1", [admin_user_id])?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    fn setup() -> (Connection, TokenCipher, DateTime<Utc>) {
        let c = Connection::open_in_memory().unwrap();
        crate::db::migrate(&c).unwrap();
        for id in [1, 2] {
            c.execute(
                "INSERT INTO admin_users (id, webauthn_id, email, display_name, created_at) VALUES (?1, ?2, ?3, 'A', '')",
                params![id, format!("w{id}"), format!("a{id}@example.com")],
            )
            .unwrap();
        }
        (c, TokenCipher::new(&[7; 32]), Utc.with_ymd_and_hms(2026, 12, 6, 15, 0, 0).unwrap())
    }

    #[test]
    fn a_stored_token_comes_back_until_it_expires() {
        let (c, cipher, now) = setup();
        let ttl = chrono::Duration::minutes(50);
        store(&c, &cipher, 1, "treasurer", &"tok-1".into(), now, ttl).unwrap();

        let t = load(&c, &cipher, 1, now + chrono::Duration::minutes(49)).unwrap().unwrap();
        assert_eq!((t.tt_username.as_str(), t.token.expose_secret()), ("treasurer", "tok-1"));
        assert_eq!(t.expires_at, now + ttl);
        assert!(load(&c, &cipher, 2, now).unwrap().is_none(), "another admin has none");

        assert!(load(&c, &cipher, 1, now + ttl).unwrap().is_none());
        let rows: i64 = c.query_row("SELECT COUNT(*) FROM tt_tokens", [], |r| r.get(0)).unwrap();
        assert_eq!(rows, 0, "reading deleted the expired row");
    }

    #[test]
    fn the_token_is_not_stored_in_plain_text() {
        let (c, cipher, now) = setup();
        store(&c, &cipher, 1, "treasurer", &"secret-token".into(), now, chrono::Duration::minutes(5)).unwrap();
        let ct: Vec<u8> = c.query_row("SELECT ciphertext FROM tt_tokens", [], |r| r.get(0)).unwrap();
        assert!(!ct.windows(12).any(|w| w == b"secret-token"));
    }

    #[test]
    fn storing_again_replaces_and_writing_deletes_other_expired_rows() {
        let (c, cipher, now) = setup();
        store(&c, &cipher, 2, "other", &"old".into(), now, chrono::Duration::minutes(5)).unwrap();
        store(&c, &cipher, 1, "treasurer", &"a".into(), now, chrono::Duration::minutes(50)).unwrap();
        let later = now + chrono::Duration::minutes(10);
        store(&c, &cipher, 1, "treasurer2", &"b".into(), later, chrono::Duration::minutes(50)).unwrap();
        let rows: Vec<i64> =
            c.prepare("SELECT admin_user_id FROM tt_tokens").unwrap().query_map([], |r| r.get(0)).unwrap().map(Result::unwrap).collect();
        assert_eq!(rows, vec![1]);
        let t = load(&c, &cipher, 1, later).unwrap().unwrap();
        assert_eq!((t.tt_username.as_str(), t.token.expose_secret()), ("treasurer2", "b"));
    }

    #[test]
    fn a_token_moved_to_another_admin_or_read_with_another_key_is_dropped() {
        let (c, cipher, now) = setup();
        store(&c, &cipher, 1, "treasurer", &"tok".into(), now, chrono::Duration::minutes(50)).unwrap();
        c.execute("UPDATE tt_tokens SET admin_user_id = 2", []).unwrap();
        assert!(load(&c, &cipher, 2, now).unwrap().is_none());

        store(&c, &cipher, 1, "treasurer", &"tok".into(), now, chrono::Duration::minutes(50)).unwrap();
        assert!(load(&c, &TokenCipher::new(&[8; 32]), 1, now).unwrap().is_none());
        let rows: i64 = c.query_row("SELECT COUNT(*) FROM tt_tokens", [], |r| r.get(0)).unwrap();
        assert_eq!(rows, 0);
    }

    #[test]
    fn keys_must_be_32_bytes_of_base64() {
        assert!(TokenCipher::from_base64("AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=").is_ok());
        assert!(TokenCipher::from_base64("AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA").is_ok());
        assert!(TokenCipher::from_base64("c2hvcnQ=").unwrap_err().contains("32 bytes"));
        assert!(TokenCipher::from_base64("%%%").unwrap_err().contains("base64"));
    }
}
