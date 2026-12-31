use ubs_proto::{Command, PushMessage, TunnelMessage};
use ubs_store_proto::StoreError;
use uuid::Uuid;

use super::SqliteStore;
use crate::error::{ApiError, ApiResult};
use crate::push::Event;
use crate::routes::now_ms;
use crate::store::{CommandStore, Committed};

impl CommandStore for SqliteStore {
    async fn send_command(
        &self,
        account_id: Uuid,
        sender: Uuid,
        target: Uuid,
        payload: &[u8],
    ) -> ApiResult<Committed<Uuid>> {
        let now = now_ms();
        self.check_disk(payload.len() as u64)?;
        let mut tx = self.write_device(account_id, sender).await?;
        let found: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM devices WHERE id = $1 AND account_id = $2)",
        )
        .bind(target)
        .bind(account_id)
        .fetch_one(&mut *tx)
        .await?;
        if !found {
            return Err(ApiError::Store(StoreError::NotFound));
        }
        let (pending, pending_bytes, last_created): (i64, i64, i64) = sqlx::query_as(
            "SELECT (SELECT count(*) FROM commands WHERE target_device = $1 AND expires_at > $3),
                    (SELECT coalesce(sum(length(payload)), 0) FROM commands WHERE account_id = $2 AND expires_at > $3),
                    (SELECT coalesce(max(created_at), 0) FROM commands WHERE target_device = $1)",
        )
        .bind(target)
        .bind(account_id)
        .bind(now)
        .fetch_one(&mut *tx)
        .await?;
        if pending >= self.commands.max_pending_commands {
            return Err(ApiError::Conflict(
                "too_many_commands",
                "the target device has too many pending commands".into(),
            ));
        }
        if pending_bytes + payload.len() as i64 > self.commands.max_pending_command_bytes {
            return Err(ApiError::Conflict(
                "too_many_commands",
                "the account has too many pending commands".into(),
            ));
        }

        let id = Uuid::new_v4();
        let created = ubs_store_proto::rules::next_modified(now, last_created);
        sqlx::query(
            "INSERT INTO commands (id, account_id, target_device, sender_device, payload, created_at, expires_at)
             VALUES ($1, $2, $3, $4, $5, $6, $7)",
        )
        .bind(id)
        .bind(account_id)
        .bind(target)
        .bind(sender)
        .bind(payload)
        .bind(created)
        .bind(now + i64::from(self.commands.command_ttl_secs) * 1000)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        let command = Command {
            id: id.to_string(),
            sender_device: sender.to_string(),
            created,
            payload: payload.to_vec(),
        };
        Ok(Committed {
            value: id,
            events: vec![Event {
                account: account_id,
                target: Some(target),
                exclude: None,
                message: PushMessage::Command,
                detail: Some(TunnelMessage::Command(Box::new(command))),
            }],
        })
    }

    async fn list_commands(&self, device_id: Uuid) -> ApiResult<Vec<Command>> {
        let rows: Vec<(Uuid, Uuid, i64, Vec<u8>)> = sqlx::query_as(
            "SELECT id, sender_device, created_at, payload
             FROM commands WHERE target_device = $1 AND expires_at > $2
             ORDER BY created_at, id LIMIT $3",
        )
        .bind(device_id)
        .bind(now_ms())
        .bind(self.commands.max_pending_commands)
        .fetch_all(&self.reader)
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

    async fn ack_command(&self, account_id: Uuid, device_id: Uuid, id: Uuid) -> ApiResult<bool> {
        let mut tx = self.write_device(account_id, device_id).await?;
        let result = sqlx::query("DELETE FROM commands WHERE id = $1 AND target_device = $2")
            .bind(id)
            .bind(device_id)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(result.rows_affected() > 0)
    }
}
