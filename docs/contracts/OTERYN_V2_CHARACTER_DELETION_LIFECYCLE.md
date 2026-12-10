# Character deletion grace and restore

**Status: ACCEPTED.** Platform #317 adopts [GAME-CHAR-DELETION-V1 at Game commit
1a1e671f](https://github.com/Oteryn/Oteryn-Game/blob/1a1e671f445532d2458506f87ffd136c448d272a/docs/contracts/OTERYN_GAME_CHARACTER_DELETION_V1.md)
(Game PR #3874) over the existing closed [Character Authority v2 wire](OTERYN_V2_CHARACTER_SERVICES_COMMAND_CONTRACT_PROPOSAL.md).
Activation requires separate approval.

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
  conflict for a reopened operation remains in reconciliation. Game generation
  2 and later defer operations without retained receipts. A restore notice
  fences fresh schedule and cancel issuance even after acknowledgement until
  the peers qualify fresh execution in a new protocol. Receipt exchange and
  projection delivery continue to drain.
- Platform's `character_services_v2.*` flags default off. The master, schedule,
  cancel, exchange and projection switches use the existing
  `OTERYN_CHARACTER_SERVICES_*` settings. Scheduling requires cancellation.
  Game uses `platform.services_v2_enabled` with its
  `OTERYN_CHARACTER_COMMANDS_V2_ENABLED` override.
