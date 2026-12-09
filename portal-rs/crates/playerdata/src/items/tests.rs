#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
use super::{model::*, store::*, web};
use async_trait::async_trait;
use sha2::{Digest, Sha256};
use sqlx::{PgConnection, PgPool, postgres::PgPoolOptions};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use uuid::Uuid;

// SOURCE: synthetic mappings from G-10 revision 2, Platform proposal; no Game
// fixture is copied. Read-only Game reference: 857f15f376907c592bb28d854fccff18a15cdf87.
const NOW: u64 = 1793836800;
fn ident(n: u64) -> String {
    format!("019a0000-0000-7000-8000-{n:012x}")
}
fn actor() -> Uuid {
    Uuid::parse_str(&ident(1)).unwrap()
}
fn world() -> Uuid {
    Uuid::parse_str(&ident(2)).unwrap()
}
fn character() -> Uuid {
    Uuid::parse_str(&ident(3)).unwrap()
}
fn cut() -> Cut {
    Cut {
        character_revision: "1".into(),
        from_projection_revision: "1".into(),
        to_projection_revision: "1".into(),
        projection_epoch: "1".into(),
        recovery_generation: "1".into(),
    }
}
fn item(n: u64) -> Item {
    Item {
        item_instance_id: ident(n),
        definition_family: "ITEM".into(),
        definition_production_key: "oteryn:content.item.backpack".into(),
        definition_revision_ref: "rev-1".into(),
        quantity: 1,
        root: Root::Equipment,
        town_id: None,
        depot_box: None,
        house_id: None,
        spatial_position_hex: None,
        equipment_slot: Some(3),
        parent_item_instance_id: None,
        placement_ordinal: n.to_string(),
    }
}
fn record(revision: u64, payload: Payload) -> Record {
    let (family, kind) = match payload {
        Payload::Begin(_) => ("ITEMS", "ITEMS_BEGIN"),
        Payload::Page(_) => ("ITEMS", "ITEMS_PAGE"),
        Payload::End(_) => ("ITEMS", "ITEMS_END"),
        Payload::Bank(_) => ("BANK", "BANK_ENTRY"),
        Payload::Market(_) => ("MARKET", "MARKET_EVENT"),
        Payload::Trade(_) => ("PLAYER_TRADE", "PLAYER_TRADE_EVENT"),
    };
    let bank = family == "BANK";
    Record {
        contract_version: 1,
        operation: "PublishGameJournalRecordV1".into(),
        source_authority: "OTERYN_GAME_JOURNAL".into(),
        account_id: ident(1),
        world_id: ident(2),
        character_id: (!bank).then(|| ident(3)),
        character_revision: (!bank).then(|| "1".into()),
        from_projection_revision: (!bank).then(|| "1".into()),
        to_projection_revision: (!bank).then(|| "1".into()),
        projection_epoch: (!bank).then(|| "1".into()),
        family: family.into(),
        recovery_generation: "1".into(),
        source_revision: revision.to_string(),
        record_id: ident(100 + revision),
        occurred_at: NOW.to_string(),
        coverage_start_at: NOW.to_string(),
        kind: kind.into(),
        payload,
    }
}
fn snapshot(items: Vec<Item>) -> Vec<Record> {
    let count = items.len() as u32;
    let pages = items
        .chunks(32)
        .enumerate()
        .map(|(i, items)| Page {
            snapshot_id: ident(5),
            page_index: i as u32,
            items: items.to_vec(),
        })
        .collect::<Vec<_>>();
    let begin = Begin {
        snapshot_id: ident(5),
        character_revision: "1".into(),
        page_count: pages.len() as u32,
        item_count: count,
        depots: vec![0, 10],
        houses: vec![],
    };
    let mut hash = Sha256::new();
    let mut records = vec![record(1, Payload::Begin(begin.clone()))];
    for (i, p) in pages.into_iter().enumerate() {
        hash.update(serde_json::to_vec(&p).unwrap());
        records.push(record(i as u64 + 2, Payload::Page(p)));
    }
    records.push(record(
        records.len() as u64 + 1,
        Payload::End(End {
            snapshot_id: ident(5),
            page_count: begin.page_count,
            item_count: count,
            pages_sha256: format!("{:x}", hash.finalize()),
        }),
    ));
    records
}
fn bank() -> Record {
    record(
        1,
        Payload::Bank(Bank {
            operation_occurrence_id: ident(8),
            event_id: ident(9),
            entry_id: ident(10),
            previous_entry_id: None,
            kind: "DEPOSIT".into(),
            direction: "CREDIT".into(),
            amount: "100".into(),
            balance_before: "0".into(),
            balance_after: "100".into(),
        }),
    )
}
fn market_and_trade() -> [Record; 2] {
    let mut market = record(
        1,
        Payload::Market(Market {
            event_id: ident(212),
            offer_id: ident(213),
            side: "SELL".into(),
            state: "CREDIT_HELD".into(),
            end_state: Some("FILLED".into()),
            definition_family: "ITEM".into(),
            definition_production_key: "item.coin".into(),
            definition_revision_ref: "rev-1".into(),
            amount: 10,
            remaining: 0,
            piece_price: "2".into(),
            fee_gold: "0".into(),
            held_credit_gold: "20".into(),
        }),
    );
    market.record_id = ident(210);
    let line = |n| Line {
        item_instance_id: ident(n),
        definition_family: "ITEM".into(),
        definition_production_key: "item.coin".into(),
        definition_revision_ref: "rev-1".into(),
        quantity: 10,
    };
    let mut trade = record(
        1,
        Payload::Trade(Trade {
            occurrence_id: ident(214),
            transaction_id: ident(215),
            event_id: ident(216),
            given: vec![line(217)],
            received: vec![line(218)],
        }),
    );
    trade.record_id = ident(211);
    [market, trade]
}
fn bytes(r: &Record) -> Vec<u8> {
    serde_json::to_vec(r).unwrap()
}

#[test]
fn canonical_contract_and_invalid_inputs() {
    for r in snapshot(vec![item(11)]).into_iter().chain([bank()]) {
        assert!(Record::parse(&bytes(&r)).is_ok());
    }
    let r = bank();
    let canonical = String::from_utf8(bytes(&r)).unwrap();
    let invalid = [
        format!(" {canonical}"),
        canonical.replace("\"contract_version\":1", "\"contract_version\":2"),
        canonical.replace("\"amount\":\"100\"", "\"amount\":100"),
        canonical.replace("\"balance_after\":\"100\"", "\"balance_after\":\"99\""),
        canonical.replace("\"DEPOSIT\"", "\"FEE\""),
        canonical.replace("\"source_revision\":\"1\"", "\"source_revision\":\"01\""),
        canonical.replace("\"character_id\":null,", ""),
        canonical.replace(
            "\"contract_version\":1,",
            "\"contract_version\":1,\"contract_version\":1,",
        ),
        canonical.replace("\"operation\":", "\"unknown\":true,\"operation\":"),
        canonical.replace("\"account_id\":\"019a", "\"account_id\":\"019A"),
        canonical.replace("\"amount\":\"100\"", "\"amount\":\"1000000000000\""),
        canonical.replace(
            "\"contract_version\":1,\"operation\":\"PublishGameJournalRecordV1\"",
            "\"operation\":\"PublishGameJournalRecordV1\",\"contract_version\":1",
        ),
    ];
    for b in invalid {
        assert!(
            Record::parse(b.as_bytes()).is_err(),
            "accepted malformed bytes"
        );
    }
    assert!(counter("18446744073709551616", false).is_err());
    assert!(Record::parse(&vec![b'a'; 65537]).is_err());
}
#[test]
fn complete_snapshot_digest_and_graph() {
    let mut parent = item(11);
    let mut child = item(12);
    child.parent_item_instance_id = Some(parent.item_instance_id.clone());
    let records = snapshot(vec![parent.clone(), child.clone()]);
    assert!(assemble(&records[..2]).unwrap().is_none());
    assert_eq!(assemble(&records).unwrap().unwrap().items.len(), 2);
    assert!(
        assemble(&snapshot(vec![]))
            .unwrap()
            .unwrap()
            .items
            .is_empty()
    );
    let mut bad = records.clone();
    if let Payload::End(e) = &mut bad[2].payload {
        e.pages_sha256 = "0".repeat(64);
    }
    assert!(assemble(&bad).is_err());
    child.parent_item_instance_id = Some(ident(999));
    assert!(assemble(&snapshot(vec![parent.clone(), child.clone()])).is_err());
    child.parent_item_instance_id = Some(parent.item_instance_id.clone());
    parent.parent_item_instance_id = Some(child.item_instance_id.clone());
    assert!(assemble(&snapshot(vec![parent, child])).is_err());
    let mut bad = records.clone();
    bad[2].projection_epoch = Some("2".into());
    assert!(assemble(&bad).is_err());
    let mut bad = records.clone();
    bad[2].occurred_at = (NOW + 1).to_string();
    assert!(assemble(&bad).is_err());
    let mut misplaced = item(12);
    misplaced.root = Root::Depot;
    misplaced.equipment_slot = None;
    misplaced.town_id = Some(99);
    misplaced.depot_box = Some(1);
    assert!(assemble(&snapshot(vec![misplaced])).is_err());
    let mut dup = item(12);
    dup.placement_ordinal = "11".into();
    assert!(assemble(&snapshot(vec![item(11), dup])).is_err());
}
#[test]
fn roots_depth_and_house_fail_closed() {
    let mut rows = vec![];
    for n in 11..44 {
        let mut i = item(n);
        if n > 11 {
            i.parent_item_instance_id = Some(ident(n - 1));
        }
        rows.push(i);
    }
    assert!(assemble(&snapshot(rows)).is_err());
    let mut i = item(11);
    i.root = Root::Inbox;
    i.equipment_slot = None;
    assert!(Record::parse(&bytes(&snapshot(vec![i.clone()])[1])).is_ok());
    i.root = Root::House;
    i.house_id = Some("oteryn:content.house.example".into());
    assert!(Record::parse(&bytes(&snapshot(vec![i])[1])).is_err());
    let mut r = snapshot(vec![]).remove(0);
    if let Payload::Begin(b) = &mut r.payload {
        b.houses.push("oteryn:content.house.example".into());
    }
    assert!(Record::parse(&bytes(&r)).is_err());
}
#[test]
fn market_and_trade_validation() {
    let m = Market {
        event_id: ident(12),
        offer_id: ident(13),
        side: "SELL".into(),
        state: "FILLED".into(),
        end_state: None,
        definition_family: "ITEM".into(),
        definition_production_key: "oteryn:content.item.gold_coin".into(),
        definition_revision_ref: "rev-1".into(),
        amount: 10,
        remaining: 0,
        piece_price: "2".into(),
        fee_gold: "0".into(),
        held_credit_gold: "0".into(),
    };
    let r = record(1, Payload::Market(m.clone()));
    assert!(Record::parse(&bytes(&r)).is_ok());
    let mut m = m;
    m.held_credit_gold = "20".into();
    assert!(Record::parse(&bytes(&record(1, Payload::Market(m.clone())))).is_err());
    m.state = "CREDIT_HELD".into();
    m.end_state = Some("FILLED".into());
    assert!(Record::parse(&bytes(&record(1, Payload::Market(m)))).is_ok());
    let line = |n| Line {
        item_instance_id: ident(n),
        definition_family: "ITEM".into(),
        definition_production_key: "item.coin".into(),
        definition_revision_ref: "rev-1".into(),
        quantity: 10,
    };
    let mut t = Trade {
        occurrence_id: ident(14),
        transaction_id: ident(15),
        event_id: ident(16),
        given: vec![line(17)],
        received: vec![line(18)],
    };
    assert!(Record::parse(&bytes(&record(1, Payload::Trade(t.clone())))).is_ok());
    t.received[0].quantity = 101;
    assert!(Record::parse(&bytes(&record(1, Payload::Trade(t)))).is_err());
}

#[derive(Debug)]
struct TestEvidence {
    deny: AtomicBool,
    now: std::sync::atomic::AtomicU64,
    unpriced: AtomicBool,
    second_bank_account: Option<Uuid>,
}
impl TestEvidence {
    fn new() -> Self {
        Self {
            deny: AtomicBool::new(false),
            now: NOW.into(),
            unpriced: AtomicBool::new(false),
            second_bank_account: None,
        }
    }

    fn permits_account(&self, account: Uuid, family: &str) -> bool {
        account == actor() || (family == "BANK" && self.second_bank_account == Some(account))
    }
}
#[async_trait]
impl Evidence for TestEvidence {
    async fn authorize(&self, _: &mut PgConnection, s: &Scope, a: Access) -> Result<Proof> {
        let account = s.account_id.parse::<Uuid>().map_err(|_| Error::Denied)?;
        if self.deny.load(Ordering::SeqCst)
            || !self.permits_account(account, &s.family)
            || s.world_id != ident(2)
            || s.recovery_generation != "1"
            || (s.family != "BANK"
                && (s.character_id.as_deref() != Some(ident(3).as_str()) || s.cut != Some(cut())))
        {
            return Err(Error::Denied);
        }
        if matches!(a, Access::Read(who) if who != account) {
            return Err(Error::Denied);
        }
        Ok(Proof {
            now: self.now.load(Ordering::SeqCst),
            coverage_start: NOW,
            coverage_through: self.now.load(Ordering::SeqCst),
        })
    }
    async fn definition(&self, _: &mut PgConnection, _: &Item) -> Result<Definition> {
        Ok(Definition {
            maximum_quantity: 100,
            container: true,
            tradeable: true,
            estimated_gold: (!self.unpriced.load(Ordering::SeqCst)).then_some(10),
            price_source: Some("NPC".into()),
        })
    }
    async fn resolve(
        &self,
        _: &mut PgConnection,
        a: Uuid,
        w: Uuid,
        c: Option<Uuid>,
        family: &str,
    ) -> Result<Scope> {
        if !self.permits_account(a, family) {
            return Err(Error::Denied);
        }
        Ok(Scope {
            source_authority: "OTERYN_GAME_JOURNAL".into(),
            account_id: a.to_string(),
            world_id: w.to_string(),
            character_id: c.map(|v| v.to_string()),
            cut: c.map(|_| cut()),
            family: family.into(),
            recovery_generation: "1".into(),
        })
    }
}
struct TestDb {
    pool: PgPool,
    admin: PgPool,
    schema: String,
}
impl TestDb {
    async fn new() -> Option<Self> {
        Self::with_migrations(false).await
    }
    async fn with_migrations(all: bool) -> Option<Self> {
        let Ok(url) = std::env::var("PORTAL_TEST_DATABASE_URL") else {
            eprintln!("PostgreSQL test skipped: PORTAL_TEST_DATABASE_URL is unset");
            return None;
        };
        let admin = PgPoolOptions::new()
            .max_connections(2)
            .connect(&url)
            .await
            .unwrap();
        let schema = format!("t76_{}", Uuid::now_v7().simple());
        sqlx::query(sqlx::AssertSqlSafe(format!("CREATE SCHEMA {schema}")))
            .execute(&admin)
            .await
            .unwrap();
        let search = schema.clone();
        let pool = PgPoolOptions::new()
            .max_connections(5)
            .after_connect(move |c, _| {
                let search = search.clone();
                Box::pin(async move {
                    sqlx::query(sqlx::AssertSqlSafe(format!("SET search_path TO {search}")))
                        .execute(c)
                        .await?;
                    Ok(())
                })
            })
            .connect(&url)
            .await
            .unwrap();
        if all {
            oteryn_db::migrate(&pool).await.unwrap();
        } else {
            sqlx::raw_sql(include_str!(
                "../../../../migrations/20261105230112_t76_items.sql"
            ))
            .execute(&pool)
            .await
            .unwrap();
        }
        Some(Self {
            pool,
            admin,
            schema,
        })
    }
    fn projection(&self) -> (Projection, Arc<TestEvidence>) {
        self.projection_with(TestEvidence::new())
    }
    fn projection_with(&self, evidence: TestEvidence) -> (Projection, Arc<TestEvidence>) {
        let e = Arc::new(evidence);
        (
            Projection {
                pool: self.pool.clone(),
                flags: Flags {
                    ingest: true,
                    items: true,
                    history: true,
                    bazaar_shortcut: false,
                },
                evidence: e.clone(),
            },
            e,
        )
    }
    async fn close(self) {
        self.pool.close().await;
        oteryn_db::test_support::drop_fixture_schema(&self.admin, &self.schema)
            .await
            .unwrap();
        self.admin.close().await;
    }
}
async fn ingest(p: &Projection, r: &Record) -> Result<()> {
    p.ingest(&bytes(r), "OTERYN_GAME_JOURNAL").await
}

#[tokio::test]
async fn pg_atomic_snapshot_search_valuation_and_restart() {
    let Some(db) = TestDb::new().await else {
        return;
    };
    let (p, _) = db.projection();
    let records = snapshot(vec![item(11)]);
    ingest(&p, &records[0]).await.unwrap();
    ingest(&p, &records[1]).await.unwrap();
    assert!(matches!(
        p.inventory(actor(), world(), character(), "").await,
        Err(Error::Unavailable)
    ));
    ingest(&p, &records[2]).await.unwrap();
    let restarted = Projection {
        pool: db.pool.clone(),
        flags: p.flags,
        evidence: p.evidence.clone(),
    };
    let v = restarted
        .inventory(actor(), world(), character(), "backpack")
        .await
        .unwrap();
    assert_eq!(v.items.len(), 1);
    assert_eq!(v.estimated_total, Some(10));
    assert!(!v.items[0].bazaar_shortcut);
    assert!(
        restarted
            .inventory(actor(), world(), character(), "missing")
            .await
            .unwrap()
            .items
            .is_empty()
    );
    assert!(matches!(
        p.inventory(actor(), world(), character(), &"x".repeat(129))
            .await,
        Err(Error::Invalid)
    ));
    for lang in ["pl", "en"] {
        let html = web::render_inventory(
            p.inventory(actor(), world(), character(), "")
                .await
                .unwrap(),
            lang,
        );
        assert!(html.contains("label for=\"q\""));
        assert!(html.contains("name=\"viewport\""));
        std::fs::write(format!("/tmp/t76-{lang}.html"), html).unwrap();
    }
    db.close().await;
}
#[tokio::test]
async fn pg_owner_staff_transfer_generation_and_peer_denials() {
    let Some(db) = TestDb::new().await else {
        return;
    };
    let (p, e) = db.projection();
    for r in snapshot(vec![item(11)]) {
        ingest(&p, &r).await.unwrap();
    }
    let foreign = Uuid::parse_str(&ident(90)).unwrap();
    assert!(matches!(
        p.inventory(foreign, world(), character(), "").await,
        Err(Error::Denied)
    ));
    // Staff uses the same unprivileged actor path: no role can bypass ownership.
    assert!(matches!(
        p.history(foreign, world(), None, "BANK").await,
        Err(Error::Denied)
    ));
    e.deny.store(true, Ordering::SeqCst);
    assert!(matches!(
        p.inventory(actor(), world(), character(), "").await,
        Err(Error::Denied)
    ));
    assert!(matches!(
        ingest(&p, &snapshot(vec![])[0]).await,
        Err(Error::Denied)
    ));
    e.deny.store(false, Ordering::SeqCst);
    let mut r = bank();
    r.recovery_generation = "2".into();
    assert!(matches!(ingest(&p, &r).await, Err(Error::Denied)));
    assert!(matches!(
        p.ingest(&bytes(&bank()), "OTHER_PURPOSE").await,
        Err(Error::Denied)
    ));
    let mut old = snapshot(vec![]).remove(0);
    old.character_revision = Some("2".into());
    if let Payload::Begin(b) = &mut old.payload {
        b.character_revision = "2".into();
    }
    assert!(matches!(ingest(&p, &old).await, Err(Error::Denied)));
    db.close().await;
}
#[tokio::test]
async fn pg_exact_retry_conflict_gap_and_concurrency() {
    let Some(db) = TestDb::new().await else {
        return;
    };
    let (p, _) = db.projection();
    let r = bank();
    let (a, b) = tokio::join!(ingest(&p, &r), ingest(&p, &r));
    a.unwrap();
    b.unwrap();
    assert_eq!(
        p.history(actor(), world(), None, "BANK")
            .await
            .unwrap()
            .records
            .len(),
        1
    );
    let mut conflict = r.clone();
    if let Payload::Bank(b) = &mut conflict.payload {
        b.amount = "101".into();
        b.balance_after = "101".into();
    }
    assert!(matches!(ingest(&p, &conflict).await, Err(Error::Conflict)));
    let mut gap = r.clone();
    gap.source_revision = "3".into();
    gap.record_id = ident(103);
    assert!(matches!(ingest(&p, &gap).await, Err(Error::Conflict)));
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM pd_t76_events")
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert_eq!(count, 1);
    let cursor: String = sqlx::query_scalar("SELECT cursor::text FROM pd_t76_streams")
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert_eq!(cursor, "1");
    db.close().await;
}
#[tokio::test]
async fn pg_bad_end_rolls_back_and_empty_is_proven() {
    let Some(db) = TestDb::new().await else {
        return;
    };
    let (p, _) = db.projection();
    let rs = snapshot(vec![]);
    ingest(&p, &rs[0]).await.unwrap();
    let mut bad = rs[1].clone();
    if let Payload::End(e) = &mut bad.payload {
        e.pages_sha256 = "0".repeat(64);
    }
    assert!(matches!(ingest(&p, &bad).await, Err(Error::Conflict)));
    assert!(
        p.inventory(actor(), world(), character(), "")
            .await
            .is_err()
    );
    ingest(&p, &rs[1]).await.unwrap();
    let v = p
        .inventory(actor(), world(), character(), "")
        .await
        .unwrap();
    assert!(v.items.is_empty());
    assert_eq!(v.estimated_total, Some(0));
    db.close().await;
}
#[tokio::test]
async fn pg_retention_unpriced_and_replay_floor() {
    let Some(db) = TestDb::new().await else {
        return;
    };
    let (p, e) = db.projection();
    let rs = snapshot(vec![item(11)]);
    for r in &rs {
        ingest(&p, r).await.unwrap();
    }
    e.unpriced.store(true, Ordering::SeqCst);
    let v = p
        .inventory(actor(), world(), character(), "")
        .await
        .unwrap();
    assert_eq!(v.estimated_total, None);
    assert_eq!(v.unpriced, 1);
    e.now.store(NOW + RETENTION, Ordering::SeqCst);
    assert!(matches!(
        p.inventory(actor(), world(), character(), "").await,
        Err(Error::Unavailable)
    ));
    p.cleanup(NOW + 61 * 86400).await.unwrap();
    let bytes: Option<Vec<u8>> = sqlx::query_scalar("SELECT snapshot FROM pd_t76_streams")
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert!(bytes.is_none());
    e.now.store(NOW, Ordering::SeqCst);
    assert!(matches!(ingest(&p, &rs[0]).await, Err(Error::Conflict)));
    db.close().await;
}
#[tokio::test]
async fn pg_bank_chain_account_scope_and_default_off() {
    let Some(db) = TestDb::new().await else {
        return;
    };
    let (mut p, e) = db.projection();
    let r = bank();
    ingest(&p, &r).await.unwrap();
    let mut next = r.clone();
    next.source_revision = "2".into();
    next.record_id = ident(102);
    if let Payload::Bank(b) = &mut next.payload {
        b.event_id = ident(19);
        b.operation_occurrence_id = ident(18);
        b.entry_id = ident(20);
        b.previous_entry_id = Some(ident(999));
        b.balance_before = "100".into();
        b.balance_after = "200".into();
    }
    assert!(matches!(ingest(&p, &next).await, Err(Error::Conflict)));
    if let Payload::Bank(b) = &mut next.payload {
        b.previous_entry_id = Some(ident(10));
    }
    ingest(&p, &next).await.unwrap();
    assert_eq!(
        p.history(actor(), world(), None, "BANK")
            .await
            .unwrap()
            .records
            .len(),
        2
    );
    assert!(matches!(
        p.history(actor(), world(), Some(character()), "BANK").await,
        Err(Error::Invalid)
    ));
    assert!(matches!(
        p.history(actor(), world(), None, "MARKET").await,
        Err(Error::Invalid)
    ));
    // Character ownership becoming unavailable does not rebind an account bank stream.
    let history = p.history(actor(), world(), None, "BANK").await.unwrap();
    assert_eq!(history.coverage_start, NOW);
    e.now.store(NOW + RETENTION, Ordering::SeqCst);
    assert!(
        p.history(actor(), world(), None, "BANK")
            .await
            .unwrap()
            .records
            .is_empty()
    );
    p.flags = Flags::default();
    assert!(matches!(ingest(&p, &r).await, Err(Error::Unavailable)));
    assert!(matches!(
        p.inventory(actor(), world(), character(), "").await,
        Err(Error::Unavailable)
    ));
    assert!(matches!(
        p.history(actor(), world(), None, "BANK").await,
        Err(Error::Unavailable)
    ));
    db.close().await;
}

#[tokio::test]
async fn pg_location_filters_keep_snapshot_estimate() {
    let Some(db) = TestDb::new().await else {
        return;
    };
    let (p, _) = db.projection();
    let equipment = item(11);
    let mut depot = item(12);
    depot.root = Root::Depot;
    depot.equipment_slot = None;
    depot.town_id = Some(10);
    depot.depot_box = Some(2);
    let mut inbox = item(13);
    inbox.root = Root::Inbox;
    inbox.equipment_slot = None;
    for record in snapshot(vec![equipment, depot, inbox]) {
        ingest(&p, &record).await.unwrap();
    }
    let all = p
        .inventory(actor(), world(), character(), "BACKPACK")
        .await
        .unwrap();
    assert_eq!(all.items.len(), 3);
    assert_eq!(all.estimated_total, Some(30));
    let depot = p
        .inventory_at(actor(), world(), character(), "backpack", Location::Depot)
        .await
        .unwrap();
    assert_eq!(depot.items.len(), 1);
    assert_eq!(depot.items[0].item.town_id, Some(10));
    assert_eq!(depot.items[0].item.depot_box, Some(2));
    assert_eq!(depot.estimated_total, all.estimated_total);
    db.close().await;
}

#[tokio::test]
async fn pg_bank_history_pages_follow_committed_entries() {
    let Some(db) = TestDb::new().await else {
        return;
    };
    let second = Uuid::parse_str(&ident(300)).unwrap();
    let mut evidence = TestEvidence::new();
    evidence.second_bank_account = Some(second);
    let (p, evidence) = db.projection_with(evidence);
    let mut previous = None;
    for n in 1..=51 {
        let mut r = bank();
        r.record_id = ident(100 + n);
        r.source_revision = n.to_string();
        let Payload::Bank(entry) = &mut r.payload else {
            panic!("expected bank entry");
        };
        entry.operation_occurrence_id = ident(300 + n);
        entry.event_id = ident(400 + n);
        entry.entry_id = ident(500 + n);
        entry.previous_entry_id = previous.replace(entry.entry_id.clone());
        entry.amount = "1".into();
        entry.balance_before = (n - 1).to_string();
        entry.balance_after = n.to_string();
        ingest(&p, &r).await.unwrap();
    }
    let page = p
        .history_page(actor(), world(), None, "BANK", None)
        .await
        .unwrap();
    assert_eq!(page.records.len(), 50);
    let cursor = page.next_cursor.as_deref().unwrap();
    assert_eq!(cursor, format!("{}.{NOW}", ident(150)));
    evidence.now.store(NOW + 1, Ordering::SeqCst);
    let next = p
        .history_page(actor(), world(), None, "BANK", Some(cursor))
        .await
        .unwrap();
    assert_eq!(next.records.len(), 1);
    assert_eq!(next.through, page.through);
    assert!(next.next_cursor.is_none());
    assert!(matches!(&next.records[0].payload, Payload::Bank(b) if b.balance_after == "51"));
    assert!(matches!(
        p.history_page(second, world(), None, "BANK", Some(cursor))
            .await,
        Err(Error::Invalid)
    ));
    db.close().await;
}

#[tokio::test]
async fn pg_browser_owner_foreign_and_unknown_evidence() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    use axum::{
        Extension, Router,
        body::Body,
        extract::{ConnectInfo, State},
        http::{Request, StatusCode},
        middleware,
        routing::get,
    };
    use http_body_util::BodyExt;
    use oteryn_web::session::{BrowserSession, SessionLayer};
    use tower::ServiceExt;
    async fn login(
        Extension(session): Extension<BrowserSession>,
        State(who): State<Uuid>,
    ) -> StatusCode {
        oteryn_web::session::rotate(&session, oteryn_web::session::PrivilegeChange::Login(who))
            .await
            .unwrap();
        StatusCode::OK
    }
    async fn cookie(pool: PgPool, who: Uuid) -> String {
        let login = Router::new()
            .route("/login", get(login))
            .route_layer(middleware::from_fn_with_state(
                SessionLayer::new(pool),
                oteryn_web::session::middleware,
            ))
            .with_state(who);
        let r = login
            .oneshot(Request::get("/login").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::OK);
        r.headers()["set-cookie"]
            .to_str()
            .unwrap()
            .split(';')
            .next()
            .unwrap()
            .to_string()
    }
    let Some(db) = TestDb::new().await else {
        return;
    };
    let second = Uuid::parse_str(&ident(99)).unwrap();
    let (p, e) = db.projection_with(TestEvidence {
        second_bank_account: Some(second),
        ..TestEvidence::new()
    });
    // Keep the world catalogue unavailable while installing the real browser
    // session schema and rotation history for the owner and foreign requests.
    for migration in [
        include_str!("../../../../migrations/20261105155256_t03_accounts.sql"),
        include_str!("../../../../migrations/20261105144852_t02_web_sessions.sql"),
        include_str!("../../../../migrations/20261105220221_t08_sessions.sql"),
        include_str!("../../../../migrations/20261105160300_t04a_rate_limits.sql"),
        include_str!("../../../../migrations/20261202103000_rate_limit_observed_threshold.sql"),
        include_str!("../../../../migrations/20261202160011_web_session_cookie_history.sql"),
    ] {
        sqlx::raw_sql(migration).execute(&db.pool).await.unwrap();
    }
    for account in [actor(), second] {
        sqlx::query("INSERT INTO accounts(id,email,password_hash,status,email_verified_at,locale) VALUES($1,$1::text||'@example.invalid','test','active',clock_timestamp(),'en')")
            .bind(account).execute(&db.pool).await.unwrap();
    }
    let priced = Item {
        definition_family: "Item".into(),
        definition_production_key: "ruby".into(),
        quantity: 3,
        ..item(62)
    };
    for r in snapshot((11..62).map(item).chain([priced]).collect()) {
        ingest(&p, &r).await.unwrap();
    }
    let mut bank_entry = bank();
    bank_entry.record_id = ident(209);
    if let Payload::Bank(entry) = &mut bank_entry.payload {
        entry.amount = "73199".into();
        entry.balance_after = "73199".into();
    }
    ingest(&p, &bank_entry).await.unwrap();
    bank_entry.account_id = second.to_string();
    bank_entry.record_id = ident(219);
    if let Payload::Bank(entry) = &mut bank_entry.payload {
        entry.operation_occurrence_id = ident(220);
        entry.event_id = ident(221);
        entry.entry_id = ident(222);
        entry.amount = "84627".into();
        entry.balance_after = "84627".into();
    }
    ingest(&p, &bank_entry).await.unwrap();
    for record in market_and_trade() {
        ingest(&p, &record).await.unwrap();
    }
    let uri = format!("/en/panel/items/{}/{}", world(), character());
    let app = web::router(p).layer(Extension(ConnectInfo(
        "192.0.2.10:40000".parse::<std::net::SocketAddr>().unwrap(),
    )));
    let owner = cookie(db.pool.clone(), actor()).await;
    let foreign = cookie(db.pool.clone(), second).await;
    let index = app
        .clone()
        .oneshot(
            Request::get("/en/account/journal/items")
                .header("cookie", &owner)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(index.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(index.headers()["cache-control"], "private, no-store");

    let request = |cookie: &str| {
        Request::get(&uri)
            .header("cookie", cookie)
            .body(Body::empty())
            .unwrap()
    };
    let r = app.clone().oneshot(request(&owner)).await.unwrap();
    assert_eq!(r.status(), StatusCode::OK);
    assert_eq!(r.headers()["cache-control"], "private, no-store");
    let body = r.into_body().collect().await.unwrap().to_bytes();
    assert!(
        std::str::from_utf8(&body)
            .unwrap()
            .contains("Items at logout")
    );
    let r = app.clone().oneshot(request(&foreign)).await.unwrap();
    assert_eq!(r.status(), StatusCode::NOT_FOUND);
    let body = r.into_body().collect().await.unwrap().to_bytes();
    assert!(!std::str::from_utf8(&body).unwrap().contains("backpack"));
    let r = app.clone().oneshot(request("")).await.unwrap();
    assert_eq!(r.status(), StatusCode::UNAUTHORIZED);
    let prices = "loot%20ruby%3D23";
    for (page, other, cookie, status) in [
        (1, 2, &owner, StatusCode::OK),
        (2, 1, &owner, StatusCode::OK),
        (2, 1, &foreign, StatusCode::NOT_FOUND),
    ] {
        let response = app
            .clone()
            .oneshot(
                Request::get(format!(
                    "{uri}?location=equipment&prices={prices}&page={page}"
                ))
                .header("cookie", cookie)
                .body(Body::empty())
                .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), status);
        let body = response.into_body().collect().await.unwrap().to_bytes();
        let html = std::str::from_utf8(&body).unwrap();
        if status == StatusCode::OK {
            assert!(html.contains("<dt>Estimated assets in game gold</dt><dd>579</dd>"));
            assert!(html.contains(&format!(
                "href=\"?q=&amp;location=equipment&amp;prices={prices}&amp;page={other}\""
            )));
            if page == 2 {
                assert!(html.contains("<h2>ruby</h2>"));
                assert!(html.contains("<dt>Estimated assets in game gold</dt><dd>69</dd>"));
                assert!(html.contains("<dd>Player-entered price</dd>"));
            }
        } else {
            assert!(!html.contains("ruby"));
            assert!(!html.contains("Player-entered price"));
        }
    }
    let snapshot = || async {
        sqlx::query_scalar::<_, serde_json::Value>(
            "SELECT jsonb_build_object(
                'streams',(SELECT jsonb_agg(s ORDER BY s.stream_key) FROM pd_t76_streams s),
                'records',(SELECT jsonb_agg(r ORDER BY r.stream_key,r.source_revision) FROM pd_t76_records r),
                'events',(SELECT jsonb_agg(e ORDER BY e.stream_key,e.event_id) FROM pd_t76_events e)
            )",
        )
        .fetch_one(&db.pool)
        .await
        .unwrap()
    };
    let before = snapshot().await;
    for (suffix, expected) in [
        ("?location=equipment&q=BACKPACK", StatusCode::OK),
        ("?location=inbox&q=backpack", StatusCode::OK),
        ("?location=house", StatusCode::SERVICE_UNAVAILABLE),
        ("?location=bank", StatusCode::BAD_REQUEST),
        ("?location=equipment&q=BACKPACK&page=2", StatusCode::OK),
        ("?page=0", StatusCode::BAD_REQUEST),
    ] {
        let response = app
            .clone()
            .oneshot(
                Request::get(format!("{uri}{suffix}"))
                    .header("cookie", &owner)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), expected, "{suffix}");
        let body = response.into_body().collect().await.unwrap().to_bytes();
        let html = std::str::from_utf8(&body).unwrap();
        if suffix.starts_with("?location=inbox") {
            assert!(html.contains("No matching items"));
        }
        if suffix == "?location=equipment&q=BACKPACK" {
            assert!(
                html.contains("href=\"?q=BACKPACK&amp;location=equipment&amp;prices=&amp;page=2\"")
            );
            assert!(!html.contains("<option value=\"house\""));
        }
        if suffix.ends_with("page=2") {
            assert_eq!(html.matches("oteryn:content.item.backpack").count(), 1);
            assert!(
                html.contains("href=\"?q=BACKPACK&amp;location=equipment&amp;prices=&amp;page=1\"")
            );
        }
    }
    for lang in ["en", "pl"] {
        for (path, private) in [
            (
                format!("/{lang}/panel/items/{}/{}", world(), character()),
                "backpack",
            ),
            (
                format!("/{lang}/panel/history/{}/market/{}", world(), character()),
                "item.coin",
            ),
            (
                format!("/{lang}/panel/history/{}/trades/{}", world(), character()),
                "item.coin",
            ),
        ] {
            for (cookie, expected) in [(&owner, StatusCode::OK), (&foreign, StatusCode::NOT_FOUND)]
            {
                let response = app
                    .clone()
                    .oneshot(
                        Request::get(&path)
                            .header("cookie", cookie)
                            .body(Body::empty())
                            .unwrap(),
                    )
                    .await
                    .unwrap();
                assert_eq!(response.status(), expected, "{path}");
                assert_eq!(response.headers()["cache-control"], "private, no-store");
                let body = response.into_body().collect().await.unwrap().to_bytes();
                assert_eq!(
                    std::str::from_utf8(&body).unwrap().contains(private),
                    expected == StatusCode::OK,
                    "{path}",
                );
                assert_eq!(snapshot().await, before, "{path}");
            }
        }
        let path = format!("/{lang}/panel/history/{}/bank", world());
        let response = app
            .clone()
            .oneshot(
                Request::get(format!("{path}?cursor=invalid"))
                    .header("cookie", &owner)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        for (cookie, own, other) in [(&owner, "73199", "84627"), (&foreign, "84627", "73199")] {
            let response = app
                .clone()
                .oneshot(
                    Request::get(&path)
                        .header("cookie", cookie)
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK, "{path}");
            assert_eq!(response.headers()["cache-control"], "private, no-store");
            let body = response.into_body().collect().await.unwrap().to_bytes();
            let html = std::str::from_utf8(&body).unwrap();
            assert!(html.contains(own), "{path} omitted the actor's entry");
            assert!(
                !html.contains(other),
                "{path} exposed the other account's entry"
            );
            assert_eq!(snapshot().await, before, "{path}");
        }
    }
    e.deny.store(true, Ordering::SeqCst);
    let r = app.clone().oneshot(request(&owner)).await.unwrap();
    assert_eq!(r.status(), StatusCode::NOT_FOUND);
    assert_eq!(r.headers()["cache-control"], "private, no-store");
    let policy = oteryn_web::ratelimit::NamedPolicy::PublicGameData;
    oteryn_db::test_support::wait_for_rate_window(&db.pool, policy.window_seconds(), 50)
        .await
        .unwrap();
    for _ in 0..=policy.limit() {
        let r = app.clone().oneshot(request(&owner)).await.unwrap();
        if r.status() == StatusCode::TOO_MANY_REQUESTS {
            assert!(r.headers().contains_key("retry-after"));
            assert_eq!(r.headers()["cache-control"], "private, no-store");
            db.close().await;
            return;
        }
        assert_eq!(r.status(), StatusCode::NOT_FOUND);
    }
    panic!("journal request budget was not enforced");
}

#[tokio::test]
async fn pg_erasure_fences_character_and_preserves_account_bank() {
    let Some(db) = TestDb::new().await else {
        return;
    };
    let (p, _) = db.projection();
    for r in snapshot(vec![item(11)]) {
        ingest(&p, &r).await.unwrap();
    }
    let mut bank = bank();
    bank.record_id = ident(150);
    ingest(&p, &bank).await.unwrap();
    for record in market_and_trade() {
        ingest(&p, &record).await.unwrap();
    }
    for family in ["MARKET", "PLAYER_TRADE"] {
        let history = p
            .history_page(actor(), world(), Some(character()), family, None)
            .await
            .unwrap();
        assert_eq!(history.records.len(), 1);
    }
    p.erase(actor(), Some(character())).await.unwrap();
    for family in ["MARKET", "PLAYER_TRADE"] {
        assert!(matches!(
            p.history_page(actor(), world(), Some(character()), family, None)
                .await,
            Err(Error::Unavailable)
        ));
    }
    assert!(matches!(
        p.inventory(actor(), world(), character(), "").await,
        Err(Error::Unavailable)
    ));
    assert_eq!(
        p.history(actor(), world(), None, "BANK")
            .await
            .unwrap()
            .records
            .len(),
        1
    );
    assert!(matches!(
        ingest(&p, &snapshot(vec![item(11)])[0]).await,
        Err(Error::Conflict)
    ));
    p.erase(actor(), None).await.unwrap();
    assert!(matches!(
        p.history(actor(), world(), None, "BANK").await,
        Err(Error::Unavailable)
    ));
    let remaining: i64 =
        sqlx::query_scalar("SELECT count(*) FROM pd_t76_records WHERE canonical_bytes IS NOT NULL")
            .fetch_one(&db.pool)
            .await
            .unwrap();
    assert_eq!(remaining, 0);
    db.close().await;
}

#[tokio::test]
async fn pg_multiple_pages_market_and_trade_are_not_wealth() {
    let Some(db) = TestDb::new().await else {
        return;
    };
    let (p, _) = db.projection();
    for r in snapshot((11..44).map(item).collect()) {
        ingest(&p, &r).await.unwrap();
    }
    let [market, trade] = market_and_trade();
    ingest(&p, &market).await.unwrap();
    ingest(&p, &market).await.unwrap();
    ingest(&p, &trade).await.unwrap();
    assert_eq!(
        p.history(actor(), world(), Some(character()), "MARKET")
            .await
            .unwrap()
            .records
            .len(),
        1
    );
    assert_eq!(
        p.history(actor(), world(), Some(character()), "PLAYER_TRADE")
            .await
            .unwrap()
            .records
            .len(),
        1
    );
    assert_eq!(
        p.inventory(actor(), world(), character(), "")
            .await
            .unwrap()
            .estimated_total,
        Some(330)
    );
    assert_eq!(
        p.inventory(actor(), world(), character(), "")
            .await
            .unwrap()
            .items
            .len(),
        33
    );
    db.close().await;
}

#[tokio::test]
async fn pg_expired_exact_replay_preserves_outcome_without_payload() {
    let started = std::time::Instant::now();
    let Some(db) = TestDb::new().await else {
        return;
    };
    let (p, e) = db.projection();
    let r = bank();
    ingest(&p, &r).await.unwrap();
    e.now.store(NOW + RETENTION + 1, Ordering::SeqCst);
    p.cleanup(NOW + RETENTION + 1).await.unwrap();
    ingest(&p, &r).await.expect("retained exact replay");
    let retained: i64 =
        sqlx::query_scalar("SELECT count(*) FROM pd_t76_records WHERE canonical_bytes IS NOT NULL")
            .fetch_one(&db.pool)
            .await
            .unwrap();
    assert_eq!(retained, 0);
    db.close().await;
    eprintln!(
        "PG pg_expired_exact_replay_preserves_outcome_without_payload {:?}",
        started.elapsed()
    );
}

#[tokio::test]
async fn pg_production_retention_erases_item_snapshots_and_event_payloads() {
    use oteryn_db::outbox::Cleanup;
    let started = std::time::Instant::now();
    let Some(db) = TestDb::with_migrations(true).await else {
        return;
    };
    let (p, _) = db.projection();
    for r in snapshot(vec![item(11)]) {
        ingest(&p, &r).await.unwrap();
    }
    let mut ledger = bank();
    ledger.record_id = ident(9999);
    ingest(&p, &ledger).await.unwrap();
    sqlx::query("UPDATE pd_t76_streams SET snapshot_at=0 WHERE snapshot IS NOT NULL")
        .execute(&db.pool)
        .await
        .unwrap();
    sqlx::query("UPDATE pd_t76_records SET occurred_at=extract(epoch FROM clock_timestamp())::bigint-31*86400")
        .execute(&db.pool)
        .await
        .unwrap();
    sqlx::query("UPDATE pd_t76_events SET occurred_at=extract(epoch FROM clock_timestamp())::bigint-31*86400")
        .execute(&db.pool)
        .await
        .unwrap();
    crate::retention::Retention(db.pool.clone())
        .clean()
        .await
        .unwrap();
    let counts: (i64,i64,i64) = sqlx::query_as("SELECT (SELECT count(*) FROM pd_t76_streams WHERE snapshot IS NOT NULL),(SELECT count(*) FROM pd_t76_records WHERE canonical_bytes IS NOT NULL),(SELECT count(*) FROM pd_t76_events WHERE canonical_bytes IS NOT NULL)").fetch_one(&db.pool).await.unwrap();
    assert_eq!(counts, (0, 0, 0));
    let hashes: i64 =
        sqlx::query_scalar("SELECT count(*) FROM pd_t76_records WHERE digest IS NOT NULL")
            .fetch_one(&db.pool)
            .await
            .unwrap();
    assert_eq!(hashes, 4);
    db.close().await;
    eprintln!(
        "PG pg_production_retention_erases_item_snapshots_and_event_payloads {:?}",
        started.elapsed()
    );
}

#[tokio::test]
async fn postgres_pd2_01_production_lifecycle_dispatches_item_erasure() {
    let started = std::time::Instant::now();
    let Some(db) = TestDb::with_migrations(true).await else {
        return;
    };
    let (p, e) = db.projection();
    let inventory = snapshot(vec![item(11)]);
    for r in &inventory {
        ingest(&p, r).await.unwrap();
    }
    let mut ledger = bank();
    ledger.record_id = ident(9999);
    ingest(&p, &ledger).await.unwrap();
    // Retention runs on the database clock, so the account ledger must stay
    // inside its real window while the character rows below age out.
    let now: i64 = sqlx::query_scalar("UPDATE pd_t76_records r SET occurred_at=extract(epoch FROM clock_timestamp())::bigint FROM pd_t76_streams s WHERE r.stream_key=s.stream_key AND s.character_id IS NULL RETURNING r.occurred_at").fetch_one(&db.pool).await.unwrap();
    e.now.store(u64::try_from(now).unwrap(), Ordering::SeqCst);
    sqlx::query("INSERT INTO pd_erasure_jobs(account_id,character_id) VALUES($1,$2)")
        .bind(ident(1))
        .bind(ident(3))
        .execute(&db.pool)
        .await
        .unwrap();
    sqlx::query("UPDATE pd_t76_records r SET occurred_at=extract(epoch FROM clock_timestamp())::bigint-62*86400 FROM pd_t76_streams s WHERE r.stream_key=s.stream_key AND s.character_id IS NOT NULL").execute(&db.pool).await.unwrap();
    crate::retention::Retention(db.pool.clone())
        .expire_batch()
        .await
        .unwrap();
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM pd_t76_records r JOIN pd_t76_streams s USING(stream_key) WHERE s.character_id IS NOT NULL AND (r.canonical_bytes IS NOT NULL OR r.occurred_at<>0)").fetch_one(&db.pool).await.unwrap();
    assert_eq!(count, 0);
    let hashes: i64 = sqlx::query_scalar("SELECT count(*) FROM pd_t76_records r JOIN pd_t76_streams s USING(stream_key) WHERE s.character_id IS NOT NULL").fetch_one(&db.pool).await.unwrap();
    assert_eq!(hashes, 3, "deletion replay hashes survive 120 days");

    assert!(matches!(
        ingest(&p, &inventory[0]).await,
        Err(Error::Conflict)
    ));
    assert_eq!(
        p.history(actor(), world(), None, "BANK")
            .await
            .unwrap()
            .records
            .len(),
        1
    );
    sqlx::query("INSERT INTO pd_erasure_jobs(account_id) VALUES($1)")
        .bind(ident(1))
        .execute(&db.pool)
        .await
        .unwrap();
    crate::retention::Retention(db.pool.clone())
        .expire_batch()
        .await
        .unwrap();
    assert!(matches!(
        p.history(actor(), world(), None, "BANK").await,
        Err(Error::Unavailable)
    ));
    db.close().await;
    eprintln!(
        "postgres_pd2_01_production_lifecycle_dispatches_item_erasure duration={:?}",
        started.elapsed()
    );
}

#[tokio::test]
async fn postgres_pd2_03_production_item_metadata_cleanup_advances_floor() {
    let started = std::time::Instant::now();
    let Some(db) = TestDb::with_migrations(true).await else {
        return;
    };
    let (p, _) = db.projection();
    let ledger = bank();
    ingest(&p, &ledger).await.unwrap();
    sqlx::query("UPDATE pd_t76_records SET occurred_at=extract(epoch FROM clock_timestamp())::bigint-62*86400").execute(&db.pool).await.unwrap();
    sqlx::query("UPDATE pd_t76_events SET occurred_at=extract(epoch FROM clock_timestamp())::bigint-62*86400").execute(&db.pool).await.unwrap();
    crate::retention::Retention(db.pool.clone())
        .expire_batch()
        .await
        .unwrap();
    let state:(i64,i64,String)=sqlx::query_as("SELECT (SELECT count(*) FROM pd_t76_records),(SELECT count(*) FROM pd_t76_events),retention_floor::text FROM pd_t76_streams").fetch_one(&db.pool).await.unwrap();
    assert_eq!(state, (0, 0, "1".into()));
    assert!(matches!(ingest(&p, &ledger).await, Err(Error::Conflict)));
    db.close().await;
    eprintln!(
        "postgres_pd2_03_production_item_metadata_cleanup_advances_floor duration={:?}",
        started.elapsed()
    );
}

#[test]
fn qualified_price_inventory_marks_missing_rows() {
    let html = web::render_inventory(
        Inventory {
            at_logout: 1_800_000_000,
            snapshot_id: ident(4),
            depots: Vec::new(),
            items: vec![
                ValuedItem {
                    item: item(11),
                    container: None,
                    estimate: Some(30),
                    price_source: Some("Player-entered price".into()),
                    bazaar_shortcut: false,
                },
                ValuedItem {
                    item: item(12),
                    container: None,
                    estimate: None,
                    price_source: None,
                    bazaar_shortcut: false,
                },
            ],
            estimated_total: None,
            unpriced: 1,
            snapshot_empty: false,
        },
        "en",
    );
    assert!(html.contains("<dd>30</dd>"));
    assert!(html.contains("<dd>Player-entered price</dd>"));
    assert!(html.contains("<dd>Missing price</dd>"));
    assert!(html.contains("<dd>Unavailable</dd>"));
}
