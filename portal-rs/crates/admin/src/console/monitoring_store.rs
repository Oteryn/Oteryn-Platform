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

    #[cfg(test)]
    pub(in crate::console) fn with_report_test_authority(
        mut self,
        signer: (Arc<signer::KeyRing>, String),
        binding: crate::control_http::AgentBinding,
    ) -> Self {
        self.signer = Some(signer);
        self.bindings.push(binding);
        self
    }

    pub(super) fn phase2_agent_ready(&self, agent: &control::Agent, operation: &str) -> bool {
        agent.connected
            && agent.advertised_operations.iter().any(|entry| {
                entry.operation == operation
                    && entry.operation_version == 1
                    && entry.kind == control::Kind::Query
            })
            && self.has_result_authority(agent)
    }

    async fn phase2_agents(&self, operation: &str) -> Result<Vec<control::Agent>, Error> {
        if !self.phase2_enabled(operation) || self.signer.is_none() {
            return Ok(vec![]);
        }
        self.store
            .current_channel_agents(&self.pool)
            .await
            .map_err(|_| Error::Unavailable)
    }

    pub(in crate::console) async fn phase2_targets(
        &self,
        operation: &str,
    ) -> Result<Vec<control::Target>, Error> {
        let agents = self.phase2_agents(operation).await?;
        let mut targets = Vec::new();
        if operation == "ops.alerts.list"
            && control::catalog::global_alerts_owner(&agents, operation, control::Kind::Query)
                .is_some_and(|owner| self.phase2_agent_ready(owner, operation))
        {
            targets.push(control::Target::default());
        }
        for agent in agents
            .into_iter()
            .filter(|agent| self.phase2_agent_ready(agent, operation))
        {
            targets.extend(agent.served_worlds.into_iter().map(|id| control::Target {
                world_id: Some(id),
                ..control::Target::default()
            }));
            targets.extend(agent.served_nodes.into_iter().map(|id| control::Target {
                node_id: Some(id),
                ..control::Target::default()
            }));
        }
        Ok(targets)
    }

    async fn phase2_owner(
        &self,
        operation: &str,
        target: &control::Target,
    ) -> Result<control::Agent, Error> {
        if control::catalog::global_alerts(operation, target) {
            let agents = self.phase2_agents(operation).await?;
            return control::catalog::global_alerts_owner(&agents, operation, control::Kind::Query)
                .filter(|owner| self.phase2_agent_ready(owner, operation))
                .cloned()
                .ok_or(Error::Unavailable);
        }
        let selector = match (target.world_id.as_ref(), target.node_id.as_ref()) {
            (Some(id), None) => Some((id, false)),
            (None, Some(id)) => Some((id, true)),
            _ => return Err(Error::Invalid),
        };
        if selector.is_some_and(|(id, _)| {
            id.trim().is_empty() || id.len() > 256 || id.chars().any(char::is_control)
        }) || (target.account_ref.is_some() || target.character_id.is_some())
            && !(operation == control::catalog::DELETION_STATUS
                && control::catalog::valid_read_target(operation, target))
        {
            return Err(Error::Invalid);
        }
        let mut owners = self
            .phase2_agents(operation)
            .await?
            .into_iter()
            .filter(|agent| self.phase2_agent_ready(agent, operation))
            .filter(|agent| {
                selector.is_none_or(|(id, node)| {
                    if node {
                        agent.served_nodes.contains(id)
                    } else {
                        agent.served_worlds.contains(id)
                    }
                })
            });
        let owner = owners.next().ok_or(Error::Unavailable)?;
        if owners.next().is_some() {
            return Err(Error::Unavailable);
        }
        Ok(owner)
    }

    pub(in crate::console) async fn submit_phase2(
        &self,
        actor: CheckContext,
        session: &BrowserSession,
        operation: &str,
        target: control::Target,
        params: Value,
    ) -> Result<Uuid, Error> {
        self.submit_phase2_with_grants(actor, session, operation, target, params, &[])
            .await
    }

    pub(in crate::console) async fn submit_phase2_with_grants(
        &self,
        actor: CheckContext,
        session: &BrowserSession,
        operation: &str,
        target: control::Target,
        params: Value,
        grants: &[Permission],
    ) -> Result<Uuid, Error> {
        if !control::commands::panel_operation_supported(operation) {
            return Err(Error::Unavailable);
        }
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
                grants,
                target,
                params,
                risk,
                admission: QueryAdmission::Explicit,
            },
        )
        .await
    }

    /// The verified code of a query that Game refused.
    pub(in crate::console) async fn phase2_refusal(
        &self,
        actor: Uuid,
        operation: &str,
        request_id: Uuid,
    ) -> Result<Option<String>, Error> {
        if !self.phase2_enabled(operation) {
            return Ok(None);
        }
        let Some(request) = self
            .store
            .get(request_id)
            .await
            .map_err(|_| Error::Unavailable)?
            .filter(|row| {
                row.actor == actor
                    && row.operation == operation
                    && matches!(
                        row.status,
                        control::Status::Rejected | control::Status::Failed
                    )
            })
        else {
            return Ok(None);
        };
        let owner = self.phase2_owner(operation, &request.target.0).await?;
        let request = self
            .authorized_request(
                actor,
                &owner,
                operation,
                &request.target.0,
                Some(&request.params),
                Some(request_id),
            )
            .await?;
        match self.verified_result(&owner, request.as_ref()).await {
            Ok(receipt) => Ok(receipt
                .and_then(|receipt| receipt.error)
                .map(|error| error.code)),
            Err(Error::Read(GameReadError::InvalidTarget)) => Ok(Some("ADM_INVALID_PARAMS".into())),
            Err(error) => Err(error),
        }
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
                Ok(Phase2Result::Succeeded {
                    owner: Box::new(control::commands::ReceiptOwner {
                        agent_id: owner.agent_id,
                        owner_epoch: owner.owner_epoch,
                    }),
                    target: request.target.0,
                    params: request.params,
                    value: receipt.result.0,
                    completed,
                })
            }
            _ => Ok(Phase2Result::Unavailable),
        }
    }
}
