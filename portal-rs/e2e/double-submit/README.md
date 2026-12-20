# Browser form resubmission

Start the disposable PostgreSQL, HTTPS browser launcher, worker and SMTP sink described in the [browser qualification guide](../README.md). From `portal-rs/e2e`, use the launcher's private environment file.

```sh
node run.mjs /absolute/scratch/env.json test --config double-submit/playwright.config.mjs
```

The suite inherits the Polish and English projects at 1440 × 900 and 390 × 900. It uses one worker and disables retries, traces and screenshots. The ticket history case uses Chromium’s back/forward cache to resubmit the original form.

| Form | Evidence |
| --- | --- |
| Player ticket creation | Concurrent submissions and browser history replay redirect to the same ticket. Reload issues a GET. PostgreSQL retains one ticket and one initial message. Revoked, rotated and unrelated session tokens receive a localized 403 and create zero tickets. |
| Staff ticket reply | A parallel replay and a different stale reply each receive a localized 409. The accepted reply produces one message, one audit entry, one notification, one completed outbox job and one SMTP delivery. |
| CMS page save | The English source and the Polish translation use the real editorial form. Concurrent creation and two competing edits of the saved page each leave one accepted revision and audit entry. The index reload and public page show the saved content. |
| Staff role creation and permission replacement | Duplicate creation produces one role and one creation audit. A duplicate permission replacement and a competing stale form both receive conflicts. A fresh form applies the second permission set, leaving two ordered replacement audits. |
| Character profile save | An LCFA portfolio enters through the launcher's real mTLS listener. One save advances the privacy revision and writes one event. The replay, competing tab and older form without a baseline receive localized conflicts. The reloaded profile shows the saved comment. |
