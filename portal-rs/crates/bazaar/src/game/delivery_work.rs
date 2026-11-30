//! Coalesced rechecks in the existing scheduling table. Evidence admission,
//! queue changes and resync all run under the issuer lock.
use super::IngestResult;
use sqlx::PgConnection;
use uuid::Uuid;

#[derive(Clone, Copy)]
pub(super) struct Queue {
    prefix: &'static str,
    end: &'static str,
    cursor: &'static str,
    operation_keys: bool,
}

pub(super) const DELIVERY: Queue = Queue {
    prefix: "delivery-dirty:",
    end: "delivery-dirty;",
    cursor: "delivery-evidence-scan",
    operation_keys: false,
};
pub(super) const LISTING: Queue = Queue {
    prefix: "resync-listing-dirty:",
    end: "resync-listing-dirty;",
    cursor: "resync-listing-scan",
    operation_keys: false,
};
pub(super) const OPERATION: Queue = Queue {
    // Digit bounds work with the column collation and the existing primary key.
    prefix: "resync-operation-dirty:0:",
    end: "resync-operation-dirty:1",
    cursor: "resync-operation-scan",
    operation_keys: true,
};

pub(super) async fn mark_status(
    db: &mut PgConnection,
    listing: Uuid,
    result: IngestResult,
) -> Result<(), sqlx::Error> {
    mark_evidence_work(db, listing, Some(result), None).await
}

async fn mark_evidence_work(
    db: &mut PgConnection,
    listing: Uuid,
    status: Option<IngestResult>,
    operation: Option<Uuid>,
) -> Result<(), sqlx::Error> {
    // Quarantine removes custody evidence. An applied STATUS can also invalidate
    // a listing that an in-progress rebuild has already checked.
    // Delivery owns terminal item sales, as it does in the listing scan.
    sqlx::query(
        "WITH subject AS (
             SELECT l.id,l.state,l.kind='item' AND (
                 l.state='completed'
                 OR EXISTS (SELECT 1 FROM bazaar_authority_compensations c WHERE c.listing_id=l.id)
                 OR EXISTS (SELECT 1 FROM bazaar_game_outbox o WHERE o.listing_id=l.id
                     AND (o.command='DeliverBazaarItem'
                         OR (l.state='awaiting_delivery' AND o.command='ReturnBazaarItem')))
             ) AS delivery
             FROM bazaar_listings l WHERE l.id=$1
         )
         INSERT INTO bazaar_work_cursors(queue,cursor_id)
         SELECT $2 || id,id FROM subject WHERE delivery
         UNION ALL
         SELECT $3 || id,id FROM subject
         WHERE NOT (delivery AND state IN ('completed','cancelled'))
           AND ($4 OR ($5 AND EXISTS (
               SELECT 1 FROM bazaar_resync_progress p
               JOIN bazaar_game_issuer i USING (projection_epoch,recovery_generation)
               WHERE i.singleton AND subject.id<=p.listing_cursor
                 AND NOT EXISTS (
                     SELECT 1 FROM bazaar_authority_resync r
                     WHERE r.projection_epoch=p.projection_epoch
                       AND r.recovery_generation=p.recovery_generation)
           )))
         UNION ALL
         SELECT $6 || o.operation_id,o.operation_id
         FROM bazaar_resync_progress p
         JOIN bazaar_game_issuer i USING (projection_epoch,recovery_generation)
         JOIN bazaar_authority_resync r USING (projection_epoch,recovery_generation)
         JOIN bazaar_game_outbox o ON o.operation_id=$7
         WHERE i.singleton AND o.source_revision<=p.operation_cursor
           AND (o.command NOT IN ('DeliverBazaarItem','ReturnBazaarItem')
                OR NOT EXISTS (SELECT 1 FROM subject WHERE delivery))
           AND (EXISTS (SELECT 1 FROM bazaar_authority_conflicts c WHERE c.operation_id=o.operation_id)
                OR NOT EXISTS (SELECT 1 FROM bazaar_authority_decisions d
                               WHERE d.operation_id=o.operation_id
                                 AND d.recovery_generation=p.recovery_generation))
         ON CONFLICT DO NOTHING",
    )
    .bind(listing)
    .bind(DELIVERY.prefix)
    .bind(LISTING.prefix)
    .bind(status == Some(IngestResult::Quarantined))
    .bind(status == Some(IngestResult::Applied))
    .bind(OPERATION.prefix)
    .bind(operation)
    .execute(db)
    .await?;
    Ok(())
}

pub(super) async fn mark_operation(
    db: &mut PgConnection,
    operation: Uuid,
) -> Result<(), sqlx::Error> {
    let listing =
        sqlx::query_scalar("SELECT listing_id FROM bazaar_game_outbox WHERE operation_id=$1")
            .bind(operation)
            .fetch_optional(&mut *db)
            .await?;
    if let Some(listing) = listing {
        // A late receipt needs its audit, and a conflict invalidates a prior audit.
        // Forward revisions and repeat attestations leave the checkpoint alone.
        mark_evidence_work(db, listing, None, Some(operation)).await?;
    }
    Ok(())
}

impl Queue {
    async fn keys(
        self,
        db: &mut PgConnection,
        after: &str,
        through: &str,
        limit: i64,
    ) -> Result<Vec<(Uuid, Option<crate::State>)>, sqlx::Error> {
        let query = if self.operation_keys {
            "SELECT cursor_id,NULL::bazaar_state FROM bazaar_work_cursors
             WHERE queue>$1 AND queue<=$2 ORDER BY queue LIMIT $3"
        } else {
            "SELECT w.cursor_id,l.state FROM bazaar_work_cursors w
             JOIN bazaar_listings l ON l.id=w.cursor_id
             WHERE w.queue COLLATE \"C\">$1 AND w.queue COLLATE \"C\"<=$2
             ORDER BY w.queue COLLATE \"C\" LIMIT $3"
        };
        sqlx::query_as(query)
            .bind(after)
            .bind(through)
            .bind(limit)
            .fetch_all(db)
            .await
    }

    pub(super) async fn mark(
        self,
        db: &mut PgConnection,
        listing: Uuid,
    ) -> Result<(), sqlx::Error> {
        sqlx::query(
            "INSERT INTO bazaar_work_cursors(queue,cursor_id) VALUES($2 || $1::uuid,$1)
                 ON CONFLICT DO NOTHING",
        )
        .bind(listing)
        .bind(self.prefix)
        .execute(db)
        .await?;
        Ok(())
    }

    pub(super) async fn batch(
        self,
        db: &mut PgConnection,
    ) -> Result<Vec<(Uuid, Option<crate::State>)>, sqlx::Error> {
        let start = self.prefix;
        let cursor: Option<Uuid> =
            sqlx::query_scalar("SELECT cursor_id FROM bazaar_work_cursors WHERE queue=$1")
                .bind(self.cursor)
                .fetch_optional(&mut *db)
                .await?;
        let after = cursor.map_or_else(|| start.to_owned(), |id| format!("{start}{id}"));
        let mut subjects = self.keys(db, &after, self.end, 24).await?;
        if subjects.len() < 24 && cursor.is_some() {
            subjects.extend(
                self.keys(db, start, &after, 24 - subjects.len() as i64)
                    .await?,
            );
        }
        if let Some((last, _)) = subjects.last() {
            sqlx::query(
                "INSERT INTO bazaar_work_cursors(queue,cursor_id) VALUES($1,$2)
                     ON CONFLICT(queue) DO UPDATE SET cursor_id=EXCLUDED.cursor_id",
            )
            .bind(self.cursor)
            .bind(last)
            .execute(&mut *db)
            .await?;
        }
        Ok(subjects)
    }

    pub(super) async fn remove(
        self,
        db: &mut PgConnection,
        subject: Uuid,
    ) -> Result<(), sqlx::Error> {
        sqlx::query("DELETE FROM bazaar_work_cursors WHERE queue=$2 || $1::uuid")
            .bind(subject)
            .bind(self.prefix)
            .execute(db)
            .await?;
        Ok(())
    }

    pub(super) async fn pending(
        self,
        db: &mut PgConnection,
        terminal_only: bool,
    ) -> Result<bool, sqlx::Error> {
        if self.operation_keys {
            return sqlx::query_scalar(
                "SELECT EXISTS(SELECT 1 FROM bazaar_work_cursors WHERE queue>$1 AND queue<$2)",
            )
            .bind(self.prefix)
            .bind(self.end)
            .fetch_one(db)
            .await;
        }
        sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM bazaar_work_cursors w JOIN bazaar_listings l ON l.id=w.cursor_id
             WHERE w.queue COLLATE \"C\">$3 AND w.queue COLLATE \"C\"<$1 AND (NOT $2 OR l.state IN ('completed','cancelled')))",
        )
        .bind(self.end)
        .bind(terminal_only)
        .bind(self.prefix)
        .fetch_one(db)
        .await
    }
}
