# Remaining browser coverage gaps

The [coverage delta](DELTA.md) lists the request pattern for each row. The [qualified Game read capture](GAME_READS.md) records later browser submissions for this lane. The reasons below reflect the remaining gaps.

The [staff control ledger](staff-control/LEDGER.md) records the nine staff control gaps and the player-search POST route across all four browser projects.

## Forms without passing submission evidence

| Rows | Reason |
| --- | --- |
| `F-web-15366296186789` | The unprefixed badge POST and localized redirect have evidence from a Rust integration test. The badge selection form remains unsubmitted in both browser captures. |

## Authority and fixture gaps

| Rows | Reason |
| --- | --- |
| `F-atlas-161391314177223` | The bestiary form requires the owner's progress. The configured Atlas source returns unavailable. |
| `F-bazaar-249147474695525` | The Game-backed listing renders the admitted signed snapshot. The receiver declines non-null snapshot items, and the legacy item-search form requires those contents. |
| `F-community-4730707544746` | The unprefixed Guild page renders the projection and submits its filter to the localized Guild route. |
| `F-minigames-114652082160743`, `F-minigames-187973382217026`, `F-minigames-280573004026262` | Game-confirmed ownership populates the collection selector. Deck controls still require an accepted bestiary mapping and verified private progress. |
| `F-minigames-24012547260821`, `F-minigames-177564890723493`, `F-minigames-218934052584363`, `R-minigames-115252755875764` | Battle actions require a deck and an owned active battle from an admitted character collection. |
| `F-minigames-58824648762686`, `F-minigames-267968195854043` | Claim and purchase controls require an admitted season and authoritative progress. |
| `F-payments-249659384691764` | Native coin checkout requires an existing Game-authorized order for the authenticated account. |
| `F-stats-216992143813701`, `F-stats-222324429744041` | The browser verifies that a current Game skills cut leaves growth statistics unavailable without completed UTC-day experience history. Forward and back controls still require multiple pages of historical ranks. |
| `F-web-33906076394532`, `R-web-98846564089840` | The character rename and deletion form requires recent lifecycle evidence specific to those operations. The fixture supplies character ownership. |
| `F-world-86048466149919`, `R-world-71870839689412` | An imported WorldStore version renders the picker and visibility controls. World writes still need passing submission evidence. |

The imported Wiki fixture covers the landing, search and entity filters and
an empty second page. A catalogue with more than 24 matching published
entities is still needed to exercise the next-page button.

## Legacy and duplicate inventory entries

| Rows | Reason |
| --- | --- |
| `F-bazaar-23275926065244`, `F-bazaar-46767873991968`, `F-bazaar-86148115874390`, `F-bazaar-140015055205774`, `F-bazaar-160340630540621`, `F-bazaar-187660078956952`, `F-bazaar-221617554685096`, `F-bazaar-231195288605257`, `F-bazaar-250676990346223`, `R-bazaar-13638167717685` | The composed portal uses the Game Bazaar sale, bid and control routes. They supersede these legacy create, bid, offer and item-state forms. |
| `R-bazaar-137999873732047` | The inventory has two indistinguishable patterns for this GET route. The recorder assigns the request to `R-bazaar-82908904463903` in inventory order. |
