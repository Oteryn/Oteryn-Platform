# Source

These files are an unchanged copy from `Oteryn/Oteryn-Game` at commit
`bd61c4bc55b889e29a261197706719445ba7c679`, path
`docs/contracts/fixtures/character-name-lock-stream-v1/`. The contract is
`docs/contracts/OTERYN_GAME_NAME_LOCK_STREAM_V1.md` at the same commit. That commit is on
a Game branch, not on Game `main`. Do not edit the copies; replace all of them together
when Game publishes a new version, and update this file.

## Platform reason codes

The Platform sends `reason_code` from this table, which repeats `REASONS` in
`portal-rs/crates/characters/src/services/namelock.rs`. Numbers are never reused.

| `reason_code` | Platform code | Meaning |
|---|---|---|
| 1 | `OFFENSIVE_NAME` | Offensive name |
| 2 | `IMPERSONATION` | Pretending to be someone else |
| 3 | `NAME_RULE` | Other break of the name rules |
| 4 | `APPEAL_ACCEPTED` | Lifted after an appeal |
| 5 | `DECIDED_BY_MISTAKE` | Lifted because it was a mistake |
| 6 | `CHARACTER_RENAMED` | Lifted because the character was renamed |

The `reason_code` 9 and the cursor `n:42` in the copied fixtures are examples only. The
Platform's cursors are `n:` and a UUID.
