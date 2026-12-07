import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { test } from "node:test";
import { runInNewContext } from "node:vm";

const script = readFileSync(new URL("../../../../static/js/journal-reminders.js", import.meta.url), "utf8");

function browser(currentKey) {
    const calls = [];
    const enable = { addEventListener: (_, listener) => { enable.click = listener; } };
    const feedback = {};
    const settings = { dataset: { csrf: "test", key: "AQID" } };
    const manager = {
        getSubscription: async () => ({
            options: { applicationServerKey: currentKey.buffer },
            endpoint: "old",
            unsubscribe: async () => { calls.push("unsubscribe"); },
            toJSON: () => ({ endpoint: "old" }),
        }),
        subscribe: async ({ applicationServerKey }) => {
            calls.push(["subscribe", [...applicationServerKey]]);
            return { toJSON: () => ({ endpoint: "new" }) };
        },
    };
    const elements = {
        "#journal-reminders": settings,
        "#push-enable": enable,
        "#push-revoke": { addEventListener() {} },
        "#push-status": feedback,
    };
    runInNewContext(script, {
        atob,
        document: { documentElement: { lang: "en" }, querySelector: selector => elements[selector] },
        window: { PushManager: true, Notification: true },
        Notification: { requestPermission: async () => "granted" },
        navigator: { serviceWorker: { register: async () => ({ active: true, pushManager: manager }) } },
        location: { pathname: "/en/account/journal/reminders" },
        fetch: async (_, { method, body }) => {
            calls.push([method, JSON.parse(body).endpoint]);
            return { ok: true };
        },
    });
    return { enable, feedback, calls };
}

test("push enrollment replaces a subscription bound to the old VAPID key", async () => {
    const { enable, feedback, calls } = browser(Uint8Array.of(4, 5, 6));
    await enable.click();
    assert.deepEqual(calls, [["DELETE", "old"], "unsubscribe", ["subscribe", [1, 2, 3]], ["POST", "new"]]);
    assert.equal(feedback.textContent, "Browser reminders enabled.");
});

test("push enrollment keeps a subscription bound to the configured VAPID key", async () => {
    const { enable, calls } = browser(Uint8Array.of(1, 2, 3));
    await enable.click();
    assert.deepEqual(calls, [["POST", "old"]]);
});
