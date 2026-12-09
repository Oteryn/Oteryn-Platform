# Game client directory v1 vectors

Repository: `Oteryn/Oteryn-Game` (read-only).
Commit: `ec35ed82577d7f9db15a7b61a7c6ab5ea2871b9f` (`origin/main`).
Source root: `docs/contracts/fixtures/client-directory-v1/`.
The files are copied byte for byte with `git show <commit>:<path>`; a change
to any of them is a re-pin to a new Game commit, never a hand edit.

`tests/directory.rs` (`client_directory_fixture_pinned_to_game`) compares these
bytes with the Platform vectors in `docs/contracts/fixtures/client-directory-v1/`,
and the PostgreSQL leg compares the `GET /v1/client/directory` response with
them. `directory-empty`, `directory-three-channels` and `directory-unavailable`
exist only on the Platform side and are not pinned here.

| File | SHA-256 | Game Git blob SHA-1 |
| --- | --- | --- |
| `directory-anonymous.json` | `f566ff46c65ba1759846fcc926ab48e54ed2c8351b9796b8173c008617c79268` | `2a7654c4e4b069962036982205adde6a4433a45a` |
| `directory-owner.json` | `5b840fbb59ee5ee20eda50da81151e1405199faa22ed0c998dbc99658f21196d` | `3ec2f7aedf8f81e27d4159bae4f1b5e7208689a1` |
| `directory-rejected-route-key.json` | `f8de9973248b897b260d452d923b335be53737b20a2945166e9e0fe62aa6c2c1` | `bc0db9310a70403c455cbf4676c3fd8396dc3507` |
| `directory-unknown-pvp-type.json` | `499ee5b3add993a1a80d44162d7e7c7265940e0804de716cf08ba1e138a00111` | `b4bb0fe1cc9afb276615e8b5f43c60acb1649118` |
