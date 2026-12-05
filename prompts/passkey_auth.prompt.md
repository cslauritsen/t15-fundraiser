# Passkey Sign-in for /admin — Implementation Plan

Replace the Google OIDC login on `/admin` with WebAuthn passkeys. Admins are invited by other
admins, enroll a passkey from a single-use invitation link, and receive recovery codes. Admin
accounts, passkeys, invitations, recovery codes and sessions all live in the SQLite database.

Read `prompts/SPEC.md` and the module comment at the top of `backend/src/admin.rs` first. The
admin pages are server-rendered HTML from `admin.rs` (not the Leptos SPA), and that stays true.

## 1. Decisions already made

| Topic | Decision |
|---|---|
| Cutover | One release removes OIDC completely. No transition period. |
| Invitation delivery | The app sends no email. The invite form creates the invitation and shows a link for the admin to copy and send themselves. |
| First admin | A CLI command, `t15-fundraiser invite-admin <email>`, prints an invitation link. It is also the break-glass path. |
| Roles | All admins are equal. Any admin can invite, revoke invitations, and disable or re-enable other admins. |
| Removing admins | Disable only. Admin rows are never deleted, so the audit trail stays intact. |
| Invitation lifetime | One global setting, `INVITE_TTL_HOURS` (default 72). No per-invitation override. |
| Sessions | They do not expire on a timer. They end by sign-out, revocation, or the admin being disabled. |
| Step-up | Sensitive account actions require a passkey check within the last 10 minutes (§7). |
| Leftover `admins` in catalog.yaml | Startup fails with an error that says what to do. |

## 2. Scope

**Build this:**
- Schema migration V7 with the tables in §4.
- Passkey sign-in at `/admin` (one button, no email field).
- Invitation creation, listing and revocation at `/admin/users`; enabling and disabling admins.
- Invitation acceptance: enroll a passkey, then show recovery codes once.
- Recovery-code sign-in.
- `/admin/account`: add, rename and remove passkeys; regenerate recovery codes; list and revoke
  sessions.
- `invite-admin` CLI command.
- Removal of OIDC: the `openidconnect` dependency, `OIDC_CLIENT_ID` / `OIDC_CLIENT_SECRET`,
  `/admin/callback`, `AdminOidc`, the encrypted cookie key, and the catalog `admins` list.
- Tests and documentation updates.

**Out of scope:**
- Sending email from the app.
- Roles or per-page permissions.
- Changing an admin's email address.
- Passwords, TOTP, or any second sign-in method besides recovery codes.
- Attestation checks or restricting which authenticators may be used.
- A stored audit-log table. Auth events go to the existing `tracing` logs.

## 3. Configuration

| Variable | Meaning |
|---|---|
| `BASE_URL` | Already required. Its host becomes the WebAuthn relying-party ID and the whole value is the expected origin. |
| `INVITE_TTL_HOURS` | Optional, default `72`. Reject values outside 1 to 720 at startup. |

Remove `oidc_client_id` and `oidc_client_secret` from `Config`. If `OIDC_CLIENT_ID` or
`OIDC_CLIENT_SECRET` is still set, log one warning that it is no longer used; do not fail.

Two consequences of deriving the relying-party ID from `BASE_URL`:

- Passkeys are bound to the domain. Sandbox and live have separate passkeys, and changing the
  live domain later invalidates every passkey (recover with `invite-admin`).
- WebAuthn rejects IP addresses. Local development must use `http://localhost:3000`, not
  `http://127.0.0.1:3000`. Update `.env.example` and the README. Startup should fail with a clear
  message when the `BASE_URL` host is an IP address, and when it is not `https` and not
  `localhost`.

Trunk does not proxy `/admin` today. Add a `[[proxy]]` entry for `http://127.0.0.1:8080/admin`
to `frontend/Trunk.toml` so the admin pages are served from the same origin as `BASE_URL` in
development.

**catalog.yaml.** Delete the `admins` key from the repository's `catalog.yaml` in this change.
In `catalog.rs`, keep recognising the key only to reject it: if it is present (even empty),
loading fails with:

> catalog.yaml: `admins` is no longer supported. Admins now sign in with passkeys and are managed
> at /admin/users. Remove the `admins:` key. To create the first admin, run
> `t15-fundraiser invite-admin <email>`.

Remove `Catalog::is_admin` and its tests; add a test for the error.

## 4. Schema (migration V7)

Timestamps use the same text format as the rest of `db.rs` (`db::ts`). Tokens and codes are
never stored; only their SHA-256 hex digest is (the `sha2` crate is already a dependency). They
are random and high-entropy, so a plain hash is enough.

```sql
CREATE TABLE admin_users (
    id            INTEGER PRIMARY KEY,
    webauthn_id   TEXT NOT NULL UNIQUE,     -- UUID used as the WebAuthn user handle
    email         TEXT NOT NULL UNIQUE,     -- lowercased; the audit identity; never changes
    display_name  TEXT NOT NULL,
    created_at    TEXT NOT NULL,
    disabled_at   TEXT,
    disabled_by   TEXT
);

CREATE TABLE admin_passkeys (
    id             INTEGER PRIMARY KEY,
    user_id        INTEGER NOT NULL REFERENCES admin_users(id),
    credential_id  TEXT NOT NULL UNIQUE,    -- base64url
    passkey_json   TEXT NOT NULL,           -- the serialized webauthn-rs Passkey
    nickname       TEXT NOT NULL,
    created_at     TEXT NOT NULL,
    last_used_at   TEXT
);

CREATE TABLE admin_recovery_codes (
    id          INTEGER PRIMARY KEY,
    user_id     INTEGER NOT NULL REFERENCES admin_users(id),
    code_hash   TEXT NOT NULL UNIQUE,
    created_at  TEXT NOT NULL,
    used_at     TEXT
);

CREATE TABLE admin_invitations (
    id            INTEGER PRIMARY KEY,
    token_hash    TEXT NOT NULL UNIQUE,
    email         TEXT NOT NULL,            -- lowercased
    display_name  TEXT NOT NULL,
    created_by    TEXT NOT NULL,            -- inviter's email, or 'cli'
    created_at    TEXT NOT NULL,
    expires_at    TEXT NOT NULL,
    used_at       TEXT,
    revoked_at    TEXT,
    revoked_by    TEXT
);

CREATE TABLE admin_sessions (
    id                INTEGER PRIMARY KEY,
    token_hash        TEXT NOT NULL UNIQUE,
    user_id           INTEGER NOT NULL REFERENCES admin_users(id),
    created_at        TEXT NOT NULL,
    last_seen_at      TEXT NOT NULL,
    last_verified_at  TEXT NOT NULL,        -- last passkey or recovery-code check (step-up)
    signed_in_with    TEXT NOT NULL,        -- 'passkey' | 'recovery_code' | 'invitation'
    user_agent        TEXT NOT NULL,
    revoked_at        TEXT
);

CREATE TABLE admin_webauthn_challenges (
    id          TEXT PRIMARY KEY,           -- random; carried in a short-lived cookie
    kind        TEXT NOT NULL,              -- 'register' | 'authenticate'
    user_id     INTEGER,                    -- set when adding a passkey or stepping up
    invitation_id INTEGER,                  -- set when enrolling from an invitation
    state_json  TEXT NOT NULL,              -- serialized webauthn-rs ceremony state
    expires_at  TEXT NOT NULL               -- created + 5 minutes
);
```

```sql
CREATE TABLE admin_recovery_failures (
    id         INTEGER PRIMARY KEY,
    email      TEXT NOT NULL,               -- lowercased, as typed; may not be a real admin
    failed_at  TEXT NOT NULL
);
CREATE INDEX admin_recovery_failures_email ON admin_recovery_failures(email, failed_at);
```

Rows older than the 15-minute window are deleted in the same cleanup as expired challenges.

Add a migration test in the style of the existing ones (a V6 database with data migrates to V7).
Existing `synced_by`, `linked_by`, `recorded_by` and similar columns keep holding the admin's
email and need no change.

Expired challenges and long-dead invitations are deleted opportunistically whenever a new
challenge is created; no background job.

## 5. Dependencies

- Add `webauthn-rs` (current 0.5.x) with `danger-allow-state-serialisation` (ceremony state is
  stored in SQLite between the two requests) and `conditional-ui` (discoverable-credential
  sign-in).
- Add `getrandom` or `rand` for tokens and recovery codes if neither is already a direct
  dependency.
- Remove `openidconnect`. Change `axum-extra`'s feature from `cookie-private` to `cookie`.
  Remove `cookie_key` and `admin_oidc` from `AppState`.

**Check before committing to the crate:** `webauthn-rs` links OpenSSL, while this project
otherwise uses rustls. Confirm that the Docker build stage (`cargo-chef` on bookworm) compiles
it, that the `debian:bookworm-slim` runtime image has `libssl3` (install it explicitly in the
Dockerfile instead of relying on `ca-certificates` to pull it in), and that
`build-linux-amd64.sh` and the release workflow still pass.

If OpenSSL turns out to be a problem, the fallback is `passki`, a pure-Rust WebAuthn library
covering the same ceremony layer. It is young (0.3) and has not been evaluated for this project,
so read its code and tests before adopting it. Keep all library calls inside
`auth/ceremony.rs` (§5.1) so that swapping libraries touches one file.

**Check against the crate docs:** sign-in without an email field needs discoverable
credentials. Confirm that the registration options request one (`residentKey: required`); if
`start_passkey_registration` does not, set it on the options before sending them to the browser.

### 5.1 Module layout

The auth code is a module directory in the backend, not a separate crate and not more code in
`admin.rs` (already about 1,900 lines):

```
backend/src/auth/
    mod.rs        routes(), the signed-in-admin extractor, shared types
    ceremony.rs   the only file that calls the WebAuthn library
    store.rs      database functions for the admin_* tables
    session.rs    session cookie, lookup, step-up
    invite.rs     invitation and recovery-code handlers and token/code generation
    pages.rs      HTML for sign-in, invitation, account and users pages
    webauthn.js   served at /admin/webauthn.js via include_str!
```

Keep the interface to the rest of the backend narrow: `auth::routes()`, the extractor that
yields the signed-in admin (id and email), and the CLI entry point for `invite-admin`. The
report handlers in `admin.rs` use only the extractor. The V7 schema constant stays in `db.rs`
with the other migrations; the page helpers and `ADMIN_STYLE` that both modules need become
`pub(crate)`.

With that boundary, moving the module into a workspace crate later is mostly moving files. Do
that only when a second application needs it.

## 6. Flows

All POST endpoints keep the existing `foreign_origin` check. Every page in this section is sent
with `Cache-Control: no-store` and `Referrer-Policy: same-origin` (not `no-referrer`: Chromium then sends `Origin: null` on same-site form posts, which the foreign-origin check refuses; found in the browser check).

The browser side is one small script served at `/admin/webauthn.js`. It uses
`PublicKeyCredential.parseCreationOptionsFromJSON`, `parseRequestOptionsFromJSON` and
`credential.toJSON()`, and shows a plain message when the browser has no WebAuthn support.

### 6.1 Sign in with a passkey

1. `GET /admin` when signed out shows a sign-in page: a "Sign in with passkey" button and a
   "Use a recovery code" link. (Signed in, it shows today's admin home.)
2. `POST /admin/login/start` begins a discoverable authentication, stores the state in
   `admin_webauthn_challenges`, sets the challenge-id cookie, and returns the options as JSON.
3. `POST /admin/login/finish` loads and deletes the challenge, identifies the user from the
   credential's user handle, and verifies the assertion against that user's passkeys. It refuses
   disabled users. On success it updates the stored passkey (counter, `last_used_at`), creates a
   session, and returns the redirect target.

Failures all return the same message ("Sign-in failed") and log the reason.

### 6.2 Invite

1. `/admin/users` has a form with email and display name. Email is validated with the existing
   helper in `shared/src/validate.rs` and lowercased.
2. `POST /admin/users/invite` (step-up required) creates an invitation with a 256-bit random
   token and `expires_at = now + INVITE_TTL_HOURS`. Any earlier unused invitation for the same
   email is revoked.
3. The response page shows the link `{BASE_URL}/admin/invite/{token}` exactly once, with a copy
   button, the email it was created for, and when it expires. The token cannot be shown again;
   a lost link means creating a new invitation.
4. The page lists pending invitations (email, created by, expires) with a revoke button, and
   recent used, expired and revoked ones.

Inviting an email that already belongs to an active admin is allowed and is how a locked-out
admin recovers: accepting it replaces that admin's passkeys, recovery codes and sessions (§6.3).
The form says so before submitting. Inviting a disabled admin's email is refused with "re-enable
this admin first".

### 6.3 Accept an invitation

1. `GET /admin/invite/{token}` only displays. It must not consume the invitation, because link
   scanners and chat previews fetch URLs. Valid: show the email and a "Create passkey" button
   with an optional nickname field. Unknown, used, expired or revoked: one generic "This
   invitation is no longer valid" page.
2. `POST /admin/invite/{token}/start` re-checks the invitation and begins passkey registration
   for that email (reusing the existing `webauthn_id` when the email already has an account).
3. `POST /admin/invite/{token}/finish` does the following in one transaction:
   - marks the invitation used with `UPDATE ... WHERE used_at IS NULL AND revoked_at IS NULL`
     and aborts if no row changed (two tabs cannot both succeed);
   - creates the admin, or for an existing admin deletes their passkeys and recovery codes and
     revokes their sessions;
   - stores the passkey and ten new recovery codes;
   - creates a session.
4. The response shows the recovery codes once (§6.4).

### 6.4 Recovery codes

- Ten codes per admin, each 80 random bits shown as four groups of four base32 characters.
- Shown once, after enrollment and after regeneration, with copy and download-as-text buttons
  and an "I have saved these" link onward. The page explains that each code works once.
- `GET /admin/recover` asks for email and one code. `POST /admin/recover` normalizes the code
  (case, spaces, dashes), looks up the hash for that email, marks it used, and creates a session
  with `signed_in_with = 'recovery_code'`. It then redirects to `/admin/account` with a notice
  to add a new passkey and how many codes remain.
- Unknown email, wrong code, used code and disabled admin all give the same error.
- `POST /admin/account/recovery-codes` (step-up required) replaces all of the admin's codes.
- `/admin/account` shows how many unused codes remain and warns at two or fewer.

### 6.5 Manage passkeys and sessions (`/admin/account`)

- List passkeys: nickname, created, last used.
- Add a passkey (step-up required): start and finish endpoints as in §6.3, excluding the
  admin's existing credentials so the same authenticator is not registered twice.
- Rename a passkey.
- Remove a passkey (step-up required). Removing the last one is refused.
- List the admin's sessions: created, last seen, browser, how they signed in, with the current
  one marked. Revoke one, or "sign out everywhere else".

### 6.6 Manage admins (`/admin/users`)

- List admins: name, email, created, passkey count, last sign-in, enabled or disabled.
- Disable (step-up required): sets `disabled_at` and `disabled_by` and revokes that admin's
  sessions. An admin cannot disable themselves, which guarantees one active admin always
  remains.
- Re-enable (step-up required): clears the disabled fields. Passkeys and codes are untouched.

### 6.7 CLI

`t15-fundraiser invite-admin <email> [--name "Display Name"]`

- Needs only `BASE_URL`, `DATABASE_PATH` and `INVITE_TTL_HOURS`; it must not require the Stripe
  variables (follow `export`, which opens the database directly).
- Creates an invitation with `created_by = 'cli'` and prints the link and its expiry.
- If the email belongs to a disabled admin it re-enables them and says so, since this is the
  break-glass path.
- Add it to `USAGE`.

## 7. Sessions and step-up

- The cookie `admin_session` holds a 256-bit random token; the database stores its hash. Keep
  `Path=/admin`, `HttpOnly`, `SameSite=Lax`, and `Secure` when `BASE_URL` is https.
- No server-side expiry. Browsers cap cookie lifetime at about 400 days, so set `Max-Age` to 400
  days and reissue the cookie when `last_seen_at` is updated. Update `last_seen_at` at most once
  an hour per session to avoid a write on every request.
- Because sessions are now database rows, they survive restarts. (Today the cookie key is
  regenerated at startup, so every deploy signs everyone out.)
- Replace `current_admin(&st, &jar) -> Option<String>` with an async lookup returning the
  admin's id and email, valid only when the session is not revoked and the admin is not
  disabled. An axum extractor that redirects to `/admin` when absent would remove the repeated
  `let Some(email) = ... else` blocks at the roughly twenty call sites; the handlers keep using
  the email for logging and the `*_by` columns.
- `GET /admin/logout` becomes `POST /admin/logout` and revokes the session row as well as
  clearing the cookie.
- **Step-up.** Actions marked "step-up required" need `last_verified_at` within 10 minutes.
  Otherwise the server answers that verification is needed, the page runs a passkey assertion
  (`/admin/verify/start` and `/finish`, which must resolve to the signed-in admin), updates
  `last_verified_at`, and retries the action. Signing in or accepting an invitation sets
  `last_verified_at`, so nothing extra is asked right after sign-in. A recovery-code sign-in also
  sets it, because adding a new passkey is the reason for that sign-in.

## 8. Abuse limits

- Add a second `RateLimiter` for the unauthenticated auth endpoints (login start and finish,
  recover, invitation start and finish), keyed by `client_key`: 10 requests per minute per
  address.
- Recovery attempts are also limited per email: 5 failures in 15 minutes, after which that
  email gets the generic error until the window passes. Failures are counted in the database
  (`admin_recovery_failures`), not in memory, so the limit holds across restarts and across
  instances sharing the database.
- Nothing that sign-in correctness or lockout depends on is kept in process memory: challenge
  state, sessions and recovery failures are all rows. The per-address limiter is the existing
  in-memory `RateLimiter` and is best-effort only; with more than one instance each would allow
  its own budget.
- Invitation tokens and session tokens are compared by hash lookup, never by string comparison.

## 9. Logging

Log with `tracing`, using the admin's email as today: sign-in success and failure, invitation
created, revoked and accepted, passkey added, renamed and removed, recovery code used, codes
regenerated, session revoked, admin disabled and re-enabled. Never log tokens, codes, or
credential material.

## 10. Tests

- `db.rs`: V6 to V7 migration; invitation single-use under two concurrent accepts; expiry and
  revocation; recovery code used once; disabling revokes sessions.
- `backend/tests/api.rs`: replace `admin_cookie` with a helper that inserts an admin and a
  session row and returns the cookie. Replace the three OIDC tests (redirect to Google, bogus
  cookie, logout) with their passkey equivalents. Add: signed-out routes redirect; a revoked
  session and a disabled admin are signed out; invite form creates a link; an invitation page
  for an expired, used or revoked token shows the generic page; `GET` on an invitation does not
  consume it; recovery sign-in succeeds once and fails on reuse; the uniform error for unknown
  email; step-up refuses a stale session; an admin cannot disable themselves; the last passkey
  cannot be removed; foreign-origin POSTs are refused on the new endpoints.
- `catalog.rs`: a catalog with `admins` fails to load with the message in §3.
- `config.rs`: `INVITE_TTL_HOURS` bounds; IP-address and non-https `BASE_URL` rejection.
- **Ceremonies end to end.** Try `webauthn-authenticator-rs` with its `softpasskey` feature as a
  dev-dependency to drive register and authenticate in a test. If it does not build cleanly
  here, cover the ceremony with a Playwright script using Chromium's virtual authenticator and
  record that in the README.

## 11. Documentation

- `README.md`: replace "Admin CSV export (web)" setup (Google client, redirect URI, `admins`
  list) with passkey setup: `invite-admin`, inviting others, recovery codes, what to do when
  locked out. Update the dev section for `localhost` and the `/admin` proxy.
- `.env.example`: remove the OIDC block, add `INVITE_TTL_HOURS`, change `BASE_URL` to
  `http://localhost:3000`.
- `prompts/SPEC.md`: its non-goal "User accounts, logins, or an admin UI" is out of date; note
  that admin sign-in is described here.
- `catalog.yaml`: remove the `admins` block and its comment.
- Module comment at the top of `admin.rs`.

## 12. Alternatives considered

- **An existing auth crate.** None found covers invitations, recovery codes and admin
  management. `oauth2-passkey-axum` is the closest (passkeys, sessions, SQLite, ready-made
  pages) but is built around self-registration and Google sign-in and brings its own tables and
  pages. `alibi`, `yauth` and `rustauth-passkey` are broad, young frameworks. A library is used
  for the WebAuthn ceremony only; the rest is a few tables and forms specific to this app.
- **Pocket ID.** A self-hosted, passkey-only OIDC provider with user management and one-time
  setup links. The existing OIDC code could point at it with the issuer made configurable.
  Rejected because it is a second service to run, back up and expose, and its state would not
  live in this app's database; it remains the option if writing the least code becomes the
  priority.
- **A separate crate.** Rejected for now: one consumer, a single migration chain in `db.rs`, and
  shared page styling. See §5.1.

## 13. Suggested order of work

1. Add `webauthn-rs`, confirm the Docker image builds and runs (§5), and confirm discoverable
   registration. If OpenSSL is the problem, evaluate `passki`; otherwise stop and reassess.
2. Migration V7 and the `db.rs` functions with their tests.
3. Create `backend/src/auth/` (§5.1). Sessions: the new cookie, the lookup or extractor, logout. Switch every admin handler over
   and move the test helper. OIDC still compiles but is unreachable at this point.
4. Sign-in ceremony and `/admin/webauthn.js`.
5. Invitations: CLI, form, acceptance, recovery-code display.
6. Recovery sign-in.
7. `/admin/account` and `/admin/users`, with step-up.
8. Delete OIDC, the cookie key, and the catalog `admins` list; add the startup errors.
9. Rate limits, logging, documentation.

## 14. Live rollout

1. Deploy to the sandbox first and enroll there (sandbox passkeys are separate from live).
2. Remove `admins` from the live `catalog.yaml` (it is baked into the image, so this ships with
   the release) and drop the OIDC variables from `~/secrets/greenery-live.env`.
3. Deploy live. From this moment nobody can sign in to `/admin` until step 4; the shop and
   payments are unaffected.
4. `docker exec <container> t15-fundraiser invite-admin <your email>`, open the link, create a
   passkey, save the recovery codes.
5. Invite the other admins from `/admin/users` and send each their link.
6. Delete the Google OAuth client in the Google Cloud console.
7. Back up the database as usual; it now holds the passkeys, so a restore from before an
   enrollment loses that enrollment.

## 15. Implementation notes

Deviations from the plan above that the implementation made on purpose. Everything else follows
the plan.

- **Challenge ids travel in the JSON body, not a cookie.** Every `start` endpoint answers
  `{"challenge_id", "options"}` and every `finish` takes `{"challenge_id", "response"}`
  (`webauthn.js` carries the id). The `admin_webauthn_challenges.id` comment in §4 about a cookie
  is therefore stale. A challenge is a single-use row bound to its `kind`, and for step-up to the
  signed-in user; invitation enrollment binds it to the invitation.
- **Ceremony options.** The library's `mediation: "conditional"` is dropped from sign-in options
  because sign-in is a button, not an autofill field. Registration requires a resident key.
- **Recovery codes are shown by returning HTML.** The invitation `finish` endpoint answers
  `{"html": ...}` with the code page, and sets the session cookie in the same response, so the
  codes are rendered once and never re-fetchable.
- **Step-up is a page, not a retry.** A stale session gets a 403 "Confirm it's you" page
  (`sign_in::step_up_required_response`); its script runs `/admin/verify/start` and `/finish`
  and sends the admin back to `/admin`, where they repeat the action. The failed request is not
  replayed. Forms that need it carry `data-step-up`.
- **Revoking an invitation also needs step-up.** The plan marks only creating one; revoking is
  gated too, because it is cheap to confirm and it stops a stolen session from cancelling
  invitations.
- **Adding a passkey checks step-up on `start` only.** `finish` is tied to that `start` through
  its challenge (5 minute life, inside the 10 minute window).
- **Extractor and cookie reissue.** `auth::AdminSession` is the extractor (it redirects to
  `/admin`); `Option<AdminSession>` is used where a page also renders signed out (`/admin`,
  logout). Because an extractor cannot set headers, the extractor leaves the refreshed cookie in a
  request extension and the `auth::reissue_session_cookie` middleware attaches it.
- **Module layout.** `invite/` is a directory (`mod.rs` for invitations and the CLI function,
  `recovery.rs` for recovery codes and `/admin/recover`). There is no `pages.rs`: the page shell
  stays in `admin.rs` as `pub(crate)`, and each handler file builds its own HTML.
- **`invite-admin` re-enables a disabled admin when it creates the invitation**, not when the
  invitation is accepted. Inviting through the web form refuses disabled admins.
- **Invitation status codes.** An unusable invitation page answers `410 Gone` with the generic
  text; `start` and `finish` answer 410 with a JSON message.
- **Recovery rate limit.** Once an email has 5 failures in 15 minutes, further attempts are
  refused without being recorded, so recovery resumes when the oldest of those failures is 15
  minutes old. A successful sign-in does not clear earlier failures. The per-address limiter is
  one shared `auth_limiter` (10 per minute) across login start/finish, recovery and the
  invitation start/finish endpoints; the step-up endpoints need a session and are not limited.
- **V7 includes `admin_recovery_failures`** (with the index) in the same migration as the other
  tables, and cleanup of old failures, expired challenges and invitations older than 30 days runs
  whenever a challenge is created.
- **Logout** redirects to `/` rather than `/admin` (some password managers would sign straight
  back in), and works without a valid session (it only clears the cookie).
- **Display names** are limited to 80 characters; the CLI defaults the name to the part of the
  email before the `@`.
- **Startup.** `serve` validates `BASE_URL` for passkeys first, before loading the catalog or
  opening the database; `check-catalog`, `export` and `export-annual-fees` do not need it.
- **Ceremony tests** use `webauthn-authenticator-rs` (`softpasskey`) as a dev-dependency; no
  Playwright script was needed. Real-browser behaviour is untested in CI.
