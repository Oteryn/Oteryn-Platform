//! Request-local valuations over already-authorized journal reads.
use super::{GOLD_CEILING, Item, Purpose, Selection, gold, npc};
use crate::{
    hunts::{Error, Quote, key},
    items::model::definition_key,
};
use serde_json::Value;
use sqlx::{PgConnection, PgPool};
use std::collections::BTreeMap;
use time::Date;
use uuid::Uuid;

pub(crate) type Selections = BTreeMap<(bool, String), Selection>;

pub(crate) struct ViewPrices {
    pub world_enabled: bool,
    pub bazaar_enabled: bool,
    pub custom: String,
    pub npc: String,
    pub bazaar: String,
}

pub(crate) fn parse(raw: &str) -> Result<Selections, Error> {
    parse_with_item_key(raw, key)
}

pub(crate) fn parse_inventory(raw: &str) -> Result<Selections, Error> {
    parse_with_item_key(raw, |item| definition_key(item).is_ok())
}

fn parse_with_item_key(raw: &str, item_key: fn(&str) -> bool) -> Result<Selections, Error> {
    const MAX_LINES: usize = 40;
    const MAX_BYTES: usize = 4096;
    // Form submission adds one CR per textarea newline.
    if raw.len() > MAX_BYTES + MAX_LINES
        || raw.lines().count() > MAX_LINES
        || raw.len() - raw.matches("\r\n").count() > MAX_BYTES
    {
        return Err(Error::Invalid);
    }
    let mut prices = BTreeMap::new();
    for line in raw.lines().map(str::trim).filter(|line| !line.is_empty()) {
        let (entry, value) = line.split_once('=').ok_or(Error::Invalid)?;
        let (purpose, item) = entry.split_once(' ').ok_or(Error::Invalid)?;
        let supplies = match purpose {
            "loot" => false,
            "supply" => true,
            _ => return Err(Error::Invalid),
        };
        let selection = if value == "bazaar" {
            Selection::Bazaar
        } else if let Some((npc, service)) = value.split_once('|') {
            if !key(npc) || !key(service) {
                return Err(Error::Invalid);
            }
            Selection::Npc {
                npc_key: npc.to_owned(),
                service_key: service.to_owned(),
            }
        } else {
            let gold = value.parse::<i64>().map_err(|_| Error::Invalid)?;
            if !(0..=GOLD_CEILING).contains(&gold) {
                return Err(Error::Invalid);
            }
            Selection::Custom { unit_gold: gold }
        };
        if !item_key(item)
            || prices
                .insert((supplies, item.to_owned()), selection)
                .is_some()
        {
            return Err(Error::Invalid);
        }
    }
    Ok(prices)
}

impl ViewPrices {
    pub async fn hunt(
        &self,
        pool: &PgPool,
        catalogue: Option<&(Uuid, String)>,
        key: &str,
        purpose: Purpose,
        selection: &Selection,
    ) -> Option<Quote> {
        if let Selection::Custom { unit_gold } = selection {
            return self.custom_quote(*unit_gold);
        }
        let (world, commit) = catalogue?;
        let mut db = pool.acquire().await.ok()?;
        let (version, commit, item) = self.item(&mut db, key, Some(commit), None).await?;
        self.resolve(
            &mut db,
            (*world, version, &commit),
            &item,
            purpose,
            selection,
        )
        .await
    }

    pub async fn inventory(
        &self,
        db: &mut PgConnection,
        world: Uuid,
        key: &str,
        revision: &str,
        selection: &Selection,
    ) -> Option<Quote> {
        if let Selection::Custom { unit_gold } = selection {
            return self.custom_quote(*unit_gold);
        }
        let (version, commit, item) = self.item(db, key, None, Some(revision)).await?;
        self.resolve(
            db,
            (world, version, &commit),
            &item,
            Purpose::Loot,
            selection,
        )
        .await
    }

    async fn item(
        &self,
        db: &mut PgConnection,
        key: &str,
        commit: Option<&str>,
        revision: Option<&str>,
    ) -> Option<(Uuid, String, Item)> {
        if !self.world_enabled {
            return None;
        }
        let (version, commit, revision): (Uuid, String, String) = sqlx::query_as(
            "SELECT e.version_id, v.source_commit, e.data #>> '{declaration,identity,revision}'
             FROM world_entities e
             JOIN world_active_version a ON a.version_id=e.version_id
             JOIN world_versions v ON v.id=e.version_id AND v.status='ready'
             JOIN world_visibility p USING(kind,key)
             WHERE e.kind='Item' AND e.key=$1 AND e.publishable AND p.allowed
               AND ($2::text IS NULL OR v.source_commit=$2)
               AND e.data #>> '{declaration,identity,key}'=$1
               AND ($3::text IS NULL OR e.data #>> '{declaration,identity,revision}'=$3)",
        )
        .bind(key)
        .bind(commit)
        .bind(revision)
        .fetch_optional(db)
        .await
        .ok()??;
        Some((
            version,
            commit,
            Item {
                key: key.to_owned(),
                revision,
            },
        ))
    }

    async fn resolve(
        &self,
        db: &mut PgConnection,
        (world, version, commit): (Uuid, Uuid, &str),
        item: &Item,
        purpose: Purpose,
        selection: &Selection,
    ) -> Option<Quote> {
        match selection {
            Selection::Custom { unit_gold } => self.custom_quote(*unit_gold),
            Selection::Npc {
                npc_key,
                service_key,
            } => {
                let (npc_data, service_data): (Value, Value) = sqlx::query_as(
                    "SELECT n.data, s.data FROM world_active_version a
                     JOIN world_entities n ON n.version_id=a.version_id AND n.kind='NPC' AND n.key=$2
                     JOIN world_entities s ON s.version_id=a.version_id AND s.kind='Service' AND s.key=$3
                     JOIN world_visibility pn ON pn.kind=n.kind AND pn.key=n.key
                     JOIN world_visibility ps ON ps.kind=s.kind AND ps.key=s.key
                     WHERE a.version_id=$1 AND pn.allowed AND ps.allowed AND n.publishable AND s.publishable",
                )
                .bind(version).bind(npc_key).bind(service_key).fetch_optional(db).await.ok()??;
                self.npc_quote(
                    (&npc_data, &service_data),
                    item,
                    purpose,
                    (npc_key, service_key, commit),
                )
            }
            Selection::Bazaar if self.bazaar_enabled => {
                let sample = oteryn_bazaar::history::settled_item_quote(
                    db,
                    world,
                    &item.key,
                    &item.revision,
                )
                .await
                .ok()?;
                self.bazaar_quote(commit, sample)
            }
            Selection::Bazaar => None,
        }
    }

    pub(super) fn custom_quote(&self, unit_gold: i64) -> Option<Quote> {
        gold(unit_gold).then(|| Quote {
            unit_gold,
            provenance: self.custom.clone(),
        })
    }

    pub(super) fn npc_quote(
        &self,
        (npc_data, service_data): (&Value, &Value),
        item: &Item,
        purpose: Purpose,
        (npc, service, commit): (&str, &str, &str),
    ) -> Option<Quote> {
        let unit_gold = npc::select(npc_data, service_data, item, purpose, npc, service).ok()?;
        Some(Quote {
            unit_gold,
            provenance: format!("{} · {npc} · {service} · {commit}", self.npc),
        })
    }

    pub(super) fn bazaar_quote(
        &self,
        commit: &str,
        sample: Option<(i64, i64, Date)>,
    ) -> Option<Quote> {
        let (unit_gold, count, cutoff) = sample?;
        (gold(unit_gold) && count >= 5).then(|| Quote {
            unit_gold,
            provenance: format!("{} · {commit} · {count} · < {cutoff} UTC", self.bazaar),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prices_accept_browser_line_endings_at_the_limit() -> Result<(), Error> {
        let lines: Vec<_> = (0..40).map(|n| format!("loot item:{n:088}=12")).collect();
        let lf = lines.join("\n");
        let crlf = lines.join("\r\n");
        assert_eq!(lf.len(), 4079);
        assert!(crlf.len() > 4096);
        assert_eq!(parse(&crlf)?, parse(&lf)?);
        assert_eq!(parse(&lf)?.len(), 40);
        assert_eq!(parse(&format!("{crlf}{}", " ".repeat(17)))?.len(), 40);
        assert_eq!(
            parse(&format!("{crlf}{}", " ".repeat(18))),
            Err(Error::Invalid)
        );
        assert_eq!(parse(&format!("{lf}\nloot x:a=1")), Err(Error::Invalid));
        assert_eq!(
            parse(&format!("{lf}{}", " ".repeat(18))),
            Err(Error::Invalid)
        );
        Ok(())
    }

    #[test]
    fn prices_distinguish_sources_and_check_bounds() -> Result<(), Error> {
        let prices = parse(
            "loot item:ruby=12\nsupply item:ruby=15\nloot item:ore=bazaar\nsupply item:ore=npc:merchant|service:trade",
        )?;
        assert_eq!(
            prices.get(&(false, "item:ruby".to_owned())),
            Some(&Selection::Custom { unit_gold: 12 })
        );
        assert_eq!(
            prices.get(&(true, "item:ruby".to_owned())),
            Some(&Selection::Custom { unit_gold: 15 })
        );
        assert_eq!(
            prices.get(&(false, "item:ore".to_owned())),
            Some(&Selection::Bazaar)
        );
        assert!(matches!(
            prices.get(&(true, "item:ore".to_owned())),
            Some(Selection::Npc { .. })
        ));
        for malformed in [
            "loot item:ruby=-1",
            "loot item:ruby=1000000000000",
            "loot item:ruby=1\nloot item:ruby=2",
            "unknown item:ruby=1",
            "loot ruby=1",
            "loot item:ruby=npc:merchant|broken",
        ] {
            assert_eq!(parse(malformed), Err(Error::Invalid));
        }
        Ok(())
    }
}
