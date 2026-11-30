//! Bounded, owner-private solo hunts derived on demand from the reconciled G-9 journal.

use super::{Error, Filter, Flags, Session, journal};
use sqlx::PgPool;
use uuid::Uuid;

#[derive(Debug, PartialEq, Eq)]
pub struct Hunt {
    pub session: Session,
    /// World and catalogue revision when all segments share the same catalogue.
    pub catalogue: Option<(Uuid, String)>,
    /// Sealed occurrences already included in the session's loot totals.
    pub drops: Vec<RareDrop>,
}

#[derive(Debug, PartialEq, Eq)]
pub struct RareDrop {
    pub item_key: String,
    pub quantity: i64,
    pub occurred_at: i64,
    pub monster_key: Option<String>,
    pub place_key: Option<String>,
    pub rarity_rule_key: String,
}

#[derive(Clone)]
pub struct Reader {
    journal: journal::Journal,
    enabled: bool,
}

impl Reader {
    /// Bind reads to the configured G-9 source and existing hunt read flag.
    pub fn new(pool: PgPool, source: &str, flags: Flags) -> Self {
        Self {
            journal: journal::Journal {
                pool,
                source: source.to_owned(),
            },
            enabled: flags.read,
        }
    }

    /// Read for an authenticated owner using current server time in Unix seconds.
    /// With no IDs, return up to 20 hunts with the supplied filter and offset.
    /// Up to eight distinct IDs may be requested in one cut. The results follow
    /// the requested order and any missing or suppressed hunt fails the read.
    /// A party-only filter returns `Error::Unavailable`.
    pub async fn read(
        &self,
        account: Uuid,
        now: i64,
        filter: &Filter,
        ids: &[Uuid],
    ) -> Result<Vec<Hunt>, Error> {
        if !self.enabled || filter.party == Some(true) {
            return Err(Error::Unavailable);
        }
        let solo = Filter {
            party: Some(false),
            ..filter.clone()
        };
        // The journal reader owns the snapshot for generation, all member
        // records and current authorization. Ingest bounds applied_through by
        // stored_through in the same transaction that reconciles the records.
        self.journal
            .read(account, now, &solo, ids)
            .await?
            .into_iter()
            .map(Hunt::try_from)
            .collect()
    }
}

impl std::fmt::Debug for Reader {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Reader")
            .field("enabled", &self.enabled)
            .finish_non_exhaustive()
    }
}

impl TryFrom<journal::Hunt> for Hunt {
    type Error = Error;

    fn try_from(hunt: journal::Hunt) -> Result<Self, Error> {
        let drops = hunt
            .drops
            .ok_or(Error::Unavailable)?
            .into_iter()
            .map(|drop| {
                Ok(RareDrop {
                    item_key: drop.item_key,
                    quantity: drop.quantity.parse().map_err(|_| Error::Unavailable)?,
                    occurred_at: drop.occurred_at.parse().map_err(|_| Error::Unavailable)?,
                    monster_key: drop.monster_key,
                    place_key: drop.place_key,
                    rarity_rule_key: drop.rarity_rule_key,
                })
            })
            .collect::<Result<_, Error>>()?;
        Ok(Self {
            session: hunt.session,
            catalogue: hunt.catalogue,
            drops,
        })
    }
}
