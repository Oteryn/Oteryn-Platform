use super::*;
use oteryn_bazaar::game::runtime::{CatalogueItem, Runtime};

pub(super) struct Row {
    pub item: CatalogueItem,
    pub request: Uuid,
    pub previous: Uuid,
    pub denied: bool,
    pub minimum: i64,
}

pub(super) async fn catalogue(
    db: &mut sqlx::PgConnection,
    runtime: &Runtime,
    world: Uuid,
) -> Result<Vec<Row>, Error> {
    let items = match runtime.item_catalogue(db, world).await {
        Ok(items) => items,
        Err(oteryn_bazaar::game::Error::Database(e)) => return Err(e.into()),
        Err(_) => return Ok(Vec::new()),
    };
    let keys: Vec<_> = items.iter().map(|i| i.key.as_str()).collect();
    let versions: Vec<_> = items.iter().map(|i| i.version.as_str()).collect();
    let current: Vec<(Uuid, bool, i64)> = sqlx::query_as(
        "SELECT COALESCE(p.id,$4), COALESCE(p.denied,false), COALESCE(p.minimum_value,1)
         FROM unnest($2::text[], $3::text[]) WITH ORDINALITY AS d(key,version,ord)
         LEFT JOIN LATERAL (
             SELECT id,denied,minimum_value FROM bazaar_item_restrictions
             WHERE world_id=$1 AND family='item' AND production_key=d.key AND revision_ref=d.version
             ORDER BY created_at DESC,id DESC LIMIT 1
         ) p ON true ORDER BY d.ord",
    )
    .bind(world)
    .bind(keys)
    .bind(versions)
    .bind(Uuid::nil())
    .fetch_all(db)
    .await?;
    Ok(items
        .into_iter()
        .zip(current)
        .map(|(item, (previous, denied, minimum))| Row {
            item,
            request: Uuid::now_v7(),
            previous,
            denied,
            minimum,
        })
        .collect())
}

pub(super) struct Selection {
    pub revision: u64,
    pub previous: Uuid,
}

impl Selection {
    pub fn parse(input: &Input) -> Result<Option<Self>, StatusCode> {
        if input.action != "policy" {
            return Ok(None);
        }
        Ok(Some(Self {
            revision: input
                .revision
                .parse()
                .map_err(|_| StatusCode::UNPROCESSABLE_ENTITY)?,
            previous: input
                .previous
                .parse()
                .map_err(|_| StatusCode::UNPROCESSABLE_ENTITY)?,
        }))
    }

    // Re-read after the exclusive moderation gate, before appending a decision.
    pub async fn check(
        &self,
        db: &mut sqlx::PgConnection,
        runtime: Option<&Runtime>,
        command: &StaffCommand,
    ) -> Result<(), Error> {
        let StaffCommand::RestrictItem {
            world,
            production_key,
            revision_ref,
            ..
        } = command
        else {
            return Err(oteryn_bazaar::Error::InvalidInput.into());
        };
        let rows = catalogue(db, runtime.ok_or(Error::Disabled)?, *world).await?;
        if !rows.iter().any(|r| {
            r.item.revision == self.revision
                && r.previous == self.previous
                && r.item.key == *production_key
                && r.item.version == *revision_ref
        }) {
            return Err(oteryn_bazaar::Error::IdempotencyConflict.into());
        }
        Ok(())
    }
}
