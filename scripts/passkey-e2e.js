// Real-browser check of the passkey admin flow, using Chromium's virtual authenticator.
// The unit and API tests use a software authenticator and cannot catch browser behaviour
// (e.g. the `Origin: null` a no-referrer policy causes, found by this script).
//
//   export E2E_DIR=$(mktemp -d)   # scratch dir
//   export BASE_URL=http://localhost:8099 BIND_ADDR=127.0.0.1:8099 DATABASE_PATH=$E2E_DIR/e2e.db \
//          STRIPE_SECRET_KEY=sk_test_x STRIPE_WEBHOOK_SECRET=whsec_x FRONTEND_DIR=$E2E_DIR
//   t15-fundraiser invite-admin first@example.org --name "First Admin" > $E2E_DIR/invite.txt
//   t15-fundraiser serve &
//   node scripts/passkey-e2e.js   # needs `playwright` (npm i playwright) and python3
//
// Run it against a throwaway database: it edits `admin_sessions` rows directly to simulate a stale
// passkey check, and creates and disables a second admin.
const { chromium } = require('playwright');
const { execSync } = require('child_process');
const fs = require('fs');
const S = process.env.E2E_DIR; // holds invite.txt (output of `invite-admin`) and e2e.db (DATABASE_PATH); screenshots land here
const BASE = process.env.E2E_BASE || 'http://localhost:8099'; // must equal the server's BASE_URL
const inviteLink = fs.readFileSync(S + '/invite.txt', 'utf8').match(/http:\/\/\S+/)[0];

let failures = 0;
function ok(cond, msg) { console.log((cond ? 'PASS ' : 'FAIL ') + msg); if (!cond) failures++; }
async function text(page) { return (await page.locator('body').innerText()).replace(/\s+/g, ' '); }

async function withAuthenticator(context, page) {
  const cdp = await context.newCDPSession(page);
  await cdp.send('WebAuthn.enable');
  const added = await cdp.send('WebAuthn.addVirtualAuthenticator', {
    options: { protocol: 'ctap2', transport: 'internal', hasResidentKey: true,
               hasUserVerification: true, isUserVerified: true, automaticPresenceSimulation: true },
  });
  cdp.authId = added.authenticatorId;
  cdp.clear = async () => {
    const { credentials } = await cdp.send('WebAuthn.getCredentials', { authenticatorId: cdp.authId });
    for (const c of credentials) await cdp.send('WebAuthn.removeCredential', { authenticatorId: cdp.authId, credentialId: c.credentialId });
  };
  return cdp;
}

(async () => {
  const browser = await chromium.launch();
  const ctx = await browser.newContext({ baseURL: BASE });
  const page = await ctx.newPage();
  page.on('response', async r => { if (r.status() === 403) { const rq = r.request(); console.log('403', rq.method(), r.url(), 'origin=', JSON.stringify(rq.headers()['origin']), 'ctype=', rq.headers()['content-type'], 'body=', (await r.text().catch(()=>'')).slice(0,300).replace(/\s+/g,' ')); } });
  page.on('pageerror', e => console.log('PAGEERROR', e.message));
  page.on('console', m => { if (m.type() === 'error') console.log('CONSOLE', m.text()); });
  const cdp1 = await withAuthenticator(ctx, page);

  // 1. Accept the invitation: GET shows the form, finish shows the codes once.
  await page.goto(inviteLink);
  ok((await text(page)).includes('first@example.org'), 'invite page shows the invited email');
  await page.screenshot({ path: S + '/1-invite.png' });
  await page.locator('form[data-passkey-register] [type=submit]').click();
  await page.waitForFunction(() => /[A-Z2-7]{4}-[A-Z2-7]{4}-[A-Z2-7]{4}-[A-Z2-7]{4}/.test(document.body.innerText), null, { timeout: 15000 })
    .catch(async e => { console.log('no codes; page says:', (await text(page)).slice(0, 400)); });
  const body1 = await text(page);
  const codes = body1.match(/[A-Z2-7]{4}-[A-Z2-7]{4}-[A-Z2-7]{4}-[A-Z2-7]{4}/g) || [];
  ok(codes.length === 10, `ten recovery codes shown after enrolling (got ${codes.length})`);
  await page.screenshot({ path: S + '/2-codes.png' });

  // 2. The invitation link is now dead.
  const p2 = await ctx.newPage();
  const r = await p2.goto(inviteLink);
  ok(r.status() === 410, `used invitation link answers 410 (got ${r.status()})`);
  await p2.close();

  // 3. Signed in already.
  await page.goto('/admin');
  ok((await text(page)).includes('Signed in as first@example.org'), '/admin shows signed in after enrolling');

  // 4. Log out, then sign in with the passkey.
  await page.locator('form[action="/admin/logout"] button').click();
  await page.waitForLoadState();
  await page.goto('/admin');
  ok(await page.locator('[data-passkey-login]').count() === 1, 'signed out after logout');
  await page.locator('[data-passkey-login]').click();
  await page.waitForURL('**/admin', { timeout: 15000 }).catch(() => {});
  await page.waitForFunction(() => document.body.innerText.includes('Signed in as'), null, { timeout: 15000 }).catch(() => {});
  ok((await text(page)).includes('Signed in as first@example.org'), 'passkey sign-in works (discoverable, no email typed)');
  await page.screenshot({ path: S + '/3-home.png' });

  // 5. Invite a second admin (step-up form).
  await page.goto('/admin/users');
  await page.fill('form[action="/admin/users/invite"] input[name=email]', 'second@example.org');
  await page.fill('form[action="/admin/users/invite"] input[name=display_name]', 'Second Admin');
  await page.check('form[action="/admin/users/invite"] input[name=role_treasurer]');
  await page.locator('form[action="/admin/users/invite"] [type=submit]').click();
  await page.waitForFunction(() => /\/admin\/invite\//.test(document.body.innerText) || /\/admin\/invite\//.test(document.documentElement.innerHTML), null, { timeout: 15000 }).catch(() => {});
  const inviteHtml = await page.content();
  const link2 = (inviteHtml.match(/https?:\/\/[^"'<\s]+\/admin\/invite\/[A-Za-z0-9_-]+/) || [])[0];
  ok(!!link2, 'invite form produced a link');
  await page.screenshot({ path: S + '/4-invite-created.png' });

  // 6. Account page lists one passkey; add a second one.
  await page.goto('/admin/account');
  ok((await text(page)).includes('Passkey'), 'account page lists the first passkey');
  await cdp1.clear(); // a second device: it does not hold the credential the server excludes
  await page.fill('form[data-passkey-register] input[name=nickname]', 'Second key');
  await page.locator('form[data-passkey-register] [type=submit]').click();
  await page.waitForFunction(() => document.body.innerText.includes('Second key'), null, { timeout: 15000 }).catch(() => {});
  if (!(await text(page)).includes('Second key')) console.log('PAGE:', (await text(page)).slice(0, 500));
  ok((await text(page)).includes('Second key'), 'added a second passkey from the account page');

  // 7. Stale verification: the add-passkey flow must step up by itself and retry.
  execSync(`python3 - <<'EOF'\nimport sqlite3\nc=sqlite3.connect('${S}/e2e.db')\nc.execute("UPDATE admin_sessions SET last_verified_at='2020-01-01T00:00:00Z'")\nc.commit()\nEOF`);
  await page.goto('/admin/account');
  let starts = 0;
  await page.route('**/admin/account/passkeys/start', async route => {
    starts++;
    if (starts === 2) await cdp1.clear(); // the step-up assertion already used the old key
    await route.continue();
  });
  await page.fill('form[data-passkey-register] input[name=nickname]', 'Third key');
  await page.locator('form[data-passkey-register] [type=submit]').click();
  await page.waitForFunction(() => document.body.innerText.includes('Third key'), null, { timeout: 20000 }).catch(() => {});
  ok(starts === 2, `stale session: start was retried once after the passkey check (starts=${starts})`);
  ok((await text(page)).includes('Third key'), 'stale session: add-passkey stepped up automatically and succeeded');

  // 8. Stale verification on a plain form: step-up form runs the check, then submits.
  execSync(`python3 - <<'EOF'\nimport sqlite3\nc=sqlite3.connect('${S}/e2e.db')\nc.execute("UPDATE admin_sessions SET last_verified_at='2020-01-01T00:00:00Z'")\nc.commit()\nEOF`);
  await page.goto('/admin/account');
  const before = await page.locator('form[action$="/remove"]').count();
  await page.locator('form[action$="/remove"]').first().locator('[type=submit]').click();
  await page.waitForLoadState('networkidle');
  await page.goto('/admin/account');
  const after = await page.locator('form[action$="/remove"]').count();
  ok(after === before - 1, `stale session: remove-passkey form stepped up and removed one (${before} -> ${after})`);

  // 9. Recovery code sign-in from a fresh browser with no authenticator.
  const ctx2 = await browser.newContext({ baseURL: BASE });
  const rp = await ctx2.newPage();
  await rp.goto('/admin/recover');
  await rp.fill('input[name=email]', 'first@example.org');
  await rp.fill('input[name=code]', codes[0].toLowerCase().replace(/-/g, ' '));
  await rp.locator('[type=submit]').click();
  await rp.waitForURL('**/admin/account**', { timeout: 15000 }).catch(() => {});
  ok(rp.url().includes('notice=recovered'), 'recovery code signs in and lands on the account page');
  ok((await text(rp)).toLowerCase().includes('recovery'), 'account page shows the recovery notice');
  await rp.screenshot({ path: S + '/5-recovered.png' });
  // reuse fails
  const ctx3 = await browser.newContext({ baseURL: BASE });
  const rp3 = await ctx3.newPage();
  await rp3.goto('/admin/recover');
  await rp3.fill('input[name=email]', 'first@example.org');
  await rp3.fill('input[name=code]', codes[0]);
  await rp3.locator('[type=submit]').click();
  await rp3.waitForLoadState();
  ok(!rp3.url().includes('/admin/account'), 'a used recovery code is refused');

  // 10. Second admin enrolls, then the first disables them.
  const ctx4 = await browser.newContext({ baseURL: BASE });
  const sp = await ctx4.newPage();
  await withAuthenticator(ctx4, sp);
  await sp.goto(link2);
  await sp.locator('form[data-passkey-register] [type=submit]').click();
  await sp.waitForFunction(() => /[A-Z2-7]{4}-[A-Z2-7]{4}-/.test(document.body.innerText), null, { timeout: 15000 }).catch(() => {});
  await sp.goto('/admin');
  ok((await text(sp)).includes('Signed in as second@example.org'), 'second admin enrolled from the copied link');
  await page.goto('/admin/users');
  await page.locator('form[action$="/disable"] [type=submit]').first().click();
  await page.waitForLoadState('networkidle');
  await sp.goto('/admin');
  ok(await sp.locator('[data-passkey-login]').count() === 1, 'disabled admin is signed out immediately');

  await browser.close();
  console.log(failures === 0 ? 'ALL PASSED' : `${failures} FAILED`);
  process.exit(failures ? 1 : 0);
})().catch(e => { console.error('SCRIPT ERROR', e); process.exit(2); });
