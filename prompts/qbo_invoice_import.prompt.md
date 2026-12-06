# QuickBooks Online Invoice Import — Implementation Spec

Let the treasurer bill unpaid campouts by downloading a CSV from `/admin` and importing it into
QuickBooks Online (QBO) with *Settings > Import data > Invoices*. Today the treasurer creates each
invoice in QBO by hand and types its number into `/admin/invoices`.

Read `prompts/SPEC.md` first, then the campout invoice code this builds on:
`db::billable_campouts`, `db::record_campout_invoice`, `export::write_campout_invoices_csv`, and
the `/admin/invoices` and `/admin/trooptrack` handlers in `backend/src/admin.rs`. `/admin` is
server-rendered HTML behind passkey sign-in; keep to its patterns (same-origin check on every
POST, `tracing` audit line naming the admin's email, redirect-with-notice after a POST).

**The requirement everything else serves:** an invoice must land on the right, already existing
QBO customer. The CSV import matches a customer by display name only, and with "add new
customers" ticked a name that doesn't match silently creates a duplicate customer. So the app
never guesses: a household is exported only when the treasurer has confirmed which QBO customer
it bills, and the CSV carries that customer's display name exactly as QBO exported it.

## 1. Scope

**Build this:**
- Households: which TroopTrack members (scouts and adults) belong together (§4).
- QBO customer snapshot: upload of the QBO "Customer Contact List" export, repeatable (§5).
- Linking: one confirmed QBO customer per household, or an explicit "create new customer" (§6).
- Export: QBO invoice-import CSV files with app-assigned invoice numbers, recorded so nothing
  is billed twice (§7, §8).
- QBO product snapshot and a product per campout (§7a).
- Tests (§10) and a treasurer runbook in `README.md` (§11).

**Out of scope:**
- The QuickBooks API (OAuth, real customer IDs, creating invoices directly).
- Billing anything but campouts from `db::billable_campouts`.
- Recording payments, credit memos or discounts (the import rejects negative amounts).
- Any LLM or outside service for matching. Names never leave the server; use
  `backend/src/name_match.rs` (strsim plus the nickname table). This is a standing decision.
- Background jobs. TroopTrack tokens last about an hour, so every TroopTrack fetch is part of
  the interactive sync on `/admin/trooptrack`.

## 2. What QBO's importer requires

From Intuit's "Import multiple invoices" article and `samples/sample_invoice_import.csv` (the
sample QBO offers for download). Treat these as hard rules:

- `.csv` only. At most **100 invoices** and **1,000 rows** per file.
- Required per line: invoice number, customer, invoice date, due date, item amount.
- No negative amounts.
- The import is unavailable if sales tax is set up in the QBO company.
- Products/services must already exist in QBO. A line whose item is unknown gets a generic item
  called "sales", so each campout's product name (§7a) must match QBO's exactly.
- Customers should already exist. The import screen has a checkbox to add customers that don't.
- "Custom transaction numbers" must be on in *Account and settings*, or QBO replaces our invoice
  numbers with its own and §8's bookkeeping is wrong.
- The treasurer maps columns and picks the date format on the import screen.

Header row, exactly as in the sample (the importer pre-maps these):

```
*InvoiceNo,*Customer,*InvoiceDate,*DueDate,Terms,Location,Memo,Item(Product/Service),ItemDescription,ItemQuantity,ItemRate,*ItemAmount,Service Date,Note to customer
```

Not stated by Intuit, so the spec chooses the conservative reading and §10's manual check
confirms it:
- The sample leaves customer and dates blank on an invoice's second and later lines; the article
  says every line needs them. **Repeat them on every line.**
- Whether customer matching ignores case or surrounding spaces is undocumented. **Write the
  display name byte for byte as exported.**
- UTF-8 **without** a byte-order mark (a BOM would become part of the first header name). The
  app's other CSV exports write a BOM; this one must not.

## 3. Configuration (`catalog.yaml`)

A new optional block; without it the export page explains what to add, and the rest of the
feature (households, snapshot, linking) still works.

```yaml
qbo_invoices:
  terms: "Due on receipt"        # invoice date and due date are both the export date
  number_prefix: "C"             # invoice numbers are prefix + sequence, e.g. C1001
  first_number: 1001             # used only when no number has been issued yet
  note_to_customer: ""           # optional
  snapshot_warn_days: 7          # warn when the customer snapshot is older than this
```

There is no item setting: every campout has its own QBO product (§7a). Validate at load like
the other blocks: `terms` non-empty, no control characters;
prefix plus the longest plausible number at most 21 characters (QBO's invoice number limit;
confirm in the manual check). The amount stays `annual_fee.campout_rate_cents`.

## 4. Households

Households come from TroopTrack. A probe of the live API (`scripts/tt-probe-fields.py`, field
names only) found:

- `GET /v1/users` returns `{"users": [...]}` with no household field. Each record has `user_id`,
  `first_name`, `last_name`, `scout` (bool) and `email` (filled on 152 of 174), among others.
- `GET /v1/users/{id}` returns `{"user": {...}}` with `households`: a **list** of
  `{household_id, name, line1, line2, city, state, zip_code}`. Address fields are often empty
  strings. Both youth and adults carry it, so members sharing a `household_id` form a household.
- The detail record also carries `money_accounts`, ranks and badges. Ignore them; never store or
  log them.

Sync changes (`/admin/trooptrack`, same interactive sign-in as today):

- After the user list, fetch `GET /v1/users/{id}` for every user (about 175 requests): a few at
  a time (4 concurrent), parsed tolerantly like the rest of `trooptrack.rs` (ids may arrive as
  numbers or strings; missing `households` means none).
- A user whose detail request fails keeps the memberships from the previous sync, and the sync
  result says how many failed. Memberships are replaced only for users fetched successfully, so
  a partial sync never empties a household.
- Store `email` from the list on `tt_users`, and each household's name and address. They are
  matching evidence for §6 (the QBO export has billing addresses too).
- The sync form gets a note that it now takes longer, and the run record counts households.

Rules:

- A member may be in **several** households (the field is a list; think two-home families). A
  scout in exactly one is billed to it. A scout in more than one is not billed until the
  treasurer picks the billing household on `/admin/households`; the choice is kept across syncs
  while the scout remains in that household, and is cleared (and flagged) if they leave it.
- A scout in no household is held back from export with that reason; the fix is in TroopTrack.
- Households are not edited in the app. TroopTrack is the source; the app only adds the billing
  choice above and the customer link in §6.
- When a household's membership changes after its customer link was confirmed, keep the link
  and flag the household for a second look.

## 5. QBO customer snapshot

The treasurer uploads the QBO export (*Reports > Customer Contact List > Export to Excel*) on
`/admin/qbo-customers`. Real shape, from the current export (402 customers):

- `.xlsx`, one sheet. Rows 1-2 are titles ("Troop 15", "Customer Contact List"), row 3 is blank,
  row 4 is the header: `Customer | Phone Numbers | Email | Full Name | Billing Address |
  Shipping Address` in columns B-G (column A is empty). Data follows. The last row is a
  timestamp in column A. Find the header row by its labels, not by position, and accept the
  same report saved as `.csv`.
- **There is no customer ID in the export.** The display name (`Customer`) is the only key QBO
  gives us and the only thing the invoice import matches on.
- Display names are free-form: `Pat Smith (Alex)` (91), `Smith, Pat` (78), `Pat/Sam Smith (Alex)`
  (58 contain `/`), plain names, a few with a trailing digit, apostrophes, one non-ASCII.
  No two differ only by case, and none contain `:`.
- `Email` is filled on about half (204 of 402), 44 cells hold several comma-separated addresses,
  and 18 addresses appear on more than one customer. Email is supporting evidence, never a key.

Behaviour:
- Parse with the `calamine` crate (xlsx) or `csv`. Accept via multipart upload (enable axum's
  `multipart` feature), capped at 5 MB. Reject a file with no recognisable header row, and one
  with duplicate display names, with a message that says which.
- An upload **replaces the snapshot's view of what exists** but keeps history: upsert by exact
  display name, set `last_seen_upload`; customers absent from this upload get `missing_since`.
  Nothing is deleted, so links never dangle silently.
- After every upload, show a reconciliation summary: customers added, customers gone, and for
  each **linked** customer that is gone, the likely rename (a customer new in this upload that
  shares the link's stored email, or has a very close name). The treasurer confirms the rename
  or relinks; the app does not relink by itself.
- A household waiting on a new customer (§6) becomes an ordinary confirmed link when its exact
  chosen name appears in an upload. That is the one automatic transition, and it is safe
  because the treasurer chose that exact name.
- The upload file is PII. It is never written to disk outside the database and never committed
  (`Customers*.xlsx` is in `.gitignore`); tests use an invented fixture.

This is the repeatable part of the process: whenever customers are added, renamed or merged in
QBO outside this flow, upload a fresh export and work the reconciliation list.

## 6. Linking a household to a customer

Page `/admin/households`: every household with a youth member, its members, and its state:

| State | Meaning | Exported? |
| --- | --- | --- |
| `unlinked` | no decision yet | no |
| `linked` | treasurer confirmed an existing customer, present in the latest snapshot | yes |
| `new` | treasurer chose "create in QBO" with a display name | yes |
| `broken` | linked customer is missing from the latest snapshot | no |

- **The treasurer confirms every link.** The app only ranks candidates, with the reason shown:
  shared email address; same street address and ZIP as the customer's billing address; the
  household name; an adult's first and last name in the customer name or `Full Name`;
  household last name plus a scout's first name inside parentheses; fuzzy or nickname name
  match. Show the top few, plus a search box over all customers so any one can be picked.
- Store on the link: the display name verbatim, and the customer's email cell at link time
  (the secondary key used for rename detection in §5).
- One customer per household. Linking a customer that another household already uses is
  allowed (families get entered twice, or split) but requires ticking an explicit
  confirmation, and both households show the shared customer.
- **New customer:** prefilled `Parent First Last (Scout, Scout)` using the household's first
  adult by name and its youth members' first names; the treasurer can edit it. Reject a name
  that is empty, over 100 characters, contains `:` (QBO's sub-customer separator), a tab or a
  line break, or equals an existing display name after trimming, collapsing spaces and
  lowercasing. Warn when it is merely similar to an existing one.
- Unlinking is always possible; it does not touch invoices already exported.

## 7a. A QBO product per campout

The troop tracks income campout by campout, so each campout is its own product/service in QBO
and every invoice line uses the product of the campout it bills. A wrong product name does not
fail the import: QBO books the line to a generic "sales" item. So, as with customers, the app
only writes product names it has seen in a QBO export.

**Product snapshot.** The treasurer uploads QBO's product list (*Sales > Products & services >
export*, or the "Product/Service List" report) on `/admin/qbo-products`. Real shape, from
`samples/Troop 15_Product_Service List.csv` (112 products):

- CSV, UTF-8, CRLF. Rows 1-2 are titles, row 3 is blank, row 4 is the header:
  `Product/Service full name,Type,Memo/Description,Sales price,Purchase price`. Blank rows and
  a quoted timestamp row end the file. Some description cells contain line breaks, so parse
  with the `csv` crate, never by line. Find the header by its labels; accept the same report
  as `.xlsx` too (share the reader with §5).
- The key is `Product/Service full name`. Names are short codes or words (`adkdep`, `April`,
  `August Outing`); no two differ only by case. None in the sample contains `:` or
  surrounding space, but a product inside a QBO category is shown as `Category:Item`, so `:` is
  legal here; store names byte for byte and compare trimmed.
- `Type` is `Service` or `Non-inventory`; `Sales price` is often blank and is informational
  only (the billed amount is always the configured campout rate; show a note when they differ).
- Same upload rules as §5: 5 MB cap, upsert by exact name, `missing_since` for products that
  disappear, nothing deleted, reject duplicates, summary of added and gone after each upload.
  The sample file holds no personal data and may be used in tests.

**Assigning a product to a campout.** On `/admin/qbo-export`, a "Campout products" section lists
the year's campouts that have billable attendance.

- The treasurer **picks** a product from the snapshot (searchable list); there is no free-text
  entry. The app ranks likely products for each campout (campout title or month against the
  product name and description) but saves only what the treasurer submits.
- For a new campout the treasurer first creates the product in QBO, uploads a fresh product
  list, then picks it.
- Two campouts may share a product only with a ticked confirmation.
- A campout with no product, or whose product is missing from the latest snapshot, is never
  exported; its lines are held back (§7).
- The assignment is stored apart from the synced event and survives re-syncs. Changing it
  affects future exports only; each exported line keeps the name it was billed under.
- Whether the import's item column wants the full name (`Category:Item`) or just the item name
  for a product inside a category is undocumented; the manual check in §10 settles it. Until
  then, warn when a picked product's name contains `:`.

## 7. Export

Page `/admin/qbo-export?year=`:

1. **Preview.** From `db::billable_campouts`, the campouts not yet invoiced, grouped by
   household. Two lists: *ready* (household `linked` or `new`), and *held back* with the reason
   per scout: no household, several households with no billing choice, household `unlinked` or
   `broken`, annual fee row needs review
   (`fee_in_review`), campout has no QBO product or its product is missing from the snapshot (§7a), or no campout rate configured. A
   household's invoice carries only its exportable lines; lines held back for a missing product
   are billed on a later export once the product is named. Show the snapshot's age, and warn past
   `snapshot_warn_days`. Refuse to generate with no snapshot at all.
2. **Generate.** One POST, one transaction: assign an invoice number per household (§8), write
   a `campout_invoices` row for every scout-campout on it, and store the batch. Then offer the
   file(s) for download. Generating is what marks campouts as invoiced; downloading again
   returns the identical stored file.
3. **After import.** The page lists past batches with their files and a per-batch "void":
   allowed only by explicit confirmation, it clears that batch's `campout_invoices` rows so the
   campouts are due again. Voided numbers are never reused. The existing per-campout "clear" on
   `/admin/invoices` keeps working for single failures.

File contents:
- One invoice per household, one line per scout per campout, ordered by scout then date.
- At most 100 invoices and 1,000 rows per file; split a larger batch into numbered files,
  never splitting an invoice across files. Households that need a new customer go in a
  **separate file** from those billing existing customers, so the treasurer ticks "add new
  customers" only for that file and a typo can't create a duplicate anywhere else.
- Columns: `*InvoiceNo` the assigned number; `*Customer` the linked display name verbatim;
  `*InvoiceDate` and `*DueDate` the export date in the troop's timezone, `MM/DD/YYYY`; `Terms`
  and `Note to customer` from config; `Item(Product/Service)` the campout's product name (§7a); `Memo` `Campouts <scouting year>`;
  `ItemDescription` `<Scout first last>: <campout title> (<M/D/YYYY>)`; `ItemQuantity` `1`;
  `ItemRate` and `*ItemAmount` the rate as `40.00`; `Service Date` the campout date;
  `Location` empty. Repeat invoice-level cells on every line (§2).
- The download page states, next to each file: choose date format MM/DD/YYYY; whether to tick
  "add new customers"; the product names the file uses and the product snapshot's age; the
  invoice count and total, to compare with QBO's import summary.

## 8. Data model

One additive migration (the next `SCHEMA_V<n>` in `backend/src/db.rs`, same pattern as the
others, with a migration test from the previous version). Names are a guide; keep the meaning.

- `tt_households(tt_household_id PRIMARY KEY, name, line1, line2, city, state, zip_code,
  synced_at)`
- `tt_household_members(tt_household_id, tt_user_id, PRIMARY KEY (tt_household_id, tt_user_id))`
- `scout_billing_household(tt_user_id PRIMARY KEY, tt_household_id, chosen_by, chosen_at)`, only
  for scouts in more than one household
- `tt_users.email` (nullable)
- `qbo_customer_uploads(id, uploaded_by, uploaded_at, report_stamp, row_count, sha256)`
- `qbo_customers(id, display_name UNIQUE, emails, full_name, phone, billing_address,
  first_seen_upload, last_seen_upload, missing_since)`
- `household_customers(tt_household_id PRIMARY KEY, display_name, email_at_link, state
  CHECK (state IN ('linked','new')), confirmed_by, confirmed_at, members_at_link)`.
  `broken` is derived (linked, and the customer has `missing_since`), not stored.
- `qbo_export_batches(id, scouting_year, invoice_date, created_by, created_at, voided_by,
  voided_at)` and `qbo_export_files(batch_id, seq, kind CHECK (kind IN ('existing','new')),
  filename, body, invoice_count, total_cents)`
- `qbo_product_uploads` and `qbo_products(id, full_name UNIQUE, type, description, sales_price,
  first_seen_upload, last_seen_upload, missing_since)`, mirroring the customer tables.
- `campout_products(tt_event_id PRIMARY KEY, product_name, set_by, set_at)`. A separate table,
  not a column on `tt_events`, so a sync that rewrites events can't lose it.
- `campout_invoices` gains `qbo_batch_id` (nullable), `qbo_customer` (the display name billed)
  and `qbo_product` (the product name billed). Hand-recorded invoices leave both null.
- Invoice numbers: next number is one more than the highest ever issued (kept in a one-row
  table so voids don't free numbers), starting at `first_number`.

## 9. Work plan for agents

Each task is one PR on `feat/qbo-invoice-csv` (or a branch off it), with its tests. Task 0 goes
first and alone, because every later task touches `db.rs`; after it, tasks 1-3 are independent
and can run in parallel; 4 needs 1 and 2; 5 needs 3 and 4.

| # | Task | Depends on | Done when |
| --- | --- | --- | --- |
| 0 | Schema migration and typed `db` functions for §8; `qbo_invoices` config block (§3) | — | migration test from the prior version passes; config validation tests pass |
| 1 | Households (§4): per-user detail fetch in the sync, `/admin/households` membership view, billing-household choice | 0 | a mocked sync produces the expected households; a failed detail fetch keeps old memberships; the billing choice survives a re-sync |
| 2 | Customer snapshot (§5) and product snapshot (§7a): shared report reader, upload pages, reconciliation summaries | 0 | fixture xlsx and csv parse to the same rows; the product sample parses to 112 products; re-upload marks missing and proposes customer renames |
| 3 | CSV writer (§7 "File contents") as a pure function in `export.rs`: typed invoices in, files out | 0 | golden-file test; split and limit tests |
| 4 | Linking (§6): candidate ranking in `name_match.rs`, link/new/unlink actions, states | 1, 2 | ranking tests over the name patterns in §5; shared-customer and name-collision rules enforced |
| 5 | Campout products (§7a) and export page (§7): preview, generate, download, void | 3, 4 | end-to-end test: generate marks campouts invoiced, second generate is empty, void restores them; a campout without a product is held back and billed once named |
| 6 | README runbook (§11) and the manual check (§10) written up as a checklist | 5 | — |

Rules for every task: no real names, emails or the real `Customers.xlsx` in code, tests, logs
or commit messages; `cargo test` and `cargo clippy` clean; don't change the behaviour of
`/admin/invoices` beyond showing the batch a number came from.

## 10. Testing

- **Parser:** title rows, header found by label, timestamp footer ignored, multi-address email
  cells, duplicate display names rejected, csv and xlsx equivalent.
- **Display name fidelity:** names with apostrophes, commas, `/`, parentheses, trailing digits,
  non-ASCII and double spaces round-trip from upload to CSV unchanged, correctly quoted.
- **Linking:** nothing is exported for `unlinked` or `broken`; a rename is proposed, never
  applied; a `new` household flips to `linked` when its exact name appears in an upload.
- **Export:** header equals the sample's byte for byte; no BOM; invoice cells repeated on every
  line; 101 households produce two files; a 1,000-row boundary never splits an invoice;
  existing and new customers never share a file; amounts are positive with two decimals.
- **Product parser:** multi-line description cells, title rows, timestamp footer, a name with
  `:` and one with surrounding space kept verbatim (synthetic cases; the sample has neither).
- **Products:** each line carries its own campout's product; a campout without one is held back
  while the household's other lines export; a later rename doesn't alter stored batches.
- **Idempotency:** generating twice bills nothing twice; a voided batch's numbers aren't reused.
- **Manual check (treasurer, once, before first real use):** import a one-invoice file for a
  test customer and confirm: the header pre-maps; MM/DD/YYYY dates land right; repeated
  customer cells are accepted; our invoice number is kept; each line's item resolves to that campout's
  product rather than "sales" (use two campouts on the test invoice); then a one-invoice "new customer" file creates exactly the
  chosen display name. Also import one invoice whose customer differs from QBO's only by case,
  and record whether QBO matched or offered to create; adjust §2 if it surprises.

## 11. Treasurer runbook (for README)

1. Sync TroopTrack. 2. Export the Customer Contact List from QBO and upload it; work the
reconciliation list. 3. Link any unlinked households. 3a. Create a product in QBO for each new campout, upload
the product list, and pick each campout's product on the export page. 4. Preview the export, generate, download.
5. Import each file in QBO (*Settings > Import data > Invoices*), ticking "add new customers"
only for the new-customer file; compare count and total with the page. 6. Upload a fresh
customer export so new customers become confirmed links. If an import fails wholesale, void the
batch; if single invoices fail, clear them on `/admin/invoices`.

## 12. Decisions

- Customer key is the exact QBO display name, with the email cell kept as a secondary key for
  rename detection. The export has no customer ID, and the import matches on the name.
- The treasurer confirms every household-customer link; the app only ranks candidates.
- One invoice per household per export, one line per scout per campout.
- The app assigns invoice numbers and records them at generation.
- New customers are named `Parent First Last (Scout, Scout)`, editable, checked for collisions.
- Each campout is its own QBO product, picked by the treasurer from an uploaded QBO
  product list; lines for a campout without one wait.
- Terms "Due on receipt"; prefix and first number are configuration.
- Scouts whose annual fee row needs review are held back, not billed.
