# Oteryn v2 character rename

Status **ACCEPTED**. Platform #319 adopts GAME-CHAR-RENAME-V1 as accepted
in Game PR #3874 at staging commit
`1a1e671f445532d2458506f87ffd136c448d272a`. The coordination revision is
1 and the Character Authority wire version is 2.
[Game rename contract](https://github.com/Oteryn/Oteryn-Game/blob/1a1e671f445532d2458506f87ffd136c448d272a/docs/contracts/OTERYN_GAME_CHARACTER_RENAME_V1.md)
[Character Authority v2](https://github.com/Oteryn/Oteryn-Game/blob/1a1e671f445532d2458506f87ffd136c448d272a/docs/contracts/OTERYN_GAME_CHARACTER_AUTHORITY_COMMANDS_V2.md)

1. Platform binds the authenticated owner and character to the old display
   name, exact requested display name, and character revision shown at
   confirmation. A mismatch against fresh owner evidence requires a new
   confirmation before issuance. The wire intent carries the confirmed
   revision as `expected_character_revision`.
2. Game checks ACTIVE lifecycle and offline session generation under its
   deciding locks. Platform renders session refusal from the authoritative
   `CHAR_CMD_CHARACTER_IN_SESSION` receipt. An unfenced offline observation
   confers no write authority.
3. Game serializes final assignment in the global CHAR-NAME-1 namespace. An
   ambiguous outcome leaves the original coin hold and operation in place
   for reconciliation. No separate expiring name reservation is introduced.
   Any future paid integration must consume the original ADM5 purchase
   binding under the producer contract. Payment providers are deferred.
4. Platform checks a per-character cooldown both at confirmation and at
   serialized issuance and records the applicable policy revision with the
   attempt. A matching COMMITTED receipt starts cooldown once from Game's
   `decided_at` using the bound duration. A refusal, reservation, replay, or
   later settlement leaves the deadline unchanged. Policy revision 1 is
   86,400 seconds and also applies to legacy committed receipts without a
   recorded policy. Configure a new duration by inserting a higher policy
   revision. The owner-scoped history
   shows authoritative old and new display names. Current presentation
   follows the Game projections by stable CharacterId, epoch, and revision.
   Historical names provide no default redirect.
5. After restore, Platform holds fresh issuance until the peers qualify proof
   of freshness. Reconciliation uses the original immutable intent and
   preserves surviving receipt bytes and their original generation. A replay
   of a surviving receipt for a reopened operation returns a generation
   conflict and awaits reconciliation before settlement. A lost receipt stays
   unresolved even after expiry. Neither case creates a new authorization
   or releases the original hold without terminal proof.
6. Platform uses the closed v2 codec and binds COMMITTED `name` to the exact
   intent `requested_name`. A successful receipt ingest returns
   `{"contract_version":2,"result":"accepted"}`.
   [Pinned wire vectors](https://github.com/Oteryn/Oteryn-Game/tree/1a1e671f445532d2458506f87ffd136c448d272a/docs/contracts/fixtures/character-rename-v1)

Rename issuance remains default-off. Fresh unbound portal rename intents
receive `CHAR_CMD_UNSUPPORTED` from Game. The accepted contract grants no
activation authority. Receipt ingestion and reconciliation must remain
available when issuance is paused.
