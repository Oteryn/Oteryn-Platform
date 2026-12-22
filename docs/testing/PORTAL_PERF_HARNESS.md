# Portal launch performance harness

The harness measures the [launch performance gate (§9.1) and public response budget (§8)](../architecture/OTERYN_PORTAL_RUST_PLAN.md#91-rollback-and-cutover-gate) against an already running, isolated staging fixture stack. The budget thresholds, operators, internal load multiplier, and Atlas download rate live in [budgets.json](../../portal-rs/e2e/perf/budgets.json).

The [login burst](PORTAL_LOGIN_BURST.md) is a separate test: many players start a game login at the same moment instead of arriving at a fixed rate.

## Prepare the staging run

- Use Node 22+, the locked dependencies in `portal-rs/e2e` (`npm ci`), and an installed Chromium selected by `CHROMIUM_PATH`. Use the same browser build, reference machine and CPU/GPU settings for comparisons. Trust the fixture CA in Chromium's certificate store. For Node HTTPS requests supply the fixture CA as `caFile`; the internal listener also requires the authorized fixture peer's `certFile` and `keyFile`.
- Reuse the [browser fixture stack](../../portal-rs/e2e/README.md) or its staging equivalent. Record the exact portal revision, fixture dataset and flag configuration in the run record. Verify the public world data, wiki calculators and Atlas are served. Use the versioned `test-support/staging-atlas` fixture with `atlasWiring: true` for wiring checks. Launch evidence requires a release-sized overview and newly drawn tiles during the pan. The report records cold-frame samples and results independently if pan measurement fails. Start measured runs with the same dataset, server cache state and background traffic policy.
- Choose an agreed expected aggregate internal request rate and representative internal operations with successful response markers. The harness sends twice that rate, over the named routes in equal proportions. For example, the standard fixture stack exposes the mTLS Character command `POST /internal/v1/game-auth/character-commands/pending`. Use the authorized Character command identity, the `ListPendingCharacterCommandsV1` request used by [the fixture producer](../../portal-rs/e2e/game-closure-producer.mjs), and a response marker such as `"pending":`. All configured internal routes use the same listener and peer identity. Include the workload and peer selection in the run record.
- Serve the Go gateway from the last Platform revision containing it, `2d45732c`, or the agreed pinned Go comparison revision. Use a separate but equivalent disposable issuer state and the same hardware allocation, transport and successful protocol-2 `POST /v1/login` scenarios as Rust. Prepare the same sequence of fresh staging attempts for both isolated stacks. Review the login rate limits before choosing the dispatch rate. Use normal admitted traffic and include any rate-limit failures in the result. A health endpoint or refused login cannot qualify the gateway.
- Prepare an executable for the approved incremental content build and a separate preparation command. Preparation restores the same successful warm build state and applies the same versioned input delta for each trial. The measured command builds and validates the changed content, checks success against the expected artifact and exits nonzero on failure. Record the producer revision, input snapshot, delta and wrapper revision. The Atlas content producer is outside the portal tree, so the harness takes these commands from the staging run file. Keep all build work in disposable directories.

## Run file and invocation

Create a private JSON run file outside the checkout. Use absolute paths for fixture material and build working directory. Keep credentials, request bodies, certificate keys and fixture files out of the repository and report directory.

| Run file key | Value |
| --- | --- |
| `fixtureRevision`, `goRevision`, `referenceMachine`, `contentChange` | Non-sensitive identifiers referring to the recorded staging inputs and reference machine. |
| `public` | HTTP target object with bare `origin` and optional `caFile`. Used for localized home, worlds, loot calculator and Atlas. Atlas private CA runs require Linux Chromium and NSS `certutil` (the `libnss3-tools` package on Debian/Ubuntu). Supply PEM CA certificates. Chromium imports them into a temporary trust database and validates HTTPS normally. |
| `internal` | Object with `target` (bare HTTPS `origin`, `caFile`, `certFile`, `keyFile`) and `routes` (array of route objects). |
| `gateway` | Object with `target`, `goTarget` (HTTP target objects) and `routes` (matched protocol-2 login scenarios, supplied once and used on both gateways). |
| `publicRps`, `toolsRps`, `expectedInternalRps`, `gatewayRps` | Positive aggregate rates in requests/s. Each group runs separately. |
| `httpSamplesPerRoute`, `coldTrials`, `frames`, `buildTrials` | Integers. Minimums are 100 HTTP samples, 3 cold Atlas navigations, 100 CPU frame samples, and 3 incremental builds. |
| `atlasWiring` | Optional boolean, default `false`. Set to `true` for the single-tile staging fixture. The wiring report requires successful movement and a rendered tile after the pan. Launch evidence requires the default probe, which also draws a newly loaded tile. |
| `build` | Object with absolute `cwd` and two arrays, `prepare` and `measure`, each containing an executable followed by its arguments. Both receive the 1-based `PORTAL_PERF_BUILD_TRIAL`. Each command has a 60-minute timeout. |

Each route object has a unique lowercase `name` (letters, digits and hyphens), `path`, `method` (GET by default, POST for JSON), exact HTTP `status`, and a non-sensitive response substring `contains`. For a repeatable POST use `bodyFile` with raw JSON. For per-request POST payloads use `bodiesFile` with a JSON array containing exactly five warmup objects followed by `httpSamplesPerRoute` objects, in dispatch order. Gateway login requires the per-request form. The successful marker should identify the response shape without embedding an issued ticket or token.

From the repository root, with the fixture stack already running and the parent output directory present:

```sh
node portal-rs/e2e/perf/run.mjs /absolute/path/fixture-run.json /absolute/path/new-report-directory
```

The command creates a new output directory with `report.json` and `report.md`. It exits 1 on a budget breach, a failed probe, missing comparison evidence, or configuration/output errors. A new run needs a new report directory. The reports include named fixtures, measurement counts, p95/p99/max in milliseconds, and the applicable gate. Record the run inputs alongside the reports in a private staging record.

## Measurement details

- HTTP timings use a monotonic clock from dispatch until the full body is received. Each group warms up each route five times, then dispatches at the scheduled open-loop rate with keep-alive connections and a 10-second request deadline. Latency does not control the next dispatch. A missed dispatch schedule, saturated generator, rate-limit response, or unexpected response fails the run. Compare per-route percentiles so a fast route cannot mask a slow one.
- Cold Atlas uses a fresh Chromium context per trial with browser cache disabled and download shaped to 50 Mbit/s. The probe waits for the overview canvas to draw a real Atlas tile, then records the second animation-frame timestamp relative to navigation start so there was an intervening opportunity to paint. This is a cold browser-cache measurement. CPU frame samples sum Chromium main-thread task time between animation frames during a pan across uncached tiles, including later frames with image-triggered redraws. The launch pan must draw a newly loaded Atlas tile. Samples include asynchronous redraw and main-thread rendering work and exclude compositor and GPU execution.
- The incremental build measures wall-clock time from spawning the build command through successful exit. The warm-state preparation time is excluded. Each cold first frame and incremental build trial must satisfy its absolute budget, so these gates use the maximum while also reporting both percentiles.
- Percentiles use nearest rank (`ceil(p × sample count)`). Absolute thresholds are strict. The Go comparison permits equality and uses the measured Go p99 for each matching scenario.

Static and evaluator checks need Node only:

```sh
for file in portal-rs/e2e/perf/*.mjs; do node --check "$file" || exit 1; done
node --test portal-rs/e2e/perf/evaluate.test.mjs
```
