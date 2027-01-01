//! Row accounting and cleanup for disposable observability data.

use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::Result;

use super::{now_ms, Store};

/// 请求体与响应分片只在最近这些天内保留。
///
/// 一次 1.6 MB 的请求体就会写进 `llm_call_requests`，实测 20 561 行累计 12.7 GB，
/// 而指标本身都在 `llm_calls` 里，丢了原始报文不影响统计。
const DETAIL_RETENTION: Duration = Duration::from_secs(7 * 24 * 60 * 60);
/// 两次清理之间的间隔。
const PRUNE_INTERVAL: Duration = Duration::from_secs(6 * 60 * 60);
/// 每批删除的行数，避免一次事务长时间占住写锁。
const PRUNE_BATCH: usize = 200;

#[derive(Clone, Copy, Debug, Default, Serialize)]
pub struct StatisticsStorage {
    pub call_count: i64,
    pub trace_count: i64,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum StatisticsStorageScope {
    #[default]
    Details,
    All,
}

impl Store {
    pub async fn statistics_storage(&self) -> Result<StatisticsStorage> {
        let (call_count, trace_count) = sqlx::query_as::<_, (i64, i64)>(
            "SELECT (SELECT COUNT(*) FROM llm_calls), (SELECT COUNT(*) FROM cursor_run_traces)",
        )
        .fetch_one(&self.pool)
        .await?;

        Ok(StatisticsStorage {
            call_count,
            trace_count,
        })
    }

    pub async fn clear_statistics_storage(&self) -> Result<StatisticsStorage> {
        let _write = self.writes.lock().await;
        let mut transaction = self.pool.begin().await?;
        Self::clear_detail_storage_tx(&mut transaction).await?;
        transaction.commit().await?;
        self.statistics_storage().await
    }

    /// 删除超过保留期的请求体与响应分片，返回删除的行数。
    ///
    /// 分批删除：首次清理可能积压数 GB，一次性事务会长时间占住写锁，
    /// 让正在进行的那一轮请求卡在落库上。
    pub async fn prune_detailed_storage(&self) -> Result<u64> {
        let cutoff = now_ms() - DETAIL_RETENTION.as_millis() as i64;
        let mut removed = 0;
        loop {
            let batch = self.prune_detailed_batch(cutoff).await?;
            if batch == 0 {
                break;
            }
            removed += batch;
        }
        if removed > 0 {
            tracing::info!(removed, "pruned observability payloads past retention");
        }
        Ok(removed)
    }

    async fn prune_detailed_batch(&self, cutoff: i64) -> Result<u64> {
        let _write = self.writes.lock().await;
        let mut transaction = self.pool.begin().await?;
        let mut removed = 0;
        for table in ["llm_call_requests", "llm_call_response_chunks"] {
            let deleted = sqlx::query(&format!(
                "DELETE FROM {table} WHERE rowid IN
                 (SELECT {table}.rowid FROM {table}
                  JOIN llm_calls ON llm_calls.call_id = {table}.call_id
                  WHERE llm_calls.created_at_ms < ? LIMIT ?)"
            ))
            .bind(cutoff)
            .bind(PRUNE_BATCH as i64)
            .execute(&mut *transaction)
            .await?
            .rows_affected();
            removed += deleted;
        }
        transaction.commit().await?;
        Ok(removed)
    }

    /// 启动时清理一次，之后每 [`PRUNE_INTERVAL`] 清理一次。
    pub async fn prune_detailed_storage_loop(self, shutdown: tokio_util::sync::CancellationToken) {
        loop {
            if let Err(error) = self.prune_detailed_storage().await {
                tracing::warn!(%error, "failed to prune observability payloads");
            }
            tokio::select! {
                () = shutdown.cancelled() => return,
                () = tokio::time::sleep(PRUNE_INTERVAL) => {}
            }
        }
    }

    pub async fn clear_all_statistics_storage(&self) -> Result<StatisticsStorage> {
        let _write = self.writes.lock().await;
        let mut transaction = self.pool.begin().await?;
        Self::clear_trace_artifacts_tx(&mut transaction).await?;
        sqlx::query("DELETE FROM llm_calls")
            .execute(&mut *transaction)
            .await?;
        sqlx::query("DELETE FROM cursor_run_traces")
            .execute(&mut *transaction)
            .await?;
        transaction.commit().await?;
        self.statistics_storage().await
    }

    async fn clear_detail_storage_tx(
        transaction: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    ) -> Result<()> {
        sqlx::query("DELETE FROM llm_call_requests")
            .execute(&mut **transaction)
            .await?;
        sqlx::query("DELETE FROM llm_call_response_chunks")
            .execute(&mut **transaction)
            .await?;
        Self::clear_trace_artifacts_tx(transaction).await
    }

    async fn clear_trace_artifacts_tx(
        transaction: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    ) -> Result<()> {
        sqlx::query(
            "CREATE TEMP TABLE IF NOT EXISTS clear_statistics_blob_ids(
                blob_id BLOB PRIMARY KEY
             )",
        )
        .execute(&mut **transaction)
        .await?;
        sqlx::query("DELETE FROM clear_statistics_blob_ids")
            .execute(&mut **transaction)
            .await?;
        sqlx::query(
            "INSERT OR IGNORE INTO clear_statistics_blob_ids(blob_id)
             SELECT blob_id FROM cursor_run_trace_artifacts",
        )
        .execute(&mut **transaction)
        .await?;
        sqlx::query("DELETE FROM cursor_run_trace_artifacts")
            .execute(&mut **transaction)
            .await?;
        sqlx::query(
            "DELETE FROM blobs
             WHERE blob_id IN (SELECT blob_id FROM clear_statistics_blob_ids)
               AND NOT EXISTS (
                   SELECT 1 FROM cursor_run_trace_artifacts a WHERE a.blob_id = blobs.blob_id
               )
               AND NOT EXISTS (
                   SELECT 1 FROM blob_edges e
                   WHERE e.parent_blob_id = blobs.blob_id OR e.child_blob_id = blobs.blob_id
               )",
        )
        .execute(&mut **transaction)
        .await?;
        sqlx::query("DROP TABLE clear_statistics_blob_ids")
            .execute(&mut **transaction)
            .await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        model::{NewLlmCall, ProviderType},
        store::now_ms,
    };

    fn call(call_id: &str) -> NewLlmCall {
        NewLlmCall {
            call_id: call_id.into(),
            run_id: "run".into(),
            conversation_id: "conversation".into(),
            provider_call_index: 0,
            model_hash: "model".into(),
            provider_type: ProviderType::OpenAiResponses,
            provider_url: "https://example.com/v1/responses".into(),
            request_type: ProviderType::OpenAiResponses,
            request_url: "https://example.com/v1/responses".into(),
            model_id: "gpt-test".into(),
            display_name: "GPT Test".into(),
            reasoning_effort: None,
            fast: false,
            message_count: 1,
            tool_count: 0,
            detailed: true,
        }
    }

    /// 保留期只清掉过期调用的原始报文，指标行与近期报文都要留下。
    #[tokio::test]
    async fn prune_drops_payloads_past_retention_only() {
        let directory = tempfile::tempdir().unwrap();
        let store = Store::connect(&format!(
            "sqlite://{}",
            directory.path().join("test.db").display()
        ))
        .await
        .unwrap();

        for id in ["stale", "recent"] {
            store.start_llm_call(&call(id)).await.unwrap();
            store
                .record_llm_request(
                    id,
                    &serde_json::json!({}),
                    &serde_json::json!({"model": "gpt-test"}),
                    true,
                )
                .await
                .unwrap();
        }
        sqlx::query("UPDATE llm_calls SET created_at_ms = ? WHERE call_id = 'stale'")
            .bind(now_ms() - DETAIL_RETENTION.as_millis() as i64 - 1)
            .execute(store.pool())
            .await
            .unwrap();

        assert_eq!(store.prune_detailed_storage().await.unwrap(), 1);

        let kept: Vec<String> =
            sqlx::query_scalar("SELECT call_id FROM llm_call_requests ORDER BY call_id")
                .fetch_all(store.pool())
                .await
                .unwrap();
        assert_eq!(kept, vec!["recent".to_string()]);
        let calls: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM llm_calls")
            .fetch_one(store.pool())
            .await
            .unwrap();
        assert_eq!(calls, 2);
    }
}
