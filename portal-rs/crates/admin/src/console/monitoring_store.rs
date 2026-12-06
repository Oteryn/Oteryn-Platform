//! Phase-2 report selection over the shared signed-query admission and receipt checks.
use super::*;
use crate::console::monitoring::Phase2Result;

impl StoredChannel {
    #[cfg(test)]
    pub(in crate::console) fn with_phase2_test_config(
        pool: PgPool,
        allowlist: control::Phase2Allowlist,
    ) -> Self {
        Self {
            store: control::Store::new(pool.clone(), control::Config { enabled: true })
                .with_phase2_allowlist(allowlist),
            pool,
            signer: None,
            bindings: vec![],
        }
    }

    fn phase2_agent_ready(&self, agent: &control::Agent, operation: &str) -> bool {
        agent.connected
            && agent.advertised_operations.iter().any(|entry| {
                entry.operation == operation
                    && entry.operation_version == 1
                    && entry.kind == control::Kind::Query
            })
            && self.has_result_authority(agent)
    }

    pub(in crate::console) async fn phase2_targets(
        &self,
        operation: &str,
    ) -> Result<Vec<(bool, String)>, Error> {
        if !self.phase2_enabled(operation) || self.signer.is_none() {
            return Ok(vec![]);
        }
        let agents = self.store.agents().await.map_err(|_| Error::Unavailable)?;
        let mut targets = std::collections::BTreeSet::new();
        for agent in &agents {
            if self.phase2_agent_ready(agent, operation) {
                targets.extend(agent.served_worlds.iter().map(|id| (false, id.clone())));
                targets.extend(agent.served_nodes.iter().map(|id| (true, id.clone())));
            }
        }
        Ok(targets.into_iter().collect())
    }

    pub(in crate::console) async fn global_alerts_ready(&self) -> bool {
        self.signer.is_some()
            && self
                .phase2_owner("ops.alerts.list", &control::Target::default())
                .await
                .is_ok()
    }

    async fn phase2_owner(
        &self,
        operation: &str,
        target: &control::Target,
    ) -> Result<control::Agent, Error> {
        if control::catalog::global_alerts(operation, target) {
            let agents = self.store.agents().await.map_err(|_| Error::Unavailable)?;
            return control::catalog::global_alerts_owner(&agents, operation, control::Kind::Query)
                .filter(|owner| self.has_result_authority(owner))
                .cloned()
                .ok_or(Error::Unavailable);
        }
        let (id, node) = match (target.world_id.as_ref(), target.node_id.as_ref()) {
            (Some(id), None) => (id, false),
            (None, Some(id)) => (id, true),
            _ => return Err(Error::Invalid),
        };
        if id.trim().is_empty()
            || id.len() > 256
            || id.chars().any(char::is_control)
            || target.account_ref.is_some()
            || target.character_id.is_some()
        {
            return Err(Error::Invalid);
        }
        let mut owners: Vec<_> = self
            .store
            .agents()
            .await
            .map_err(|_| Error::Unavailable)?
            .into_iter()
            .filter(|agent| {
                if node {
                    agent.served_nodes.contains(id)
                } else {
                    agent.served_worlds.contains(id)
                }
            })
            .collect();
        owners.sort_unstable_by_key(|agent| std::cmp::Reverse(agent.owner_epoch));
        match owners.as_slice() {
            [owner, rest @ ..]
                if rest
                    .first()
                    .is_none_or(|other| other.owner_epoch < owner.owner_epoch)
                    && self.phase2_agent_ready(owner, operation) =>
            {
                Ok(owner.clone())
            }
            _ => Err(Error::Unavailable),
        }
    }

    pub(in crate::console) async fn submit_phase2(
        &self,
        actor: CheckContext,
        session: &BrowserSession,
        operation: &str,
        target: control::Target,
        params: Value,
    ) -> Result<Uuid, Error> {
        let definition = self
            .store
            .phase2_query(operation, 1)
            .ok_or(Error::Unavailable)?;
        if !self.store.valid_phase2_query(operation, 1, &params) {
            return Err(Error::Invalid);
        }
        let risk = if operation == "analytics.query" {
            control::catalog::ECONOMY_QUERIES
                .iter()
                .find(|query| params["query_id"].as_str() == Some(query.id))
                .ok_or(Error::Invalid)?
                .minimum
        } else {
            definition.minimum
        };
        let risk = match risk {
            signer::RiskClass::R0 => control::RiskClass::R0,
            signer::RiskClass::R1 => control::RiskClass::R1,
            _ => return Err(Error::Denied),
        };
        let owner = self.phase2_owner(operation, &target).await?;
        self.submit_query(
            actor,
            session,
            &owner,
            QuerySpec {
                operation,
                permission: definition.permission,
                target,
                params,
                risk,
                admission: QueryAdmission::Explicit,
            },
        )
        .await
    }

    pub(in crate::console) async fn phase2_result(
        &self,
        actor: Uuid,
        operation: &str,
        request_id: Uuid,
    ) -> Result<Phase2Result, Error> {
        if !self.phase2_enabled(operation) {
            return Ok(Phase2Result::Unavailable);
        }
        let Some(request) = self
            .store
            .get(request_id)
            .await
            .map_err(|_| Error::Unavailable)?
            .filter(|row| row.actor == actor && row.operation == operation)
        else {
            return Ok(Phase2Result::Unavailable);
        };
        let owner = self.phase2_owner(operation, &request.target.0).await?;
        let Some(request) = self
            .authorized_request(
                actor,
                &owner,
                operation,
                &request.target.0,
                Some(&request.params),
                Some(request_id),
            )
            .await?
        else {
            return Ok(Phase2Result::Unavailable);
        };
        match request.status {
            control::Status::Queued
            | control::Status::Delivered
            | control::Status::Accepted
            | control::Status::InProgress
                if request.expires_at > OffsetDateTime::now_utc() =>
            {
                Ok(Phase2Result::Pending)
            }
            control::Status::Succeeded
                if request.expires_at + PHASE2_RESULT_RETENTION > OffsetDateTime::now_utc() =>
            {
                let Some(receipt) = self.verified_result(&owner, Some(&request)).await? else {
                    return Ok(Phase2Result::Refused);
                };
                let Some(completed) = receipt
                    .completed_at
                    .as_deref()
                    .and_then(|stamp| OffsetDateTime::parse(stamp, &Rfc3339).ok())
                else {
                    return Ok(Phase2Result::Refused);
                };
                if operation == "analytics.query"
                    && receipt.result.0["context"]["world_id"].as_str()
                        != request.target.0.world_id.as_deref()
                {
                    return Ok(Phase2Result::Refused);
                }
                Ok(Phase2Result::Succeeded {
                    params: request.params,
                    value: receipt.result.0,
                    completed,
                })
            }
            _ => Ok(Phase2Result::Unavailable),
        }
    }
}
