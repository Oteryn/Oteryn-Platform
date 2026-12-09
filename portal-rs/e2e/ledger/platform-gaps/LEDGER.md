# Playwright coverage ledger

Tested revision `255872bfd61db900d41a4a997d3be0e37a448aac`, run `29a7b0f5-1535-493b-ba48-33c3767d38e7`.

10 rows, 10 hit, 0 unhit, 0 form rows never submitted.

| Crate | Unhit |
| --- | ---: |
| web | 0 |
| wiki | 0 |
| world | 0 |

| ID | Method and path | Submitter | Actors and statuses | HTTP 2xx or 3xx | HTTP 400/401/403/404/422 |
| --- | --- | --- | --- | --- | --- |
| F-web-15366296186789 | POST `/account/badges` | Unnamed | player [session] 303 | Yes | No |
| F-wiki-5428367139875 | GET `/{lang}/wiki/{kind}` | Unnamed | anonymous [none] 200 | Yes | No |
| F-wiki-22119884537424 | GET `/{lang}/wiki/search` | Unnamed | anonymous [none] 200 | Yes | No |
| F-wiki-58594829099106 | GET `/{lang}/wiki` | Unnamed | anonymous [none] 200 | Yes | No |
| F-wiki-154492065254748 | GET `/wiki/search` | Unnamed | anonymous [none] 200 | Yes | No |
| F-wiki-172496912900389 | GET `/wiki/{kind}` | Unnamed | anonymous [none] 200 | Yes | No |
| F-wiki-250551961713734 | GET `/wiki` | Unnamed | anonymous [none] 200 | Yes | No |
| F-world-86048466149919 | POST `/admin/world` | Unnamed | platform_admin [session] 303 | Yes | No |
| F-world-89263600590152 | GET `/admin/world` | Unnamed | platform_admin [session] 200 | Yes | No |
| R-world-71870839689412 | POST `/admin/world` | — | game_viewer + ledger_world_reader [session] 403, platform_admin [session] 303 | Yes | Yes |
