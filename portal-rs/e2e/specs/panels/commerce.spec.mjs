import {createHash, randomBytes} from 'node:crypto';
import {expect, test} from '../../fixtures.mjs';
import {csrfRejected, pool} from '../../helpers.mjs';
import {catalogCommand, importGameCatalog, uuid7} from '../../staff-commerce-helpers.mjs';
import {query, unique} from '../../staff-rbac-helpers.mjs';

const origin = process.env.PORTAL_E2E_ORIGIN || 'https://localhost:18443';
const digest = value => createHash('sha256').update(value).digest();

async function actor(context, lang, staffRole) {
  const session = randomBytes(32).toString('hex');
  const csrf = randomBytes(32).toString('hex');
  const grant = randomBytes(32).toString('hex');
  const [{id, password_hash}] = await query(
    `INSERT INTO accounts(email,password_hash,status,email_verified_at,locale)
     VALUES ($1,'commerce-test-only','active',now(),$2) RETURNING id,password_hash`,
    [`${unique()}@example.test`, lang],
  );
  if (staffRole) {
    await query("INSERT INTO account_roles(account_id,role_id) SELECT $1,id FROM roles WHERE key=$2", [id, staffRole]);
    const [{generation}] = await query(
      'INSERT INTO account_mfa_totp(account_id,secret,confirmed) VALUES($1,$2,true) RETURNING generation',
      [id, randomBytes(32)],
    );
    await query(
      `INSERT INTO account_mfa_tokens(token_hash,account_id,generation,credential_hash,purpose,expires_at)
       VALUES($1,$2,$3,$4,'grant',clock_timestamp()+interval '15 minutes')`,
      [digest(grant), id, generation, digest(password_hash)],
    );
  }
  await query(
    `INSERT INTO web_sessions(id_hash,account_id,idle_expires_at,absolute_expires_at,user_agent_summary,csrf_token,data,authorization_generation)
     SELECT $1,id,now()+interval '15 minutes',now()+interval '1 hour','commerce test',$3,$4,native_security_generation
     FROM accounts WHERE id=$2`,
    [digest(session), id, csrf, JSON.stringify(staffRole ? {mfa_grant: grant} : {})],
  );
  await context.addCookies([{name: '__Host-oteryn_session', value: session, url: origin, secure: true, httpOnly: true}]);
  return {id, csrf};
}

async function open(page, path, status = 200) {
  expect((await page.goto(path, {waitUntil: 'domcontentloaded'})).status()).toBe(status);
}
async function width(page) {
  expect(await page.evaluate(() => document.documentElement.scrollWidth)).toBeLessThanOrEqual(page.viewportSize().width);
}
async function post(page, path, form, status) {
  const response = await page.request.post(path, {form, headers: {origin}, maxRedirects: 0});
  expect(response.status()).toBe(status);
}

test('store orders and delivery are scoped to the signed-in buyer', async ({page, browser}, info) => {
  const lang = info.project.metadata.locale;
  const {id: buyer} = await actor(page.context(), lang);
  const sellerContext = await browser.newContext({baseURL: origin, locale: lang});
  const order = uuid7();
  const request = uuid7();
  const operation = uuid7();
  const line = uuid7();
  const entitlement = uuid7();
  const delivery = uuid7();
  const revision = digest(order).toString('hex');
  const offer = `test.order.${order}`;
  const db = pool();
  const conn = await db.connect();
  try {
    await conn.query('BEGIN');
    await conn.query('INSERT INTO wallet_accounts(account_id) VALUES($1)', [buyer]);
    await conn.query("INSERT INTO wallet_operations(id,kind,account_id,amount) VALUES($1,'store_purchase',$2,-17)", [operation, buyer]);
    await conn.query("INSERT INTO store_purchase_requests(purchase_request_id,account_id,request_bytes,request_digest,result,answer_bytes) VALUES($1,$2,'{}',$3,'ACCEPTED','{}')", [request, buyer, revision]);
    await conn.query("INSERT INTO store_price_list_imports(catalog_revision,canonical_bytes,imported_by) VALUES($1,'{}',$2)", [revision, buyer]);
    await conn.query("INSERT INTO store_offers(catalog_revision,offer_key,currency,unit_price,max_quantity,purchasable,canonical_bytes) VALUES($1,$2,'COINS',17,1,true,'{}')", [revision, offer]);
    await conn.query("INSERT INTO store_orders(order_id,purchase_request_id,account_id,character_id,world_id,wallet_operation_id,wallet_idempotency_key,currency,total_price) VALUES($1,$2,$3,$4,$5,$6,$7,'COINS',17)", [order, request, buyer, uuid7(), uuid7(), operation, order]);
    await conn.query('INSERT INTO store_order_lines(line_id,order_id,catalog_revision,offer_key,quantity,unit_price) VALUES($1,$2,$3,$4,1,17)', [line, order, revision, offer]);
    await conn.query("INSERT INTO store_fulfilment_units(entitlement_id,line_id,unit_index,account_id,product_id,product_version,unit_kind,grant_key,grant_revision,quantity) VALUES($1,$2,0,$3,'premium.test','1','PREMIUM_TIME','test','1',1)", [entitlement, line, buyer]);
    await conn.query(`INSERT INTO store_operations(operation_id,issuer_authority,operation_kind,entitlement_id,intent_bytes,binding_digest,state)
      VALUES($1,'OTERYN_PLATFORM_STORE_AUTHORITY','DELIVER',$2,'{}',$3,'REJECTED')`, [delivery, entitlement, revision]);
    await conn.query(`INSERT INTO store_receipts(receipt_id,issuer_authority,operation_id,operation_kind,receipt_bytes,receipt_digest,binding_digest,outcome,result_code,recovery_generation,decided_at)
      VALUES($1,'OTERYN_PLATFORM_STORE_AUTHORITY',$2,'DELIVER','{}',$3,$3,'REJECTED','test',1,1)`, [uuid7(), delivery, revision]);
    await conn.query('COMMIT');
    const base = `/${lang}/account/store-orders`;
    await open(page, '/account');
    await expect(page.locator(`a[href="${base}"]`).first()).toBeVisible();
    await open(page, base);
    await expect(page.getByRole('link', {name: offer})).toBeVisible();
    await width(page);
    await page.getByRole('link', {name: offer}).click();
    await expect(page.locator('main')).toContainText('premium.test');
    await expect(page.locator('main')).toContainText(lang === 'pl' ? 'Oczekuje na dostawę' : 'Awaiting delivery');
    await expect(page.locator('main')).toContainText(lang === 'pl' ? 'Ostatnie potwierdzenie odrzucono' : 'Latest receipt rejected');
    await expect(page.locator('main')).toContainText(/\d{4}-\d{2}-\d{2} .*UTC/);
    await width(page);
    await open(page, `${base}/bad-id`, 422);
    await open(page, `${base}?before=bad-id`, 422);

    await actor(sellerContext, lang);
    const other = await sellerContext.newPage();
    await open(other, base);
    await expect(other.locator('main')).not.toContainText(offer);
    await open(other, `${base}/${order}`, 404);
    await expect(other.locator('main')).not.toContainText(offer);
    const disabledOrigin = process.env.PORTAL_E2E_NATIVE_PANEL_OFF_ORIGIN;
    expect(disabledOrigin).toBeTruthy();
    await open(page, `${disabledOrigin}/account`);
    await expect(page.locator(`a[href="${base}"]`)).toHaveCount(0);
    await open(page, `${disabledOrigin}${base}`, 404);
    await open(page, `${disabledOrigin}${base}/${order}`, 404);
    await query('UPDATE accounts SET email_verified_at=NULL WHERE id=$1', [buyer]);
    for (const path of [base, `${base}/${order}`]) {
      const response = await page.goto(path, {waitUntil: 'domcontentloaded'});
      expect(response.status()).toBe(403);
      expect(response.headers()['cache-control']).toBe('no-store');
      await expect(page.locator('main')).not.toContainText(offer);
    }
  } finally {
    await conn.query('ROLLBACK');
    conn.release();
    await db.end();
    await sellerContext.close();
  }
});

test('staff stage proposals and activate verified Game revisions with replay fencing', async ({page, browser}, info) => {
  const lang = info.project.metadata.locale;
  const opts = {baseURL: origin, locale: lang, viewport: info.project.use.viewport};
  const staffContext = await browser.newContext(opts);
  const importContext = await browser.newContext(opts);
  const offers = `/admin/store-catalog?lang=${lang}`;
  const activation = `/admin/store-activation?lang=${lang}`;
  const [{catalog_revision: previous}] = await query('SELECT catalog_revision FROM store_active_catalog WHERE id=1');
  try {
    const {id} = await actor(staffContext, lang, 'platform_admin');
    const admin = await staffContext.newPage();
    const importRole = unique();
    const [{id: importRoleId}] = await query('INSERT INTO roles(key) VALUES($1) RETURNING id', [importRole]);
    await query("INSERT INTO role_permissions(role_id,permission) VALUES($1,'admin.access'),($1,'store.catalog.import')", [importRoleId]);
    const {id: importerId, csrf: importCsrf} = await actor(importContext, lang, importRole);
    const importer = await importContext.newPage();
    const {csrf: refusedCsrf} = await actor(page.context(), lang, 'security_admin');
    const offer = `commerce.${unique()}`;
    const current = importGameCatalog(id, offer, 21);
    const verified = importGameCatalog(id, offer, 41);
    catalogCommand(['activate', current], id);
    await open(page, offers, 403);
    await open(page, activation, 403);
    await open(admin, '/admin');
    await expect(admin.locator(`nav[data-panel=admin] a[href="${offers}"]`)).toBeVisible();
    await expect(admin.locator(`nav[data-panel=admin] a[href="${activation}"]`)).toBeVisible();
    await open(admin, `${offers}&unexpected=true`, 400);
    await open(admin, `${activation}&unexpected=true`, 400);
    const opposite = lang === 'pl' ? 'en' : 'pl';
    await staffContext.addCookies([{name: 'portal_language', value: opposite, url: origin}]);
    await open(admin, offers);
    await expect(admin.locator('html')).toHaveAttribute('lang', lang);
    await expect(admin.locator(`header form[action="/${lang}/logout"]`).first()).toBeAttached();
    await expect(admin.locator(`header form[action="/${opposite}/logout"]`)).toHaveCount(0);
    await expect(admin.locator('main')).toContainText(offer);
    const item = admin.locator('main article').filter({hasText: offer});
    await expect(item).toContainText(lang === 'pl'
      ? 'Flaga zakupu w katalogu · Dostępna do zakupu'
      : 'Catalog purchase flag · Available for purchase');
    await expect(item).toContainText(lang === 'pl'
      ? 'Zakup w sklepie przeglądarkowym · Niedostępna do zakupu'
      : 'Browser Store checkout · Unavailable for purchase');
    await width(admin);
    const stage = admin.locator('main form');
    await expect(item.getByRole('button', {name: lang === 'pl' ? 'Zapisz propozycję ceny' : 'Save price proposal'})).toBeVisible();
    const csrf = await stage.locator('[name=_csrf]').inputValue();
    const fields = {_csrf: csrf, current, offer, price: '31', reason: 'price_correction'};
    await csrfRejected(admin, offers, fields);
    await post(admin, offers, {...fields, price: '-1'}, 422);
    await post(admin, offers, {...fields, reason: 'short'}, 422);
    await post(page, offers, {...fields, _csrf: refusedCsrf}, 403);
    await post(admin, offers, fields, 303);
    await post(admin, offers, fields, 303);
    await open(importer, offers);
    await post(importer, offers, {...fields, _csrf: importCsrf, price: '32'}, 303);
    await open(importer, activation, 403);
    expect(await query('SELECT unit_price::int AS price FROM store_price_proposals WHERE base_revision=$1 AND offer_key=$2 ORDER BY unit_price', [current, offer])).toEqual([{price: 31}, {price: 32}]);
    expect(await query("SELECT staff_reason FROM audit_log WHERE actor=$1 AND action='store.catalog.price.staged'", [importerId]))
      .toEqual([{staff_reason: 'price_correction'}]);
    expect(await query('SELECT 1 FROM store_offers WHERE offer_key=$1 AND unit_price=31', [offer])).toEqual([]);
    expect((await query('SELECT catalog_revision FROM store_active_catalog WHERE id=1'))[0].catalog_revision).toBe(current);
    await open(admin, offers);
    await expect(admin.locator('main')).toContainText(`${offer} · 31 COINS`);

    async function activationForm(revision) {
      await open(admin, activation);
      const card = admin.locator('article').filter({hasText: revision});
      await expect(card).toContainText(revision === verified ? '21 → 41' : '41 → 21');
      await width(admin);
      const fields = await card.locator('form').evaluate(form => Object.fromEntries(new FormData(form)));
      return {...fields, reason: 'game_catalog_verified'};
    }
    const activate = await activationForm(verified);
    await csrfRejected(admin, activation, activate);
    await post(admin, activation, {...activate, revision: 'bad'}, 422);
    await post(page, activation, {...activate, _csrf: refusedCsrf}, 403);
    await post(importer, activation, {...activate, _csrf: importCsrf}, 403);
    await post(admin, activation, activate, 303);
    const returnToA = await activationForm(current);
    await post(admin, activation, returnToA, 303);
    await post(admin, activation, activate, 409);
    expect((await query('SELECT catalog_revision FROM store_active_catalog WHERE id=1'))[0].catalog_revision).toBe(current);
    const audit = await query("SELECT action,before,after FROM audit_log WHERE actor=$1 AND staff_reason IS NOT NULL AND action IN ('store.catalog.price.staged','store.catalog.activated') ORDER BY created_at", [id]);
    expect(audit.map(row => row.action)).toEqual(['store.catalog.price.staged', 'store.catalog.activated', 'store.catalog.activated']);
    expect(audit[0].before.unit_price).toBe(21);
    expect(audit[0].after.unit_price).toBe(31);
  } finally {
    await query('UPDATE store_active_catalog SET catalog_revision=$1 WHERE id=1', [previous]);
    await importContext.close();
    await staffContext.close();
  }
});

test('payment review supports scoped search, reconciliation, and four-eyes refund', async ({page, browser}, info) => {
  const lang = info.project.metadata.locale;
  const {id: account, csrf: refusedCsrf} = await actor(page.context(), lang, 'security_admin');
  const opts = {baseURL: origin, locale: lang, viewport: info.project.use.viewport};
  const staff = await browser.newContext(opts);
  const reviewer = await browser.newContext(opts);
  try {
    const {csrf} = await actor(staff, lang, 'platform_admin');
    const {id: reviewerId, csrf: reviewerCsrf} = await actor(reviewer, lang, 'platform_admin');
    const admin = await staff.newPage();
    const second = await reviewer.newPage();
    const intent = uuid7();
    await query("INSERT INTO payment_intents(id,account_id,provider,provider_reference,amount,currency,state) VALUES($1,$2,'test',$3,250,'PLN','succeeded')", [intent, account, `test-${intent}`]);
    const base = `/admin/payment-review?lang=${lang}`;
    await open(page, base, 403);
    await open(admin, '/admin');
    await expect(admin.locator(`nav[data-panel=admin] a[href="${base}"]`)).toBeVisible();
    await open(admin, `${base}&account=${account}`);
    await expect(admin.getByRole('button', {name: lang === 'pl' ? 'Szukaj' : 'Search'})).toBeVisible();
    await expect(admin.getByRole('link', {name: intent})).toBeVisible();
    await width(admin);
    await admin.getByRole('link', {name: intent}).click();
    await expect(admin.locator('main')).toContainText('2.50 PLN');
    await expect(admin.locator('main')).toContainText(account);
    await width(admin);
    await open(admin, `${base}&id=invalid`, 422);
    await open(admin, `${base}&id=${uuid7()}`, 404);
    await open(admin, `${base}&queue=true`);
    const state = lang === 'pl' ? 'chargeback' : 'refunded';
    async function createCoinOrder(state) {
      const reversed = uuid7();
      const quote = uuid7();
      const order = uuid7();
      const packageId = uuid7();
      const invoice = uuid7();
      const kind = state === 'chargeback' ? state : 'refund';
      await query("INSERT INTO payment_intents(id,account_id,provider,provider_reference,amount,currency,state) VALUES($1,$2,'test',$3,250,'EUR',$4)",
        [reversed, account, `test-${reversed}`, state]);
      await query("INSERT INTO invoices(id,intent_id,account_id,amount,currency) VALUES($1,$2,$3,250,'EUR')", [invoice, reversed, account]);
      await query("INSERT INTO coin_purchase_quotes(id,payer_account_id,package_id,coins,minor_units,currency,exponent,environment,expires_at) VALUES($1,$2,$3,25,250,'EUR',3,'testing',now())",
        [quote, account, packageId]);
      await query(`INSERT INTO coin_purchase_orders(id,payer_account_id,request_id,quote_id,package_id,coins,minor_units,currency,exponent,environment,payment_intent_id,state,receipt_id,review_required,code)
        VALUES($1,$2,$3,$4,$5,25,250,'EUR',3,'testing',$6,$7,$8,$9,'review')`,
        [order, account, uuid7(), quote, packageId, reversed, state === 'succeeded' ? 'paid' : state,
          invoice, state !== 'succeeded']);
      if (state !== 'succeeded') {
        await query("INSERT INTO coin_purchase_reversals(id,order_id,payer_account_id,kind,provider,provider_event_id,coins,debited,outcome) VALUES($1,$2,$3,$4,'test',$5,25,0,'held')",
          [uuid7(), order, account, kind, reversed]);
      }
      return {reversed, order};
    }
    const nativeRefund = await createCoinOrder('succeeded');
    // Seed the paid lot. The staff approval must book the debit and enqueue its job.
    await query(`WITH wallet AS (
        INSERT INTO wallet_accounts(account_id) VALUES($1) RETURNING account_id
      ), credit AS (
        INSERT INTO wallet_operations(id,kind,account_id,amount)
        SELECT $2,'top_up',account_id,25 FROM wallet RETURNING id,account_id,amount
      ), entry AS (
        INSERT INTO wallet_entries(id,operation_id,account_id,available_delta,reserved_delta)
        SELECT uuidv7(),id,account_id,amount,0 FROM credit
      )
      INSERT INTO wallet_purchase_lots(purchase_id,account_id,credit_operation_id,provider,capture_id,
        method_code,sandbox,purchased_at,matures_at,hold_days,policy_revision,credited,remaining)
      SELECT $3,account_id,id,'test',id::text,'test:sandbox',true,now(),now(),0,'fixture',amount,amount
      FROM credit`, [account, nativeRefund.reversed, nativeRefund.order]);
    const refundOperation = uuid7();
    const nativeRequest = '/admin/commerce/refund-coins';
    const nativeFields = {
      _csrf: csrf, target: nativeRefund.reversed, request_id: refundOperation, amount: '25', reason: 'refund_requested',
    };
    await csrfRejected(admin, nativeRequest, nativeFields);
    await post(admin, nativeRequest, {...nativeFields, amount: '0'}, 422);
    await post(page, nativeRequest, {...nativeFields, _csrf: refusedCsrf}, 403);
    await post(admin, nativeRequest, nativeFields, 303);
    await open(admin, `${base}&id=${nativeRefund.reversed}`);
    await expect(admin.locator('main')).toContainText('0.250 EUR');
    await expect(admin.locator('main')).toContainText(lang === 'pl' ? 'Oczekuje na drugą osobę zatwierdzającą' : 'Awaiting second reviewer');
    const exactVersion = await admin.locator('input[name=version]').inputValue();
    const nativeApproval = `/admin/commerce/approvals/${refundOperation}`;
    const nativeDecision = {reason: 'refund_verified', _csrf: reviewerCsrf};
    await open(second, '/admin/commerce');
    const nativeApprovalForm = second.locator(`form[action="${nativeApproval}"]`);
    const refundAmountLabel = lang === 'pl' ? 'Kwota zwrotu' : 'Refund amount';
    await expect(nativeApprovalForm.getByText(`${refundAmountLabel}: 0.250 EUR`, {exact: true})).toBeVisible();
    await csrfRejected(second, nativeApproval, nativeDecision);
    await post(admin, nativeApproval, {...nativeDecision, _csrf: csrf}, 403);
    // Defer only this order's new job before it can be claimed by the separate worker.
    expect(nativeRefund.order).toMatch(/^[0-9a-f]{8}(?:-[0-9a-f]{4}){3}-[0-9a-f]{12}$/);
    const schedule = `coin_refund_${nativeRefund.order.replaceAll('-', '')}`;
    let queuedVersion;
    try {
      await query(`
        CREATE FUNCTION ${schedule}() RETURNS trigger LANGUAGE plpgsql AS $$
        BEGIN
          NEW.run_after := 'infinity'::timestamptz;
          RETURN NEW;
        END;
        $$;
        CREATE TRIGGER ${schedule} BEFORE INSERT ON outbox FOR EACH ROW
        WHEN (NEW.kind='payments.coin_refund' AND NEW.idempotency_key='${nativeRefund.order}')
        EXECUTE FUNCTION ${schedule}();
      `);
      await post(second, nativeApproval, nativeDecision, 303);
      await post(second, nativeApproval, nativeDecision, 303);
      await open(admin, `${base}&id=${nativeRefund.reversed}`);
      queuedVersion = await admin.locator('input[name=version]').inputValue();
      await open(admin, `${base}&queue=true`);
      await expect(admin.getByRole('link', {name: nativeRefund.reversed})).toHaveCount(0);
      expect(await query(`UPDATE outbox AS job
        SET state='dead',attempts=job.max_attempts,run_after=now(),updated_at=now()
        FROM wallet_operations AS booking JOIN wallet_lot_allocations AS allocation
          ON allocation.operation_id=booking.id
        WHERE job.kind='payments.coin_refund' AND job.idempotency_key=$1::uuid::text
          AND job.state='pending' AND job.attempts=0
          AND job.payload->>'request_id'=booking.id::text AND allocation.purchase_id=$1::uuid
          AND booking.id=$2 AND booking.account_id=$3 AND booking.reason='coin-purchase-refund'
        RETURNING booking.amount::int AS debit, allocation.coins::int AS coins`,
      [nativeRefund.order, refundOperation, account])).toEqual([{debit: -25, coins: 25}]);
    } finally {
      await query(`DROP TRIGGER IF EXISTS ${schedule} ON outbox; DROP FUNCTION IF EXISTS ${schedule}();`);
    }
    await open(admin, `${base}&queue=true`);
    await admin.getByRole('link', {name: nativeRefund.reversed}).click();
    await expect(admin.locator('main')).toContainText(lang === 'pl' ? 'Wyczerpano próby przekazania zwrotu operatorowi' : 'Provider delivery attempts exhausted');
    const exhaustedVersion = await admin.locator('input[name=version]').inputValue();
    expect(exhaustedVersion).not.toBe(exactVersion);
    expect(exhaustedVersion).not.toBe(queuedVersion);
    const firstReversal = await createCoinOrder(state);
    const {reversed, order} = await createCoinOrder(state);
    const [{hold_id: hold}] = await query("INSERT INTO coin_purchase_holds(account_id,order_id,reason) VALUES($1,$2,'reversal_insufficient_balance') RETURNING hold_id", [account, firstReversal.order]);
    // A review from the historical handler is visible, but has no evidence version.
    await query(`INSERT INTO commerce_operations(id,actor_id,target_id,command,reason_sha256,requires_approval,result)
      VALUES($1,$2,$3,'{"kind":"reconcile"}',repeat('a',64),false,
        jsonb_build_object('resolution_code','reviewed_no_payment_state_change'))`, [uuid7(), reviewerId, reversed]);
    await open(admin, `${base}&queue=true`);
    await admin.getByRole('link', {name: reversed}).click();
    await expect(admin.locator('main')).toContainText('0.250 EUR');
    await expect(admin.locator('main')).toContainText('25 COINS');
    await expect(admin.locator('main')).toContainText(lang === 'pl' ? 'Blokada zakupów' : 'Purchase hold');
    await expect(admin.locator('main')).toContainText(lang === 'pl' ? 'Obciążenie zwrotne' : 'Refund reversal');
    if (state === 'refunded') await expect(admin.locator('main')).toContainText('Refund settlement verified');
    await width(admin);

    const reconcile = '/admin/payment-review';
    const reviewForm = admin.locator(`form[action^="${reconcile}?"]`);
    const readReview = async () => ({
      ...await reviewForm.evaluate(form => Object.fromEntries(new FormData(form))),
      reason: 'evidence_reviewed',
    });
    for (const path of ['/admin/payment-review', '/admin/commerce/reconcile']) {
      const invalid = await admin.request.post(`${path}?lang=${lang}`, {
        form: {...await readReview(), version: 'unversioned-evidence'},
        headers: {origin, accept: 'text/html'}, maxRedirects: 0,
      });
      expect(invalid.status()).toBe(422);
      expect(await invalid.text()).toContain(`<html lang="${lang}"`);
    }
    const staleReview = await readReview();
    // An order revision can change without a payment-state transition.
    await query('UPDATE coin_purchase_orders SET revision=revision+1 WHERE id=$1', [order]);
    await post(admin, reconcile, staleReview, 409);
    expect(await query("SELECT id FROM commerce_operations WHERE id=$1", [staleReview.request_id])).toEqual([]);
    await open(admin, `${base}&id=${reversed}`);
    await expect(admin.locator('main')).toContainText(lang === 'pl' ? 'Ostatnia zapisana weryfikacja' : 'Last review recorded');
    const beforeCredit = await readReview();
    const adjustment = uuid7();
    await post(admin, '/admin/commerce/adjust', {
      _csrf: csrf, target: account, request_id: adjustment, amount: '30',
      reason: 'Exercise repayment from wallet credit',
    }, 303);
    const adjustmentApproval = `/admin/commerce/approvals/${adjustment}`;
    await open(second, '/admin/commerce');
    await csrfRejected(second, adjustmentApproval, {reason: 'value_verified'});
    await post(second, adjustmentApproval, {_csrf: reviewerCsrf}, 422);
    await post(second, adjustmentApproval, {_csrf: reviewerCsrf, reason: 'value_withdrawn'}, 422);
    await post(second, adjustmentApproval, {_csrf: reviewerCsrf, reason: 'value_verified'}, 303);
    await post(second, adjustmentApproval, {_csrf: reviewerCsrf, reason: 'value_verified'}, 303);
    expect(await query("SELECT staff_reason FROM audit_log WHERE request_id=$1 AND action='commerce.approved'", [adjustment]))
      .toEqual([{staff_reason: 'value_verified'}]);
    await post(admin, reconcile, beforeCredit, 409);
    await open(admin, `${base}&id=${reversed}`);
    await expect(admin.locator('main')).toContainText('20 COINS');
    const beforeRelease = await readReview();
    await post(admin, `/admin/players/${account}`, {
      _csrf: csrf, action: 'release-coin-hold', hold, reason: 'Release the reviewed purchase hold',
    }, 303);
    await post(admin, reconcile, beforeRelease, 409);
    await open(admin, `${base}&id=${reversed}`);
    await expect(admin.locator('main')).toContainText('20 COINS');
    await expect(admin.locator('main dd').filter({hasText: lang === 'pl' ? /^Brak$/ : /^Absent$/})).toHaveCount(1);
    await post(admin, '/admin/commerce/reconcile', {
      _csrf: csrf, target: reversed, request_id: uuid7(), reason: 'evidence_reviewed',
    }, 422);
    await open(admin, `${base}&queue=true`);
    await expect(admin.getByRole('link', {name: reversed})).toBeVisible();
    const legacy = `/admin/commerce/reconcile?lang=${lang}`;
    await open(admin, `${legacy}&id=${reversed}`);
    const legacyForm = admin.locator('form[action^="/admin/commerce/reconcile?"]');
    const reviewFields = {
      ...await legacyForm.evaluate(form => Object.fromEntries(new FormData(form))),
      reason: 'evidence_reviewed',
    };
    await csrfRejected(admin, reconcile, reviewFields);
    await post(page, reconcile, {...reviewFields, _csrf: refusedCsrf}, 403);
    await post(admin, reconcile, {...reviewFields, id: 'bad'}, 422);
    await post(admin, reconcile, {...reviewFields, reason: ''}, 422);
    await post(admin, reconcile, {...reviewFields, reason: 'Unapproved free-text reason'}, 422);
    await post(admin, legacy, reviewFields, 303);
    await post(admin, reconcile, reviewFields, 303);
    await expect.poll(() => query('SELECT state FROM payment_intents WHERE id=$1', [reversed])).toEqual([{state}]);
    expect(await query("SELECT staff_reason FROM audit_log WHERE target=$1 AND action='commerce.payment.reviewed'", [reversed])).toEqual([{staff_reason: reviewFields.reason}]);
    await open(admin, `${base}&id=${reversed}`);
    await expect(admin.locator('main')).toContainText(lang === 'pl' ? 'Ostatnia zapisana weryfikacja' : 'Last review recorded');
    await open(admin, `${base}&queue=true`);
    await expect(admin.getByRole('link', {name: reversed})).toHaveCount(0);
    await query('UPDATE coin_purchase_orders SET revision=revision+1 WHERE id=$1', [order]);
    await open(admin, `${base}&queue=true`);
    await expect(admin.getByRole('link', {name: reversed})).toBeVisible();

    const common = {target: intent, reason: 'refund_requested'};
    const refund = '/admin/commerce/refund';
    const request = uuid7();
    await csrfRejected(admin, refund, {...common, request_id: request});
    await post(admin, refund, {...common, reason: '', _csrf: csrf, request_id: request}, 422);
    await post(admin, refund, {...common, reason: 'Verify payment and provider records', _csrf: csrf, request_id: request}, 422);
    const cancelled = uuid7();
    await post(admin, refund, {...common, _csrf: csrf, request_id: cancelled}, 303);
    const cancellation = `/admin/commerce/cancellations/${cancelled}`;
    await open(second, '/admin/commerce');
    await csrfRejected(second, cancellation, {reason: 'refund_withdrawn'});
    await post(second, cancellation, {_csrf: reviewerCsrf}, 422);
    await post(second, cancellation, {_csrf: reviewerCsrf, reason: 'refund_verified'}, 422);
    await post(second, cancellation, {_csrf: reviewerCsrf, reason: 'refund_withdrawn'}, 303);
    await post(second, cancellation, {_csrf: reviewerCsrf, reason: 'refund_withdrawn'}, 303);
    await post(second, `/admin/commerce/approvals/${cancelled}`, {_csrf: reviewerCsrf, reason: 'refund_verified'}, 409);
    expect(await query("SELECT staff_reason FROM audit_log WHERE request_id=$1 AND action='commerce.cancelled'", [cancelled]))
      .toEqual([{staff_reason: 'refund_withdrawn'}]);
    expect(await query('SELECT operation_id FROM commerce_refunds WHERE operation_id=$1', [cancelled])).toEqual([]);

    await post(admin, refund, {...common, _csrf: csrf, request_id: request}, 303);
    await post(admin, refund, {...common, _csrf: csrf, request_id: request}, 303);
    expect(await query("SELECT staff_reason FROM audit_log WHERE request_id=$1 AND action='commerce.requested'", [request]))
      .toEqual([{staff_reason: 'refund_requested'}]);
    const approval = `/admin/commerce/approvals/${request}`;
    await open(second, '/admin/commerce');
    await csrfRejected(second, approval);
    const approvalReason = 'refund_verified';
    await post(admin, approval, {_csrf: csrf, reason: approvalReason}, 403);
    await post(second, approval, {_csrf: reviewerCsrf}, 422);
    await post(second, approval, {_csrf: reviewerCsrf, reason: 'short'}, 422);
    await post(second, '/admin/commerce/approvals/bad', {_csrf: reviewerCsrf}, 422);
    const approvalForm = second.locator(`form[action="${approval}"]`);
    await expect(approvalForm.locator('select[name=reason]')).toHaveAttribute('required', '');
    await post(second, approval, {_csrf: reviewerCsrf, reason: approvalReason}, 303);
    await post(second, approval, {_csrf: reviewerCsrf, reason: approvalReason}, 303);
    expect(await query("SELECT staff_reason,after->'result' AS result FROM audit_log WHERE actor=$1 AND action='commerce.approved' AND target=$2 AND request_id=$3", [reviewerId, intent, request]))
      .toEqual([{staff_reason: approvalReason, result: {intent, queued: true, amount: 250, currency: 'PLN'}}]);
    await open(second, `/admin/console/audit?request_id=${request}&operation=commerce.approved`);
    await expect(second.locator('main')).toContainText('commerce.approved');
    await expect.poll(() => query('SELECT state FROM commerce_refunds WHERE operation_id=$1', [request]), {timeout: 30_000}).toEqual([{state: 'done'}]);
    expect((await query('SELECT intent_id FROM commerce_refunds WHERE operation_id=$1', [request]))[0].intent_id).toBe(intent);
    await open(admin, `${base}&id=${intent}`);
    await expect(admin.locator('main')).toContainText(lang === 'pl' ? 'Próby przekazania zwrotu operatorowi' : 'Provider delivery attempts');
    await expect(admin.locator('main')).toContainText(lang === 'pl' ? 'Wysłano do operatora' : 'Dispatched to provider');
    expect(await query('SELECT state FROM payment_intents WHERE id=$1', [intent])).toEqual([{state: 'succeeded'}]);
    const beforeRefusal = await readReview();
    // Project a definitive refusal from the same records written by the worker's refusal path.
    await query("UPDATE commerce_refunds SET state='pending',provider_reference=NULL,attempt_id=NULL,claimed_at=NULL WHERE operation_id=$1", [request]);
    await query("UPDATE commerce_operations SET result=result || jsonb_build_object('refund_outcome','refused','queued',false) WHERE id=$1", [request]);
    await open(admin, `${base}&id=${intent}`);
    await expect(admin.locator('main')).toContainText(lang === 'pl' ? 'Operator odmówił zwrotu' : 'Refund refused by provider');
    await post(admin, reconcile, beforeRefusal, 409);

  } finally {
    await staff.close();
    await reviewer.close();
  }
});
