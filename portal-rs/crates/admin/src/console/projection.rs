//! Allowlisted presentation of the pinned ADM-01 OperationResult union.
use super::{
    Field, FieldLabel as L, FieldValue, Operation, Record, RecordName,
    access::{Error, Policy},
    audit::{GameCursor, LedgerRow, LedgerTarget},
    players,
};
use serde_json::Value;
use uuid::Uuid;
fn bad() -> Error {
    Error::Unavailable
}
fn text(v: &Value, key: &str) -> Result<String, Error> {
    v.get(key)
        .and_then(Value::as_str)
        .filter(|s| s.len() <= 512 && !s.chars().any(char::is_control))
        .map(str::to_owned)
        .ok_or_else(bad)
}
fn optional(v: &Value, key: &str) -> Option<String> {
    v.get(key).and_then(Value::as_str).map(str::to_owned)
}
fn array<'a>(v: &'a Value, key: &str) -> Result<&'a Vec<Value>, Error> {
    v.get(key).and_then(Value::as_array).ok_or_else(bad)
}
fn number(v: &Value, key: &str) -> Result<String, Error> {
    v.get(key)
        .filter(|n| n.is_number())
        .map(Value::to_string)
        .ok_or_else(bad)
}
fn boolean(v: &Value, key: &str) -> Result<bool, Error> {
    v.get(key).and_then(Value::as_bool).ok_or_else(bad)
}
fn list(v: &Value, key: &str) -> Result<String, Error> {
    array(v, key)?
        .iter()
        .map(|v| v.as_str().ok_or_else(bad))
        .collect::<Result<Vec<_>, _>>()
        .map(|v| v.join(", "))
}
fn field(label: L, value: String) -> Field {
    Field {
        label,
        value: FieldValue::Text(value),
    }
}
fn flag(label: L, value: bool, yes: &'static str, no: &'static str) -> Field {
    Field {
        label,
        value: FieldValue::Label(if value { yes } else { no }),
    }
}
fn world(v: &Value) -> Result<Record, Error> {
    Ok(Record {
        name: RecordName::Text(format!("{} · {}", text(v, "world_id")?, text(v, "name")?)),
        fields: vec![
            field(L::State, text(v, "state")?),
            field(L::MapRevision, text(v, "map_revision")?),
            field(L::ContentRevision, text(v, "content_revision")?),
            field(L::RulesetRevision, text(v, "ruleset_revision")?),
            field(L::PolicyRevision, text(v, "policy_revision")?),
            field(L::Channels, list(v, "channels")?),
        ],
    })
}
fn node(v: &Value) -> Result<Record, Error> {
    Ok(Record {
        name: RecordName::Text(text(v, "node_id")?),
        fields: vec![
            flag(
                L::Health,
                boolean(v, "ready")?,
                "node-ready",
                "node-not-ready",
            ),
            field(L::Build, text(v, "build")?),
            field(L::Cpu, number(v, "cpu_percent")?),
            field(L::Memory, text(v, "memory_bytes")?),
            field(L::Assignment, list(v, "worlds")?),
        ],
    })
}
pub(super) fn partial(operation: Operation, value: &Value) -> bool {
    (operation == Operation::Overview && value["db_available"].as_bool() == Some(false))
        || value
            .get("next_cursor")
            .is_some_and(|cursor| !cursor.is_null())
}

pub(super) fn records(operation: Operation, v: &Value) -> Result<Vec<Record>, Error> {
    match operation {
        Operation::Agents => array(v, "agents")?
            .iter()
            .map(|agent| {
                Ok(Record {
                    name: RecordName::Text(text(agent, "agent_id")?),
                    fields: vec![
                        field(L::Build, text(agent, "build")?),
                        field(L::CatalogDigest, text(agent, "catalog_digest")?),
                        field(L::LastHeartbeat, text(agent, "last_heartbeat")?),
                        flag(L::Connected, boolean(agent, "connected")?, "yes", "no"),
                    ],
                })
            })
            .collect(),
        Operation::AnalyticsCatalog => array(v, "metrics")?
            .iter()
            .map(|metric| {
                let mut fields = vec![field(L::MetricRevision, text(metric, "metric_revision")?)];
                if let Some(watermark) = optional(metric, "watermark") {
                    fields.push(field(L::Watermark, watermark));
                }
                Ok(Record {
                    name: RecordName::Text(text(metric, "query_id")?),
                    fields,
                })
            })
            .collect(),
        Operation::Worlds => array(v, "worlds")?.iter().map(world).collect(),
        Operation::World => Ok(vec![world(v)?]),
        Operation::Nodes => array(v, "nodes")?.iter().map(node).collect(),
        Operation::Node => Ok(vec![node(v)?]),
        Operation::Overview => Ok(vec![Record {
            name: RecordName::Label("record-overview"),
            fields: vec![
                field(L::Players, number(v, "players_online")?),
                flag(
                    L::Health,
                    boolean(v, "db_available")?,
                    "available",
                    "unavailable",
                ),
                field(L::Alerts, array(v, "alerts")?.len().to_string()),
            ],
        }]),
        Operation::Database => {
            let connections = array(v, "connections")?
                .iter()
                .map(|r| {
                    Ok(format!(
                        "{}: {}",
                        text(r, "role")?,
                        number(r, "connections")?
                    ))
                })
                .collect::<Result<Vec<_>, Error>>()?
                .join(", ");
            let mut fields = vec![
                field(L::Connections, connections),
                field(L::Locks, number(v, "locks_waiting")?),
                field(L::CacheHit, number(v, "cache_hit_ratio")?),
            ];
            for (key, label) in [
                ("oldest_transaction_seconds", L::OldestTransaction),
                ("replication_lag_seconds", L::Lag),
                ("bloat_estimate_bytes", L::Bloat),
            ] {
                if let Some(value) = v.get(key) {
                    if value.is_null() {
                        fields.push(Field {
                            label,
                            value: FieldValue::Label("unavailable"),
                        });
                        continue;
                    }
                    let value = if let Some(text) = value.as_str() {
                        text.to_owned()
                    } else if value.is_number() {
                        value.to_string()
                    } else {
                        return Err(Error::Unavailable);
                    };
                    fields.push(field(label, value));
                }
            }
            Ok(vec![Record {
                name: RecordName::Label("database"),
                fields,
            }])
        }
        Operation::Migrations => array(v, "migrations")?
            .iter()
            .map(|m| {
                Ok(Record {
                    name: RecordName::Text(text(m, "version")?),
                    fields: vec![
                        flag(L::Applied, boolean(m, "applied")?, "yes", "no"),
                        flag(L::Drift, boolean(m, "checksum_drift")?, "yes", "no"),
                    ],
                })
            })
            .collect(),
    }
}
fn character(v: &Value, dossier: bool) -> Result<players::Character, Error> {
    let details = if dossier {
        let skills = array(v, "skills")?
            .iter()
            .map(|s| {
                Ok((
                    text(s, "name")?,
                    s.get("level")
                        .and_then(Value::as_u64)
                        .and_then(|n| u32::try_from(n).ok())
                        .ok_or_else(bad)?,
                ))
            })
            .collect::<Result<Vec<_>, Error>>()?;
        let position = v.get("position").ok_or_else(bad)?;
        Some(players::Dossier {
            vocation: text(v, "vocation")?,
            skills,
            position: format!(
                "{}, {}, {}",
                number(position, "x")?,
                number(position, "y")?,
                number(position, "z")?
            ),
            online: boolean(v, "online")?,
            premium: boolean(v, "premium")?,
            guild: optional(v, "guild"),
            house: optional(v, "house"),
            bank_balance: text(v, "bank_balance")?,
            last_login_times: array(v, "last_logins")?
                .iter()
                .map(|v| v.as_str().map(str::to_owned).ok_or_else(bad))
                .collect::<Result<_, _>>()?,
        })
    } else {
        None
    };
    Ok(players::Character {
        id: text(v, "character_id")?,
        name: text(v, "name")?,
        world: text(v, "world_id")?,
        level: v
            .get("level")
            .and_then(Value::as_u64)
            .and_then(|n| u32::try_from(n).ok())
            .ok_or_else(bad)?,
        dossier: details,
    })
}
fn sanction_account(v: &Value) -> Result<Option<oteryn_characters::lcfa::AccountId>, Error> {
    use oteryn_characters::lcfa::AccountId;
    let mut account = None;
    for row in array(v, "sanctions")? {
        match row.get("account_ref") {
            None | Some(Value::Null)
                if row.get("character_id").and_then(Value::as_str).is_some() => {}
            Some(Value::String(reference)) => {
                let id = AccountId::parse(reference).map_err(|_| bad())?;
                if account.replace(id).is_some_and(|previous| previous != id) {
                    return Err(bad());
                }
            }
            _ => return Err(bad()),
        }
    }
    Ok(account)
}

pub(super) async fn verify_sanction_account(
    projection: &oteryn_characters::lcfa::Projection,
    character: &str,
    completed_at: &str,
    value: &Value,
) -> Result<(), Error> {
    use oteryn_characters::lcfa::CharacterId;
    let Some(account) = sanction_account(value).map_err(|_| Error::SanctionsUnavailable)? else {
        return Ok(());
    };
    let character = CharacterId::parse(character).map_err(|_| Error::SanctionsUnavailable)?;
    let completed =
        time::OffsetDateTime::parse(completed_at, &time::format_description::well_known::Rfc3339)
            .map_err(|_| Error::SanctionsUnavailable)?;
    let completed_at = completed.unix_timestamp() + i64::from(completed.nanosecond() != 0);
    let owner = projection
        .staff_character_owner(character, completed_at)
        .await
        .map_err(|_| Error::SanctionsUnavailable)?;
    if owner != Some(account) {
        return Err(Error::SanctionsUnavailable);
    }
    Ok(())
}

pub(super) fn snapshot(
    operation: &str,
    request_id: Uuid,
    observed_at: String,
    target_character: Option<&str>,
    v: &Value,
) -> Result<players::Snapshot, Error> {
    let mut snapshot = players::Snapshot {
        request_id,
        observed_at,
        characters: None,
        inventory: None,
        stash_balances: vec![],
        sanctions: None,
        has_next_page: matches!(
            operation,
            "player.search" | "player.inventory.get" | "sanction.list"
        ) && v.get("next_cursor").is_some_and(Value::is_string),
    };
    match operation {
        "player.search" => {
            snapshot.characters = Some(
                array(v, "players")?
                    .iter()
                    .map(|c| character(c, false))
                    .collect::<Result<_, _>>()?,
            )
        }
        "player.character.get" => {
            let dossier = character(v, true)?;
            if target_character != Some(dossier.id.as_str()) {
                return Err(bad());
            }
            snapshot.characters = Some(vec![dossier]);
        }
        "player.inventory.get" => {
            snapshot.inventory = Some(
                array(v, "items")?
                    .iter()
                    .map(|i| {
                        Ok(players::Item {
                            instance_id: text(i, "instance_id")?,
                            type_id: number(i, "type_id")?,
                            location: text(i, "location")?,
                            count: text(i, "count")?,
                        })
                    })
                    .collect::<Result<_, Error>>()?,
            );
            snapshot.stash_balances = array(v, "stash_balances")?
                .iter()
                .map(|balance| {
                    Ok(players::StashBalance {
                        type_id: number(balance, "type_id")?,
                        count: text(balance, "count")?,
                    })
                })
                .collect::<Result<_, Error>>()?;
        }
        "sanction.list" => {
            snapshot.sanctions = Some(
                array(v, "sanctions")?
                    .iter()
                    .map(|s| {
                        match s.get("character_id") {
                            None | Some(Value::Null) => {}
                            Some(Value::String(id)) if target_character == Some(id.as_str()) => {}
                            _ => return Err(bad()),
                        }
                        Ok(players::Sanction {
                            sanction_id: text(s, "sanction_id")?,
                            kind: text(s, "kind")?,
                            active: boolean(s, "active")?,
                        })
                    })
                    .collect::<Result<_, Error>>()?,
            )
        }
        _ => return Err(Error::Unavailable),
    }
    Ok(snapshot)
}
pub(super) fn ledger(v: &Value) -> Result<Vec<LedgerRow>, Error> {
    array(v, "entries")?
        .iter()
        .map(|r| {
            let value = r
                .get("target")
                .filter(|target| target.is_object())
                .ok_or_else(bad)?;
            let field = |name| match value.get(name) {
                None | Some(Value::Null) => Ok(None),
                Some(_) => text(value, name).map(|id| Some(id).filter(|id| !id.is_empty())),
            };
            let target = LedgerTarget {
                character: field("character_id")?,
                world: field("world_id")?,
                node: field("node_id")?,
                account: field("account_ref")?,
            };
            Ok(LedgerRow {
                request_id: text(r, "request_id")?.parse().map_err(|_| bad())?,
                ledger_id: text(r, "ledger_id")?,
                admin: text(r, "admin_id")?,
                operation: text(r, "operation")?,
                target,
                status: text(r, "status")?,
                observed_at: text(r, "finished_at")?,
            })
        })
        .collect()
}
pub(super) fn ledger_cursor(
    value: &Value,
    day: time::OffsetDateTime,
) -> Result<Option<GameCursor>, Error> {
    match value.get("next_cursor") {
        None | Some(Value::Null) => Ok(None),
        Some(_) => {
            let peer = text(value, "next_cursor")?;
            Ok((!peer.is_empty()).then_some(GameCursor { day, peer }))
        }
    }
}

pub(super) fn policy(v: &Value) -> Result<Vec<Policy>, Error> {
    array(v, "operations")?
        .iter()
        .map(|p| {
            Ok(Policy {
                operation: text(p, "operation")?,
                minimum_risk: text(p, "min_risk_class")?,
                permission: list(p, "allowed_permissions")?,
            })
        })
        .collect()
}
pub(super) fn target(v: &Value) -> Result<String, Error> {
    ["character_id", "world_id", "node_id", "account_ref"]
        .into_iter()
        .find_map(|key| optional(v, key))
        .ok_or_else(bad)
}
pub(super) fn preview(v: &Value) -> Result<Option<Vec<String>>, Error> {
    let effects = array(v, "effects")?;
    if effects.len() > 100 {
        return Ok(None);
    }
    effects
        .iter()
        .map(|e| {
            Ok(format!(
                "{} · {} · {} → {}",
                text(e, "aggregate")?,
                text(e, "id")?,
                optional(e, "before_revision").unwrap_or_default(),
                optional(e, "after_revision").unwrap_or_default()
            ))
        })
        .collect::<Result<Vec<_>, _>>()
        .map(Some)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn ledger_projects_targetless_entries_and_rejects_malformed_targets() {
        let mut result = json!({
            "entries": [{
                "request_id": "00000000-0000-0000-0000-000000000001",
                "ledger_id": "entry",
                "admin_id": "admin",
                "operation": "world.list",
                "status": "succeeded",
                "finished_at": "2026-11-25T00:00:00Z",
                "target": {}
            }]
        });
        assert!(
            matches!(ledger(&result).as_deref(), Ok([row]) if row.target.selected(None).is_none())
        );
        result["entries"][0]["target"] = json!({"world_id": null, "account_ref": null});
        assert!(
            matches!(ledger(&result).as_deref(), Ok([row]) if row.target.selected(None).is_none())
        );
        result["entries"][0]["target"] = json!({"world_id": "world-a"});
        assert!(matches!(
            ledger(&result).as_deref(),
            Ok([row]) if row.target.selected(None) == Some("world-a")
        ));
        for invalid in [json!(null), json!([]), json!({"world_id": 42})] {
            result["entries"][0]["target"] = invalid;
            assert!(ledger(&result).is_err());
        }
        if let Some(entry) = result["entries"][0].as_object_mut() {
            entry.remove("target");
        }
        assert!(ledger(&result).is_err());
    }

    #[test]
    fn preview_bounds_effects_and_rejects_malformed_data() {
        let effect = json!({
            "aggregate":"sanction", "id":"sanction-1",
            "before_revision":"1", "after_revision":"2"
        });
        assert!(matches!(
            preview(&json!({"effects":vec![effect.clone(); 100]})),
            Ok(Some(effects)) if effects == vec!["sanction · sanction-1 · 1 → 2"; 100]
        ));
        assert!(matches!(
            preview(&json!({"effects":vec![effect; 101]})),
            Ok(None)
        ));
        for invalid in [
            json!({"effects":null}),
            json!({"effects":[{"id":"missing-aggregate"}]}),
        ] {
            assert!(matches!(preview(&invalid), Err(Error::Unavailable)));
        }
    }

    #[test]
    fn account_scoped_sanctions_need_one_valid_account_reference() {
        let first = Uuid::now_v7();
        let second = Uuid::now_v7();
        assert!(
            sanction_account(&json!({"sanctions":[{"character_id":null,"account_ref":null}]}))
                .is_err()
        );
        assert!(
            sanction_account(&json!({"sanctions":[{"character_id":null,"account_ref":"invalid"}]}))
                .is_err()
        );
        assert!(matches!(
            sanction_account(&json!({"sanctions":[{"character_id":null,"account_ref":first}]})),
            Ok(Some(account)) if account.as_uuid() == first
        ));
        assert!(sanction_account(&json!({"sanctions":[
            {"character_id":null,"account_ref":first}, {"character_id":null,"account_ref":second}
        ]})).is_err());
    }

    #[test]
    fn sanction_rows_must_match_the_target_when_an_id_is_present() {
        let project = |id| {
            snapshot(
                "sanction.list",
                Uuid::now_v7(),
                String::new(),
                Some("character-a"),
                &json!({"sanctions":[{"sanction_id":"s1", "kind":"warning",
                    "active":true, "character_id":id}]}),
            )
        };
        assert!(project(json!("character-a")).is_ok());
        assert!(project(Value::Null).is_ok());
        assert!(matches!(
            project(json!("character-b")),
            Err(Error::Unavailable)
        ));
        assert!(matches!(project(json!(42)), Err(Error::Unavailable)));
    }

    #[test]
    fn character_dossier_requires_an_exact_character_target() {
        let result = json!({
            "character_id": "character-a", "name": "Verified Knight", "world_id": "world-a",
            "level": 42, "vocation": "knight", "skills": [],
            "position": {"x": 1, "y": 2, "z": 3}, "online": true,
            "premium": true, "bank_balance": "123", "last_logins": [], "sanctions": [],
        });
        let project = |target| {
            snapshot(
                "player.character.get",
                Uuid::now_v7(),
                "2026-11-22T15:00:00Z".into(),
                target,
                &result,
            )
        };
        assert!(matches!(
            project(Some("character-a")),
            Ok(players::Snapshot { characters: Some(dossier), .. })
                if dossier.first().is_some_and(|character| character.id == "character-a")
        ));
        assert!(matches!(
            project(Some("character-b")),
            Err(Error::Unavailable)
        ));
        assert!(matches!(project(None), Err(Error::Unavailable)));
    }
}
