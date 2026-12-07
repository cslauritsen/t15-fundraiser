use anyhow::{Context, Result, bail};
use secrecy::SecretString;
use std::path::PathBuf;

pub struct Config {
    pub bind_addr: String,
    pub base_url: String,
    pub database_path: String,
    pub catalog_path: PathBuf,
    /// Contains `images/`.
    pub static_dir: PathBuf,
    /// Trunk build output (the SPA).
    pub frontend_dir: PathBuf,
    pub stripe_secret_key: SecretString,
    pub stripe_webhook_secret: SecretString,
    /// How long an admin invitation link stays valid.
    pub invite_ttl_hours: u32,
    /// Trust `X-Forwarded-For` for rate limiting (only behind a reverse proxy).
    pub trust_proxy: bool,
    pub allow_missing_images: bool,
    /// TroopTrack partner token; without it the /admin TroopTrack sync is disabled.
    pub tt_partner_token: Option<SecretString>,
    pub tt_base_url: String,
    /// Key for stored TroopTrack user tokens, base64 of 32 bytes; required when
    /// `TT_PARTNER_TOKEN` is set.
    pub tt_token_key: Option<SecretString>,
    /// How long a TroopTrack user token is kept after sign-in.
    pub tt_token_ttl_minutes: u32,
}

fn var(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.is_empty())
}

fn required(name: &str) -> Result<String> {
    var(name).with_context(|| format!("missing required environment variable {name}"))
}

const DEFAULT_INVITE_TTL_HOURS: u32 = 72;

/// Parses `INVITE_TTL_HOURS`: unset means the default; anything but a whole number from 1 to
/// 720 (30 days) is an error.
fn parse_invite_ttl_hours(raw: Option<&str>) -> Result<u32> {
    let Some(raw) = raw else { return Ok(DEFAULT_INVITE_TTL_HOURS) };
    match raw.trim().parse::<u32>() {
        Ok(h) if (1..=720).contains(&h) => Ok(h),
        _ => bail!("INVITE_TTL_HOURS must be a whole number of hours from 1 to 720, got {raw:?}"),
    }
}

/// `INVITE_TTL_HOURS` from the environment, validated. Needed by `serve` and `invite-admin`.
pub fn invite_ttl_hours_from_env() -> Result<u32> {
    parse_invite_ttl_hours(var("INVITE_TTL_HOURS").as_deref())
}

const DEFAULT_TT_TOKEN_TTL_MINUTES: u32 = 50;

/// Parses `TT_TOKEN_TTL_MINUTES`: unset means 50 (TroopTrack's tokens last about an hour);
/// anything but a whole number from 1 to 1440 is an error.
fn parse_tt_token_ttl_minutes(raw: Option<&str>) -> Result<u32> {
    let Some(raw) = raw else { return Ok(DEFAULT_TT_TOKEN_TTL_MINUTES) };
    match raw.trim().parse::<u32>() {
        Ok(m) if (1..=1440).contains(&m) => Ok(m),
        _ => bail!("TT_TOKEN_TTL_MINUTES must be a whole number of minutes from 1 to 1440, got {raw:?}"),
    }
}

/// `TT_TOKEN_KEY`, checked, when TroopTrack sync is on (`TT_PARTNER_TOKEN` set); not read otherwise.
fn tt_token_key(partner_token_set: bool, raw: Option<String>) -> Result<Option<SecretString>> {
    if !partner_token_set {
        return Ok(None);
    }
    let raw = raw.context(
        "TT_PARTNER_TOKEN is set, so TT_TOKEN_KEY is required: 32 random bytes in base64, e.g. from `openssl rand -base64 32`",
    )?;
    crate::tt_token::TokenCipher::from_base64(&raw).map_err(|e| anyhow::anyhow!("TT_TOKEN_KEY: {e}"))?;
    Ok(Some(raw.into()))
}

fn flag(name: &str) -> bool {
    matches!(var(name).as_deref(), Some("1" | "true" | "yes"))
}

impl Config {
    pub fn database_path_from_env() -> String {
        var("DATABASE_PATH").unwrap_or_else(|| "./data/fundraiser.db".into())
    }

    pub fn from_env() -> Result<Self> {
        let base_url = required("BASE_URL")?.trim_end_matches('/').to_string();
        if !base_url.starts_with("http://") && !base_url.starts_with("https://") {
            bail!("BASE_URL must start with http:// or https://");
        }
        let stripe_secret_key = required("STRIPE_SECRET_KEY")?;
        let tt_partner_token = var("TT_PARTNER_TOKEN");
        if !stripe_secret_key.starts_with("sk_") && !stripe_secret_key.starts_with("rk_") {
            bail!("STRIPE_SECRET_KEY must be a Stripe secret (sk_...) or restricted (rk_...) key");
        }
        Ok(Config {
            bind_addr: var("BIND_ADDR").unwrap_or_else(|| "127.0.0.1:8080".into()),
            base_url,
            database_path: Self::database_path_from_env(),
            catalog_path: var("CATALOG_PATH").unwrap_or_else(|| "./catalog.yaml".into()).into(),
            static_dir: var("STATIC_DIR").unwrap_or_else(|| "./static".into()).into(),
            frontend_dir: var("FRONTEND_DIR").unwrap_or_else(|| "./frontend/dist".into()).into(),
            stripe_secret_key: stripe_secret_key.into(),
            stripe_webhook_secret: required("STRIPE_WEBHOOK_SECRET")?.into(),
            invite_ttl_hours: invite_ttl_hours_from_env()?,
            trust_proxy: flag("TRUST_PROXY"),
            allow_missing_images: flag("ALLOW_MISSING_IMAGES"),
            tt_token_key: tt_token_key(tt_partner_token.is_some(), var("TT_TOKEN_KEY"))?,
            tt_token_ttl_minutes: parse_tt_token_ttl_minutes(var("TT_TOKEN_TTL_MINUTES").as_deref())?,
            tt_partner_token: tt_partner_token.map(Into::into),
            tt_base_url: var("TT_BASE_URL")
                .unwrap_or_else(|| trooptrack_api_client::DEFAULT_BASE_URL.into())
                .trim_end_matches('/')
                .to_string(),
        })
    }
}

/// Just what the catalog checker needs (no Stripe secrets required).
pub struct CatalogPaths {
    pub catalog_path: PathBuf,
    pub images_dir: PathBuf,
    pub check_images: bool,
}

impl CatalogPaths {
    pub fn from_env() -> Self {
        let static_dir: PathBuf = var("STATIC_DIR").unwrap_or_else(|| "./static".into()).into();
        CatalogPaths {
            catalog_path: var("CATALOG_PATH").unwrap_or_else(|| "./catalog.yaml".into()).into(),
            images_dir: static_dir.join("images"),
            check_images: !flag("ALLOW_MISSING_IMAGES"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn invite_ttl_defaults_and_accepts_the_allowed_range() {
        assert_eq!(parse_invite_ttl_hours(None).unwrap(), 72);
        assert_eq!(parse_invite_ttl_hours(Some("1")).unwrap(), 1);
        assert_eq!(parse_invite_ttl_hours(Some(" 24 ")).unwrap(), 24);
        assert_eq!(parse_invite_ttl_hours(Some("720")).unwrap(), 720);
    }

    #[test]
    fn tt_token_ttl_defaults_to_50_and_checks_the_range() {
        assert_eq!(parse_tt_token_ttl_minutes(None).unwrap(), 50);
        assert_eq!(parse_tt_token_ttl_minutes(Some("1")).unwrap(), 1);
        assert_eq!(parse_tt_token_ttl_minutes(Some("1440")).unwrap(), 1440);
        for bad in ["0", "1441", "-1", "ten", ""] {
            assert!(parse_tt_token_ttl_minutes(Some(bad)).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn tt_token_key_is_required_only_with_a_partner_token() {
        assert!(tt_token_key(false, None).unwrap().is_none());
        assert!(tt_token_key(false, Some("not base64".into())).unwrap().is_none());
        assert!(tt_token_key(true, None).unwrap_err().to_string().contains("TT_TOKEN_KEY is required"));
        assert!(tt_token_key(true, Some("c2hvcnQ=".into())).is_err());
        let key = "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=";
        assert!(tt_token_key(true, Some(key.into())).unwrap().is_some());
    }

    #[test]
    fn invite_ttl_rejects_values_outside_one_to_720() {
        for bad in ["0", "721", "-5", "1.5", "three", ""] {
            assert!(parse_invite_ttl_hours(Some(bad)).is_err(), "{bad:?}");
        }
    }
}
