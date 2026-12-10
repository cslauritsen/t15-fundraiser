// Real-browser, real-database check of the catalog admin (/admin/catalog, /admin/settings), of
// what the shop sees (/api/catalog, checkout, /images), and of admin roles (who sees and may do
// what; inviting with roles; changing roles on /admin/users and with the set-roles command). Self-contained: it makes a temp directory
// with its own catalog.yaml, static/images and SQLite databases, runs the real binary (starting,
// restarting and stopping it), enrolls an admin with Chromium's virtual authenticator, drives the
// pages like a person would, and checks the results in the browser, through the API and directly
// in the database file.
//
//   cargo build -p t15-fundraiser
//   node scripts/catalog-e2e.js     # needs `playwright` (npm i playwright) and python3
//
// Options (environment): T15_BIN (default ./target/debug/t15-fundraiser), E2E_PORT (default 8098),
// E2E_KEEP=1 keeps the temp directory (screenshots and server logs are there; the path is printed).
// Exit code 0 when every check passes, 1 when any fails, 2 when the script itself breaks.
const { chromium } = require('playwright');
const { spawn, execFileSync } = require('child_process');
const fs = require('fs');
const os = require('os');
const path = require('path');

const BIN = path.resolve(process.env.T15_BIN || './target/debug/t15-fundraiser');
const PORT = Number(process.env.E2E_PORT || 8098);
const BASE = `http://localhost:${PORT}`; // passkeys need a host name, not 127.0.0.1
const DIR = fs.mkdtempSync(path.join(os.tmpdir(), 't15-catalog-e2e-'));

let failures = 0;
let shot = 0;
function ok(cond, msg, detail) {
  console.log((cond ? 'PASS ' : 'FAIL ') + msg);
  if (!cond) { failures++; if (detail !== undefined) console.log('     got:', String(detail).slice(0, 600)); }
}
async function text(page) { return (await page.locator('body').innerText()).replace(/\s+/g, ' '); }
async function snap(page, name) { await page.screenshot({ path: path.join(DIR, `${String(++shot).padStart(2, '0')}-${name}.png`), fullPage: true }); }

// ---- Fixtures ------------------------------------------------------------------------------------

// A real 1x1 PNG.
const PNG = Buffer.from('iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNk+M9QDwADhgGAWjR9awAAAABJRU5ErkJggg==', 'base64');
const OFFSET_H = -5; // the shop's offset in the seed's closes_at
/** The shop's local date `days` from now, YYYY-MM-DD. */
function day(days) { return new Date(Date.now() + days * 864e5 + OFFSET_H * 3600e3).toISOString().slice(0, 10); }
/** An exact time `hours` from now, RFC 3339 in UTC. */
function at(hours) { return new Date(Date.now() + hours * 3600e3).toISOString().replace(/\.\d+Z$/, 'Z'); }

const item = (id, extra = '', image = 'seed.png') =>
  `  - id: ${id}\n    name: Item ${id}\n    price_cents: 2500\n    fulfillment: scout_delivery\n    image: ${image}\n    image_alt: Photo of ${id}\n${extra}`;
const SEED = `closes_at: "2099-12-31T23:59:59-05:00"
delivery_note: "Seed delivery note"
shipping_note: "Seed shipping note"
fulfillment:
  local_zip_prefixes: ["441"]
support:
  email: seed@example.org
  phone: 216-555-0000
items:
${item('always')}${item('later', `    not_before: ${day(3)}\n`)}${item('over', `    not_after: ${day(-3)}\n`)}${item('window', `    not_before: ${day(-3)}\n    not_after: ${day(3)}\n`)}${item('soon', `    not_before: "${at(2)}"\n`)}annual_fee:
  scouting_year: "2026-2027"
  amount_cents: 25000
  closes_at: "2099-10-31T23:59:59-05:00"
  max_scouts: 4
qbo_invoices:
  terms: "Due on receipt"
  number_prefix: "C"
  first_number: 1001
`;

fs.mkdirSync(path.join(DIR, 'static/images'), { recursive: true });
fs.writeFileSync(path.join(DIR, 'static/images/seed.png'), PNG);
fs.writeFileSync(path.join(DIR, 'catalog.yaml'), SEED);
fs.writeFileSync(path.join(DIR, 'index.html'), '<!doctype html><title>shop</title>');

// ---- Server --------------------------------------------------------------------------------------

function env(db, catalogPath) {
  return {
    PATH: process.env.PATH, HOME: process.env.HOME, RUST_LOG: 'info', NO_COLOR: '1',
    BASE_URL: BASE, BIND_ADDR: `127.0.0.1:${PORT}`, DATABASE_PATH: path.join(DIR, db),
    CATALOG_PATH: catalogPath, STATIC_DIR: path.join(DIR, 'static'), FRONTEND_DIR: DIR,
    STRIPE_SECRET_KEY: 'sk_test_e2e', STRIPE_WEBHOOK_SECRET: 'whsec_e2e',
  };
}

let server = null;
let logNo = 0;
/** Starts the binary; resolves with a function returning the log so far. */
async function start(db, catalogPath) {
  const log = path.join(DIR, `server-${++logNo}.log`);
  const out = fs.openSync(log, 'w');
  server = spawn(BIN, ['serve'], { env: env(db, catalogPath), stdio: ['ignore', out, out] });
  for (let i = 0; i < 100; i++) {
    if (server.exitCode !== null) throw new Error(`server exited:\n${fs.readFileSync(log, 'utf8')}`);
    try { if ((await fetch(`${BASE}/healthz`)).ok) return () => fs.readFileSync(log, 'utf8'); } catch (_) {}
    await new Promise(r => setTimeout(r, 100));
  }
  throw new Error('server did not start');
}
async function stop() {
  if (!server || server.exitCode !== null) return;
  const done = new Promise(r => server.once('exit', r));
  server.kill('SIGINT');
  await done;
}

/** Runs SQL against a database file and returns the rows (python3's sqlite3, so no extra deps). */
function sql(db, query) {
  const py = 'import json,sqlite3,sys\nc=sqlite3.connect(sys.argv[1])\nprint(json.dumps(c.execute(sys.argv[2]).fetchall()))';
  return JSON.parse(execFileSync('python3', ['-c', py, path.join(DIR, db), query]).toString());
}

// ---- Browser helpers -----------------------------------------------------------------------------

async function withAuthenticator(context, page) {
  const cdp = await context.newCDPSession(page);
  await cdp.send('WebAuthn.enable');
  await cdp.send('WebAuthn.addVirtualAuthenticator', {
    options: { protocol: 'ctap2', transport: 'internal', hasResidentKey: true,
               hasUserVerification: true, isUserVerified: true, automaticPresenceSimulation: true },
  });
}

/** Creates an admin with `invite-admin` (a superuser unless `args` says `--role ...`) against
 * `db` and enrolls a passkey in `page`. */
async function enroll(page, db, email, args = []) {
  const out = execFileSync(BIN, ['invite-admin', email, ...args], { env: env(db, '/nonexistent') }).toString();
  await enrollLink(page, out.match(/http:\/\/\S+/)[0], email);
}

/** Opens an invitation link in `page` and creates the passkey. */
async function enrollLink(page, link, email) {
  await page.goto(link);
  await page.locator('form[data-passkey-register] [type=submit]').click();
  await page.waitForFunction(() => /[A-Z2-7]{4}-[A-Z2-7]{4}-[A-Z2-7]{4}-[A-Z2-7]{4}/.test(document.body.innerText), null, { timeout: 15000 });
  await page.goto('/admin');
  ok((await text(page)).includes(`Signed in as ${email}`), `admin ${email} enrolled with a passkey`);
}

/** Clicks the submit button of the form matching `formSel` and waits for the resulting page. */
async function submit(page, formSel) {
  await Promise.all([page.waitForNavigation(), page.locator(`${formSel} [type=submit]`).first().click()]);
}

/** Fills the item form's fields (only those given). */
async function fillItem(page, fields) {
  for (const [name, value] of Object.entries(fields)) {
    if (name === 'fulfillment') await page.selectOption('select[name=fulfillment]', value);
    else await page.fill(`[name=${name}]`, value);
  }
}

async function shopIds(page) {
  const r = await page.request.get('/api/catalog');
  return (await r.json()).items.map(i => i.id);
}
async function shop(page) { return (await page.request.get('/api/catalog')).json(); }

function orderBody(itemId) {
  return {
    lines: [{ item_id: itemId, qty: 1 }], email: 'pat@example.com', buyer_name: 'Pat Smith', phone: '(216) 555-0142',
    scout_name: 'Alex', delivery: { street: '1 Main St', city: 'Cleveland', state: 'OH', zip: '44101' },
    shipping: null, gift_message: null,
  };
}

// ---- Scenario 1: seeded from catalog.yaml --------------------------------------------------------

async function seeded(browser) {
  const DB = 'seeded.db';
  let log = await start(DB, path.join(DIR, 'catalog.yaml'));
  ok(log().includes('catalog copied into the database'), 'first start copies catalog.yaml into the empty database', log());

  const ctx = await browser.newContext({ baseURL: BASE });
  const page = await ctx.newPage();
  page.on('pageerror', e => console.log('PAGEERROR', e.message));
  await withAuthenticator(ctx, page);

  // -- Seed and windows, as the shop sees them.
  ok(JSON.stringify(await shopIds(page)) === '["always","window"]',
    'shop offers only items inside their window (empty bound = no limit; dates and exact times)', await shopIds(page));
  const rows = sql(DB, 'SELECT id, position, not_before, not_after FROM catalog_items ORDER BY position');
  ok(rows.length === 5 && rows[1][0] === 'later' && rows[1][2] === day(3) && rows[2][3] === day(-3) && rows[0][2] === null,
    'database holds every seeded item, in order, with its window as written', JSON.stringify(rows));
  const settingsJson = JSON.parse(sql(DB, 'SELECT json FROM catalog_settings')[0][0]);
  ok(settingsJson.delivery_note === 'Seed delivery note' && settingsJson.annual_fee.amount_cents === 25000,
    'database holds the seeded settings', JSON.stringify(settingsJson));
  for (const id of ['later', 'over', 'soon']) {
    const r = await page.request.post('/api/checkout', { data: orderBody(id) });
    ok(r.status() === 422, `checkout refuses ${id}, which is outside its window`, `${r.status()} ${await r.text()}`);
  }

  // -- Sign in; the pages need a session.
  const anon = await (await browser.newContext({ baseURL: BASE })).newPage();
  await anon.goto('/admin/catalog');
  ok(new URL(anon.url()).pathname === '/admin' && (await anon.locator('[data-passkey-login]').count()) === 1,
    'signed out, /admin/catalog sends you to sign in');
  await enroll(page, DB, 'treasurer@example.org');

  // -- The list.
  await page.goto('/admin/catalog');
  let t = await text(page);
  ok(t.includes('Items (5 total, 2 offered now)'), 'catalog page counts all items and those offered now', t);
  const status = async id => (await page.locator(`tr:has(code:text-is("${id}")) td`).nth(8).innerText()).trim();
  ok(await status('later') === 'upcoming' && await status('over') === 'ended' && await status('window') === 'shown'
     && await status('always') === 'shown' && await status('soon') === 'upcoming', 'each item shows its status right now');
  ok(t.includes(`from ${day(3)}`) && t.includes(`through ${day(-3)}`) && t.includes(`${day(-3)} to ${day(3)}`) && t.includes('always'),
    'each item shows its window');
  ok((await page.locator('nav.side a[href="/admin/catalog"]').count()) === 1 && (await page.locator('nav.side a[href="/admin/settings"]').count()) === 1,
    'navigation links to the catalog and the settings');
  await snap(page, 'catalog');

  // -- Add an item.
  await page.click('a[href="/admin/catalog/new"]');
  await fillItem(page, { id: 'syrup', name: 'Maple Syrup', description: 'Sweet', price: '$15.50', fulfillment: 'direct_ship',
    max_qty: '', image: 'seed.png', image_alt: 'A bottle', not_before: '', not_after: '', position: '1' });
  await snap(page, 'new-item');
  await submit(page, 'form[action="/admin/catalog/new"]');
  ok((await text(page)).includes('Added syrup.'), 'adding an item confirms it');
  ok((await shopIds(page))[0] === 'syrup', 'the new item is offered at once, at the position given');
  const syrup = (await shop(page)).items[0];
  ok(syrup.price_cents === 1550 && syrup.max_qty === 20 && syrup.fulfillment === 'direct_ship' && syrup.image_url === '/images/seed.png',
    'the new item has the typed price, the default max quantity and its fulfillment', JSON.stringify(syrup));
  ok(JSON.stringify(sql(DB, "SELECT position, price_cents, not_before, not_after FROM catalog_items WHERE id='syrup'")) === '[[1,1550,null,null]]',
    'the new item is in the database');

  // -- Refused adds keep what was typed and change nothing.
  await page.goto('/admin/catalog/new');
  await fillItem(page, { id: 'syrup', name: 'Second Syrup', price: '9', fulfillment: 'direct_ship', image: 'seed.png', image_alt: 'x' });
  await submit(page, 'form[action="/admin/catalog/new"]');
  t = await text(page);
  ok(t.includes('Nothing was saved') && t.includes('already exists') && (await page.inputValue('[name=name]')) === 'Second Syrup',
    'a duplicate id is refused and the form keeps what was typed', t);
  await fillItem(page, { id: 'free', price: 'free' });
  await submit(page, 'form[action="/admin/catalog/new"]');
  ok((await text(page)).includes('Price must be a dollar amount'), 'a bad price is refused');
  await fillItem(page, { id: 'nopic', price: '9', image: 'missing.png' });
  await submit(page, 'form[action="/admin/catalog/new"]');
  ok((await text(page)).includes('image file "missing.png" not found'), 'an image that does not exist is refused');
  ok(sql(DB, 'SELECT count(*) FROM catalog_items')[0][0] === 6, 'refused adds wrote nothing');

  // -- Edit windows.
  const editForm = id => `form[action="/admin/catalog/item/${id}"]`;
  await page.goto('/admin/catalog/item/later');
  ok((await page.inputValue('[name=not_before]')) === day(3) && (await page.inputValue('[name=price]')) === '25.00',
    'the edit form shows the stored values');
  await fillItem(page, { not_before: day(5), not_after: day(4) });
  await submit(page, editForm('later'));
  t = await text(page);
  ok(t.includes('not_before is after not_after') && (await page.inputValue('[name=not_after]')) === day(4),
    'an inverted window is refused, keeping the typed dates', t);
  ok(sql(DB, "SELECT not_before, not_after FROM catalog_items WHERE id='later'")[0].join() === `${day(3)},`, 'the refused edit changed nothing in the database');
  await fillItem(page, { not_before: 'next week', not_after: '' });
  await submit(page, editForm('later'));
  ok((await text(page)).includes('must be a date (YYYY-MM-DD)'), 'an unreadable date is refused');

  await fillItem(page, { not_before: '', not_after: '' });
  await submit(page, editForm('later'));
  ok((await text(page)).includes('Saved later.') && (await shopIds(page)).includes('later'), 'clearing both bounds offers the item always');
  ok(JSON.stringify(sql(DB, "SELECT not_before, not_after FROM catalog_items WHERE id='later'")) === '[[null,null]]', 'empty bounds are stored as NULL');

  await page.goto('/admin/catalog/item/over');
  await fillItem(page, { not_after: '' });
  await submit(page, editForm('over'));
  ok((await shopIds(page)).includes('over'), 'clearing an ended item\'s not_after offers it again (no upper limit)');

  await page.goto('/admin/catalog/item/always');
  await fillItem(page, { not_after: at(-1) });
  await submit(page, editForm('always'));
  ok(!(await shopIds(page)).includes('always'), 'an exact not_after in the past ends the item at once');
  await page.goto('/admin/catalog/item/always');
  await fillItem(page, { not_before: day(0), not_after: day(0) });
  await submit(page, editForm('always'));
  ok((await shopIds(page)).includes('always'), 'the same date for both bounds offers the item all of that day');

  await page.goto('/admin/catalog/item/window');
  await fillItem(page, { name: 'Window Wreath', price: '40', max_qty: '3', position: '99' });
  await submit(page, editForm('window'));
  let ids = await shopIds(page);
  const w = (await shop(page)).items.find(i => i.id === 'window');
  ok(ids[ids.length - 1] === 'window' && w.name === 'Window Wreath' && w.price_cents === 4000 && w.max_qty === 3,
    'editing name, price, max quantity and position (past the end = last) works', JSON.stringify(ids));

  // -- Images.
  await page.goto('/admin/catalog');
  await page.setInputFiles('form[action="/admin/catalog/images"] input[name=file]', { name: 'Gift.png', mimeType: 'image/png', buffer: PNG });
  await submit(page, 'form[action="/admin/catalog/images"]');
  ok((await text(page)).includes('Uploaded image Gift.png.'), 'uploading an image confirms it');
  let r = await page.request.get('/images/Gift.png');
  ok(r.status() === 200 && r.headers()['content-type'] === 'image/png' && Buffer.compare(await r.body(), PNG) === 0,
    'the uploaded image is served with its type and bytes');
  r = await page.request.get('/images/seed.png');
  ok(r.status() === 200, 'images in static/images are still served');
  ok(sql(DB, "SELECT length(bytes), uploaded_by FROM catalog_images WHERE name='Gift.png'")[0].join() === `${PNG.length},treasurer@example.org`,
    'the image is stored in the database with who uploaded it');
  await page.setInputFiles('form[action="/admin/catalog/images"] input[name=file]', { name: 'evil.png', mimeType: 'image/png', buffer: Buffer.from('<svg onload=alert(1)>') });
  await submit(page, 'form[action="/admin/catalog/images"]');
  ok((await text(page)).includes('not a PNG, JPEG, GIF or WebP'), 'a file that is not an image is refused');
  await page.setInputFiles('form[action="/admin/catalog/images"] input[name=file]', { name: 'x.png', mimeType: 'image/png', buffer: PNG });
  await page.fill('form[action="/admin/catalog/images"] input[name=name]', 'x.html');
  await submit(page, 'form[action="/admin/catalog/images"]');
  ok((await text(page)).includes('must end in .png'), 'an image name without an image extension is refused');

  await page.goto('/admin/catalog/item/syrup');
  await fillItem(page, { image: 'Gift.png' });
  await submit(page, editForm('syrup'));
  ok((await shop(page)).items.find(i => i.id === 'syrup').image_url === '/images/Gift.png', 'an item can use the uploaded image');
  await page.goto('/admin/catalog');
  ok((await page.locator('tr:has(code:text-is("Gift.png"))').innerText()).includes('used by syrup'),
    'an image in use shows who uses it and has no delete button');
  r = await page.request.post('/admin/catalog/images/delete', { form: { name: 'Gift.png' }, headers: { Origin: BASE } });
  ok(r.status() === 409, 'deleting an image in use is refused', r.status());

  // -- CSV download.
  r = await page.request.get('/admin/catalog/items.csv');
  const csv = (await r.text()).replace(/^﻿/, '');
  ok(r.status() === 200 && csv.startsWith('id,name,description,price,fulfillment,max_qty,image,image_alt,not_before,not_after'),
    'the CSV download has the import columns', csv.slice(0, 200));
  ok(csv.split('\n')[1].startsWith('syrup,Maple Syrup,Sweet,15.50,direct_ship,20,Gift.png,A bottle,,'), 'the CSV lists items in order with their values', csv);

  // -- CSV import: all or nothing.
  const csvPath = path.join(DIR, 'import.csv');
  const importFile = async (content, mode) => {
    fs.writeFileSync(csvPath, content);
    await page.goto('/admin/catalog');
    await page.setInputFiles('form[action="/admin/catalog/import"] input[name=file]', csvPath);
    await page.check(`form[action="/admin/catalog/import"] input[name=mode][value=${mode}]`);
    await submit(page, 'form[action="/admin/catalog/import"]');
    return text(page);
  };
  const before = JSON.stringify(sql(DB, 'SELECT * FROM catalog_items ORDER BY position'));
  t = await importFile('id,name,price,fulfillment,image,image_alt\nok,Fine,10,direct_ship,seed.png,x\nBAD ID,,-1,by mule,seed.png,x\n', 'merge');
  ok(t.includes('Nothing was saved') && t.includes('Line 3 (BAD ID): id') && t.includes('Line 3 (BAD ID): price') && t.includes('Line 3 (BAD ID): fulfillment'),
    'a CSV with bad rows reports each problem with its line', t);
  t = await importFile('id,name,price,fulfillment,image,image_alt,colour\nok,Fine,10,direct_ship,seed.png,x,red\n', 'merge');
  ok(t.includes('Unknown column "colour"'), 'a CSV with an unknown column is refused');
  t = await importFile('id,name,price,fulfillment,image,image_alt\nok,Fine,10,direct_ship,nope.png,x\n', 'merge');
  ok(t.includes('image file "nope.png" not found'), 'a CSV row is checked like a form (missing image)');
  ok(JSON.stringify(sql(DB, 'SELECT * FROM catalog_items ORDER BY position')) === before, 'refused imports changed nothing in the database');

  t = await importFile(`IMAGE_ALT,Id,Name,Price_Cents,Fulfillment,Image,Not_Before,Not_After\n` +
    `Big box,box,Gift Box,6000,Direct Ship,Gift.png,,\n` +
    `Garland,garland,Garland,4500,scout_delivery,seed.png,${day(10)},\n` +
    `Photo of always,always,Item always,2600,scout_delivery,seed.png,,\n`, 'merge');
  ok(t.includes('Imported: 2 added, 1 updated, 0 removed.'), 'merge import adds new items and updates listed ones', t);
  ids = await shopIds(page);
  ok(ids.includes('box') && !ids.includes('garland') && ids.includes('syrup'),
    'merge import: windows apply to imported items and unlisted items stay', JSON.stringify(ids));
  ok(sql(DB, "SELECT price_cents, not_before, not_after FROM catalog_items WHERE id='always'")[0].join() === '2600,,',
    'merge import replaces the whole row of an updated item (its old window is gone)');

  t = await importFile('id,name,description,price,fulfillment,max_qty,image,image_alt,not_before,not_after\n' +
    'window,Window,,40.00,scout_delivery,5,seed.png,W,,\nsyrup,Syrup,,15.50,direct_ship,,Gift.png,A bottle,,\n', 'replace');
  ok(t.includes('Imported: 0 added, 2 updated,') && t.includes('removed.'), 'replace import reports what it removed', t);
  ok(JSON.stringify(await shopIds(page)) === '["window","syrup"]' && sql(DB, 'SELECT count(*) FROM catalog_items')[0][0] === 2,
    'replace import makes the file the whole list, in its order');
  await snap(page, 'after-import');

  // -- Delete an item.
  await page.goto('/admin/catalog/item/window');
  ok((await page.locator('input[name=confirm][required]').count()) === 1, 'delete needs its confirm box ticked');
  r = await page.request.post('/admin/catalog/item/window/delete', { form: {}, headers: { Origin: BASE } });
  ok(r.status() === 400 && sql(DB, 'SELECT count(*) FROM catalog_items')[0][0] === 2, 'without the confirm box the server refuses the delete');
  await page.check('input[name=confirm]');
  await submit(page, 'form[action="/admin/catalog/item/window/delete"]');
  ok((await text(page)).includes('Deleted window.') && JSON.stringify(await shopIds(page)) === '["syrup"]', 'deleting an item removes it from the shop');
  ok((await page.goto('/admin/catalog/item/window')).status() === 404, 'a deleted item\'s page is gone');

  // -- Settings.
  await page.goto('/admin/settings');
  ok((await page.inputValue('[name=closes_at]')) === '2099-12-31T23:59:59-05:00' && (await page.inputValue('[name=fee_amount]')) === '250.00'
     && (await page.isChecked('[name=fee_enabled]')) && (await page.isChecked('[name=qbo_enabled]')),
    'the settings form shows the stored settings');
  await snap(page, 'settings');
  await page.fill('[name=delivery_note]', 'Delivered by scouts Nov 20.');
  await page.fill('[name=local_zip_prefixes]', '441, 440');
  await page.fill('[name=local_zips]', '44012');
  await page.fill('[name=support_email]', 'help@example.org');
  await page.uncheck('[name=fee_enabled]');
  await submit(page, 'form[action="/admin/settings"]');
  ok((await text(page)).includes('Shop settings saved.'), 'saving the settings confirms it');
  let s = await shop(page);
  ok(s.delivery_note === 'Delivered by scouts Nov 20.' && JSON.stringify(s.local_zip_prefixes) === '["441","440"]'
     && JSON.stringify(s.local_zips) === '["44012"]' && s.support.email === 'help@example.org',
    'the shop sees the new notes, ZIPs and support contact at once', JSON.stringify(s));
  ok((await page.request.get('/api/annual-fee')).status() === 404, 'turning the annual fee off disables its page at once');
  await page.goto('/admin');
  ok((await page.locator('nav.side a[href="/admin/annual-fees"]').count()) === 0, 'the navigation drops the annual fee pages');
  ok(JSON.parse(sql(DB, 'SELECT json FROM catalog_settings')[0][0]).annual_fee === null, 'the database stores the fee as turned off');

  await page.goto('/admin/settings');
  await page.check('[name=fee_enabled]');
  await page.fill('[name=fee_scouting_year]', '2027-2028');
  await page.fill('[name=fee_amount]', 'lots');
  await page.fill('[name=fee_closes_at]', '2099-10-31T23:59:59-05:00');
  await page.fill('[name=fee_max_scouts]', '3');
  await page.fill('[name=fee_campout_rate]', '35');
  await submit(page, 'form[action="/admin/settings"]');
  t = await text(page);
  ok(t.includes('Annual fee amount must be') && (await page.inputValue('[name=fee_scouting_year]')) === '2027-2028',
    'a bad fee amount is refused, keeping what was typed', t);
  await page.fill('[name=fee_amount]', '300');
  await submit(page, 'form[action="/admin/settings"]');
  const fee = await (await page.request.get('/api/annual-fee')).json();
  ok(fee.amount_cents === 30000 && fee.max_scouts === 3 && fee.scouting_year === '2027-2028', 'turning the fee back on serves the new fee', JSON.stringify(fee));

  await page.goto('/admin/catalog/item/syrup');
  await fillItem(page, { fulfillment: 'scout_delivery' });
  await submit(page, editForm('syrup'));
  await page.goto('/admin/settings');
  await page.fill('[name=local_zip_prefixes]', '');
  await page.fill('[name=local_zips]', '');
  await submit(page, 'form[action="/admin/settings"]');
  ok((await text(page)).includes('no local_zip_prefixes or local_zips are configured'), 'settings are checked with the items (no ZIPs for scout delivery)');
  await page.fill('[name=closes_at]', 'tomorrow');
  await page.fill('[name=local_zip_prefixes]', '441');
  await submit(page, 'form[action="/admin/settings"]');
  ok((await text(page)).includes('closes_at "tomorrow" is not RFC 3339'), 'an unreadable cutoff is refused');
  await page.fill('[name=closes_at]', '2020-01-01T00:00:00-05:00');
  await submit(page, 'form[action="/admin/settings"]');
  s = await shop(page);
  ok(s.open === false && (await page.request.post('/api/checkout', { data: orderBody('syrup') })).status() === 409,
    'a cutoff in the past closes the shop at once');
  await page.goto('/admin/settings');
  await page.fill('[name=closes_at]', '2099-12-31T23:59:59-05:00');
  await submit(page, 'form[action="/admin/settings"]');
  ok((await shop(page)).open === true, 'moving the cutoff forward reopens it');

  // -- Same-origin only.
  r = await page.request.post('/admin/catalog/item/syrup/delete', { form: { confirm: '1' }, headers: { Origin: 'https://evil.example' } });
  ok(r.status() === 403 && (await shopIds(page)).includes('syrup'), 'a cross-site POST is refused');

  // -- Restart: the database is the source of truth and catalog.yaml is ignored.
  const lastBy = sql(DB, 'SELECT updated_by FROM catalog_settings')[0][0];
  ok(lastBy === 'treasurer@example.org', 'the database records who last changed the catalog');
  const live = JSON.stringify(await shop(page));
  await stop();
  fs.writeFileSync(path.join(DIR, 'catalog.yaml'), SEED.replace('Seed delivery note', 'CHANGED IN FILE'));
  log = await start(DB, path.join(DIR, 'catalog.yaml'));
  ok(log().includes('the catalog file is ignored'), 'after a restart the log says catalog.yaml is ignored', log());
  ok(JSON.stringify(await shop(page)) === live, 'after a restart the shop serves exactly what was edited');
  await page.goto('/admin/catalog');
  ok((await text(page)).includes('Items (1 total, 1 offered now)'), 'the admin session survives the restart');
  await stop();
  await ctx.close();
}

// ---- Scenario 2: no catalog file, empty database -------------------------------------------------

async function unconfigured(browser) {
  const DB = 'empty.db';
  const log = await start(DB, path.join(DIR, 'does-not-exist.yaml'));
  ok(log().includes('the shop is closed until /admin/settings is saved'), 'without a catalog the server starts and says the shop is closed', log());
  const ctx = await browser.newContext({ baseURL: BASE });
  const page = await ctx.newPage();
  await withAuthenticator(ctx, page);
  let s = await shop(page);
  ok(s.open === false && s.items.length === 0, 'the shop is closed and empty');
  ok((await page.request.get('/api/annual-fee')).status() === 404, 'the annual fee page is off');

  await enroll(page, DB, 'first@example.org');
  ok((await text(page)).includes('The shop is closed: no catalog yet'), 'the overview says to set up the catalog');
  await page.goto('/admin/catalog');
  ok((await text(page)).includes('The shop is closed until the shop settings are saved'), 'the catalog page asks for the settings first');
  await page.goto('/admin/catalog/new');
  await fillItem(page, { id: 'first', name: 'First', price: '10', fulfillment: 'direct_ship', image: 'seed.png', image_alt: 'x' });
  await submit(page, 'form[action="/admin/catalog/new"]');
  ok((await text(page)).includes('Save the shop settings first'), 'items cannot be added before the settings exist');

  await page.goto('/admin/settings');
  ok(!(await page.isChecked('[name=fee_enabled]')) && (await page.inputValue('[name=closes_at]')) === '', 'the settings form starts empty');
  await page.fill('[name=closes_at]', '2099-12-31T23:59:59-05:00');
  await submit(page, 'form[action="/admin/settings"]');
  ok((await text(page)).includes('Shop settings saved.') && (await shop(page)).open === true, 'saving the settings opens the shop');

  await page.goto('/admin/catalog');
  await page.setInputFiles('form[action="/admin/catalog/images"] input[name=file]', { name: 'first.png', mimeType: 'image/png', buffer: PNG });
  await submit(page, 'form[action="/admin/catalog/images"]');
  await page.goto('/admin/catalog/new');
  await fillItem(page, { id: 'first', name: 'First', price: '10', fulfillment: 'direct_ship', image: 'first.png', image_alt: 'x' });
  await submit(page, 'form[action="/admin/catalog/new"]');
  s = await shop(page);
  ok(s.items.length === 1 && s.items[0].image_url === '/images/first.png', 'then an item with an uploaded photo is offered', JSON.stringify(s));
  await stop();
  await ctx.close();
}

// ---- Scenario 3: roles ----------------------------------------------------------------------------

/** The hrefs in the side navigation. */
async function navLinks(page) {
  return page.locator('nav.side a').evaluateAll(as => as.map(a => a.getAttribute('href')));
}
/** Whether each of `paths` opens (true) or is refused with the no-access page (false). */
async function reach(page, paths) {
  const out = {};
  for (const p of paths) {
    const r = await page.goto(p);
    out[p] = r.status() === 403 ? ((await text(page)).includes("You don't have access") ? false : 'other 403') : r.status() < 400;
  }
  return out;
}
async function newAdminPage(browser) {
  const ctx = await browser.newContext({ baseURL: BASE });
  const page = await ctx.newPage();
  page.on('pageerror', e => console.log('PAGEERROR', e.message));
  await withAuthenticator(ctx, page);
  return page;
}
const PAGES = ['/admin/catalog', '/admin/settings', '/admin/orders', '/admin/annual-fees', '/admin/invoices', '/admin/qbo-export', '/admin/users'];
const expectReach = (allowed) => Object.fromEntries(PAGES.map(p => [p, allowed.includes(p)]));

async function roles(browser) {
  const DB = 'roles.db';
  fs.writeFileSync(path.join(DIR, 'catalog.yaml'), SEED);
  await start(DB, path.join(DIR, 'catalog.yaml'));

  // -- The first admin comes from the CLI and is a superuser.
  const sup = await newAdminPage(browser);
  await enroll(sup, DB, 'super@example.org');
  ok((await text(sup)).includes('Roles: Superuser.'), 'the CLI makes a superuser by default');
  ok(JSON.stringify(await reach(sup, PAGES)) === JSON.stringify(expectReach(PAGES)), 'a superuser opens every page', JSON.stringify(await reach(sup, PAGES)));
  ok(sql(DB, "SELECT roles FROM admin_users WHERE email='super@example.org'")[0][0] === 'superuser', 'the database stores the superuser role');

  // -- A shop manager, invited from the CLI with --role.
  const shopPage = await newAdminPage(browser);
  await enroll(shopPage, DB, 'shop@example.org', ['--role', 'shop_manager']);
  let nav = await navLinks(shopPage);
  ok(['/admin/catalog', '/admin/settings', '/admin/orders', '/admin/account'].every(h => nav.includes(h))
     && !['/admin/annual-fees', '/admin/invoices', '/admin/qbo-export', '/admin/qbo-customers', '/admin/users'].some(h => nav.includes(h)),
    'a shop manager\'s menu offers the shop and orders, not money or admins', JSON.stringify(nav));
  ok(!(await text(shopPage)).includes('Annual camping fees'), 'a shop manager\'s overview leaves out the annual fees');
  let got = await reach(shopPage, PAGES);
  ok(JSON.stringify(got) === JSON.stringify(expectReach(['/admin/catalog', '/admin/settings', '/admin/orders'])),
    'a shop manager is refused the money pages and the admins page', JSON.stringify(got));
  await shopPage.goto('/admin/invoices');
  await snap(shopPage, 'no-access');
  let r = await shopPage.request.post('/admin/qbo-export', { form: { year: '2026-2027', action: 'generate' }, headers: { Origin: BASE } });
  ok(r.status() === 403, 'the server refuses a shop manager\'s QuickBooks POST too, not just the menu', r.status());
  r = await shopPage.request.post('/admin/users/invite', { form: { email: 'x@example.org', display_name: 'X', role_superuser: '1' }, headers: { Origin: BASE } });
  ok(r.status() === 403 && sql(DB, "SELECT count(*) FROM admin_invitations WHERE email='x@example.org'")[0][0] === 0,
    'a shop manager cannot invite (or make) a superuser');
  await shopPage.goto('/admin/settings');
  ok((await shopPage.locator('[name=closes_at]').count()) === 1 && (await shopPage.locator('[name=fee_enabled]').count()) === 0
     && (await shopPage.locator('[name=qbo_enabled]').count()) === 0, 'a shop manager\'s settings page has only the shop section');
  await snap(shopPage, 'settings-shop-manager');
  await shopPage.fill('[name=delivery_note]', 'From the shop manager');
  await submit(shopPage, 'form[action="/admin/settings"]');
  ok((await shop(shopPage)).delivery_note === 'From the shop manager' && (await (await shopPage.request.get('/api/annual-fee')).json()).amount_cents === 25000,
    'a shop manager saves the shop section and the fee is untouched');

  // -- A treasurer, invited on the web by the superuser.
  await sup.goto('/admin/users');
  const inv = 'form[action="/admin/users/invite"]';
  await sup.fill(`${inv} input[name=email]`, 'treasurer@example.org');
  await sup.fill(`${inv} input[name=display_name]`, 'Tess Treasurer');
  await submit(sup, inv);
  ok((await text(sup)).includes('Choose at least one role'), 'the invitation form needs a role');
  await sup.goto('/admin/users');
  await sup.fill(`${inv} input[name=email]`, 'treasurer@example.org');
  await sup.fill(`${inv} input[name=display_name]`, 'Tess Treasurer');
  await sup.check(`${inv} input[name=role_treasurer]`);
  await snap(sup, 'invite-with-roles');
  await submit(sup, inv);
  ok((await text(sup)).includes('Roles: Treasurer.'), 'the invitation link page names the roles');
  const link = await sup.inputValue('#link');
  const tres = await newAdminPage(browser);
  await enrollLink(tres, link, 'treasurer@example.org');
  nav = await navLinks(tres);
  ok(['/admin/settings', '/admin/orders', '/admin/annual-fees', '/admin/invoices', '/admin/qbo-export'].every(h => nav.includes(h))
     && !['/admin/catalog', '/admin/users'].some(h => nav.includes(h)), 'a treasurer\'s menu offers money and orders, not the catalog or admins', JSON.stringify(nav));
  got = await reach(tres, PAGES);
  ok(JSON.stringify(got) === JSON.stringify(expectReach(['/admin/settings', '/admin/orders', '/admin/annual-fees', '/admin/invoices', '/admin/qbo-export'])),
    'a treasurer is refused the catalog and the admins page', JSON.stringify(got));
  await tres.goto('/admin/settings');
  ok((await tres.locator('[name=closes_at]').count()) === 0 && (await tres.locator('[name=fee_enabled]').count()) === 1,
    'a treasurer\'s settings page has only the fee and QuickBooks sections');
  await tres.fill('[name=fee_amount]', '275');
  await submit(tres, 'form[action="/admin/settings"]');
  ok((await (await tres.request.get('/api/annual-fee')).json()).amount_cents === 27500 && (await shop(tres)).delivery_note === 'From the shop manager',
    'a treasurer saves the fee and the shop section is untouched');

  // -- The superuser changes roles on /admin/users; it applies on the next page.
  const shopId = sql(DB, "SELECT id FROM admin_users WHERE email='shop@example.org'")[0][0];
  const rolesForm = id => `form[action="/admin/users/${id}/roles"]`;
  await sup.goto('/admin/users');
  ok(await sup.isChecked(`${rolesForm(shopId)} [name=role_shop_manager]`), 'the admins page shows each admin\'s roles');
  await sup.check(`${rolesForm(shopId)} [name=role_treasurer]`);
  await submit(sup, rolesForm(shopId));
  ok((await text(sup)).includes('Roles saved.') && sql(DB, `SELECT roles FROM admin_users WHERE id=${shopId}`)[0][0] === 'treasurer,shop_manager',
    'a superuser adds a role');
  got = await reach(shopPage, ['/admin/invoices', '/admin/catalog']);
  ok(got['/admin/invoices'] === true && got['/admin/catalog'] === true, 'with both roles they get both sets of pages', JSON.stringify(got));
  await sup.goto('/admin/users');
  await sup.uncheck(`${rolesForm(shopId)} [name=role_treasurer]`);
  await sup.uncheck(`${rolesForm(shopId)} [name=role_shop_manager]`);
  await submit(sup, rolesForm(shopId));
  await shopPage.goto('/admin');
  ok((await text(shopPage)).includes('You have no role yet'), 'an admin whose roles are all taken away is told so');
  nav = await navLinks(shopPage);
  ok(JSON.stringify(nav) === '["/admin","/admin/account"]', 'and their menu has only the overview and their account', JSON.stringify(nav));
  got = await reach(shopPage, PAGES);
  ok(Object.values(got).every(v => v === false), 'and every other page refuses them', JSON.stringify(got));

  const supId = sql(DB, "SELECT id FROM admin_users WHERE email='super@example.org'")[0][0];
  await sup.goto('/admin/users');
  await sup.uncheck(`${rolesForm(supId)} [name=role_superuser]`);
  await submit(sup, rolesForm(supId));
  ok((await text(sup)).includes('You cannot remove your own superuser role') && sql(DB, `SELECT roles FROM admin_users WHERE id=${supId}`)[0][0] === 'superuser',
    'a superuser cannot drop their own superuser role');

  // -- The set-roles command (for admins who predate roles, or when no superuser is left).
  const out = execFileSync(BIN, ['set-roles', 'shop@example.org', 'shop_manager'], { env: env(DB, '/nonexistent') }).toString();
  ok(out.includes('now has: Shop manager'), 'set-roles reports the new roles', out);
  ok((await reach(shopPage, ['/admin/catalog']))['/admin/catalog'] === true, 'set-roles takes effect on the next page');
  let failed = false;
  try { execFileSync(BIN, ['set-roles', 'shop@example.org', 'root'], { env: env(DB, '/nonexistent'), stdio: 'pipe' }); } catch (_) { failed = true; }
  ok(failed && sql(DB, "SELECT roles FROM admin_users WHERE email='shop@example.org'")[0][0] === 'shop_manager', 'set-roles refuses an unknown role and changes nothing');
  await stop();
}

(async () => {
  if (!fs.existsSync(BIN)) throw new Error(`no binary at ${BIN}: run cargo build -p t15-fundraiser (or set T15_BIN)`);
  console.log(`work dir: ${DIR}`);
  const browser = await chromium.launch();
  try {
    await seeded(browser);
    await unconfigured(browser);
    await roles(browser);
  } finally {
    await stop();
    await browser.close();
  }
  console.log(failures === 0 ? 'ALL PASSED' : `${failures} FAILED`);
  if (failures === 0 && !process.env.E2E_KEEP) fs.rmSync(DIR, { recursive: true, force: true });
  else console.log(`kept ${DIR} (screenshots, server logs, databases)`);
  process.exit(failures ? 1 : 0);
})().catch(async e => { console.error('SCRIPT ERROR', e); await stop(); console.log(`kept ${DIR}`); process.exit(2); });
