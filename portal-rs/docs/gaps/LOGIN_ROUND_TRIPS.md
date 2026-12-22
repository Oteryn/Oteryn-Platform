# Database round trips of one game login

Counted by reading the code, not measured. "Before" is commit `ec363b22`, "after" is
the change that added this file. `BEGIN` and `COMMIT` count as one round trip each.
The test `admission_keeps_its_statement_sequence`
(`crates/gameauth/src/admission/audit05_tests.rs`) fails when the admission sequence
changes; update this file with it.

Assumed: success, one channel in the World, a trust
snapshot younger than two seconds, connections that have already prepared the
statements. sqlx adds one prepare round trip per new statement text on each new
connection, and one ping each time a request takes a connection from the pool.

| Operation | Before | After |
|---|---|---|
| Admission, protocol 2 | 65 | 36 |
| Admission, protocol 3, recovery handle bound to a device | 82 | 47 |
| Ticket issue with an OAuth bearer | 24 | 20 |
| Character list with an OAuth bearer | 29 | 25 |

An expired trust snapshot adds 3 statements to one admission every two seconds. Each
further channel that qualification reads costs 3 (before: 7).

## Admission, protocol 2

`S` is `crates/gameauth/src/admission/store.rs`, `T` is `tickets.rs` and `G` is
`grant.rs` beside it, `P` is `protocol3.rs` beside it, `R` is
`crates/gameauth/src/runtime.rs`, `A` is `crates/support/src/sanctions/access.rs`.
Everything from row 2 on is one transaction on one pool connection; every lock is
held until its end.

| Step | Before (`ec363b22`) | Trips | After | Trips | Lock taken |
|---|---|---|---|---|---|
| Admission budget, outside the transaction | S:436 | 1 | S:434 | 1 | budget row, for the statement |
| Begin and `lock_timeout` | S:152, S:155 | 2 | S:155 | 1 | |
| Attempt lock | S:160 | 1 | S:159 | 1 | advisory, attempt |
| Attempt already known (admission, recovery) | S:162, S:173, S:255 | 3 | S:163 | 1 | |
| Ticket lock | S:263 | 1 | S:261 | 1 | advisory, ticket |
| Ticket already consumed | S:265 | 1 | S:263 | 1 | |
| Redeem: locate ticket | T:100 | 1 | T:92 | 1 | |
| Redeem: account | T:108, T:129 | 2 | T:102 | 1 | account row, `FOR UPDATE` |
| Redeem: ticket, mark used | T:113, T:143 | 2 | T:107, T:135 | 2 | ticket row, `FOR UPDATE` |
| Access guard after redeem | A:25, A:32, A:34 | 3 | A:25, A:34 | 2 | account row (already held) |
| Account lock | S:279 | 1 | S:277 | 1 | advisory, account |
| Account state | S:280 (A:25-34) | 3 | S:278 (A:25, A:34) | 2 | |
| Attempts in the last 60 seconds | S:283 | 1 | S:281 | 1 | |
| Access guard before issue | A:25, A:32, A:34 | 3 | A:25, A:34 | 2 | |
| Character feed | T:41 | 1 | T:35 | 1 | feed row, `FOR SHARE` |
| Snapshot and character | T:60, T:66 | 2 | T:56 | 1 | |
| World route fence | G:700 | 1 | G:700 | 1 | advisory shared, World |
| Clock before selection | T:184 | 1 | | 0 | |
| Route records of the World | G:718 | 1 | G:718 | 1 | |
| Channel evidence: epoch, assignment | R:412, R:419 | 2 | R:420, R:427 | 2 | epoch and assignment rows, `FOR SHARE` |
| Channel evidence: report, ownership, clock | R:421, R:294, R:301, R:307, R:446 | 5 | R:432 | 1 | |
| Selected route record | G:926 | 1 | G:945 | 1 | channel row, `FOR SHARE` |
| Clock and recheck before signing | T:193, T:194 (R 7, G:926) | 9 | T:186 (G:854) | 1 | |
| Character feed before signing | T:210 | 1 | T:203 | 1 | |
| Sign, no database | T:211 | 0 | T:204 | 0 | |
| Clock and recheck after signing | T:212, T:213 | 9 | T:205 (G:854) | 1 | |
| Character feed after signing | T:217 | 1 | T:209 | 1 | |
| Clock for the response | S:307 | 1 | S:305 | 1 | |
| Play generation, older handles | P:116, P:118 | 2 | P:116, P:118 | 2 | generation row, handle rows |
| Store the attempt | S:351 | 1 | S:349 | 1 | |
| Clock for the final expiry check | S:467 | 1 | S:465 | 1 | |
| Commit | S:406 | 1 | S:404 | 1 | |
| Total | | 65 | | 36 | |

The account row, which one login of the same player waits for, is held for 29 round
trips instead of 55.

Protocol 3 adds `unshared` before and after signing (2), the recovery handle (4,
before: 5), the channel list (4 for one channel, before: 9) and the handle's validity
(1).

## Ticket issue and character list

`account()` (`crates/gameauth/src/tickets/mod.rs`) is one transaction: `BEGIN`, locate
the bearer, account `FOR UPDATE`, OAuth client `FOR SHARE`, token and family
`FOR UPDATE` (`crates/gameauth/src/oauth.rs:719`, `:234`,
`crates/gameauth/src/devices_authority.rs:35`, `oauth.rs:734`), the access guard
(A:25, A:34), `COMMIT`. That is 8 round trips, before: 10 (the generations were read a
second time and the guard had one statement more).

- Ticket issue (`crates/player-api/src/lib.rs`): `account()` 8, ticket budget 1, then
  one transaction of 11: the same checks, revoke the family, device family
  `FOR SHARE`, access guard, insert the ticket. Total 20, before: 24.
- Character list: `account()` 8, list budget 1, the projection read 8
  (`crates/characters/src/lcfa/store.rs:269`, unchanged), `account()` again 8. Total
  25, before: 29.
- A ticket for a remembered device saves two round trips: one in the guard and the
  separate read of the stored expiry, which the insert now returns.

## Why a combined statement is safe

Transactions run in `READ COMMITTED`. A statement sees what was committed when it
started, not what was committed while it waited for a lock. A lock that can wait
therefore stays its own statement, and the reads which must see the result come in the
next one. Two reads are combined only when nothing between them can wait. A row this
transaction has locked cannot change, so it is read once.

The recheck around signing (G:854) takes no lock. Selection has already locked the
epoch, the assignment and the channel row in the same transaction. It still reads
everything again: route record, native login switch, report, ownership, highest epoch
and the clock. The rules are the same function as for selection (`runtime::observe`).

## Repeated reads kept on purpose

- Ticket consumed, after the ticket lock: a concurrent attempt can use the ticket
  while this one waits.
- The access guard three times. The first two have a lock wait between them. The third
  has none, but it protects `issue` for every caller, so it stays.
- The guard's account status and its sanctions read: the status read can wait for a
  sanction writer.
- Account and token checks in ticket issue and after the character list: they run in a
  new transaction and notice a change since the first check. The first check also keeps
  an invalid bearer away from the budget table.
- Character feed three times, route and report three times: the feed and the report
  lose their validity with time, and signing can wait.
- `unshared` twice in protocol 3, for the same reason as the route recheck.
- The clock after the insert: a slow insert must not extend the grant.
- The play generation and the handle update stay two statements, so the generation row
  is always locked first.

## Not done, larger gains

- One database function for the lock-and-read steps could bring an admission to about
  ten round trips. A `VOLATILE` function starts a new snapshot for each of its
  statements, so the rule above still holds inside it. It needs a migration.
- The trust refresh runs inside the transaction and keeps the trust profile row locked
  until commit. Refreshing before the transaction would shorten that lock, but it then
  takes a second pool connection for a moment.
- With many channels, one statement could lock and read all channels of a World
  instead of 3 per channel.
