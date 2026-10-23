use ubs_proto::{Command, PushMessage};
use uuid::Uuid;

use super::{PgStore, emit};
use crate::config::Limits;
use crate::error::{ApiError, ApiResult};
use crate::push::Event;
use crate::store::{CommandStore, Committed};

impl CommandStore for PgStore {
    async fn send_command(
        &self,
        account_id: Uuid,
        sender: Uuid,
        target: Uuid,
        payload: &[u8],
        limits: &Limits,
    ) -> ApiResult<Committed<Uuid>> {
        let mut tx = self.pool.begin().await?;
        // Lock the target so the pending-count check below is race-free.
        let found: Option<Uuid> = sqlx::query_scalar(
            "SELECT id FROM devices WHERE id = $1 AND account_id = $2 FOR UPDATE",
        )
        .bind(target)
        .bind(account_id)
        .fetch_optional(&mut *tx)
        .await?;
        if found.is_none() {
            return Err(ApiError::NotFound);
        }
        let pending: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM commands WHERE target_device = $1 AND expires_at > now()",
        )
        .bind(target)
        .fetch_one(&mut *tx)
        .await?;
        if pending >= limits.max_pending_commands {
            return Err(ApiError::Conflict(
                "too_many_commands",
                "the target device has too many pending commands".into(),
            ));
        }

        // The target lock doesn't order senders aiming at different devices, so this
        // total can be overshot by a few commands; it only needs to stay bounded.
        let pending_bytes: i64 = sqlx::query_scalar(
            "SELECT COALESCE(sum(octet_length(payload)), 0)::bigint FROM commands WHERE account_id = $1 AND expires_at > now()",
        )
        .bind(account_id)
        .fetch_one(&mut *tx)
        .await?;
        if pending_bytes + payload.len() as i64 > limits.max_pending_command_bytes {
            return Err(ApiError::Conflict(
                "too_many_commands",
                "the account has too many pending commands".into(),
            ));
        }

        let id = Uuid::new_v4();
        sqlx::query(
            "INSERT INTO commands (id, account_id, target_device, sender_device, payload, expires_at)
             VALUES ($1, $2, $3, $4, $5, now() + make_interval(secs => $6))",
        )
        .bind(id)
        .bind(account_id)
        .bind(target)
        .bind(sender)
        .bind(payload)
        .bind(limits.command_ttl_secs as f64)
        .execute(&mut *tx)
        .await?;
        let mut events = Vec::with_capacity(1);
        emit(
            &mut tx,
            &mut events,
            Event {
                account: account_id,
                target: Some(target),
                exclude: None,
                message: PushMessage::Command,
            },
        )
        .await?;
        tx.commit().await?;
        Ok(Committed { value: id, events })
    }

    async fn list_commands(&self, device_id: Uuid, limit: i64) -> ApiResult<Vec<Command>> {
        let rows: Vec<(Uuid, Uuid, i64, Vec<u8>)> = sqlx::query_as(
            "SELECT id, sender_device, (extract(epoch FROM created_at) * 1000)::bigint, payload
             FROM commands WHERE target_device = $1 AND expires_at > now()
             ORDER BY created_at, id LIMIT $2",
        )
        .bind(device_id)
        .bind(limit)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows
            .into_iter()
            .map(|(id, sender, created, payload)| Command {
                id: id.to_string(),
                sender_device: sender.to_string(),
                created,
                payload,
            })
            .collect())
    }

    async fn ack_command(&self, device_id: Uuid, id: Uuid) -> ApiResult<bool> {
        let result = sqlx::query("DELETE FROM commands WHERE id = $1 AND target_device = $2")
            .bind(id)
            .bind(device_id)
            .execute(&self.pool)
            .await?;
        Ok(result.rows_affected() > 0)
    }
}
