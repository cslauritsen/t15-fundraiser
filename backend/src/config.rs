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
    /// Google OAuth2 client id for the /admin OIDC login.
    pub oidc_client_id: String,
    /// Google OAuth2 client secret for the /admin OIDC login.
    pub oidc_client_secret: SecretString,
    /// How long an admin invitation link stays valid.
    pub invite_ttl_hours: u32,
    /// Trust `X-Forwarded-For` for rate limiting (only behind a reverse proxy).
    pub trust_proxy: bool,
    pub allow_missing_images: bool,
    /// TroopTrack partner token; without it the /admin TroopTrack sync is disabled.
    pub tt_partner_token: Option<SecretString>,
    pub tt_base_url: String,
}

fn var(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.is_empty())
}

fn required(name: &str) -> Result<String> {
    var(name).with_context(|| format!("missing required environment variable {name}"))
}

/// Reads a secret from `env_name` if set (non-empty), otherwise from the file at `file_path`
/// (e.g. a Docker/Podman secret mounted at /run/secrets/...). Errors if neither is available.
fn required_secret(env_name: &str, file_path: &str) -> Result<String> {
    if let Some(v) = var(env_name) {
        return Ok(v);
    }
    let text = std::fs::read_to_string(file_path)
        .with_context(|| format!("missing {env_name} and could not read secret file {file_path}"))?;
    let text = text.trim().to_string();
    if text.is_empty() {
        bail!("secret file {file_path} is empty and {env_name} is not set");
    }
    Ok(text)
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
            oidc_client_id: required_secret("OIDC_CLIENT_ID", "/run/secrets/client_id")?,
            oidc_client_secret: required_secret("OIDC_CLIENT_SECRET", "/run/secrets/client_secret")?.into(),
            invite_ttl_hours: invite_ttl_hours_from_env()?,
            trust_proxy: flag("TRUST_PROXY"),
            allow_missing_images: flag("ALLOW_MISSING_IMAGES"),
            tt_partner_token: var("TT_PARTNER_TOKEN").map(Into::into),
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
    fn invite_ttl_rejects_values_outside_one_to_720() {
        for bad in ["0", "721", "-5", "1.5", "three", ""] {
            assert!(parse_invite_ttl_hours(Some(bad)).is_err(), "{bad:?}");
        }
    }
}
