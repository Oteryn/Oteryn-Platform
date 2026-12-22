# Portal login burst

The burst test starts many players at the same moment and takes each of them through the whole Platform part of a game login. It runs the real `serve`, `worker` and `gateway` processes on a disposable PostgreSQL database. The [performance harness](PORTAL_PERF_HARNESS.md) sends requests at a fixed rate instead; this test answers what a crowd sees when a world opens. The notices that the worker sends go to a local mail receiver.

The owner's target is 200 players at once, 95% of them through within 3 seconds for the whole path including Game, with no refusals. **The test records this target as met or not met. It does not assert it yet.** The change that reaches the target must also turn it into an assertion: `target.asserted` in the result file is `false` until then.

## Run it

`Portal RS E2E` runs the suite nightly and on manual dispatch in its own leg, `suites (login-burst)`. Locally, with the inputs that [the e2e README](../../portal-rs/e2e/README.md) describes:

```sh
cd portal-rs/e2e
PORTAL_E2E_ADMIN_DATABASE_URL=postgres://... PORTAL_E2E_BINARY=/absolute/oteryn-portal \
  node ci-suites-run.mjs 'login burst'
```

Linux only, because the samples come from `/proc`. Set `PORTAL_E2E_BURST_BUILD` when you run the Playwright config directly, so the result names the build that you measured.

The checks of the load generator need Node and OpenSSL only. No CI job runs them, so run them after a change here:

```sh
node --test login-burst/login-burst.test.mjs
```

## What a player does

| Path | Steps |
| --- | --- |
| `full` | Browser: authorize, sign-in page, password, consent page, approval. Client: code exchange, `GET /api/v1/game-auth/native-characters`, `POST /api/v1/game-auth/tickets`, then `POST /v1/login` at the gateway until it returns the grant. |
| `returning` | The client already holds an access token: the last three steps only. The sign-ins that produce these tokens run before the clock starts, a few at a time. |

Each size (50, 200, 500, 1000) runs on both paths and with two admission budgets:

- **120 requests a minute**, set explicitly, as a deployment that wants a lower limit does. The budget is shared by all players, so a burst of more than 120 gets refusals by construction and cannot meet the target.
- **600 requests a minute**, the default and the highest value that `PORTAL_NATIVE_ADMISSION_REQUESTS_PER_MINUTE` accepts. The setting is left out, as in a deployment that does not set it. At least 400 of 1000 players who arrive within one window are refused here too. They have to wait for the next window, which starts up to a minute after the first request. No setting lets 1000 players through in one window; that needs a change of the limit in the code.

The bursts of 50, 200 and 500 use different accounts; 1000 uses all of them again.

## How it stays honest

- All players start at one instant, and the whole path counts from that instant, so a late start of the generator counts against the result. `startLagMs` shows it. Connection and TLS handshake time is inside the numbers and is also listed as `handshakeMs`.
- Every account has a real Argon2id hash with the production parameters. The accounts share one hash to make seeding quick; every sign-in still verifies its password in full.
- Every player has its own client address. The services trust the loopback proxy (`TRUSTED_PROXIES=127.0.0.1`) and read one address from `X-Forwarded-For`, as behind the real edge. No limit of the portal is changed or bypassed. Here the player sends the header, while the real edge writes it.
- A TLS front stands in for the edge and relays bytes to the plain listeners, one connection each. A real edge may reuse connections to the services. The browser, the API calls and the gateway call each open their own connection, as a real client does.
- The Game producers keep the Character feed watermark and the runtime report fresh every 4 seconds. The result lists failed heartbeats.
- Before each burst the test deletes the row of the admission budget in the disposable database. That stands for a minute without logins.
- The load generator is four processes and the front two. The result has their CPU and event loop delay, and marks a burst `saturated` when one process was close to its limit at any moment. Part of the time then belongs to the generator.
- A `503` that a contract names is repeated unchanged after 250, 500, 1000 and 2000 ms, then the player gives up. The first answer still counts as a refusal and the pause counts in the whole path. A refusal by the budget is final.

## When it fails

The run fails when a player stops for any reason except the admission budget. That covers an unanswered request, an answer without its contract form, and any 5xx that no contract names. The named ones are an empty `503` of the character list and the ticket route, and the three `503` codes of the gateway (contract §11.2). It also fails when a grant is not valid for its player, when two players share a grant, when the database does not hold exactly one admission for each grant, when the budget refuses although the requests fit it or grants fewer than it has room for, or when a service stops.

Slow answers do not fail it.

## Results

The job summary has a table, and the job log has the complete `login-burst.json` in one line. The workflow uploads the file itself only when the leg fails. For each burst it has:

- the players granted, refused and failed, with status, code and count of every refusal, and the retries;
- p50, p95, p99 and maximum of the whole path of the granted players, the sign-in and each request, and grants per second;
- CPU, resident memory and threads of `serve`, `worker`, `gateway`, PostgreSQL, the front and the generator. The memory of PostgreSQL counts shared pages once per process;
- PostgreSQL connections, sessions that wait for a lock, the longest lock wait and the most common wait events, sampled every 100 ms.

It holds no password, token, ticket or grant.

## What it does not prove

- **Game is not included.** The path ends with the grant. The time a client needs to reach the world comes on top, so a Platform part of 3 seconds does not meet the target of 3 seconds.
- **It is not production hardware.** One GitHub runner hosts the services, PostgreSQL, the front and the players, and they compete for the same CPUs. Compare runs with each other; do not read a number as the capacity of the deployment.
- **It is not a release build.** The workflow builds one portal with the dev profile, where only the cryptography is optimized. The table names the build.
- The PostgreSQL of the workflow does not flush to disk, so commit times are better than on a real server.
- The browser part has no page assets and no time for a person to type. Passkeys, a second factor, the Turnstile check and remembered devices are not part of it.
