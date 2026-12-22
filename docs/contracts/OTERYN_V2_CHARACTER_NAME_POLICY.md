# Oteryn v2 character name policy, revision 2

Status **PROPOSED** to Oteryn Game. Owner decision 2026-12-22: one list of
forbidden words, Polish and English, is checked when a character is created and
when a name change is bought. A refused name is refused before coins are
charged, and Game makes the final check. Platform already applies this policy
to its own forms. It changes no wire field.

Revision 1 (CHAR-NAME-1) covers grammar and uniqueness and excludes blocked
words. Revision 2 keeps both rules, the comparison key and the 30-day hold, and
adds the check below.

## Shared files

| File | Content |
| --- | --- |
| `portal-rs/crates/characters/src/name_policy/policy.json` | The word lists. |
| `portal-rs/crates/characters/src/name_policy/vectors.json` | Names with the expected result: `allowed`, `reserved` or `blocked`. |

Game copies both files byte for byte from a full Platform commit SHA and records
that SHA. A word is added here first; both files then move together. Lists only
affect new names: an existing name stays until staff changes it.

## Check

The name already satisfies the revision 1 grammar.

1. Lower the ASCII letters. `words` are its parts split at spaces and `joined`
   is the name without spaces.
2. For a blocked entry, shorten every run of one letter in the name: to one
   letter when the entry has no double letter, to at most two when it has one.
3. The name is `blocked` when the shortened `joined` contains an entry of
   `blocked.anywhere`, or when a shortened word or the shortened `joined` equals
   an entry of `blocked.words`.
4. Otherwise it is `reserved` when a word or `joined`, not shortened, equals an
   entry of `reserved.words`, or when `joined` starts with an entry of
   `reserved.prefixes`.
5. Otherwise it is `allowed`.

`blocked.words` holds short words that also occur inside ordinary names, for
example in `Peacock` or `Principal`. Platform reserves one more retired product
prefix in code; it is not part of the shared list.

## Where it applies

| Path | Platform | Game |
| --- | --- | --- |
| Character creation | Form and signup, before the command is issued | Bootstrap, before the name is reserved |
| Bought name change (portal) | Before the coin reservation | Before the name is reserved |
| Bought name change (Game Store) | Not involved | Before the purchase is sent to Platform, and again at delivery |
| Staff name change | Before the request is signed | Same check |

Game refuses with the existing `CHAR_CMD_NAME_INVALID`. Reading, delivering,
restoring or transferring a character whose current name predates revision 2 is
never refused because of its name. A replay of an accepted operation returns
its stored result.
