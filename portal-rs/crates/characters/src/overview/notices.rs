use super::{Link, PgPool, Uuid, text};

#[derive(Default)]
pub(super) struct Notices {
    pub links: Vec<Link>,
    pub unavailable: bool,
}

impl Notices {
    fn add(&mut self, lang: &str, key: &str, path: Result<Option<String>, sqlx::Error>) {
        match path {
            Ok(Some(path)) => self.links.push(Link {
                label: text(lang, key),
                url: format!("/{lang}/{path}"),
            }),
            Ok(None) => {}
            Err(_) => self.unavailable = true,
        }
    }
}

pub(super) async fn load(
    pool: &PgPool,
    owner: Uuid,
    lang: &str,
    email: bool,
    tickets: bool,
) -> Notices {
    let mut notices = Notices::default();
    if email {
        let pending = async {
            let mut conn = pool.acquire().await?;
            oteryn_identity::email_change::has_pending(&mut conn, owner).await
        }
        .await;
        notices.add(
            lang,
            "pending-email",
            pending.map(|yes| yes.then(|| "account/security/email".into())),
        );
    }
    if tickets {
        let ticket = sqlx::query_scalar::<_, Uuid>(
            "SELECT id FROM tickets WHERE account_id=$1 AND unread_reply
             ORDER BY last_message_at DESC,id DESC LIMIT 1",
        )
        .bind(owner)
        .fetch_optional(pool)
        .await;
        notices.add(
            lang,
            "support-reply",
            ticket.map(|id| id.map(|id| format!("support/tickets/{id}"))),
        );
    }
    // Match the three owner-visible decision sources in support/appeals/player.
    // A workflow with a different owner or decision type cannot supply a link.
    let sanction = sqlx::query_scalar::<_, Uuid>(
        "WITH decisions AS (
            SELECT id,created_at,false AS typed FROM sanctions
            WHERE account_id=$1 AND status='active' AND acknowledged_at IS NULL
              AND (expires_at>statement_timestamp() OR (expires_at IS NULL AND approved_by IS NOT NULL))
            UNION ALL
            SELECT id,created_at,true FROM support_enforcement_decisions d
            WHERE account_id=$1 AND NOT revoked AND to_timestamp(expires_at_ms/1000.0)>statement_timestamp()
              AND NOT EXISTS (SELECT FROM sanctions WHERE id=d.id)
            UNION ALL
            SELECT w.sanction_id,w.created_at,false FROM support_appeal_workflows w
            JOIN LATERAL (
                SELECT account_id,kind,revoked,ends_at_ms FROM support_sanction_export_revisions
                WHERE sanction_stream_id=w.sanction_id ORDER BY decision_revision DESC LIMIT 1
            ) r ON r.account_id=w.owner_id AND r.kind IN (1,2)
            WHERE w.owner_id=$1 AND NOT w.typed_enforcement AND NOT r.revoked
              AND to_timestamp(r.ends_at_ms/1000.0)>statement_timestamp()
              AND NOT EXISTS (SELECT FROM sanctions WHERE id=w.sanction_id)
              AND NOT EXISTS (SELECT FROM support_enforcement_decisions WHERE id=w.sanction_id)
        )
        SELECT d.id FROM decisions d
        LEFT JOIN support_appeal_workflows a ON a.sanction_id=d.id
        WHERE a.sanction_id IS NULL OR (a.owner_id=$1 AND a.typed_enforcement=d.typed AND a.acknowledged_at IS NULL)
        ORDER BY d.created_at DESC,d.id DESC LIMIT 1",
    ).bind(owner).fetch_optional(pool).await;
    notices.add(
        lang,
        "new-sanction",
        sanction.map(|id| id.map(|id| format!("account/sanctions/{id}"))),
    );
    notices
}
