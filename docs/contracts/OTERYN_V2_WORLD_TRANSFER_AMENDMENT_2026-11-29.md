# Oteryn-v2 character world transfer amendment (2026-11-29)

## Status

`PROPOSED — DEFAULT-OFF`

prg-045 and soc-081. Adds the product and orchestration rules deferred by the [Character Authority command contract, World / channel transfer](OTERYN_V2_CHARACTER_AUTHORITY_COMMAND_CONTRACT.md#6-world--channel-transfer). The [Character services proposal](OTERYN_V2_CHARACTER_SERVICES_COMMAND_CONTRACT_PROPOSAL.md) §4 reserves `TransferCharacterWorld` / `PLATFORM_USER_WORLD_TRANSFER`. The merged [Character Transfer Contract](CHARACTER_TRANSFER_CONTRACT.md) governs Bazaar account ownership changes. A world transfer keeps `AccountId` and `CharacterId` and changes authoritative `WorldId`.

## 1. Eligibility

- Platform authenticates the account owner, resolves canonical source and destination worlds server-side and binds the confirmed quote, policy revision, character and expected source world to one service operation. Destination must differ from source. Both worlds must support the route. Allow one in-flight world transfer per character and serialize against other character services.
- Game decides current ownership, lifecycle and placement, eligible source/destination pairs, cooldown and any account restrictions, character obligations and destination capacity. Game checks housing, guild leadership, market, mail, depot, inventory, bank, quest and other unsettled obligations under its accepted transfer matrix. Game must establish how the transfer preserves or settles each applicable obligation before eligibility is granted. Premium-only destinations require current Premium authority. Missing or stale eligibility evidence blocks progress. Game revalidates under the Character Authority lock before committing placement.
- Global's standard transfer is 750 TC. This proposal uses that price for the standard product, quoted in `COINS`. Global's Express product and cooldown exception require a separate product decision. Game owns the route and cooldown matrix. [TibiaWiki — Character World Transfer](https://www.tibiawiki.com.br/wiki/Character_World_Transfer)

## 2. Forced logout and mutation ordering

1. Platform records the confirmed request and reserves the charge. Platform orchestrates forced logout before dispatching the transfer. It fences further ticket issuance and admission for the target character, requests termination of any live Game session through a transfer-purpose event on the session-ending stream, and waits for Game to confirm the character is offline, with admission, save and session release fully quiesced. A Platform logout response or queued event alone is insufficient. The event requires an accepted binding to this character and service operation. The current account-wide staff kick does not supply that binding. If Game adopts the Global transfer-platform location check, Game must prove it before logout. [Game enforcement contract, Active sessions and admission](OTERYN_V2_GAME_ENFORCEMENT_COMMAND_CONTRACT.md#active-sessions-and-admission)
2. Platform publishes the immutable world-transfer intent on the Character Authority pull path. It binds the stable operation ID, owner, character, expected character revision, source and destination worlds. Game holds the admission/mutation interlock through execution and returns a durable receipt for the resulting placement or terminal refusal.
3. Platform settles the charge from the receipt and releases its admission fence only after the outcome and authoritative routing agree. Pending or ambiguous logout, mutation or receipt keeps the fence while Platform reconciles the same operation. Game prevents source-world re-entry after committed transfer.

The current documented Game result is `CHAR_CMD_UNSUPPORTED`. It stays until this contract is accepted. Platform keeps issuance and charging off until Game also ships and demonstrates support for the accepted transfer and logout protocol. [Bazaar proposal, Hard deployment gate](OTERYN_V2_BAZAAR_CONTRACT_PROPOSAL.md#hard-deployment-gate) · [Platform character receipt decoder](../../portal-rs/crates/characters/src/commands/wire.rs#L274)

## 3. Wallet reservation, settlement and refund

Use the existing Wallet hold API. In one Platform transaction write the service record and call `Ledger::reserve_in`. Persist the reservation ID and stable Wallet operation keys bound to the service operation. If reservation is refused, do not request logout or enqueue the transfer. [Wallet ledger](../../portal-rs/crates/wallet/src/ledger.rs#L709)

| Authoritative state | Wallet action |
|---|---|
| Committed Game receipt with the expected owner, character and destination | Capture the exact reservation once with `Ledger::settle_in(..., true)`. Reconcile a failed Wallet write under its original key without re-executing the transfer. |
| Terminal refusal or cancellation with proof that the transfer cannot commit, including failure before publication | Release the exact reservation once with `Ledger::settle_in(..., false)`. Release returns the held coins to available balance and is the failed-transfer refund. |
| Pending Game execution, timeout, missing or stale receipt, or restore ambiguity | Keep the hold and reconcile. No timeout authorizes capture, release or a fresh transfer. |

`Ledger::reconcile_reservation_in` is the trusted settlement path for an already-held reservation on a known inactive account. Capture and release are mutually exclusive. Store the terminal service result and Wallet disposition together. Post-commit restore discrepancies use the Character Authority restore fence and commercial reconciliation. [Wallet ledger](../../portal-rs/crates/wallet/src/ledger.rs#L743) · [Game restore reconciliation](OTERYN_V2_GAME_RESTORE_RECONCILIATION_CONTRACT.md)

## 4. Open question — Game decision

Must transfer commit wait for the next server save, or can Game prove the equivalent durable logout, final save and release barrier for an immediate transfer? Global schedules transfer at server save. Game must choose and define the authoritative completion evidence and ordering before activation. Platform cannot infer that a save completed from a wall clock or maintenance schedule. [TibiaWiki — Character World Transfer](https://www.tibiawiki.com.br/wiki/Character_World_Transfer)

## 5. Validation required before activation

Prove repeat and conflicting requests, source/destination and ownership refusals, forced logout with an in-flight reconnect, conflicting services, the selected save barrier, Wallet reserve/capture/release replay, and success before lost acknowledgement. Prove unsupported capability creates no hold or intent.
