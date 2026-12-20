# Staging commerce simulation findings

The source staging run passed all 24 anonymous case and project combinations.
Some registration and staff password-reset attempts received HTTP 503 during
account setup. Other attempts received HTTP 429 or encountered an unavailable
staging mailbox. Those runs left the signed-in commerce assertions unverified.
An oversized item submission returned one HTTP 502 and received the expected
localized 503 on its focused rerun.

The port uses sign-in with pre-enrolled TOTP for dedicated staff accounts. Fresh
players still exercise registration and email verification, and setup failures
show the stage and HTTP status when available. Trace, screenshot and video
capture are disabled for the suite.

The pinned main revision contains the character and item Bazaar refusal
routers, and its account gate redirects anonymous readers of mounted account
pages while preserving unmounted route refusals. The port was checked with
Playwright test discovery. Live outcomes on a staging deployment of the pinned
revision remain unverified.
