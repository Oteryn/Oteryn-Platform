"use strict";

const settings = document.querySelector("#journal-reminders");
const enable = document.querySelector("#push-enable");
const revoke = document.querySelector("#push-revoke");
const feedback = document.querySelector("#push-status");
const pl = document.documentElement.lang === "pl";
const supported = "serviceWorker" in navigator && "PushManager" in window && "Notification" in window;

async function registration() {
    const worker = await navigator.serviceWorker.register("/journal-reminders/worker.js");
    if (worker.active) return worker;
    const pending = worker.installing || worker.waiting;
    if (!pending) throw new Error();
    await new Promise((resolve, reject) => {
        const check = () => {
            if (pending.state === "activated" || pending.state === "redundant") {
                pending.removeEventListener("statechange", check);
                if (pending.state === "activated") resolve();
                else reject(new Error());
            }
        };
        pending.addEventListener("statechange", check);
        check();
    });
    return worker;
}

const ready = supported && enable ? registration().catch(() => null) : Promise.resolve(null);

async function update(method, body) {
    const response = await fetch(location.pathname, {
        method,
        headers: {"Content-Type": "application/json", "X-CSRF-Token": settings.dataset.csrf},
        body: JSON.stringify(body),
    });
    if (!response.ok) throw new Error();
}

async function change(optIn) {
    if (enable) enable.disabled = true;
    revoke.disabled = true;
    try {
        if (optIn && await Notification.requestPermission() !== "granted") {
            feedback.textContent = pl ? "Nie udzielono zgody na powiadomienia." : "Notification permission was not granted.";
            return;
        }
        const worker = supported && (optIn
            ? await ready || await registration()
            : await navigator.serviceWorker.getRegistration("/journal-reminders/worker.js"));
        let current = await worker?.pushManager?.getSubscription();
        if (optIn) {
            const key = Uint8Array.from(atob(settings.dataset.key.replace(/-/g, "+").replace(/_/g, "/")),
                byte => byte.charCodeAt(0));
            if (current) {
                const oldKey = new Uint8Array(current.options.applicationServerKey);
                if (oldKey.length !== key.length || !oldKey.every((byte, index) => byte === key[index])) {
                    await update("DELETE", {endpoint: current.endpoint});
                    await current.unsubscribe();
                    current = null;
                }
            }
            const subscription = current || await worker.pushManager.subscribe({
                userVisibleOnly: true,
                applicationServerKey: key,
            });
            const data = subscription.toJSON();
            if (data.expirationTime != null) data.expirationTime = Math.floor(data.expirationTime);
            await update("POST", { ...data, bazaar: true });
            feedback.textContent = pl ? "Włączono przypomnienia w przeglądarce." : "Browser reminders enabled.";
        } else {
            await update("DELETE", current ? {endpoint: current.endpoint} : {});
            if (current) await current.unsubscribe();
            feedback.textContent = pl ? "Wyłączono przypomnienia w przeglądarce." : "Browser reminders revoked.";
        }
    } catch {
        feedback.textContent = pl ? "Nie udało się zmienić przypomnień." : "Could not update browser reminders.";
    } finally {
        if (enable) enable.disabled = !supported;
        revoke.disabled = false;
    }
}

if (enable) enable.disabled = !supported;
if (!supported) {
    feedback.textContent = pl ? "Ta przeglądarka nie obsługuje powiadomień push." : "This browser does not support push notifications.";
}
enable?.addEventListener("click", () => change(true));
revoke.addEventListener("click", () => change(false));
