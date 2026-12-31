use std::time::Duration;

use async_trait::async_trait;
use sqlx::postgres::PgNotification;

use super::{Event, EventSource};

/// The names of the PostgreSQL channels that [`PgEventSource`] listens on.
pub const CHANNELS: [&str; 4] = [
    "durable:task",
    "durable:task-suspend",
    "durable:notification",
    "durable:worker",
];

/// An [`EventSource`] that receives events via PostgreSQL LISTEN/NOTIFY.
///
/// This is the event source used by the worker by default. It listens on all
/// of the [`CHANNELS`] and parses their payloads into [`Event`]s. If the
/// underlying connection is lost then it will reconnect and emit
/// [`Event::Lagged`].
pub struct PgEventSource {
    listener: sqlx::postgres::PgListener,

    /// Set from when the connection is lost until [`Event::Lagged`] has been
    /// returned. The future returned by [`next`](EventSource::next) may be
    /// dropped while it is reconnecting, so this can't be a local variable.
    lagged: bool,
}

impl PgEventSource {
    /// Create a new event source that listens using a connection from `pool`.
    pub async fn new(pool: &sqlx::PgPool) -> sqlx::Result<Self> {
        let mut listener = sqlx::postgres::PgListener::connect_with(pool).await?;

        // Have try_recv report a lost connection right away. Otherwise, it
        // reconnects first and dropping its future while it does so would lose
        // track of the fact that the connection was ever lost.
        listener.eager_reconnect(false);
        listener.listen_all(CHANNELS).await?;

        Ok(Self {
            listener,
            lagged: false,
        })
    }
}

#[async_trait]
impl EventSource for PgEventSource {
    async fn next(&mut self) -> anyhow::Result<Event> {
        fn parse_event<T, F>(name: &str, event: &PgNotification, func: F) -> Event
        where
            F: FnOnce(T) -> Event,
            T: serde::de::DeserializeOwned,
        {
            match serde_json::from_str(event.payload()) {
                Ok(payload) => func(payload),
                Err(e) => {
                    tracing::warn!("listener received an invalid `{name}` notification: {e}");
                    Event::Lagged
                }
            }
        }

        loop {
            if self.lagged {
                while let Err(e) = sqlx::query("SELECT 1").execute(&mut self.listener).await {
                    tracing::warn!("listener received an error: {e}");
                    tokio::time::sleep(Duration::from_secs(1)).await;
                }

                self.lagged = false;
                return Ok(Event::Lagged);
            }

            break match self.listener.try_recv().await {
                Ok(Some(event)) => {
                    tracing::trace!("received event {}: {}", event.channel(), event.payload());

                    match event.channel() {
                        "durable:task" => Ok(parse_event("durable:task", &event, Event::Task)),
                        "durable:task-suspend" => Ok(parse_event(
                            "durable:task-suspend",
                            &event,
                            Event::TaskSuspend,
                        )),
                        "durable:notification" => Ok(parse_event(
                            "durable:notification",
                            &event,
                            Event::Notification,
                        )),
                        "durable:worker" => {
                            Ok(parse_event("durable:worker", &event, Event::Worker))
                        }
                        _ => continue,
                    }
                }
                Ok(None) => {
                    self.lagged = true;
                    continue;
                }
                Err(e) => {
                    tracing::warn!("listener received an error: {e}");
                    self.lagged = true;
                    continue;
                }
            };
        }
    }
}
