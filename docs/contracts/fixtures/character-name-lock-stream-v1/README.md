# Character name lock stream v1 fixtures

`request-first.json` starts from the beginning, `request-next.json` follows `page.json`.
`page-empty.json` is the answer when Game is caught up. Contract:
`docs/contracts/OTERYN_GAME_NAME_LOCK_STREAM_V1.md`. Game's encoder and decoder are held to these
files in `crates/gameplay/social/src/platform_streams/tests.rs`; key order has no meaning.
