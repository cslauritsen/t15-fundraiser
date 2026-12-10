//! Roles and what they may do (role-based access control).
//!
//! An admin holds any number of roles; what they may do is the union. The server enforces this
//! for every `/admin` request in [`crate::auth::session::require_role`], using
//! [`required_perm`] on the path, and the pages hide what the viewer's roles do not allow.
//! An admin with no role can sign in and manage their own account, and nothing else.

/// One role an admin can hold.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Role {
    /// Everything, including admins, invitations and roles ("security").
    Superuser,
    /// Annual fees, invoicing, QuickBooks and TroopTrack; the fee and QuickBooks settings.
    Treasurer,
    /// The catalog and the shop settings.
    ShopManager,
}

impl Role {
    /// Every role, in the order pages and the database list them.
    pub const ALL: [Role; 3] = [Role::Superuser, Role::Treasurer, Role::ShopManager];

    /// The name stored in the database and accepted on the command line and in forms.
    pub fn key(self) -> &'static str {
        match self {
            Role::Superuser => "superuser",
            Role::Treasurer => "treasurer",
            Role::ShopManager => "shop_manager",
        }
    }

    /// Case-insensitive; `-` and spaces count as `_`.
    pub fn parse(s: &str) -> Option<Self> {
        let k = s.trim().to_ascii_lowercase().replace(['-', ' '], "_");
        Role::ALL.into_iter().find(|r| r.key() == k)
    }

    pub fn label(self) -> &'static str {
        match self {
            Role::Superuser => "Superuser",
            Role::Treasurer => "Treasurer",
            Role::ShopManager => "Shop manager",
        }
    }

    fn bit(self) -> u8 {
        match self {
            Role::Superuser => 1,
            Role::Treasurer => 2,
            Role::ShopManager => 4,
        }
    }

    fn grants(self, p: Perm) -> bool {
        match self {
            Role::Superuser => true,
            Role::Treasurer => matches!(p, Perm::Orders | Perm::Finance | Perm::Settings),
            Role::ShopManager => matches!(p, Perm::Catalog | Perm::Orders | Perm::Settings),
        }
    }
}

/// What a route or a page section needs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Perm {
    /// Admins, invitations, roles.
    Security,
    /// Catalog items and images.
    Catalog,
    /// The greenery order report and its CSV.
    Orders,
    /// Annual fees, invoicing, QuickBooks, TroopTrack.
    Finance,
    /// The settings page (each section has its own rule: see `admin_catalog`).
    Settings,
}

/// A set of roles.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Roles(u8);

impl Roles {
    pub fn from_slice(roles: &[Role]) -> Self {
        Roles(roles.iter().fold(0, |b, r| b | r.bit()))
    }

    /// Parses a comma-separated list, ignoring blanks and names it does not know.
    pub fn parse(s: &str) -> Self {
        let roles: Vec<Role> = s.split(',').filter_map(Role::parse).collect();
        Self::from_slice(&roles)
    }

    pub fn iter(&self) -> impl Iterator<Item = Role> + '_ {
        Role::ALL.into_iter().filter(|r| self.contains(*r))
    }

    pub fn as_db_str(&self) -> String {
        self.iter().map(Role::key).collect::<Vec<_>>().join(",")
    }

    /// "Superuser, Treasurer", or "No role".
    pub fn describe(&self) -> String {
        if self.is_empty() {
            "No role".into()
        } else {
            self.iter().map(Role::label).collect::<Vec<_>>().join(", ")
        }
    }

    pub fn contains(&self, r: Role) -> bool {
        self.0 & r.bit() != 0
    }

    pub fn is_empty(&self) -> bool {
        self.0 == 0
    }

    pub fn can(&self, p: Perm) -> bool {
        self.iter().any(|r| r.grants(p))
    }

    /// The roles ticked in a form: `role_superuser=1`, `role_treasurer=1`, `role_shop_manager=1`.
    pub fn from_form(fields: &[(String, String)]) -> Self {
        let roles: Vec<Role> = Role::ALL
            .into_iter()
            .filter(|r| fields.iter().any(|(k, v)| *k == format!("role_{}", r.key()) && !v.is_empty()))
            .collect();
        Self::from_slice(&roles)
    }
}

/// Whether `path` is `prefix` itself or something below it (not a look-alike such as
/// `/admin/catalogue` for `/admin/catalog`).
fn under(path: &str, prefix: &str) -> bool {
    path.strip_prefix(prefix).is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
}

/// The permission a path under /admin needs, or `None` when any signed-in admin may use it (and
/// the sign-in, invitation and recovery pages, which work before there is a session). Paths this
/// does not know need [`Perm::Security`], so a new page is superuser-only until it is listed.
pub fn required_perm(path: &str) -> Option<Perm> {
    const OPEN_EXACT: [&str; 5] = ["/admin", "/admin/logout", "/admin/nav.js", "/admin/admin.css", "/admin/webauthn.js"];
    const OPEN_UNDER: [&str; 5] = ["/admin/account", "/admin/login", "/admin/verify", "/admin/invite", "/admin/recover"];
    if OPEN_EXACT.contains(&path) || OPEN_UNDER.iter().any(|p| under(path, p)) {
        return None;
    }
    const RULES: [(&str, Perm); 16] = [
        ("/admin/users", Perm::Security),
        ("/admin/catalog", Perm::Catalog),
        ("/admin/settings", Perm::Settings),
        ("/admin/orders", Perm::Orders),
        ("/admin/export.csv", Perm::Orders),
        ("/admin/annual-fees", Perm::Finance),
        ("/admin/annual-fees.csv", Perm::Finance),
        ("/admin/invoices", Perm::Finance),
        ("/admin/invoices.csv", Perm::Finance),
        ("/admin/scout-matching", Perm::Finance),
        ("/admin/qbo-export", Perm::Finance),
        ("/admin/qbo-customers", Perm::Finance),
        ("/admin/qbo-products", Perm::Finance),
        ("/admin/households", Perm::Finance),
        ("/admin/trooptrack", Perm::Finance),
        ("/admin/members", Perm::Finance),
    ];
    Some(RULES.iter().find(|(p, _)| under(path, p)).map_or(Perm::Security, |(_, perm)| *perm))
}

#[cfg(test)]
mod tests {
    use super::*;
    use Perm::*;
    use Role::*;

    #[test]
    fn roles_round_trip_through_the_database_text() {
        let r = Roles::from_slice(&[ShopManager, Treasurer]);
        assert_eq!(r.as_db_str(), "treasurer,shop_manager");
        assert_eq!(Roles::parse(&r.as_db_str()), r);
        assert_eq!(Roles::parse(" Superuser , shop-manager,bogus,"), Roles::from_slice(&[Superuser, ShopManager]));
        assert!(Roles::parse("").is_empty() && Roles::default().as_db_str().is_empty());
        assert!(r.contains(Treasurer) && !r.contains(Superuser));
        assert_eq!(Role::parse("shop_manager"), Some(ShopManager));
        assert_eq!(Role::parse("root"), None);
        assert_eq!(Treasurer.label(), "Treasurer");
    }

    #[test]
    fn what_each_role_may_do() {
        let can = |roles: &[Role]| {
            let r = Roles::from_slice(roles);
            [Security, Catalog, Orders, Finance, Settings].map(|p| r.can(p))
        };
        //                                 Security Catalog Orders Finance Settings
        assert_eq!(can(&[Superuser]), [true, true, true, true, true]);
        assert_eq!(can(&[ShopManager]), [false, true, true, false, true]);
        assert_eq!(can(&[Treasurer]), [false, false, true, true, true]);
        assert_eq!(can(&[ShopManager, Treasurer]), [false, true, true, true, true]);
        assert_eq!(can(&[]), [false, false, false, false, false]);
    }

    #[test]
    fn every_admin_path_maps_to_its_permission() {
        for (path, want) in [
            ("/admin/users", Some(Security)),
            ("/admin/users/invite", Some(Security)),
            ("/admin/users/7/roles", Some(Security)),
            ("/admin/users/invitations/3/revoke", Some(Security)),
            ("/admin/catalog", Some(Catalog)),
            ("/admin/catalog/item/w2/delete", Some(Catalog)),
            ("/admin/catalog/items.csv", Some(Catalog)),
            ("/admin/settings", Some(Settings)),
            ("/admin/orders", Some(Orders)),
            ("/admin/export.csv", Some(Orders)),
            ("/admin/annual-fees", Some(Finance)),
            ("/admin/annual-fees.csv", Some(Finance)),
            ("/admin/invoices", Some(Finance)),
            ("/admin/invoices.csv", Some(Finance)),
            ("/admin/scout-matching", Some(Finance)),
            ("/admin/qbo-export", Some(Finance)),
            ("/admin/qbo-export/file/1/2", Some(Finance)),
            ("/admin/qbo-customers", Some(Finance)),
            ("/admin/qbo-products", Some(Finance)),
            ("/admin/households", Some(Finance)),
            ("/admin/households/link", Some(Finance)),
            ("/admin/trooptrack", Some(Finance)),
            ("/admin/trooptrack/forget", Some(Finance)),
            ("/admin/members", Some(Finance)),
            // Open to every signed-in admin (or to nobody signed in yet).
            ("/admin", None),
            ("/admin/account", None),
            ("/admin/account/passkeys/start", None),
            ("/admin/account/recovery-codes", None),
            ("/admin/logout", None),
            ("/admin/login/start", None),
            ("/admin/verify/start", None),
            ("/admin/invite/abc", None),
            ("/admin/recover", None),
            ("/admin/nav.js", None),
            ("/admin/admin.css", None),
            ("/admin/webauthn.js", None),
        ] {
            assert_eq!(required_perm(path), want, "{path}");
        }
        // Unknown admin paths are not silently open.
        assert_eq!(required_perm("/admin/something-new"), Some(Security));
        // Look-alikes do not borrow a prefix.
        assert_eq!(required_perm("/admin/catalogue"), Some(Security));
    }
}
