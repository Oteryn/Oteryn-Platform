# Oteryn v2 character name policy, revision 2

Status **ACCEPTED**. Game commit `c7b055a3ff0ff137508580ce034f61a718de04cd` (its
`staging` branch) carries both shared files byte for byte from Platform commit
`12119163ecd5a5281fdac8e1b4d2c42122851317`. Owner decision 2026-12-22: one list of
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

1. Lower the ASCII letters. `words` are its parts split at spaces. A `group` is
   one word, or two or more neighbouring words written together. `joined` is the
   whole name without spaces.
2. Read a text as runs: a letter and how often it repeats in a row. A text
   *stretches* an entry when both have the same letters run by run and every run
   of the text is at least as long as the entry's run.
3. The name is `blocked` when, for an entry of `blocked.anywhere`, consecutive
   runs inside one word stretch it, or a whole group stretches it. A match never
   covers only a part of a word on either side of a space.
4. The name is also `blocked` when a whole group stretches an entry of
   `blocked.words` and every run that is longer than the entry's has at least
   three letters. A double letter in a short word is ordinary spelling.
5. Otherwise it is `reserved` when a group, compared letter by letter, equals an
   entry of `reserved.words`, or when `joined` starts with an entry of
   `reserved.prefixes`.
6. Otherwise it is `allowed`.

`blocked.words` holds short words that also occur inside ordinary names, for
example in `Peacock` or `Principal`. `blocked.anywhere` holds the ones whose
inflected and joined forms are refused too; a rare ordinary word that contains
one, such as `Snigger`, stays refused on purpose. Platform reserves one more
retired product prefix in code; it is not part of the shared list.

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
