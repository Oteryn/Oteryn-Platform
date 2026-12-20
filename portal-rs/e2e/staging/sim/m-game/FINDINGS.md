# Historical staging findings

Source commit `68a71922` recorded these observations on the public staging deployment in Polish and English at 1440 px and 390 px. The deployed release SHA was unknown. [Route inventory and coverage](COVERAGE.md)

- Sign-in rendered `Zaloguj się` and `Sign in` on both viewports, differing from the original probe's expected headings. The current portal uses those headings and the port checks them. [Login render logic](../../../../crates/identity/src/login_http.rs#L118)
- A valid registration submission in the Polish mobile project returned HTTP 503 instead of HTTP 303 to the inbox page. The specific unavailable dependency was unverified. The run also encountered shared-egress HTTP 429 responses. [Registration handler](../../../../crates/web/src/routes/register.rs)
- The Mailpit API returned 404 while readiness returned 200. That blocked email verification and account establishment during the original run. The current staging compose file defines a read-only mail API route for staging browser tests. [Staging ingress](../../../../../deploy/oracle/staging.compose.yml#L186)
- Public-host staff routes returned 404. Signed-in staff actions and Game agent dispatch were outside the observed coverage. [Staff guard](../../../../crates/admin/src/web.rs)
