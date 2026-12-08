# Playwright coverage ledger

Tested revision `f80a608c200d6a8766370a39eb138191647ffb53`, run `47c086e2-9016-4fa8-b2b4-f188d2f83574`.

10 rows, 10 hit, 0 unhit, 0 form rows never submitted.

| Crate | Unhit |
| --- | ---: |
| admin | 0 |

| ID | Method and path | Submitter | Actors and statuses | HTTP 2xx or 3xx | HTTP 400/401/403/404/422 |
| --- | --- | --- | --- | --- | --- |
| F-admin-2051149960876 | POST `/console/dashboard` | Unnamed | game_support [session] 303 | Yes | No |
| F-admin-17456964450888 | POST `/admin/console/players` | Unnamed | game_support [session] 303 | Yes | No |
| F-admin-38702896297808 | POST `/console/database` | Unnamed | game_support [session] 303 | Yes | No |
| F-admin-138082345336189 | POST `/console/worlds` | Unnamed | game_support [session] 303 | Yes | No |
| F-admin-253054411857215 | POST `/console/nodes` | Unnamed | game_support [session] 303 | Yes | No |
| R-admin-1919642460343 | POST `/console/database` | — | game_support [session] 303, game_support [session] 400, game_support [session] 403, game_support [session] 503, support [session] 403 | Yes | Yes |
| R-admin-122795670899350 | POST `/console/nodes` | — | game_support [session] 303, game_support [session] 400, game_support [session] 403, game_support [session] 503, support [session] 403 | Yes | Yes |
| R-admin-136010976080442 | POST `/console/worlds` | — | game_support [session] 303, game_support [session] 400, game_support [session] 403, game_support [session] 503, support [session] 403 | Yes | Yes |
| R-admin-257408427154711 | POST `/admin/console/players` | — | game_support [session] 303, game_support [session] 400, game_support [session] 403, support [session] 403 | Yes | Yes |
| R-admin-260508168334342 | POST `/console/dashboard` | — | game_support [session] 303, game_support [session] 400, game_support [session] 403, game_support [session] 503, support [session] 403 | Yes | Yes |
