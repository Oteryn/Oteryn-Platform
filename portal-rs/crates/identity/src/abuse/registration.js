"use strict";
// Work is computed locally. No password or password hash is sent to a third party.
const form = document.querySelector("form[data-registration-work]");
if (form) {
    const feedback = form.querySelector("[data-work-error]");
    let busy = false;
    form.addEventListener("submit", async (event) => {
        if (form.elements.work_token.value && form.elements.work_nonce.value) return;
        event.preventDefault();
        if (busy) return;
        busy = true;
        form.setAttribute("aria-busy", "true");
        feedback.textContent = "";
        try {
            const challengeUrl = new URL(form.action);
            challengeUrl.pathname += "/abuse/challenge";
            challengeUrl.search = "";
            challengeUrl.hash = "";
            const response = await fetch(challengeUrl, {
                method: "POST",
                credentials: "same-origin",
                headers: { "x-csrf-token": form.elements._csrf.value }
            });
            if (!response.ok) {
                if (response.status === 429) {
                    const retry = response.headers.get("Retry-After");
                    feedback.textContent = retry && /^\d+$/.test(retry)
                        ? feedback.dataset.retry.replace("%s", retry)
                        : feedback.dataset.throttled;
                } else {
                    const refusal = new DOMParser().parseFromString(await response.text(), "text/html");
                    feedback.textContent = refusal.querySelector('[role="alert"]')?.textContent
                        || feedback.dataset.workError;
                }
                return;
            }
            const challenge = await response.json();
            if (!/^[0-9A-F]{64}$/.test(challenge.token) || !Number.isInteger(challenge.bits) || challenge.bits < 16 || challenge.bits > 18) throw new Error("invalid");
            const encoder = new TextEncoder();
            const deadline = Date.now() + 240000;
            for (let nonce = 0; Date.now() < deadline; nonce++) {
                const digest = new Uint8Array(await crypto.subtle.digest("SHA-256", encoder.encode(`${challenge.token}:${nonce}`)));
                const prefix = (digest[0] << 16) | (digest[1] << 8) | digest[2];
                if ((prefix >>> (24 - challenge.bits)) === 0) {
                    form.elements.work_token.value = challenge.token;
                    form.elements.work_nonce.value = String(nonce);
                    form.requestSubmit();
                    return;
                }
                if (nonce % 256 === 0) await new Promise(resolve => setTimeout(resolve, 0));
            }
            throw new Error("expired");
        } catch {
            feedback.textContent = feedback.dataset.workError;
        } finally {
            busy = false;
            form.removeAttribute("aria-busy");
        }
    });
}
