use std::time::Duration;

use anyhow::Context;
use durable_client::DurableClient;
use futures::TryStreamExt;

/// Following the logs of a task that has already failed should emit the
/// existing logs and then end.
#[sqlx::test]
async fn follow_logs_of_failed_task(pool: sqlx::PgPool) -> anyhow::Result<()> {
    let client = DurableClient::new(pool.clone())?;
    let program = crate::load_binary(&client, "task-details.wasm").await?;

    // There is no worker running so we are free to modify the task directly.
    let task = client
        .launch("failed task", &program, &serde_json::json!(null))
        .await?;
    sqlx::query("INSERT INTO durable.log(task_id, index, message) VALUES ($1, 0, 'a message')")
        .bind(task.id())
        .execute(&pool)
        .await?;
    sqlx::query("UPDATE durable.task SET state = 'failed', wasm = NULL WHERE id = $1")
        .bind(task.id())
        .execute(&pool)
        .await?;

    let logs: Vec<String> = tokio::time::timeout(
        Duration::from_secs(10),
        task.follow_logs(&client).try_collect(),
    )
    .await
    .context("log stream did not end within 10s")??;

    assert_eq!(logs, ["a message"]);

    Ok(())
}
