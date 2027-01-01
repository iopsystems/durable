//! Tests for database errors that are not the fault of the task that hit them.

use std::time::Duration;

use anyhow::Context;
use durable_client::DurableClient;
use tokio::time::timeout;

/// How the statement that loads the program is interrupted.
#[derive(Copy, Clone)]
enum Interrupt {
    /// `pg_terminate_backend`, which is what a statement sees when the server
    /// is shut down. The server reports `57P01` and closes the connection.
    Terminate,
    /// `pg_cancel_backend`, which the server reports as `57014`.
    Cancel,
}

/// Run a task whose program load is interrupted by the database, and check
/// that the task is retried and then completes.
async fn interrupted_program_load(pool: sqlx::PgPool, interrupt: Interrupt) -> anyhow::Result<()> {
    let client = DurableClient::new(pool.clone())?;
    let program = crate::load_binary(&client, "task-details.wasm").await?;

    // Launch the tasks before there is a worker, because launching a task
    // needs the table that is about to be locked. Several tasks use the same
    // program so that some of them wait on the load started by another.
    let mut tasks = Vec::new();
    for i in 0..4 {
        let name = format!("interrupted load {i}");
        tasks.push(
            client
                .launch(&name, &program, &serde_json::json!(null))
                .await?,
        );
    }

    // Nothing can read the program while this lock is held.
    let mut lock = pool.begin().await?;
    sqlx::query("LOCK TABLE durable.wasm IN ACCESS EXCLUSIVE MODE")
        .execute(&mut *lock)
        .await?;

    let _guard = durable_test::spawn_worker(pool.clone()).await?;

    // Wait for the worker to block on reading the program. These queries don't
    // use the connection that holds the lock, because a transaction only sees
    // the activity as it was when it first looked.
    let find_blocked = async {
        loop {
            let pid: Option<i32> = sqlx::query_scalar(
                "SELECT pid
                  FROM pg_stat_activity
                 WHERE datname = current_database()
                   AND wait_event_type = 'Lock'
                   AND query LIKE '%FROM durable.wasm%'
                   AND pid <> pg_backend_pid()
                 LIMIT 1",
            )
            .fetch_optional(&pool)
            .await?;

            if let Some(pid) = pid {
                return anyhow::Ok(pid);
            }

            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    };
    let pid = timeout(Duration::from_secs(30), find_blocked)
        .await
        .context("the worker did not try to load the program within 30s")??;

    let interrupted: bool = match interrupt {
        Interrupt::Terminate => sqlx::query_scalar("SELECT pg_terminate_backend($1)"),
        Interrupt::Cancel => sqlx::query_scalar("SELECT pg_cancel_backend($1)"),
    }
    .bind(pid)
    .fetch_one(&pool)
    .await?;
    assert!(interrupted);

    // Give the worker a moment to see the error while the program still can't
    // be read, then let it through.
    tokio::time::sleep(Duration::from_millis(200)).await;
    lock.commit().await?;

    for task in tasks {
        let status = timeout(Duration::from_secs(30), task.wait(&client))
            .await
            .with_context(|| format!("task {} did not complete within 30s", task.id()))??;

        assert!(
            status.success(),
            "task {} should have been retried, but it failed",
            task.id()
        );
    }

    Ok(())
}

/// A connection that is terminated while a task's program is being loaded must
/// not fail the tasks waiting on that program.
#[sqlx::test]
async fn terminated_connection_during_program_load_retries_tasks(
    pool: sqlx::PgPool,
) -> anyhow::Result<()> {
    interrupted_program_load(pool, Interrupt::Terminate).await
}

/// The same, for a statement that is cancelled.
#[sqlx::test]
async fn cancelled_statement_during_program_load_retries_tasks(
    pool: sqlx::PgPool,
) -> anyhow::Result<()> {
    interrupted_program_load(pool, Interrupt::Cancel).await
}
