import assert from "node:assert/strict";
import {readFile} from "node:fs/promises";
import test from "node:test";
import {runInNewContext} from "node:vm";

const script = await readFile(new URL("../../../static/js/journal-reminders.js", import.meta.url), "utf8");

test("browser subscription reports storage only after the server accepts it", async () => {
    for (const [lang, saved, failed] of [
        ["en", "Browser subscription saved.", "Could not update the browser subscription."],
        ["pl", "Zapisano subskrypcję przeglądarki.", "Nie udało się zmienić subskrypcji przeglądarki."],
    ]) {
        const settings = {dataset: {csrf: "fixture-token", key: "fixture-vapid-key"}};
        const feedback = {textContent: ""};
        let clickSave;
        let reply;
        const posted = [];
        const subscription = {endpoint: "https://push.example.test/subscription"};
        const worker = {
            active: true,
            pushManager: {getSubscription: async () => ({toJSON: () => subscription})},
        };
        runInNewContext(script, {
            document: {
                documentElement: {lang},
                querySelector: (selector) => ({
                    "#journal-reminders": settings,
                    "#push-enable": {addEventListener: (_, listener) => { clickSave = listener; }},
                    "#push-revoke": {addEventListener: () => {}},
                    "#push-status": feedback,
                })[selector],
            },
            navigator: {serviceWorker: {register: async () => worker}},
            window: {PushManager: {}, Notification: {}},
            Notification: {requestPermission: async () => "granted"},
            location: {pathname: `/${lang}/account/journal/reminders`},
            fetch: (path, {method, headers, body}) => new Promise((resolve) => {
                posted.push([path, method, headers["X-CSRF-Token"], JSON.parse(body)]);
                reply = resolve;
            }),
        });

        for (const accepted of [true, false]) {
            feedback.textContent = "";
            const submission = clickSave();
            await new Promise(setImmediate);
            assert.equal(feedback.textContent, "");
            reply({ok: accepted});
            await submission;
            assert.equal(feedback.textContent, accepted ? saved : failed);
        }
        assert.deepEqual(posted, Array.from({length: 2}, () =>
            [`/${lang}/account/journal/reminders`, "POST", "fixture-token", subscription]));
    }
});
