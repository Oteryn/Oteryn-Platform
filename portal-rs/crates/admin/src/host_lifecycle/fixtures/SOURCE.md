# ADM-03 vector copies

Byte-exact copies from `Oteryn/Oteryn-Game` commit
`2ad267affe5891d4a9be8bb27274b6710e75541a`, directory
`docs/contracts/admin-host-lifecycle/v1/vectors/`. That commit is on a branch;
pin the merged commit when it lands on the Game `main`. Do not edit the files by
hand. The keys are public test seeds, not production material.

| File | SHA-256 |
| --- | --- |
| `receipt-ops-key-invalid.json` | `519b91e87e3d98062be6bc1989adedba433d9e2fca74eadcc2ce3a58b0e21e11` |
| `receipt-rejected-expired-valid.json` | `53ccbdb22717de038a91566d1d93e0159515726ff4f2836da88f99bd8938d6d4` |
| `receipt-rejected-out-of-order-valid.json` | `29d6ceec3e0c5601347ef4af55a4da498e14f6b7550dcea97f559f3c0f9ed326` |
| `receipt-rejected-replay-valid.json` | `922a9f7cd0fbf4cd79806074786fe256c92bb87db2a97006206b1cbfb11a94a1` |
| `receipt-rejected-without-last-seq-invalid.json` | `5f4a77e6931c05e6ef9e8b971fb50e1bcf32b125524046c306c34e7d8aa7b0e6` |
| `receipt-succeeded-valid.json` | `e961d7c8285e77270cc38627d76399339e3738a48612356a24cd9e7ddd388a44` |
| `receipt-succeeded-with-last-seq-invalid.json` | `b2fe4bfe9184341755d4eb11aeef7213f24801431c9dbafda7cbc69abd1259a1` |
| `start-valid.json` | `15b6922300395a6f0f05a77de08d177b3b6674eff5014f6db5713c918158dd50` |
| `status-valid.json` | `cb61305af4463132c963596886e037af0573678b29c30c9d28d82b931924c016` |
| `test-keys.json` | `1a8eae265502bb984f60e9c2bfe96f19211bd3da0e851a3cd6428df19020e363` |

The `stop` and `restart` vectors are byte-exact copies of the same directory at
commit `810d2cb9878a05ad1eea9de1904350c8c152da65` on the Game `main`.

| File | SHA-256 |
| --- | --- |
| `missing-second-approval-invalid.json` | `12cb240497c2e9a38ee9dfb07673a612c6efda45c8d00e326d9d427468ac2987` |
| `missing-step-up-invalid.json` | `03fa04195343e24eaa6d9a21670ca89ffd5c2f6287e2ced8519d4e77b603cba4` |
| `requester-as-approver-invalid.json` | `704814975f56f9cf45512b69ac86195f9cd885353d943a3038a2cba7eecb86bf` |
| `restart-valid.json` | `50b157cb89a0328fa00bd7ba31a7b840a9428574148482f25b477dbfac00bbe4` |
| `same-admin-twice-invalid.json` | `4b1a74104f5d316dc4e7395ae264e6cb92e68edb8a56524f7d4f7c6c7421abfe` |
| `stop-valid.json` | `a6ac2e22c8bcfe84b6e1d820d934903b8ca031d1aea7f3aedefa2570fb38c03c` |

These vectors predate the owner's decision of 2026-12-26 that one administrator stops
or restarts a node. Their `expected` member is therefore not used for approvals: an
envelope with an approval is refused and `missing-second-approval-invalid.json` has the
accepted form. Replace them when the Game `main` has the new vectors.
