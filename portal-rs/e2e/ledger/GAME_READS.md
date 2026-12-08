# Qualified Game read evidence

Tested revision `572ed9ded97c679dfb8dbd5b9945e59ead8fe48a`, run `a6bf5ae0-68bb-47aa-80d8-e6049b4222cd`.

12 passing Playwright cases across pl-1440, pl-390, en-1440, en-390.

This capture covers the dedicated Game read suite. The full-matrix report and
LLVM coverage are historical. The table includes passing browser submissions for
rows previously listed in GAPS.md.

| Row | Method and path | Principal, credential, and status | Passing test | Projects |
| --- | --- | --- | --- | --- |
| `F-community-3881337848774` | GET `/characters/{name}/deaths` | `anonymous` [none] 200 | Game death, guild and highscore projections populate the public filters | en-1440, en-390, pl-1440, pl-390 |
| `F-community-16287300610837` | GET `/{lang}/deaths` | `anonymous` [none] 200 | Game death, guild and highscore projections populate the public filters | en-1440, en-390, pl-1440, pl-390 |
| `F-community-71546943467822` | GET `/{lang}/rankings/{kind}` | `anonymous` [none] 200 | Game death, guild and highscore projections populate the public filters | en-1440, en-390, pl-1440, pl-390 |
| `F-community-193593469157960` | GET `/{lang}/characters/{name}/deaths` | `anonymous` [none] 200 | Game death, guild and highscore projections populate the public filters | en-1440, en-390, pl-1440, pl-390 |
| `F-community-219222581560817` | GET `/deaths` | `anonymous` [none] 200 | Game death, guild and highscore projections populate the public filters | en-1440, en-390, pl-1440, pl-390 |
| `F-community-274165327503467` | GET `/{lang}/guilds` | `anonymous` [none] 200 | Game death, guild and highscore projections populate the public filters | en-1440, en-390, pl-1440, pl-390 |
| `F-wiki-5428367139875` | GET `/{lang}/wiki/{kind}` | `platform_admin` [session] 200 | WorldStore import supplies Wiki filters and the staff version picker | en-1440, en-390, pl-1440, pl-390 |
| `F-wiki-22119884537424` | GET `/{lang}/wiki/search` | `platform_admin` [session] 200 | WorldStore import supplies Wiki filters and the staff version picker | en-1440, en-390, pl-1440, pl-390 |
| `F-wiki-58594829099106` | GET `/{lang}/wiki` | `platform_admin` [session] 200 | WorldStore import supplies Wiki filters and the staff version picker | en-1440, en-390, pl-1440, pl-390 |
| `F-wiki-154492065254748` | GET `/wiki/search` | `platform_admin` [session] 200 | WorldStore import supplies Wiki filters and the staff version picker | en-1440, en-390, pl-1440, pl-390 |
| `F-wiki-172496912900389` | GET `/wiki/{kind}` | `platform_admin` [session] 200 | WorldStore import supplies Wiki filters and the staff version picker | en-1440, en-390, pl-1440, pl-390 |
| `F-wiki-250551961713734` | GET `/wiki` | `platform_admin` [session] 200 | WorldStore import supplies Wiki filters and the staff version picker | en-1440, en-390, pl-1440, pl-390 |
| `F-world-89263600590152` | GET `/admin/world` | `platform_admin` [session] 200 | WorldStore import supplies Wiki filters and the staff version picker | en-1440, en-390, pl-1440, pl-390 |

13 prior gap rows have successful submission evidence in this capture.
