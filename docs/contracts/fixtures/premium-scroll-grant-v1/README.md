# Premium scroll grant fixtures

`request.json`, `granted.json` and `refused.json` are the exact bytes of
`docs/contracts/OTERYN_GAME_PREMIUM_SCROLL_GRANT_V1.md`, without terminal newlines. The
social `premium::scroll_grants` tests check the production request encoder and the closed
answer decoder against them.
