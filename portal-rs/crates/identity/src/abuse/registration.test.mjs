import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { test } from "node:test";
import { runInNewContext } from "node:vm";

const script = process.env.PORTAL_REGISTRATION_SCRIPT
    ? readFileSync(process.env.PORTAL_REGISTRATION_SCRIPT, "utf8")
    : readFileSync(new URL("./registration.js", import.meta.url), "utf8");

function browser(challenge, query = "") {
    const feedback = {
        textContent: "",
        dataset: {
            retry: "Try again in %s s.",
            throttled: "Try again shortly.",
            workError: "Registration check unavailable.",
        },
    };
    const form = {
        action: `https://portal.example.test/en/register${query}`,
        elements: {
            _csrf: { value: "session-csrf" },
            work_token: { value: "" },
            work_nonce: { value: "" },
        },
        submissions: [],
        querySelector: () => feedback,
        addEventListener: (_, listener) => { form.submit = listener; },
        setAttribute: (_, value) => { form.busy = value; },
        removeAttribute: () => { form.busy = false; },
        requestSubmit: () => form.submissions.push([
            form.elements.work_token.value, form.elements.work_nonce.value,
        ]),
    };
    runInNewContext(script, {
        document: { querySelector: selector =>
            selector === 'form[action$="/register"]' && query ? null : form },
        TextEncoder,
        URL,
        crypto: { subtle: { digest: async () => new Uint8Array(32) } },
        fetch: async (url, request) => {
            assert.equal(String(url), "https://portal.example.test/en/register/abuse/challenge");
            assert.equal(request.headers["x-csrf-token"], "session-csrf");
            return challenge();
        },
        HTMLFormElement: { prototype: { submit: form.requestSubmit } },
    });
    return { form, feedback };
}

test("a refused challenge shows Retry-After without submitting the password form", async () => {
    let throttled = true;
    const token = "A".repeat(64);
    const { form, feedback } = browser(async () => throttled
        ? { ok: false, status: 429, headers: new Headers({ "Retry-After": "42" }) }
        : { ok: true, json: async () => ({ token, bits: 16 }) });

    await form.submit({ preventDefault() {} });
    assert.deepEqual(form.submissions, []);
    assert.equal(feedback.textContent, "Try again in 42 s.");
    assert.equal(form.busy, false);

    throttled = false;
    await form.submit({ preventDefault() {} });
    assert.deepEqual(form.submissions, [[token, "0"]]);
    assert.equal(feedback.textContent, "");
});

test("native signup requests proof of work without sending its continuation to the challenge", async () => {
    const token = "A".repeat(64);
    const { form } = browser(async () => ({
        ok: true,
        json: async () => ({ token, bits: 16 }),
    }), "?native_login=attempt");

    await form.submit({ preventDefault() {} });
    assert.deepEqual(form.submissions, [[token, "0"]]);
    assert.equal(new URL(form.action).searchParams.get("native_login"), "attempt");
});

test("a malformed challenge never submits the password form", async () => {
    const { form, feedback } = browser(async () => ({
        ok: true,
        json: async () => ({ token: "invalid", bits: 16 }),
    }));
    await form.submit({ preventDefault() {} });
    assert.deepEqual(form.submissions, []);
    assert.equal(feedback.textContent, "Registration check unavailable.");
    assert.equal(form.busy, false);
});
