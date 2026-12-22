use super::{
    Error, WRITE_PERMISSIONS,
    catalog::{self, MASK, Table},
    platform_grant, sql,
};
use crate::{
    audit::{self, AuditContext, Entry},
    rbac::{self, CheckContext, MutationAuthorization, Permission},
};
use oteryn_identity::credentials;
use serde_json::{Map, Value, json};
use sqlx::{PgPool, Postgres, Transaction};
use std::collections::BTreeMap;
use uuid::Uuid;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Action {
    Edit,
    Delete,
    Insert,
}

pub(super) type Params = BTreeMap<String, String>;

pub(super) struct Mutation<'a> {
    pub table: &'a str,
    pub reviewed: catalog::Reviewed,
    pub query: &'a Params,
    pub form: &'a Params,
    pub action: Action,
}

pub(super) fn locator(table: &Table, query: &Params) -> Result<Vec<String>, Error> {
    let columns = table.pk();
    if columns.is_empty() {
        return Err(Error::NotFound);
    }
    let keys = columns
        .iter()
        .map(|column| {
            query
                .get(&pk_parameter(&column.name, columns.len()))
                .cloned()
                .ok_or(Error::NotFound)
        })
        .collect::<Result<Vec<_>, _>>()?;
    if query
        .keys()
        .filter(|key| *key == "pk" || key.starts_with("pk."))
        .count()
        != columns.len()
    {
        return Err(Error::NotFound);
    }
    Ok(keys)
}

pub(super) fn pk_parameter(name: &str, count: usize) -> String {
    if count == 1 {
        "pk".into()
    } else {
        format!("pk.{name}")
    }
}

fn normalized(value: &str) -> String {
    value.replace("\r\n", "\n").replace('\r', "\n")
}

fn changes<'a>(
    table: &'a Table,
    form: &Params,
    before: Option<&[Option<String>]>,
) -> Result<Vec<(&'a catalog::Column, Option<String>)>, Error> {
    for key in form.keys() {
        if let Some(name) = key
            .strip_prefix("value.")
            .or_else(|| key.strip_prefix("null."))
        {
            let (_, column) = table.column(name)?;
            if !table.writable(column, before.is_none()) {
                return Err(Error::Invalid("protected-column"));
            }
        }
    }
    let mut changes = Vec::new();
    for (index, column) in table.columns.iter().enumerate() {
        let value = form.get(&format!("value.{}", column.name));
        let null = form.contains_key(&format!("null.{}", column.name));
        if null {
            if before.is_none() || !column.nullable {
                return Err(Error::Invalid("invalid-null"));
            }
            if before.is_some_and(|cells| cells[index].is_some()) {
                changes.push((column, None));
            }
        } else if let Some(value) = value {
            let value = normalized(value);
            let changed = match before {
                Some(cells) => cells[index].as_deref().map(normalized).as_ref() != Some(&value),
                None => !value.is_empty(),
            };
            if changed {
                changes.push((column, Some(value)));
            }
        }
    }
    Ok(changes)
}

pub(super) async fn authorize(
    tx: &mut Transaction<'_, Postgres>,
    authority: &MutationAuthorization,
    context: CheckContext,
) -> Result<(), Error> {
    rbac::authorize_mutation(tx, &[], authority, context, WRITE_PERMISSIONS).await?;
    for permission in [Permission::ViewDataBrowser, Permission::ManageDataBrowser] {
        if !platform_grant(&mut **tx, context.account, permission).await? {
            return Err(Error::Denied);
        }
    }
    Ok(())
}

pub(super) async fn mutate(
    pool: &PgPool,
    authority: &MutationAuthorization,
    context: CheckContext,
    request: &Mutation<'_>,
) -> Result<(), Error> {
    let proof = context.session_proof.ok_or(Error::Denied)?;
    let mut tx = pool.begin().await?;
    rbac::mutation_budget(&mut tx).await?;
    authorize(&mut tx, authority, context).await?;
    let table = catalog::table(&mut tx, request.table, request.reviewed).await?;
    if !table.editable() {
        return Err(Error::Denied);
    }
    if credentials::sudo_account(&mut *tx, &proof.session_hash).await? != Some(context.account) {
        return Err(Error::ConfirmationRequired);
    }

    let reason = request.form.get("reason").map_or("", |s| s.trim());
    if reason.is_empty() || reason.chars().count() > 500 || reason.contains('\0') {
        return Err(Error::Invalid("invalid-reason"));
    }
    let (before, after) = if request.action == Action::Insert {
        let fields = changes(&table, request.form, None)?;
        let fields: Vec<_> = fields.iter().map(|(c, v)| (*c, v.as_deref())).collect();
        (None, Some(sql::insert(&mut tx, &table, &fields).await?))
    } else {
        let pk = locator(&table, request.query)?;
        if request.action == Action::Delete
            && request.form.get("confirm-table") != Some(&table.name)
        {
            return Err(Error::Invalid("invalid-table-confirmation"));
        }
        let version = request.form.get("version").ok_or(Error::Stale)?;
        let hash = &proof.session_hash;
        let row = sql::row(&mut tx, &table, &pk, hash, Some(version)).await?;
        let after = if request.action == Action::Delete {
            sql::delete(&mut tx, &table, &pk, hash, version).await?;
            None
        } else {
            let fields = changes(&table, request.form, Some(&row.cells))?;
            if fields.is_empty() {
                tx.commit().await?;
                return Ok(());
            }
            let fields: Vec<_> = fields.iter().map(|(c, v)| (*c, v.as_deref())).collect();
            Some(sql::update(&mut tx, &table, &pk, hash, version, &fields).await?)
        };
        (Some(row.cells), after)
    };
    let (before, after) = audit_values(&table, before.as_deref(), after.as_deref(), reason);
    audit::append(
        &mut tx,
        Entry {
            context: AuditContext {
                actor: Some(context.account),
                request_id: Uuid::now_v7(),
            },
            action: match request.action {
                Action::Edit => "data.row.updated",
                Action::Delete => "data.row.deleted",
                Action::Insert => "data.row.inserted",
            },
            target: &table.name,
            before,
            after,
        },
    )
    .await?;
    tx.commit().await.map_err(Error::form_database)?;
    Ok(())
}

fn audit_values(
    table: &Table,
    before: Option<&[Option<String>]>,
    after: Option<&[Option<String>]>,
    reason: &str,
) -> (Value, Value) {
    let snapshot = |row: Option<&[Option<String>]>| {
        let mut pk = Map::new();
        let mut changed = Map::new();
        if let Some(row) = row {
            for (index, column) in table.columns.iter().enumerate() {
                if column.pk_position.is_some() {
                    pk.insert(
                        column.name.clone(),
                        if table.masked(column) {
                            json!(MASK)
                        } else {
                            json!(row[index])
                        },
                    );
                }
                if !table.masked(column)
                    && (before.map(|row| &row[index]) != after.map(|row| &row[index]))
                {
                    changed.insert(column.name.clone(), json!(row[index]));
                }
            }
        }
        json!({"pk": pk, "columns": changed, "reason": reason})
    };
    (snapshot(before), snapshot(after))
}
