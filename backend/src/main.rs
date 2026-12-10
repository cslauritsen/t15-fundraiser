use anyhow::{Context, Result, bail};
use std::sync::Arc;
use std::time::Duration;
use t15_fundraiser::{
    AppState, StaticDirs,
    auth,
    catalog::Catalog,
    catalog_store::{CatalogStore, Opened},
    config::{self, CatalogPaths, Config},
    db::{self, Db},
    export,
    ratelimit::RateLimiter,
    router,
    stripe::StripeClient,
};
use t15_fundraiser::auth::roles::{Role, Roles};
use tracing_subscriber::EnvFilter;

const USAGE: &str = "usage: t15-fundraiser [serve | export | export-annual-fees [--year Y] | check-catalog |
                       invite-admin <email> [--name \"Display Name\"] [--role R]... |
                       set-roles <email> <role>...]

  serve               run the web server (default)
  export              print paid and needs_review orders as CSV to stdout
  export-annual-fees  print annual camping fee payments (one row per scout) as CSV to stdout;
                      --year limits it to one scouting year, e.g. --year 2026-2027
  check-catalog       validate catalog.yaml (only used to seed an empty database; the live
                      catalog is edited at /admin/catalog) and list its items
  invite-admin        create an admin invitation and print its single-use link (needs only
                      BASE_URL, DATABASE_PATH, INVITE_TTL_HOURS). Use it for the first admin and
                      when everyone is locked out; it re-enables a disabled admin. --name sets
                      the display name (default: the part of the email before the @); --role
                      chooses the roles (default: superuser), repeat it or give a comma list
  set-roles           replace an existing admin's roles, e.g. set-roles pat@example.org treasurer
                      shop_manager (needs only DATABASE_PATH). Admins who predate roles have none
                      until a superuser or this command gives them some

  Roles: superuser (everything, including admins and invitations), treasurer (annual fees,
  invoicing, QuickBooks, TroopTrack, the fee and QuickBooks settings, order reports),
  shop_manager (catalog, shop settings, order reports)";

#[tokio::main]
async fn main() -> Result<()> {
    // Load .env before anything reads the environment (incl. RUST_LOG); real env vars take precedence.
    match dotenvy::dotenv() {
        Ok(_) => {}
        Err(e) if e.not_found() => {}
        Err(e) => return Err(e).context("loading .env"),
    }
    tracing_subscriber::fmt()
        .with_env_filter(EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()))
        .init();

    match std::env::args().nth(1).as_deref() {
        None | Some("serve") => serve().await,
        Some("export") => export().await,
        Some("export-annual-fees") => export_annual_fees(std::env::args().skip(2).collect()).await,
        Some("check-catalog") => check_catalog(),
        Some("invite-admin") => invite_admin(std::env::args().skip(2).collect()).await,
        Some("set-roles") => set_roles(std::env::args().skip(2).collect()).await,
        Some(_) => bail!("{USAGE}"),
    }
}

/// `set-roles <email> <role>...`.
fn parse_set_roles_args(args: &[String]) -> Result<(String, Roles)> {
    let [email, roles @ ..] = args else { bail!("missing <email>\n{USAGE}") };
    if email.starts_with("--") || roles.is_empty() {
        bail!("{USAGE}");
    }
    Ok((email.clone(), parse_role_list(roles)?))
}

/// Role names, each possibly a comma list; an unknown name is an error, not ignored.
fn parse_role_list(values: &[String]) -> Result<Roles> {
    let mut found = Vec::new();
    for name in values.iter().flat_map(|v| v.split(',')).filter(|n| !n.trim().is_empty()) {
        found.push(Role::parse(name).with_context(|| format!("unknown role {name:?} (superuser, treasurer, shop_manager)"))?);
    }
    if found.is_empty() {
        bail!("give at least one role (superuser, treasurer, shop_manager)");
    }
    Ok(Roles::from_slice(&found))
}

async fn set_roles(args: Vec<String>) -> Result<()> {
    let (email, roles) = parse_set_roles_args(&args)?;
    let db = Db::open(&Config::database_path_from_env())?;
    let user = db.call(move |c| Ok(auth::invite::set_roles_cli(c, &email, roles))).await??;
    println!("{} ({}) now has: {}.", user.display_name, user.email, user.roles.describe());
    Ok(())
}

/// `invite-admin <email> [--name N | --name=N] [--role R | --role=R]...`; the order is free.
fn parse_invite_admin_args(args: &[String]) -> Result<(String, Option<String>, Roles)> {
    let (mut email, mut name, mut roles) = (None, None, Vec::new());
    let mut it = args.iter();
    while let Some(a) = it.next() {
        if a == "--name" {
            name = Some(it.next().with_context(|| format!("--name needs a value\n{USAGE}"))?.clone());
        } else if let Some(v) = a.strip_prefix("--name=") {
            name = Some(v.to_string());
        } else if a == "--role" {
            roles.push(it.next().with_context(|| format!("--role needs a value\n{USAGE}"))?.clone());
        } else if let Some(v) = a.strip_prefix("--role=") {
            roles.push(v.to_string());
        } else if a.starts_with("--") || email.is_some() {
            bail!("{USAGE}");
        } else {
            email = Some(a.clone());
        }
    }
    let email = email.with_context(|| format!("missing <email>\n{USAGE}"))?;
    // The CLI is how the first admin is made, so by default it makes a superuser.
    let roles = if roles.is_empty() { Roles::from_slice(&[Role::Superuser]) } else { parse_role_list(&roles)? };
    Ok((email, name, roles))
}

/// Opens the database directly like `export`, so it works without the Stripe settings.
async fn invite_admin(args: Vec<String>) -> Result<()> {
    let (email, name, roles) = parse_invite_admin_args(&args)?;
    let base_url = std::env::var("BASE_URL").ok().filter(|v| !v.is_empty()).context("missing required environment variable BASE_URL")?;
    let base_url = base_url.trim_end_matches('/').to_string();
    // The link is useless if passkeys cannot work on this origin, so say so now.
    auth::ceremony::origin_and_rp_id(&base_url).context("BASE_URL is not usable for passkeys")?;
    let ttl = chrono::Duration::hours(i64::from(config::invite_ttl_hours_from_env()?));
    let db = Db::open(&Config::database_path_from_env())?;
    let now = chrono::Utc::now();
    let created = db.call(move |c| Ok(auth::invite::invite_admin_cli(c, &base_url, ttl, now, &email, name.as_deref(), roles))).await??;
    if created.reenabled {
        println!("{} was disabled; they are enabled again.", created.email);
    }
    println!("Invitation for {} ({}) as {}.", created.display_name, created.email, created.roles.describe());
    println!("Open this link to create a passkey (single use, expires {}):", created.expires_at.to_rfc3339());
    println!("{}", created.link);
    Ok(())
}

fn check_catalog() -> Result<()> {
    let p = CatalogPaths::from_env();
    let catalog = Catalog::load(&p.catalog_path, &p.images_dir, p.check_images).map_err(|e| anyhow::anyhow!("{e:#}"))?;
    let view = catalog.view(chrono::Utc::now());
    println!("OK: {} items, orders close {}", view.items.len(), view.closes_at);
    for i in &view.items {
        println!("  {:<24} {:>8}  {:?}  {}", i.id, shared::format_cents(i.price_cents), i.fulfillment, i.name);
    }
    match &catalog.annual_fee {
        None => println!("annual_fee: not configured (the /annual-fee page is disabled)"),
        Some(f) => {
            let open = if f.is_open(chrono::Utc::now()) { "open" } else { "closed" };
            println!(
                "annual_fee: {} at {} per scout, up to {} scouts per checkout; payments close {} ({open})",
                f.scouting_year,
                shared::format_cents(f.amount_cents),
                f.max_scouts,
                f.closes_at.to_rfc3339(),
            );
            if let Some(n) = &f.note {
                println!("  note: {n}");
            }
            match f.campout_rate_cents {
                Some(c) => println!("  campout rate for scouts without the fee: {} per campout", shared::format_cents(c)),
                None => println!("  campout rate: not set (campout_rate_cents)"),
            }
        }
    }
    Ok(())
}

async fn export_annual_fees(args: Vec<String>) -> Result<()> {
    let year = match args.as_slice() {
        [] => None,
        [flag, y] if flag == "--year" && !y.is_empty() => Some(y.clone()),
        [arg] if arg.starts_with("--year=") && arg.len() > 7 => Some(arg[7..].to_string()),
        _ => bail!("{USAGE}"),
    };
    let db = Db::open(&Config::database_path_from_env())?;
    let rows = db.call(move |c| db::list_annual_fees(c, year.as_deref())).await?;
    export::write_annual_fees_csv(&rows, std::io::stdout().lock())
}

async fn export() -> Result<()> {
    let db = Db::open(&Config::database_path_from_env())?;
    let rows = db.call(|c| db::list_orders_for_export(c)).await?;
    // Product columns follow catalog order; without a readable catalog they fall back to the ids in the orders.
    let item_ids = match CatalogStore::open(&db, None, None, false) {
        Ok((c, _)) => c.get().item_ids(),
        Err(e) => {
            eprintln!("warning: catalog not loaded ({e:#}); product columns are in id order");
            Vec::new()
        }
    };
    export::write_csv(&rows, &item_ids, std::io::stdout().lock())
}

async fn serve() -> Result<()> {
    let cfg = Config::from_env()?;
    // Leftovers in an old env file are harmless, but say so once so they get cleaned up.
    if ["OIDC_CLIENT_ID", "OIDC_CLIENT_SECRET"].iter().any(|n| std::env::var_os(n).is_some()) {
        tracing::warn!("OIDC_CLIENT_ID / OIDC_CLIENT_SECRET are set but no longer used: /admin signs in with passkeys now");
    }
    // Fail fast, before touching the catalog or database, on a BASE_URL passkeys cannot use.
    let ceremony = auth::ceremony::Ceremony::new(&cfg.base_url).context("BASE_URL is not usable for passkeys")?;
    let images_dir = cfg.static_dir.join("images");
    let db = Db::open(&cfg.database_path).context("opening database")?;
    // The catalog lives in the database; catalog.yaml only seeds an empty one.
    let seed = match std::fs::read_to_string(&cfg.catalog_path) {
        Ok(text) => Some(text),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(e).with_context(|| format!("reading {}", cfg.catalog_path.display())),
    };
    let (catalog, opened) = CatalogStore::open(&db, seed.as_deref(), Some(images_dir), !cfg.allow_missing_images)
        .map_err(|e| anyhow::anyhow!("invalid catalog {}: {e:#}", cfg.catalog_path.display()))?;
    match opened {
        Opened::Seeded => tracing::info!(
            path = %cfg.catalog_path.display(),
            items = catalog.get().items.len(),
            "catalog copied into the database; edit it at /admin/catalog from now on"
        ),
        Opened::Loaded if seed.is_some() => tracing::info!(
            path = %cfg.catalog_path.display(),
            "catalog loaded from the database; the catalog file is ignored (edit at /admin/catalog)"
        ),
        Opened::Loaded => tracing::info!("catalog loaded from the database"),
        Opened::Unconfigured => tracing::warn!(
            "no catalog in the database and no catalog file: the shop is closed until /admin/settings is saved"
        ),
    }
    let state = AppState {
        catalog,
        db,
        provider: Arc::new(StripeClient::new(cfg.stripe_secret_key)),
        webhook_secret: Arc::new(cfg.stripe_webhook_secret),
        base_url: cfg.base_url.clone(),
        limiter: Arc::new(RateLimiter::new(10, Duration::from_secs(60))),
        now: Arc::new(chrono::Utc::now),
        trust_proxy: cfg.trust_proxy,
        ceremony: Arc::new(ceremony),
        invite_ttl: chrono::Duration::hours(i64::from(cfg.invite_ttl_hours)),
        auth_limiter: Arc::new(RateLimiter::new(10, Duration::from_secs(60))),
        trooptrack: match (cfg.tt_partner_token, &cfg.tt_token_key) {
            (Some(partner_token), Some(key)) => {
                let cipher = t15_fundraiser::tt_token::TokenCipher::from_base64(secrecy::ExposeSecret::expose_secret(key))
                    .map_err(|e| anyhow::anyhow!("TT_TOKEN_KEY: {e}"))?;
                Some(Arc::new(t15_fundraiser::trooptrack::TtConfig::new(
                    cfg.tt_base_url.clone(),
                    partner_token,
                    cipher,
                    chrono::Duration::minutes(i64::from(cfg.tt_token_ttl_minutes)),
                )))
            }
            // Config::from_env requires the key whenever the partner token is set.
            _ => None,
        },
    };
    let app = router(state, Some(StaticDirs { static_dir: cfg.static_dir, frontend_dir: cfg.frontend_dir }));

    let listener = tokio::net::TcpListener::bind(&cfg.bind_addr).await.with_context(|| format!("binding {}", cfg.bind_addr))?;
    tracing::info!("listening on http://{}", cfg.bind_addr);
    axum::serve(listener, app.into_make_service_with_connect_info::<std::net::SocketAddr>())
        .with_graceful_shutdown(async {
            let _ = tokio::signal::ctrl_c().await;
        })
        .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{parse_invite_admin_args, parse_set_roles_args};

    fn args(a: &[&str]) -> Vec<String> {
        a.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn invite_admin_defaults_to_superuser_and_takes_roles() {
        use t15_fundraiser::auth::roles::{Role::*, Roles};
        assert_eq!(parse_invite_admin_args(&args(&["a@x.org"])).unwrap().2, Roles::from_slice(&[Superuser]));
        let r = parse_invite_admin_args(&args(&["a@x.org", "--role", "treasurer", "--role=shop_manager"])).unwrap().2;
        assert_eq!(r, Roles::from_slice(&[Treasurer, ShopManager]));
        assert_eq!(parse_invite_admin_args(&args(&["--role", "treasurer,shop_manager", "a@x.org"])).unwrap().2, r);
        assert!(parse_invite_admin_args(&args(&["a@x.org", "--role", "root"])).is_err());
        assert!(parse_invite_admin_args(&args(&["a@x.org", "--role"])).is_err());
    }

    #[test]
    fn set_roles_args() {
        use t15_fundraiser::auth::roles::{Role::*, Roles};
        assert_eq!(parse_set_roles_args(&args(&["a@x.org", "superuser"])).unwrap(), ("a@x.org".into(), Roles::from_slice(&[Superuser])));
        assert_eq!(parse_set_roles_args(&args(&["a@x.org", "treasurer", "shop_manager"])).unwrap().1, Roles::from_slice(&[Treasurer, ShopManager]));
        for bad in [&[][..], &["a@x.org"], &["a@x.org", "root"]] {
            assert!(parse_set_roles_args(&args(bad)).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn invite_admin_args() {
        assert_eq!(parse_invite_admin_args(&args(&["a@x.org"])).unwrap().0, "a@x.org");
        assert_eq!(parse_invite_admin_args(&args(&["a@x.org"])).unwrap().1, None);
        assert_eq!(parse_invite_admin_args(&args(&["a@x.org", "--name", "Al B"])).unwrap().1.as_deref(), Some("Al B"));
        assert_eq!(parse_invite_admin_args(&args(&["--name=Al", "a@x.org"])).unwrap().0, "a@x.org");
        for bad in [&[][..], &["--name"], &["a@x.org", "b@x.org"], &["a@x.org", "--bogus"]] {
            assert!(parse_invite_admin_args(&args(bad)).is_err(), "{bad:?}");
        }
    }
}
