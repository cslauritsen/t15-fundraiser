# Troop 15 Greenery Fundraiser

Single-binary Rust site: Leptos (CSR) order form + Axum API + SQLite + Stripe Checkout.
See `prompts/SPEC.md` for the full design.

```
shared/     API types + validation used by both sides
backend/    Axum server, SQLite, Stripe client, webhook, CSV export
frontend/   Leptos SPA (built with trunk)
catalog.yaml, static/images/   the starting catalog (seeds an empty database) and the photos
```

## Set up

    cargo install trunk                       # once
    cp .env.example .env                      # fill in test-mode Stripe keys
    ./target/debug/t15-fundraiser check-catalog   # validate catalog.yaml + images (the seed)

## Develop

    # terminal 1: API + static images on :8080
    cargo run -p t15-fundraiser
    # terminal 2: SPA on :3000, proxying /api, /images and /admin to :8080
    cd frontend && trunk serve
    # terminal 3: forward Stripe webhooks (prints the whsec_ secret for .env)
    stripe listen --forward-to localhost:8080/api/stripe/webhook \
      --events checkout.session.completed,checkout.session.async_payment_succeeded,checkout.session.expired

The server loads `.env` itself at startup (searching the current directory and its parents), so
don't `source` it. Variables already set in your shell take precedence over `.env`, so an old
exported `STRIPE_SECRET_KEY` will silently win; `unset` it if Stripe returns 401. Restart the
server after editing `.env`.

Test card: `4242 4242 4242 4242`, any future date and CVC.

Open the site as **http://localhost:3000** (the default `BASE_URL` in `.env.example`), not
`127.0.0.1`: passkeys are bound to the host name in `BASE_URL`, WebAuthn rejects IP addresses, and
the server refuses to start with one. `/admin` works through the :3000 proxy for the same reason
(it must be the origin `BASE_URL` names). Create your admin with
`cargo run -p t15-fundraiser -- invite-admin you@example.org` and open the printed link.

## Production

    cd frontend && trunk build --release      # -> frontend/dist
    cargo build --release                     # -> target/release/t15-fundraiser

Run the binary with the env vars from `.env.example` behind HTTPS, and add a webhook endpoint in
the Stripe dashboard for `{BASE_URL}/api/stripe/webhook` with events `checkout.session.completed`,
`checkout.session.async_payment_succeeded` and `checkout.session.expired`.
Back up `DATABASE_PATH` (e.g. `sqlite3 data/fundraiser.db ".backup backup.db"`).

### Docker

    docker build -t t15-fundraiser --build-arg GIT_DESCRIBE=$(git describe --always --dirty --tags) .
    docker run -d --name t15 -p 8080:8080 -v t15-data:/data --env-file .env \
      -e BASE_URL=https://example.org t15-fundraiser

The image bundles the binary, the SPA, `catalog.yaml` (the seed for an empty database) and `static/`; paths and `BIND_ADDR` are
preset, so only `BASE_URL` and the Stripe keys are required. `BASE_URL` must be an https hostname
(passkeys; see "Admin sign-in" below). The SQLite database lives on the `/data` volume. Other
commands: `docker exec t15 t15-fundraiser export`. Put HTTPS in front (and set `TRUST_PROXY=1`).
The runtime image needs `libssl3` (installed in the Dockerfile) because the passkey library links
OpenSSL.

### Go live

Live runs from `docker-compose.live.yml` (project `t15-fundraiser-live`, port 8081, named volume
`t15-live-data`), separate from the sandbox in `docker-compose.yml`.

1. Stripe: finish account verification, add the payout bank account, and pick a payout schedule.
2. Stripe (live mode): add a webhook endpoint `https://troop15.org/api/stripe/webhook` for
   `checkout.session.completed`, `checkout.session.async_payment_succeeded` and
   `checkout.session.expired`; copy its `whsec_`.
3. Create `~/secrets/greenery-live.env` (never commit it):

        STRIPE_SECRET_KEY=sk_live_...
        STRIPE_WEBHOOK_SECRET=whsec_...   # the live endpoint's, not the sandbox one

   `BASE_URL`, `TRUST_PROXY` and the data path are set in the compose file. There are no
   Google/OIDC settings any more; delete `OIDC_CLIENT_ID` / `OIDC_CLIENT_SECRET` if an older file
   still has them (the server logs one warning while they are set).
4. Point the reverse proxy for `troop15.org` (HTTPS) at port 8081.
5. `GIT_DESCRIBE=$(git describe --always --dirty --tags) docker compose -f docker-compose.live.yml up -d --build`
   (tags the image `t15-fundraiser:<version>`; to roll back, rerun `up -d` without `--build` with
   `GIT_DESCRIBE` set to the earlier version, listed by `docker images t15-fundraiser`)
6. First admin: `docker exec <container> t15-fundraiser invite-admin <your email>`, open the printed
   link, create a passkey and save the recovery codes. Until you do, nobody can sign in to
   `/admin`; the shop and payments are unaffected. (Passkeys are per domain, so enroll on live
   separately from the sandbox.) Then invite the other admins from `/admin/users`.
7. Smoke test: buy one small item with a real card, confirm the webhook delivery succeeded in the
   Stripe dashboard and the order appears in `t15-fundraiser export`, then refund it.
8. Reconcile: match each Stripe payout to a deposit in the troop account, using Stripe's payout
   report and the export CSV.

When moving from the old Google sign-in: remove the `admins:` list from `catalog.yaml` (the server
refuses to start while it is there) and delete the Google OAuth client in the Google Cloud console
once the new admins are enrolled. The database now holds the passkeys, so back it up as usual; a
restore from before an enrollment loses that enrollment.

## Commands

    t15-fundraiser [serve]       run the server
    t15-fundraiser export        paid + needs_review orders as CSV on stdout
    t15-fundraiser export-annual-fees [--year 2026-2027]
                                 annual camping fee payments (one row per scout) as CSV on stdout
    t15-fundraiser check-catalog validate catalog.yaml (incl. the annual_fee block), list items;
                                 the file only seeds an empty database (see "Catalog" below)
    t15-fundraiser invite-admin <email> [--name "Display Name"] [--role R]...
                                 print a single-use link that lets that person create a passkey
                                 and become an admin; a superuser unless --role says otherwise
                                 (see "Admin sign-in (passkeys)" and "Admin roles" below)
    t15-fundraiser set-roles <email> <role>...
                                 replace an existing admin's roles (superuser, treasurer,
                                 shop_manager), e.g. for admins who predate roles

## Admin sign-in (passkeys)

`/admin` (bookmark it; it isn't linked from the site) holds the reports and the CSV export
(`GET /admin/export.csv`, the same data as `t15-fundraiser export`). Admins sign in with
**passkeys** (WebAuthn: fingerprint, face, screen lock or a security key; no passwords) and are
stored in the database along with their passkeys, recovery codes and sessions. The app sends no
email. The full design is in `prompts/passkey_auth.prompt.md`.

**First admin.** Run the command where the database lives, for example
`docker exec <container> t15-fundraiser invite-admin you@example.org --name "Your Name"`. It needs
only `BASE_URL`, `DATABASE_PATH` and optionally `INVITE_TTL_HOURS`, not the Stripe settings. Open
the printed link, create a passkey, and save the ten recovery codes shown on the next page.

**Inviting others.** A superuser opens `/admin/users`, enters an email and a name, ticks at least
one role (see "Admin roles" below), and copies the link shown. The link is shown once (only a hash is stored), works once, and expires after
`INVITE_TTL_HOURS` (default 72, 1 to 720). Send it yourself. The invitee opens it, creates a
passkey and gets their own recovery codes; opening the link does not use it up, only creating the
passkey does. Revoke a pending invitation from the same page.

**Recovery codes.** Each admin gets ten single-use codes, shown once after enrolling and after
regenerating them on `/admin/account` (regenerating replaces the whole set). If you lose your
passkey, go to `/admin/recover`, enter your email and one code; that signs you in once, and you
should add a new passkey on `/admin/account` right away. `/admin/account` warns when two or fewer
codes remain. Five wrong attempts for an email in 15 minutes pause recovery for it.

**Your account** (`/admin/account`): add, rename and remove passkeys (the last one cannot be
removed), regenerate recovery codes, and see your sessions (browser, when, how you signed in) with
revoke buttons and "sign out everywhere else". Sessions do not expire by time: they last until you
sign out (a POST button on `/admin`), revoke them, or an admin disables you.

**Step-up.** Inviting, disabling or re-enabling an admin, changing an admin's roles, revoking an invitation, adding or
removing a passkey and regenerating recovery codes need a passkey check within the last 10
minutes. Signing in counts; otherwise the page asks you to confirm with your passkey and you
repeat the action.

**Disabling admins.** `/admin/users` can disable and re-enable admins (never delete them, so the
history of who did what stays intact). Disabling ends their sessions at once and blocks passkey
and recovery-code sign-in; re-enabling brings back their passkeys and codes. You cannot disable
yourself, so one active admin always remains.

**Locked out.** Ask a superuser to invite your email again from `/admin/users`: accepting that
invitation replaces your passkeys and recovery codes and signs you out everywhere (the form says
so), and gives you the roles ticked on the new invitation. If no superuser can get in, use the
CLI: `invite-admin <email>` prints a link (for a superuser, unless `--role` says otherwise), and
for a disabled admin it also re-enables them.

## Admin roles

Every admin holds zero or more roles, and may do what any of their roles allows:

| Role | Pages |
|---|---|
| **Superuser** | everything, including `/admin/users` (admins, invitations, roles) |
| **Treasurer** | annual fees, campout invoices, scout matching, QuickBooks export/customers/products, households, TroopTrack sync and members; the annual fee and QuickBooks sections of `/admin/settings`; greenery orders and their CSV |
| **Shop manager** | `/admin/catalog` (items, images, CSV import/export); the shop section of `/admin/settings`; greenery orders and their CSV |

Every signed-in admin, with or without roles, can use the overview and their own
`/admin/account`. The server checks the role on every `/admin` request before the page's code runs
(`require_role` in `backend/src/auth/mod.rs`, with the path table in `backend/src/auth/roles.rs`)
and answers **403 "You don't have access to this page"**; a path missing from that table is
superuser-only. The menu, the overview and the settings form show only what the viewer's roles
allow, and a settings POST ignores fields from sections the admin may not change.

Only a superuser can invite (every invitation needs at least one role) or change roles, with the
checkboxes on `/admin/users`; a change applies on the admin's next page. A superuser cannot remove
their own superuser role, so someone can always manage admins.

**Upgrading.** Admins who existed before roles have **none**: they can sign in but see only their
account. Give the first of them their roles from the shell, then manage the rest on `/admin/users`:

    docker exec <container> t15-fundraiser set-roles you@example.org superuser

`set-roles` needs only `DATABASE_PATH`; it takes one or more roles (`superuser`, `treasurer`,
`shop_manager`) and replaces what the admin had.

**Passkeys are bound to the domain.** The host in `BASE_URL` is the WebAuthn relying-party ID, so
the sandbox and live sites have separate passkeys, and changing the live domain later invalidates
every passkey (recover everyone with `invite-admin`). WebAuthn rejects IP addresses, and browsers
only offer passkeys on https or `localhost`, so `serve` refuses to start for `BASE_URL`s that are
an IP address or `http` on another host. Develop on `http://localhost:3000`.

**Tests.** The ceremonies are tested end to end against a software authenticator
(`webauthn-authenticator-rs`, `softpasskey`) in `backend/tests/api.rs` and
`backend/src/auth/ceremony.rs`. They are not exercised in a real browser here; try the
sign-in once in Chrome or Safari after deploying to the sandbox.

**Browser check.** The automated tests use a software authenticator. `scripts/passkey-e2e.js` drives
the whole flow (invite, enroll, recovery codes, sign-in, step-up, disabling an admin) in Chromium with a
virtual authenticator; the header comment says how to run it against a throwaway database. Run it after
changing anything in `backend/src/auth/` or the admin pages' headers.

## Catalog

The catalog (items and shop settings) lives in the database and is edited by shop managers (the money sections of the settings by
treasurers; superusers do both), with
changes live at once (no restart):

- **`/admin/catalog`**: the items in display order with what each shows right now; add, edit
  and delete items one at a time; import or download them as CSV; upload product photos.
- **`/admin/settings`**: the greenery order cutoff (`closes_at`), delivery and shipping notes,
  local ZIP prefixes and codes, the support contact, the annual camping fee and QuickBooks
  invoice settings.

Every change is checked against the whole catalog (the same rules as before) and is all or
nothing: a refused change lists the problems and keeps what was typed.

**First start.** When the database has no catalog yet, the server copies `catalog.yaml`
(`CATALOG_PATH`) into it and logs that it did; from then on the file is ignored (the log says so
at each start). Without the file and without a stored catalog the server still starts, with the
shop closed, until `/admin/settings` is saved. `check-catalog` validates the file before that
first start.

**Item windows.** Each item has an optional *not before* and *not after*. The item is offered
from *not before* through *not after*, inclusive; an empty value means no limit on that side, so
an item with neither is always offered. A value is a date (`2026-11-01`, the whole day in the
shop's time zone, which is the offset written in the order cutoff) or a time with an offset
(`2026-11-01T09:00:00-04:00`). `/api/catalog` lists only the items offered at that moment and
checkout refuses the others; the admin pages and the orders export include every item. To stop
selling an item, set *not after* rather than deleting it.

**CSV.** A header row and these columns, in any order: `id`, `name`, `description`, `price`
(dollars, `35.00`; or `price_cents`), `fulfillment` (`scout_delivery` or `direct_ship`),
`max_qty` (default 20), `image`, `image_alt`, `not_before`, `not_after`. `description`,
`max_qty` and the two dates may be left out. *Add and update* changes the listed items and adds
new ones; *Replace* makes the file the whole list, in its order. "Download CSV" writes the same
format, so the simplest edit is download, change in a spreadsheet, import.

**Images.** An item's `image` is a file name: a PNG, JPEG, GIF or WebP uploaded on
`/admin/catalog` (stored in the database, so it survives a new container), or a file in
`static/images/`; uploads win when both exist. Both are served at `/images/{name}`. An uploaded
image cannot be deleted while an item uses it.

**Browser check.** `backend/tests/api.rs` covers the catalog routes in-process. For the real thing,
`scripts/catalog-e2e.js` builds a throwaway directory (its own `catalog.yaml`, `static/images/`
and SQLite files), runs the real binary, enrolls an admin with Chromium's virtual authenticator
and drives every catalog function through the pages: the seed and the item windows as the shop
and checkout see them, adding, editing and deleting items, refused changes, image upload, CSV
download and import (merge, replace, bad files), the settings, and a restart that must serve
exactly what was edited. A third scenario checks roles: what a superuser, a shop manager, a
treasurer and an admin with no role see and are refused, inviting with roles, changing roles on
`/admin/users`, and `set-roles`. It checks the results in the page, through the API and in the database
file. Run `cargo build -p t15-fundraiser && node scripts/catalog-e2e.js` (needs `playwright` and
`python3`); it exits non-zero on any failure and, with `E2E_KEEP=1`, keeps its screenshots and
server logs.

## Annual camping fee

`/annual-fee` lets a parent pay the troop's annual camping fee for one or more scouts in a single
Stripe Checkout. It isn't linked from the shop; share the URL directly. Configure it under
*Annual camping fee* on `/admin/settings` (untick it to disable the page and its API). In
`catalog.yaml`, the seed for an empty database, it is this block:

```yaml
annual_fee:
  scouting_year: "2026-2027"               # free text, 1-20 characters; stored on every payment
  amount_cents: 5000                       # per scout, > 0; the troop absorbs Stripe's fees
  closes_at: "2027-01-31T23:59:59-05:00"   # required, RFC 3339 with explicit offset
  max_scouts: 8                            # scouts per checkout, 1-10
  note: "Covers campouts from September through August."   # optional
  campout_rate_cents: 4000                 # optional: billed per campout attended to scouts who
                                           # didn't pay this fee (shown on /admin/trooptrack)
```

`closes_at` is separate from the greenery `closes_at`: after it the page says payments are closed
and `POST /api/annual-fee/checkout` returns 409. Sessions started before the cutoff can still be
paid, and webhooks are always processed. The offset written in `closes_at` is treated as the
troop's local time zone for displayed dates. Settings whose `closes_at` doesn't parse are refused.

The cart lives only in the parent's browser (`localStorage`); nothing is stored until Stripe
reports the payment, then one `annual_fees` row per scout is written (by the webhook, or by the
success page's status check if the webhook is late). Payments whose amount or metadata don't
check out are stored as `needs_review`. Stripe's receipt (one line per scout) is the only
confirmation email, so make sure "Successful payments" customer emails are enabled in the Stripe
dashboard (live mode). Refunds are done in the Stripe dashboard.

The existing webhook endpoint and events cover fees; no Stripe configuration changes are needed.

**Admin.** When signed in, `/admin` also shows an "Annual camping fees" summary for the configured
year (scouts paid, total collected before Stripe fees, checkouts, needs-review count, closing
date) with links to:

- `/admin/annual-fees?year=…`: the full report for a year (defaults to the configured one; links
  to every year on file). Needs-review rows are listed first; paid scouts are sorted by last name
  and flagged "possible duplicate" when the same scout was paid for in more than one checkout.
- `/admin/annual-fees.csv?year=…`: the same CSV as `t15-fundraiser export-annual-fees`
  (all years without `year`).

## TroopTrack sync

`/admin/trooptrack` copies TroopTrack members (youth or adult), campouts and their attendance into
the database (`tt_users`, `tt_events`, `tt_attendance`). Later, this will feed the report of scouts
who camped without paying the annual fee. Set `TT_PARTNER_TOKEN` (and `TT_BASE_URL` if it isn't
Troop 15's) to turn it on; without the token the page says the sync is off.

Nothing syncs on a schedule: an admin starts each sync. The first time, they type their
TroopTrack username and password; the app signs in, and the password is used only for that and
never stored or logged. The user token TroopTrack hands back is stored in `tt_tokens`, encrypted
(XChaCha20-Poly1305) with `TT_TOKEN_KEY`, for `TT_TOKEN_TTL_MINUTES` (default 50; TroopTrack's
tokens last about an hour), so the same admin can sync again, or retry a sync, without the
password. Each admin has their own; "Sign out of TroopTrack" on the page, or logging out of
/admin, deletes it. Expired tokens are deleted whenever the table is next used, and a token
TroopTrack refuses is deleted at once. `TT_TOKEN_KEY` is 32 random bytes in base64
(`openssl rand -base64 32`) and is required at startup whenever `TT_PARTNER_TOKEN` is set.
Changing it just means everyone signs in to TroopTrack again.

The sync runs in the background, one at a time; the page reloads itself every few seconds to show
its progress and then how it ended. A sync makes one request per event and one per member, four at
a time. Requests TroopTrack turns away for now (429, or 502/503/504 on a GET) are tried up to
five times in all, waiting as long as `Retry-After` asks (up to 5 minutes per wait) or backing off from
one second; if TroopTrack asks for a longer wait, or the sync passes 30 minutes, it stops and says
so. The job's state is in memory only, so a restart forgets a running sync (run it again).

The date range defaults to the configured scouting year (August 1 to July 31). The event-type filter
(default `Campout`) matches TroopTrack's event type case-insensitively, and after a sync the page
lists every type it found in the range so the filter can be adjusted. Re-syncing replaces the
attendance of the events it fetched.

Youth and adults are told apart by the `scout` flag on each TroopTrack user record (true for
youth). Members without it are listed on the page as unclassified; `classify_member` in
`backend/src/trooptrack.rs` decides this. Re-syncing updates the classification of every member.

The TroopTrack client is vendored in `vendor/trooptrack-api-client` until it's published; see the
README there.

## Members (active flag)

`/admin/members` lists the synced TroopTrack members with how many synced campouts each attended
and when they last did. Filter by youth, adults, unclassified or everyone, and by active or
inactive; sort by name or by last campout. **Active** is kept in this app only (TroopTrack has no
such field): members start active, the treasurer marks the ones who have faded away inactive,
and a sync never changes it. It is for sorting and filtering and doesn't block anything; the
scout matching page labels inactive members in its list.

## Campout invoices

`/admin/invoices?year=…` is the billing report: every youth member who attended a synced campout
in that scouting year (August 1 to July 31, by the campout's date) and has no *paid* annual fee
row of that year linked to them (see Scout matching below; a linked fee that needs review
doesn't count as paid, and is labelled). It warns while paid fee rows are still unlinked,
because those scouts would wrongly show up as unpaid. Inactive members are included and
labelled; attendance alone decides billing.

Amounts use the campout rate from the annual fee settings (`/admin/settings`; only for the
configured scouting year). After sending an invoice, type its number next to the scout, check
the campouts it covers (all are checked) and record it; one invoice can cover several campouts.
Each scout-campout keeps its invoice number, who recorded it, when, and the amount at the time.
A wrong number can be cleared. The report shows scouts with campouts still to invoice by default
(`show=all` for everyone); `/admin/invoices.csv?year=…` downloads one row per scout per campout.

## QuickBooks invoice import

Instead of keying each campout invoice into QuickBooks Online (QBO) by hand, `/admin/qbo-export`
builds CSV files for QBO's *Settings > Import data > Invoices*. The design and rules are in
`prompts/qbo_invoice_import.prompt.md`. QBO's importer matches customers by display name only and
silently creates a duplicate when a name differs, so the app never guesses: a household is
exported only after the treasurer has confirmed which QBO customer it bills.

**One-time setup**
- On `/admin/settings`, enable *QuickBooks invoices* and fill in the terms, invoice number prefix
  and first number. The annual fee's campout rate is the amount per campout.
- In QBO, turn on *Account and settings > Sales > Custom transaction numbers*, or QBO replaces
  the app's invoice numbers. The import does not work if sales tax is set up in the QBO company.
- Run the manual check once (below) before the first real batch.

**Each billing round**
1. **Sync TroopTrack** (`/admin/trooptrack`). Besides campouts it now reads each member's
   household, so the sync takes a few minutes. Scouts in several households need a billing
   household picked on `/admin/households`; scouts in none must be fixed in TroopTrack.
2. **Upload the QBO customer list** (`/admin/qbo-customers`): in QBO, *Reports > Customer Contact
   List > Export to Excel*. Customers are keyed by exact display name; the export has no customer
   ID. The page lists customers added or gone since the last upload and proposes renames for
   linked customers that disappeared. Nothing is relinked automatically.
3. **Link households** (`/admin/households`): confirm the suggested QBO customer for each
   household, pick another, or choose *create new customer in QBO* (the name is prefilled as
   `Parent Name (Scout, Scout)` and checked against existing names).
4. **Upload the QBO product list** (`/admin/qbo-products`), then on `/admin/qbo-export` pick the
   QBO product for each campout. Create the product in QBO first for a new campout.
5. **Preview, generate, download** on `/admin/qbo-export`. Lines that can't be billed yet (no
   household, unlinked customer, no product, fee needing review) are listed with the reason and
   wait for a later export. Generating assigns invoice numbers and marks the campouts invoiced;
   downloading again returns the same files.
6. **Import each file in QBO**, choosing date format MM/DD/YYYY and ticking *add new customers*
   only for the new-customer file. Compare the invoice count and total with the page.
7. **Upload a fresh customer list** so new customers become confirmed links.

If a whole import fails, void the batch on the export page (the campouts become due again;
numbers are never reused). If single invoices fail, clear them on `/admin/invoices`. When
customers are added or renamed in QBO outside this flow, upload a fresh export and work the
reconciliation list.

**Manual check, once before first use.** Import a one-invoice file for a test customer using two
campouts, and confirm: the columns pre-map; MM/DD/YYYY dates land correctly; the repeated
customer cells are accepted; the invoice number is kept; each line's item resolves to its
campout's product instead of "sales" (and how QBO treats a product inside a category); and a
one-invoice new-customer file creates exactly the chosen name. Also import one invoice whose
customer differs from an existing one only by case, and record whether QBO matched it.

The customer export holds names, emails and addresses: `Customers*.xlsx` and `Customers*.csv` are
git-ignored, and uploads are stored only in the database.

## Scout matching

Parents type scout names on the annual fee form ("Bobby Smith"); TroopTrack has the real roster
("Robert Smith"). `/admin/scout-matching?year=…` links each fee row to a TroopTrack member
(`scout_links`), so campout attendance can be compared with who paid. Sync TroopTrack first.

- **Link exact name matches** links every row whose first and last name equal exactly one non-adult
  member's, ignoring case and extra spaces. When there's more than one candidate (or none), the
  row is left for review.
- **Suggest likely matches** compares each unlinked row with the non-adult roster on the server
  (`backend/src/name_match.rs`; nothing is sent anywhere) and stores at most one *suggestion* per
  row, with a confidence and a short reason. It allows for common nicknames (a built-in table:
  Bobby for Robert, Katie for Katherine), short forms (Alex for Alexander), typos (Jaro-Winkler
  similarity via `strsim`), punctuation and Jr./III suffixes, and part of a hyphenated surname.
  A row whose first name doesn't fit gets a low-confidence suggestion only when one scout has
  that last name. When two members fit equally well ("Sam" for Samuel or Samantha) the row gets
  no suggestion. Add missing nicknames to `NICKNAMES` there.
- Each suggestion is **accepted** (it becomes a link) or **rejected**. A rejected pair is never
  suggested again; the next run may offer the next-best member. Any row can also be linked by
  hand from a list of members, or unlinked.

Nothing is linked without the treasurer. Each link records who made it and how (exact name,
accepted suggestion, or by hand).

## Tests

    cargo test                                        # shared, backend unit + HTTP integration tests
    cargo check -p frontend --target wasm32-unknown-unknown
