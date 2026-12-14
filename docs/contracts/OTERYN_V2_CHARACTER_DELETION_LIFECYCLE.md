# Character deletion grace and restore

**Status: ACCEPTED.** Platform #317 adopts [GAME-CHAR-DELETION-V1 at Game commit
1a1e671f](https://github.com/Oteryn/Oteryn-Game/blob/1a1e671f445532d2458506f87ffd136c448d272a/docs/contracts/OTERYN_GAME_CHARACTER_DELETION_V1.md)
(Game PR #3874) over the existing closed [Character Authority v2 wire](OTERYN_V2_CHARACTER_SERVICES_COMMAND_CONTRACT_PROPOSAL.md),
as amended for cancel after restore and at the deadline by [Game commit
3eadeef3](https://github.com/Oteryn/Oteryn-Game/blob/3eadeef3a79a198079b9e733a75fb6b8aae20e84/docs/contracts/OTERYN_GAME_CHARACTER_DELETION_V1.md)
(Game PR #3898, G56). Activation requires separate approval.

- The owner confirms the exact displayed name and character revision for
  schedule or cancel. Platform checks both against fresh owner-scoped Game
  evidence and carries the confirmed revision into the intent. A missing or
  stale binding requires a new confirmation. Cancel also binds the original
  schedule operation ID.
- Platform tells the owner to leave the game before submitting. Game decides
  offline eligibility under its admission and reconnect fences. The
  `CHAR_CMD_CHARACTER_IN_SESSION` receipt is authoritative.
- Game chooses the grace deadline and owns automatic finalization.
  `DELETED` in the private service projection is terminal evidence. The
  countdown is advisory and `source_observed_at` records snapshot assignment.
  The exact finalization timestamp stays in Game's audit.
- A missing outcome keeps the original operation unresolved. Restore retains
  original intent bytes, superseded receipt history and projection tombstones.
  Surviving receipts replay with their original generation. A generation
  conflict for a reopened operation remains in reconciliation. From Game
  generation 2, a `CancelCharacterDeletion` without a retained receipt can
  commit against the exact retained pending deletion operation and character
  revision when the unexpired intent was submitted before the grace deadline;
  Game records that receipt in the current recovery generation and Platform
  accepts it as terminal. Game defers other operations without retained
  receipts. A restore notice fences fresh schedule (and rename) issuance even
  after acknowledgement until the peers qualify fresh execution in a new
  protocol. Once the notice is acknowledged and the feeds have caught up,
  Platform keeps owner cancellation of a pending deletion available. Receipt
  exchange and projection delivery continue to drain.
- The cancel deadline is judged on submission: Platform issues a cancel only
  while its conservative Game time is strictly before `deletion_effective_at`,
  so the intent's `issued_at_source` precedes the deadline. Game defers
  finalization while a matching, timely, unexpired cancel is undecided, so a
  committed cancel receipt decided after the deadline is still valid.
  `CHAR_CMD_DELETION_WINDOW_CLOSED` means the intent was submitted at or after
  the deadline or the character already finalized.
- Platform's `character_services_v2.*` flags default off. The master, schedule,
  cancel, exchange and projection switches use the existing
  `OTERYN_CHARACTER_SERVICES_*` settings. Scheduling requires cancellation.
  Game uses `platform.services_v2_enabled` with its
  `OTERYN_CHARACTER_COMMANDS_V2_ENABLED` override.
