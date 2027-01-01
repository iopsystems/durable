use durable_client::DurableClient;

#[sqlx::test(fixtures("extra-table"))]
async fn enum_insert(pool: sqlx::PgPool) -> anyhow::Result<()> {
    let _guard = durable_test::spawn_worker(pool.clone()).await?;
    let client = DurableClient::new(pool)?;
    let program = crate::load_binary(&client, "sqlx-enum-insert.wasm").await?;

    let task = client
        .launch("enum insert test", &program, &serde_json::json!(null))
        .await?;
    let status = task.wait(&client).await?;

    assert!(status.success());

    Ok(())
}

/// Every integer width has to decode to the value that was selected. `bigint`
/// values used to be decoded as `smallint`, so anything above `i16::MAX`
/// failed.
#[sqlx::test]
async fn integer_widths(pool: sqlx::PgPool) -> anyhow::Result<()> {
    let _guard = durable_test::spawn_worker(pool.clone()).await?;
    let client = DurableClient::new(pool)?;
    let program = crate::load_binary(&client, "sqlx-int.wasm").await?;

    let task = client
        .launch("integer widths test", &program, &serde_json::json!(null))
        .await?;
    let status = task.wait(&client).await?;

    assert!(status.success());

    Ok(())
}
