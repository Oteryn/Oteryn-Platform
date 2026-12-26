use super::*;

// Only a new escrow intent needs this check. Returns and retries of immutable
// operations must remain possible after a policy change.
pub(super) async fn check_escrow(db: &mut PgConnection, listing: &Listing) -> Result<(), Error> {
    let (world, key, revision): (Uuid, String, String) = sqlx::query_as(
        "SELECT world_id,definition_key,definition_revision FROM bazaar_authority_assets WHERE listing_id=$1",
    )
    .bind(listing.id)
    .fetch_one(&mut *db)
    .await?;
    // stage_deposit has checked the Game definition and quantity.
    if !crate::moderation::item_allowed(
        db,
        world,
        ("item", &key, &revision),
        Some(true),
        listing.price,
    )
    .await
    .map_err(core_error)?
    {
        return Err(Error::Denied);
    }
    Ok(())
}

#[derive(Debug)]
pub struct CatalogueItem {
    pub world: Uuid,
    pub revision: u64,
    pub key: String,
    pub version: String,
    pub tradeable: bool,
    pub max_quantity: u64,
}

impl Runtime {
    /// Use the same admission, generation and watermark checks as listing creation.
    pub async fn item_catalogue(
        &self,
        db: &mut PgConnection,
        world: Uuid,
    ) -> Result<Vec<CatalogueItem>, Error> {
        self.config.current()?;
        if !self.authority().config.worlds.contains(&world) || !self.authority().fresh(db).await? {
            return Err(Error::Unavailable);
        }
        let policy = self
            .authority()
            .projection(db, "POLICY", world)
            .await?
            .ok_or(Error::Unavailable)?;
        let revision = number(&policy, "eligibility_revision")?;
        let Some(Value::Array(definitions)) = policy.get("definitions") else {
            return Err(Error::Invalid);
        };
        let mut items = Vec::new();
        for entry in definitions {
            let definition = entry.get("definition").ok_or(Error::Invalid)?;
            if text(definition, "family")? != "item" {
                continue;
            }
            let (Some(Value::Bool(tradeable)), Some(Value::Unsigned(max_quantity))) =
                (entry.get("tradeable"), entry.get("max_quantity"))
            else {
                return Err(Error::Invalid);
            };
            items.push(CatalogueItem {
                world,
                revision,
                key: text(definition, "production_key")?.into(),
                version: text(definition, "revision_ref")?.into(),
                tradeable: *tradeable,
                max_quantity: *max_quantity,
            });
        }
        Ok(items)
    }
}
