# Rust CMS editorial editions

These drafts adapt the [October editorial starter](../portal-editorial-starter-20261008.json)
to the Rust portal. Use the first line of each file, without the Markdown
heading marker, as the CMS title. Paste the remaining Markdown into Body.
English is the source revision and Polish is its reviewed translation.

| CMS slug | English draft and public path | Polish draft and public path |
| --- | --- | --- |
| `getting-started` | [Draft](getting-started.en.md) · `/en/start` | [Draft](getting-started.pl.md) · `/pl/start` |
| `server-information` | [Draft](server-information.en.md) · `/en/server-information` | [Draft](server-information.pl.md) · `/pl/server-information` |
| `support` | [Draft](support.en.md) · `/en/support` and `/en/help` | [Draft](support.pl.md) · `/pl/support` and `/pl/help` |
| `report-a-bug` | [Draft](report-a-bug.en.md) · `/en/support/report-a-bug` | [Draft](report-a-bug.pl.md) · `/pl/support/report-a-bug` |

## Review and publication

1. Review both files for each slug against the deployed Rust routes and
   enabled options in a qualification environment. The onboarding migration
   already supplies basic editions on fresh databases.
2. Before any production save, inspect current English and Polish content,
   publication windows and revision history in `/admin/pages`. If an editor
   has changed either edition, leave both intact and reconcile the proposed
   changes with that editor. Record the approved text and the two reviewed
   revisions for each slug.
3. The operator must approve the exact PL/EN copy, the target environment,
   the MFA-authenticated publisher with `admin.access` and `cms.pages.manage`,
   and the cutover time. The CMS stores drafts in the current edition row.
   Saving a draft for a published slug withdraws that locale, and changing the
   English copy can also hide Polish until it is reviewed against the new
   source. Agree on the temporary publication gap before changing either
   existing edition.
4. Reopen the reviewed English edition, save the approved copy with an empty
   publication time, then open and save Polish against that English revision.
   Check both staff previews. Reopen the English editor and use its paired
   publication window to publish both reviewed editions together. If the
   editor reports a conflict, re-read both editions and reconcile before retrying.
5. Verify `cms.page.saved` for both locales and `cms.page.scheduled` for the
   pair, with the expected publisher, slug, and publication time. After the
   window opens, read all eight public pages and both Help aliases in a guest
   browser. Check localized headings, paragraphs and lists on desktop and
   mobile. Follow the account recovery, FAQ, and bug-guide links. Confirm
   the ticket links take guests to sign-in when tickets are enabled.
   If a rollback is required, review and restore the previous English and
   Polish editions through CMS history, in that order, and publish them as a pair.

## Native Game qualification

Editorial publication supplies player guidance. Native catalogue publication
requires the Game-owned producer contract and canonical snapshot from #330.
Use the [native catalogue contract](../../contracts/OTERYN_V2_GAME_CATALOG_CONTENT_CONTRACT.md)
to qualify the producer revision, schema, supported capabilities, artifact
digest and target profile. Prove immutable inactive import, profile activation,
public projection and rollback in an authorized test environment before
requesting production activation for the exact artifact and rollback target.
Keep release artifacts, events, live world status and legal editions under
their own publication approvals.
