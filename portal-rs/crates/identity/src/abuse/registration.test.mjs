import assert from 'node:assert/strict';
import { webcrypto } from 'node:crypto';
import { readFileSync } from 'node:fs';
import test from 'node:test';
import { runInNewContext } from 'node:vm';

const script = readFileSync(new URL('./registration.js', import.meta.url), 'utf8');
const token = 'A'.repeat(60) + '1A5A'; // Nonce 0 satisfies the 16-bit test challenge.

for (const lang of ['pl', 'en']) {
    for (const valid of [true, false]) {
        test(`${lang} native signup ${valid ? 'submits proof' : 'leaves malformed proof empty'}`, async () => {
            const action = `/${lang}/register?native_login=01934f10-7c02-7001-805b-3b1122334401`;
            const challenge = `/${lang}/register/abuse/challenge`;
            const submissions = [];
            const challengeRequests = [];
            let onSubmit;
            let resumedSubmit;
            const form = {
                action: new URL(action, 'https://portal.example.test').href,
                dataset: { workChallenge: challenge },
                elements: { _csrf: { value: 'csrf' }, work_token: { value: '' }, work_nonce: { value: '' } },
                addEventListener(name, handler) {
                    assert.equal(name, 'submit');
                    onSubmit = handler;
                },
                setAttribute() {},
                removeAttribute() {},
                requestSubmit() {
                    resumedSubmit = onSubmit({ preventDefault: () => assert.fail('proof already present') })
                        .then(() => recordSubmission.call(this));
                },
            };
            function recordSubmission() {
                const target = new URL(this.action);
                submissions.push([target.pathname + target.search,
                    this.elements.work_token.value, this.elements.work_nonce.value]);
            }
            runInNewContext(script, {
                document: {
                    querySelector(selector) {
                        return selector === 'form[data-work-challenge]' ? form : null;
                    },
                },
                fetch: async (url, options) => {
                    challengeRequests.push([url, options.method, options.credentials, options.headers['x-csrf-token']]);
                    return { ok: true, json: async () => ({ token: valid ? token : 'invalid', bits: 16 }) };
                },
                TextEncoder,
                crypto: webcrypto,
                HTMLFormElement: { prototype: { submit: recordSubmission } },
            });
            assert.equal(typeof onSubmit, 'function', 'the query-bearing form must intercept submit');
            let prevented = false;
            await onSubmit({ preventDefault: () => { prevented = true; } });
            await resumedSubmit;
            assert.ok(prevented);
            assert.deepEqual(challengeRequests, [[challenge, 'POST', 'same-origin', 'csrf']]);
            assert.deepEqual(submissions, [[action, valid ? token : '', valid ? '0' : '']]);
        });
    }
}
