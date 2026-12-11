# character.session.disconnect schemas

Repository: `Oteryn/Oteryn-Game` (read-only).
Commit: `a16dc6528b464034a4f978d12ef453a44c81d72c` (`origin/main`, promotion
#3942; first added by `34727e9098`, #3851). The bytes are unchanged from the
earlier `origin/staging` pin `b60061de51dda5e7a571fa7e08246f1be9d7fd6c`.
Source root: `docs/contracts/admin-control/v1/`.
The files are copied byte for byte with `git show <commit>:<path>`.

They are kept apart from `../admin-control-v1/`: that pin must hold exactly the
operations in `GAME_OPERATIONS` (`catalog_tests.rs`,
`game_catalog_matches_fixture_schema_pairs`), and Platform does not advertise
`character.session.disconnect` (`console/remediation.rs`). Game has no
`character.session.disconnect` vector at this commit.

| File | SHA-256 | Game Git blob SHA-1 |
| --- | --- | --- |
| `character.session.disconnect.params.schema.json` | `ecff991be9f63859268173ef1d5e534f9778ed2114acb998e6857f54d9588e40` | `71722ed01dbeca51fb3bf20b95592d450ddce474` |
| `character.session.disconnect.result.schema.json` | `cfec284b6fc7c097bd2fd480638eb7ffd2996088a2782553ccacb0771a27470e` | `6208572fbde29e15051c5111d9b4dacb0278e5bb` |
