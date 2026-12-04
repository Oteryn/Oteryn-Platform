-- The unsigned generation migration widens the source column. Its successor
-- reinstalls the same outstanding-enforcement predicate over the widened type.
LOCK TABLE character_restore_locks IN EXCLUSIVE MODE;
DROP VIEW IF EXISTS support_enforcement_pending_restore;
