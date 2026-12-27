use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context;
use durable_client::DurableClient;
use durable_runtime::Config;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

async fn respond(mut stream: TcpStream) -> anyhow::Result<()> {
    let mut request = Vec::new();
    while !request.ends_with(b"\r\n\r\n") {
        if stream.read_buf(&mut request).await? == 0 {
            anyhow::bail!("connection closed before the request was complete");
        }
    }

    let body: &[u8] = if request.starts_with(b"GET /invalid-utf8 ") {
        b"\x89PNG\r\n\xff\x00\xfe"
    } else {
        b"a\0b"
    };

    // The filename is raw UTF-8, which is not a visible ASCII header value.
    let head = format!(
        "HTTP/1.1 200 OK\r\ncontent-disposition: attachment; \
         filename=\"é.png\"\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
        body.len()
    );
    stream.write_all(head.as_bytes()).await?;
    stream.write_all(body).await?;
    stream.shutdown().await?;

    Ok(())
}

/// Binary response bodies and headers need to survive both the initial request
/// and being replayed from the event log.
#[sqlx::test]
async fn binary_response_body(pool: sqlx::PgPool) -> anyhow::Result<()> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let url = format!("http://{}", listener.local_addr()?);
    let requests = Arc::new(AtomicUsize::new(0));

    let counter = requests.clone();
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            counter.fetch_add(1, Ordering::Relaxed);
            respond(stream).await.expect("failed to respond");
        }
    });

    let _guard = durable_test::spawn_worker_with(
        pool.clone(),
        Config::new()
            .suspend_margin(Duration::ZERO)
            .suspend_timeout(Duration::ZERO),
    )
    .await?;
    let client = DurableClient::new(pool.clone())?;
    let program = crate::load_binary(&client, "http-binary-body.wasm").await?;
    let task = client
        .launch("http binary body test", &program, &url)
        .await?;

    let suspended = async {
        loop {
            let state: String =
                sqlx::query_scalar("SELECT state::text FROM durable.task WHERE id = $1")
                    .bind(task.id())
                    .fetch_one(&pool)
                    .await?;

            match &*state {
                "suspended" => break anyhow::Ok(()),
                "complete" | "failed" => anyhow::bail!("task exited early: {state}"),
                _ => tokio::time::sleep(Duration::from_millis(50)).await,
            }
        }
    };
    tokio::time::timeout(Duration::from_secs(30), suspended)
        .await
        .context("task failed to suspend itself within 30s")??;

    task.notify("notification", &(), &client).await?;

    let status = tokio::time::timeout(Duration::from_secs(30), task.wait(&client))
        .await
        .context("task failed to complete in under 30s")??;
    assert!(status.success());
    assert_eq!(requests.load(Ordering::Relaxed), 2);

    Ok(())
}
