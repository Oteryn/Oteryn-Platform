# G0-V fixture provenance

The JSON files are copied byte for byte. The recovery sequence file contains only the JSON block at lines 319–559 of the pinned contract. The contract defines the derived fixtures and published hashes. The older commit supplies the original inputs.

| Local fixture | Repository | Commit | Path |
| --- | --- | --- | --- |
| `request.json` | `Oteryn/Oteryn-Game` | `b0dc1d21ab2adcbeca413c89e8349f996c3922c1` | `docs/contracts/fixtures/adm-gpo-0-v1/request.json` |
| `world.state.set-valid.json` | `Oteryn/Oteryn-Game` | `b0dc1d21ab2adcbeca413c89e8349f996c3922c1` | `docs/contracts/admin-control/v1/vectors/phase-2/world.state.set-valid.json` |
| `effect-ledger-committed.json` | `Oteryn/Oteryn-Game` | `b0dc1d21ab2adcbeca413c89e8349f996c3922c1` | `docs/contracts/fixtures/adm-gpo-0-mutations/effect-ledger-committed.json` |
| `sanction.ban.account-valid.json` | `Oteryn/Oteryn-Game` | `b0dc1d21ab2adcbeca413c89e8349f996c3922c1` | `docs/contracts/admin-control/v1/vectors/phase-2/sanction.ban.account-valid.json` |
| `succeeded.json` | `Oteryn/Oteryn-Game` | `b0dc1d21ab2adcbeca413c89e8349f996c3922c1` | `docs/contracts/fixtures/adm-gpo-0-v1/succeeded.json` |
| `wire.json` | `Oteryn/Oteryn-Game` | `c25678410377a033cf3d61633f0f19c95eee7e9e` | `docs/contracts/admin-control/v1/fixtures/delivery-dispositions/wire.json` |
| `control.json` | `Oteryn/Oteryn-Game` | `c25678410377a033cf3d61633f0f19c95eee7e9e` | `docs/contracts/admin-control/v1/fixtures/delivery-dispositions/control.json` |
| `recovery-sequences.json` | `Oteryn/Oteryn-Game` | `c25678410377a033cf3d61633f0f19c95eee7e9e` | `docs/contracts/admin-control/v1/delivery-dispositions.md` lines 319–559 |

The intent digest algorithm is specified in `Oteryn/Oteryn-Game` at `b0dc1d21ab2adcbeca413c89e8349f996c3922c1`, `crates/admin/contracts/src/effect.rs` lines 5–33.
