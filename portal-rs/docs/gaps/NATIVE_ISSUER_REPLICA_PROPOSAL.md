# A second native admission issuer

Status: PROPOSED. No code, contract or deployment change follows from this file.
It needs an architect and owner decision before any work starts.

Contract sections below refer to
[OTERYN_V2_NATIVE_GATEWAY_LOGIN_CONTRACT.md](../../../docs/contracts/OTERYN_V2_NATIVE_GATEWAY_LOGIN_CONTRACT.md).

## Why

One issuer process now signs in parallel inside a reserved expiry range. The
range costs one custody write about every 30 to 60 seconds under steady load.
Signing itself is no longer the reason to add a process. The remaining reasons
are availability (a restart or a host failure stops grants) and the CPU or
database connections of one process.

## What blocks a second process today

1. **Exclusive file lock.** Opening custody takes `.<name>.lock` for the life of
   the process (`crates/gameauth/src/keys/storage.rs`). A second issuer on the
   same file fails to start with `LockBusy`. A copy of the file on another host
   would avoid the lock and break rule 2.
2. **One writer of `last_expiry`.** Each issuer keeps the key state in memory and
   replaces the whole file. Two writers would overwrite each other's reservation
   or key state. Normal retirement could then come too early, or a retired key
   could come back.
3. **Failure is local.** After an uncertain write only the process that saw it
   refuses to sign. Another process would continue from its older state.
4. **Key changes need a stopped issuer.** `seed signing-key` needs the same lock,
   and a running issuer does not reload the file.
5. **Topology.** §9.1 describes one issuer runtime, §17A.6 keeps the issuer on
   loopback next to the Gateway, and §17A.7 says one writer at a time. A second
   host also needs the mTLS link of U14.

The database is not a blocker. Attempts, replay protection, budgets and recovery
handles live in PostgreSQL under row and advisory locks, and all issuers would
share them.

## Options

### A. Retirement time from committed attempts

Drop `last_expiry`. To retire a key, read the latest expiry signed with it from
`native_admissions` and `native_recoveries`.

- A grant is signed before its transaction commits and is delivered only after
  the commit. A grant that never committed was never delivered.
- It needs the key id and the signed `exp` in their own columns. The stored
  `expires_at_ms` is not enough, because revoking credentials shortens it while
  the signed bytes keep their own `exp`. Today both values are only inside the
  stored signing input.
- An issuer must not commit a new attempt with the old key after the retirement
  time was computed. The attempt's transaction therefore has to take a shared
  lock on the key's trust row and check it, and the switch takes the exclusive
  lock. That adds one shared lock to every login.
- Row retention must keep attempts until the key is retired. A database restore
  to an earlier point loses attempts, so after a restore retirement has to wait a
  full grant life plus the §9.3 overlap from the restore.

Result: exact retirement and no custody write for signing. The key file becomes
constant between rotations.

### B. Read-only key file for issuers, one custody writer

Issuers open the key file read-only, without the lock and without writing. One
custody command keeps the exclusive lock and is the only writer. Retirement
time then comes from one of these:

- **B1, fixed waiting time.** An issuer proves at least every 5 seconds that the
  key is still current (§9.2) and never signs more than 30 seconds ahead. After
  the switch to a new key, waiting 5 s (old trust cache) + 30 s (longest grant) +
  5 s + clock uncertainty covers every grant, whatever was signed. That is
  40 seconds plus clock uncertainty, and nothing has to be recorded per grant.
  `last_expiry` then no longer decides when a key may retire. The switch records
  one absolute "not before" time, taken from the database clock, and retirement
  compares the database clock with it. A restart of the custody command must not
  move that time earlier. If the clock steps back after the switch, the wait gets
  longer. A clock that was behind at the switch and then jumps forward ends the
  wait too early. That is covered only up to the clock uncertainty; a larger step
  needs an operator's decision.
- **B2, reservations in the database.** Each issuer keeps its reserved bound in a
  row of its own. This is more precise than needed and adds state to clean up.

B1 needs one new fact in the trust registry: which trusted key is current. Today
both keys of a rotation are trusted and only custody knows which one signs. An
issuer would then sign only with the key the registry calls current, and re-sign
with either trusted key. It also needs a way to load a new key file: a restart
per issuer is enough, one after the other. An issuer keeps the private key in
memory, so after a retirement or an emergency revocation every issuer must also
restart, or drop the key, before the key counts as removed. The registry check
stops new signatures before that.

Every issuer host holds the private key and its wrapping key. A second host
therefore doubles the places the key can leak from.

### C. One key per issuer

Each issuer has its own custody file, key id and writer. No state is shared.

- §9.2 allows two trusted keys. Two issuers use both, so neither can rotate:
  §9.3 publishes the next key before it revokes the old one.
- An attempt signed by issuer 1 must be re-signed with the same key (§6.3). If the
  retry reaches issuer 2, it cannot answer. Retries would need routing by key id,
  and a stopped issuer would block its own retries.
- Allowing more trusted keys changes §9.2, the registry and the limit Game
  accepts, for both scopes of §19.5.

Its one advantage is that a leaked key can be revoked without stopping the other
issuer.

## Recommendation

Choose **B with the fixed waiting time (B1)**, and only when a second issuer is
really needed. It keeps the two-key rule and the Game contract, needs no lock per
login and no new write per grant, and makes custody constant between rotations.
Option A is the fallback if a database-derived bound is preferred to a time
bound. Option C is not recommended.

Until then, prefer one issuer with a fast restart. A supervised restart on the
same host needs no change: the file lock is released with the process, and the
first signature after a start confirms custody with one write.

## Order of work, if accepted

1. Contract amendment and owner decisions below.
2. Registry: record the current key of each scope, with the same revision witness
   as the trust set.
3. Custody: read-only open for issuers, a single writing command, and removal of
   `last_expiry` updates from issuers. The file format can stay, but
   the field must no longer be used for retirement: without updates it is too low.
4. Readiness: today it proves that custody is writable. For a read-only issuer it
   must instead prove that the loaded key is the registry's current key.
5. Tests: two issuers on one database (one attempt, one grant, same bytes on
   retry), a rotation under load, a revocation seen by both within the bound, and
   an issuer that keeps an old file.

## What section 9 would need

| Section | Change |
|---|---|
| §9.1 | The private key may exist in up to N named issuer runtimes, each with its own service user, read-only key file and wrapping-key delivery. One separate custody command is the only writer. |
| §9.2 | The registry marks one trusted key of a scope as current. The issuer self-check also requires that the key it signs with is current. The limit of two trusted keys stays. |
| §9.3 step 4 | The switch is a registry change. Issuers load the new key file before it. |
| §9.3 step 5 | Retire at the switch + 5 s trust cache + 30 s longest grant + 5 s + clock uncertainty, recorded at the switch as one absolute time on the database clock, instead of from `last_expiry`. Then restart every issuer, so that none keeps the old key in memory. Emergency revocation is unchanged in the registry and needs the same restart. |
| §17A.6 | A second host needs the mutual TLS of U14 between Gateway and issuer, and a way for the Gateway to choose an issuer. |
| §17A.7 | "One writer at a time" stays true for the custody command; issuers become readers. Define key file delivery and access audit per host. |
| §19.5 | The same rules apply to the recovery scope on its own, with its own files and current key. |

## Decisions needed

1. Is a second issuer wanted for availability, for load, or not yet?
   Recommendation: not yet; measure one issuer first.
2. May the private key exist on more than one host? Recommendation: first allow a
   second process on the same host only, which needs neither U14 nor a second copy
   of the key.
3. Is a fixed waiting time accepted as the retirement proof, instead of the last
   signed attempt? Recommendation: yes.
