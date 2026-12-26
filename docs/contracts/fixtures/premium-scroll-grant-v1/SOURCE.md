# Source

These files are an unchanged copy from `Oteryn/Oteryn-Game` at commit
`bd61c4bc55b889e29a261197706719445ba7c679`, path
`docs/contracts/fixtures/premium-scroll-grant-v1/`. The contract is
`docs/contracts/OTERYN_GAME_PREMIUM_SCROLL_GRANT_V1.md` at the same commit. That commit is on
a Game branch, not on Game `main`. Do not edit the copies; replace all of them together
when Game publishes a new version, and update this file.

The Platform refuses a scroll with `LIMIT_REACHED` when more than 365 whole days are left,
and with `ACCOUNT_NOT_ELIGIBLE` when the account may not take value: it is unknown, not
active, unverified, being closed, in an email change lock, or under a sanction.
