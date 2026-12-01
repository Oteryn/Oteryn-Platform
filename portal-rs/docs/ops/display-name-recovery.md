# Recover display names after an earlier cutover

Use the normal `oteryn-portal migrate` command for upgrades. It captures
disputed values before the canonicalization or mirror backfill when the
corresponding migration is pending.

An earlier migrator could have erased one of the columns. Its audit events
record name presence or the edited field, so the missing text must come from
a backup or point-in-time restore. Verify the relevant migration receipt
(`20261202102900` for first canonicalization, `20261207100160` for mirroring)
and restore a copy of the database to an isolated instance at the last
committed point before that cutover. Verify that the restored copy predates
the receipt and includes the saves in question. Use only the account UUID
and the two original name columns. An empty string can be a saved value.

After applying `20261210101540`, an authorized database operator can use
the migration owner connection to call the following with bound parameters.

```sql
SELECT recover_account_display_name_conflict($1::uuid, $2::bigint, $3::text, $4::text);
```

Supply the account UUID, destructive migration version, restored
`display_name` and restored `profile_display_name`, in that order. Keep the
restored data in the operator's private database session and avoid logging
parameters. A true result records an audit event without the names and makes
the alternate available on the owner profile, authorized staff edit form and
owner export. The current live name stays in place until a new save resolves
the conflict.

A false result leaves the row unchanged. The function refuses closed accounts,
existing candidates, a live name outside the restored pair, later audited
name edits and repeat recovery of the same account. Review the evidence and
the audit history before any further action. When no usable pre-cutover copy
exists, the owner can enter a name on the profile.
