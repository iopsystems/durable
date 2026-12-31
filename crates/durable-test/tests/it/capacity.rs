//! Tests for workers that are already running `max_tasks` tasks.

use std::sync::Arc;
use std::time::Duration;

use anyhow::Context;
use async_trait::async_trait;
use durable_client::{DurableClient, Program, Task};
use durable_runtime::event::{self, Event, EventSource, PgEventSource};
use durable_runtime::{Config, NoopScheduler, SystemClock, SystemEntropy};
use tokio::time::timeout;

async fn launch(client: &DurableClient, name: &str, program: &Program) -> anyhow::Result<Task> {
    Ok(client
        .launch(name, program, &serde_json::json!(null))
        .await?)
}

async fn wait_until_active(pool: &sqlx::PgPool, task: &Task) -> anyhow::Result<()> {
    let wait = async {
        loop {
            let state: String =
                sqlx::query_scalar("SELECT state::text FROM durable.task WHERE id = $1")
                    .bind(task.id())
                    .fetch_one(pool)
                    .await?;
            if state == "active" {
                return anyhow::Ok(());
            }

            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    };

    timeout(Duration::from_secs(30), wait)
        .await
        .context("task was not claimed within 30s")?
}

async fn wait_for_success(client: &DurableClient, task: &Task) -> anyhow::Result<()> {
    let status = timeout(Duration::from_secs(10), task.wait(client))
        .await
        .with_context(|| format!("task {} did not complete within 10s", task.id()))??;
    assert!(status.success());

    Ok(())
}

/// A full worker must be able to start the task it just claimed even when
/// another task that is assigned to it has its row locked.
#[sqlx::test]
async fn locked_task_does_not_block_claim_at_capacity(pool: sqlx::PgPool) -> anyhow::Result<()> {
    let config = Config::new()
        .max_tasks(1)
        .suspend_timeout(Duration::from_secs(60));
    let _guard = durable_test::spawn_worker_with(pool.clone(), config).await?;

    let client = DurableClient::new(pool.clone())?;
    let waiter = crate::load_binary(&client, "notify-wait.wasm").await?;
    let program = crate::load_binary(&client, "task-details.wasm").await?;

    let running = launch(&client, "running", &waiter).await?;
    wait_until_active(&pool, &running).await?;

    // Both of these are assigned to the worker while it has no room for them.
    let unlocked = launch(&client, "unlocked", &program).await?;
    let locked = launch(&client, "locked", &program).await?;
    sqlx::query(
        "UPDATE durable.task
            SET running_on = (SELECT id FROM durable.worker)
          WHERE id = ANY($1)",
    )
    .bind(vec![unlocked.id(), locked.id()])
    .execute(&pool)
    .await?;

    let mut tx = pool.begin().await?;
    sqlx::query("SELECT id FROM durable.task WHERE id = $1 FOR NO KEY UPDATE")
        .bind(locked.id())
        .execute(&mut *tx)
        .await?;

    running.notify("done", &(), &client).await?;
    wait_for_success(&client, &running).await?;
    wait_for_success(&client, &unlocked).await?;

    tx.commit().await?;
    wait_for_success(&client, &locked).await
}

/// An event source which, after it delivers a notification, blocks the event
/// loop for long enough that the notified task finishes and then returns an
/// event that the worker ignores.
struct BlockAfterNotification {
    inner: PgEventSource,
    block: bool,
}

#[async_trait]
impl EventSource for BlockAfterNotification {
    async fn next(&mut self) -> anyhow::Result<Event> {
        if std::mem::take(&mut self.block) {
            // This must not yield, otherwise the worker would see that the task
            // has completed before it sees the event. The notified task may be
            // queued on this thread so block_in_place is needed to let another
            // thread run it.
            tokio::task::block_in_place(|| std::thread::sleep(Duration::from_secs(1)));
            return Ok(Event::Worker(event::Worker { worker_id: -2 }));
        }

        let event = self.inner.next().await?;
        self.block = matches!(event, Event::Notification(_));
        Ok(event)
    }
}

/// A full worker must claim more work when a task completes at the same time as
/// an unrelated event arrives.
#[sqlx::test]
async fn completion_during_event_claims_at_capacity(pool: sqlx::PgPool) -> anyhow::Result<()> {
    let options = (*pool.connect_options()).clone();

    // The task has to be able to finish while the event loop is blocked.
    tokio::task::spawn_blocking(move || {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(4)
            .enable_all()
            .build()?
            .block_on(async move {
                let pool = sqlx::PgPool::connect_with(options).await?;
                test_completion_during_event(pool).await
            })
    })
    .await?
}

async fn test_completion_during_event(pool: sqlx::PgPool) -> anyhow::Result<()> {
    let source = BlockAfterNotification {
        inner: PgEventSource::new(&pool).await?,
        block: false,
    };
    let _guard = durable_test::spawn_worker_with_dst_events(
        pool.clone(),
        Config::new()
            .max_tasks(1)
            .suspend_timeout(Duration::from_secs(60)),
        Arc::new(NoopScheduler),
        Arc::new(SystemClock),
        Arc::new(SystemEntropy),
        Box::new(source),
    )
    .await?;

    let client = DurableClient::new(pool.clone())?;
    let waiter = crate::load_binary(&client, "notify-wait.wasm").await?;
    let program = crate::load_binary(&client, "task-details.wasm").await?;

    let running = launch(&client, "running", &waiter).await?;
    wait_until_active(&pool, &running).await?;
    let queued = launch(&client, "queued", &program).await?;

    // Let the worker see the event for the queued task while it is still full,
    // and let the running task get as far as waiting for its notification.
    tokio::time::sleep(Duration::from_secs(1)).await;

    running.notify("done", &(), &client).await?;
    wait_for_success(&client, &running).await?;
    wait_for_success(&client, &queued).await
}

/// Dropping the future returned by [`PgEventSource::next`] while it is
/// reconnecting must not lose the [`Event::Lagged`] for the lost connection.
#[sqlx::test]
async fn cancelled_reconnect_still_reports_lag(pool: sqlx::PgPool) -> anyhow::Result<()> {
    let options = sqlx::postgres::PgPoolOptions::new().max_connections(1);
    let listen_pool = options
        .connect_with((*pool.connect_options()).clone())
        .await?;
    let mut source = PgEventSource::new(&listen_pool).await?;

    let killed: i64 = sqlx::query_scalar(
        "SELECT COUNT(*)
          FROM (
            SELECT pg_terminate_backend(pid)
             FROM pg_stat_activity
            WHERE datname = current_database()
              AND query LIKE 'LISTEN%'
          ) t",
    )
    .fetch_one(&pool)
    .await?;
    assert_eq!(killed, 1);
    tokio::time::sleep(Duration::from_millis(200)).await;

    // Poll once, which finds that the connection is gone, and drop the future
    // as soon as it has to wait on the reconnect.
    let first = futures::FutureExt::now_or_never(source.next());
    assert!(
        first.is_none(),
        "reconnected without waiting, got {first:?}"
    );

    let event = timeout(Duration::from_secs(10), source.next())
        .await
        .context("no event after the connection was lost")??;
    assert!(matches!(event, Event::Lagged), "got {event:?}");

    Ok(())
}
