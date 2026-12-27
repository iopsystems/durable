use std::any::Any;
use std::borrow::Cow;
use std::ops::{Deref, DerefMut};
use std::sync::Arc;

use anyhow::Context;
use chrono::{DateTime, Utc};
use futures_util::future::BoxFuture;
use futures_util::stream::BoxStream;
use serde::de::DeserializeOwned;
use serde::Serialize;
use serde_json::value::RawValue;
use sqlx::types::Json;
use sqlx::PgConnection;
use tokio::sync::broadcast::Receiver;

use crate::error::TaskStatus;
use crate::event::Notification;
use crate::resource::Resources;
use crate::util::AsyncFnOnce;
use crate::worker::{SharedState, TaskData};
use crate::Config;

pub type QueryStream<'a> =
    BoxStream<'a, Result<sqlx::Either<QueryResult, sqlx::postgres::PgRow>, sqlx::Error>>;

#[derive(Copy, Clone, Debug, Default)]
pub struct QueryResult {
    pub rows_affected: u64,
}

impl From<sqlx::postgres::PgQueryResult> for QueryResult {
    fn from(value: sqlx::postgres::PgQueryResult) -> Self {
        Self {
            rows_affected: value.rows_affected(),
        }
    }
}

impl Extend<Self> for QueryResult {
    fn extend<T: IntoIterator<Item = Self>>(&mut self, iter: T) {
        self.rows_affected += iter.into_iter().map(|r| r.rows_affected).sum::<u64>();
    }
}

pub(crate) struct RecordedEvent {
    pub(crate) index: i32,
    pub(crate) label: String,
    pub(crate) value: Json<Box<RawValue>>,
}

/// A running workflow transaction.
pub struct Transaction {
    label: Cow<'static, str>,
    index: i32,

    // SAFETY NOTE:
    // When Some this stream contains a reference to conn. It must be cleared
    // before it is safe to access conn.
    stream: Option<QueryStream<'static>>,

    // We box this field so that it has a stable address for `stream` to refer
    // to.
    conn: Option<Box<sqlx::Transaction<'static, sqlx::Postgres>>>,

    /// The log messages emitted during this transaction.
    ///
    /// These will be committed to the database at the end of the transaction.
    pub logs: String,

    /// Kept for convenience on some methods.
    shared: Arc<SharedState>,
}

impl Transaction {
    fn new(label: Cow<'static, str>, index: i32, shared: Arc<SharedState>) -> Self {
        Self {
            label,
            index,
            stream: None,
            conn: None,
            logs: String::new(),
            shared,
        }
    }

    /// Access the label for the current transaction.
    pub fn label(&self) -> &str {
        &self.label
    }

    /// Get the index of this transaction within the workflow.
    pub fn index(&self) -> i32 {
        self.index
    }

    /// Access the database connection associated with this transaction.
    ///
    /// This will only exist if a database transaction was requested when the
    /// workflow transaction was entered.
    ///
    /// Note that calling this method will drop any in-progress query stream
    /// within the transaction.
    pub fn conn(&mut self) -> Option<&mut sqlx::Transaction<'static, sqlx::Postgres>> {
        // Clear the current query stream before accessing `conn`.
        self.stream = None;
        self.conn.as_deref_mut()
    }

    /// Take the database connection associated with this transaction.
    ///
    /// This will only exist if a database transaction was requested when the
    /// workflow transaction was entered.
    ///
    /// Note that calling this method will drop any in-progress query stream
    /// within the transaction.
    pub fn take_conn(&mut self) -> Option<sqlx::Transaction<'static, sqlx::Postgres>> {
        self.stream = None;
        self.conn.take().map(|c| *c)
    }

    /// Attach a new database connection to this transaction.
    ///
    /// This returns an error if this transaction already has a database
    /// transaction attached to it. This will also unconditionally reset any
    /// existing query output stream in this transaction.
    pub fn set_conn(
        &mut self,
        txn: sqlx::Transaction<'static, sqlx::Postgres>,
    ) -> anyhow::Result<()> {
        self.stream = None;
        if self.conn.is_some() {
            anyhow::bail!("transaction already had a database connection associated with it");
        }

        self.conn = Some(Box::new(txn));
        Ok(())
    }

    /// Access the output stream for the last query run within this transaction.
    pub fn stream<'t>(&'t mut self) -> Option<&'t mut QueryStream<'t>> {
        let stream = self.stream.as_mut()?;

        // SAFETY: The actual lifetime of the stream is 't. This is just
        // changing it         back to match reality instead of the
        // 'static we need for the         self-reference to be allowed.
        let stream: &'t mut QueryStream<'t> =
            unsafe { &mut *(stream as *mut QueryStream as *mut QueryStream<'t>) };

        Some(stream)
    }

    /// Take the output stream for the last query run within this transaction.
    pub fn take_stream(&mut self) -> Option<QueryStream<'_>> {
        self.stream.take()
    }

    /// Start a new query within this database transaction and store the stream
    /// of its results within the transaction for future use.
    ///
    /// This method is meant to be used when the results of the query need to be
    /// iterated over by the wasm module. If you just want to make a query in a
    /// plugin you can use sqlx directly.
    pub fn start_query<F>(&mut self, func: F) -> anyhow::Result<()>
    where
        F: for<'t> FnOnce(&'t mut sqlx::Transaction<'static, sqlx::Postgres>) -> QueryStream<'t>,
    {
        let Some(conn) = self.conn() else {
            anyhow::bail!("no database connection associated with the current transaction")
        };

        let stream: QueryStream = func(conn);

        // SAFETY: We ensure that self.stream does not outlive the transaction
        // it was         created from.
        let stream: QueryStream<'static> = unsafe { std::mem::transmute(stream) };
        self.stream = Some(stream);

        Ok(())
    }

    /// Write some logs out to the transaction log field.
    ///
    /// This method will automatically take care of truncating the logs if they
    /// are over the limit.
    pub fn write_logs(&mut self, message: &str) {
        let remaining = self
            .shared
            .config
            .max_log_bytes_per_transaction
            .saturating_sub(self.logs.len());
        let truncated = truncate_to_prev_char_boundary(message, remaining);

        self.logs.push_str(truncated);
    }
}

#[non_exhaustive]
pub struct Task {
    pub state: TaskState,
    pub plugins: anymap3::Map<dyn Any + Send>,
    pub resources: Resources,
}

pub struct TaskState {
    pub(crate) shared: Arc<SharedState>,
    worker_id: i64,

    task: TaskData,

    txn_index: i32,
    txn: Option<Transaction>,

    /// Recorded events that are known to have already completed.
    events: Vec<RecordedEvent>,
}

impl TaskState {
    pub(crate) fn new(
        shared: Arc<SharedState>,
        task: TaskData,
        worker_id: i64,
        mut events: Vec<RecordedEvent>,
    ) -> Self {
        // We want to pop items off the back of the events.
        events.reverse();

        Self {
            shared,
            task,
            worker_id,
            txn_index: 0,
            txn: None,
            events,
        }
    }
}

impl TaskState {
    /// Get the id of the current task.
    pub fn task_id(&self) -> i64 {
        self.task.id
    }

    /// Get the name of the current task.
    pub fn task_name(&self) -> &str {
        &self.task.name
    }

    /// Get the JSON data associated with the current task.
    pub fn task_data(&self) -> &RawValue {
        &self.task.data
    }

    /// Get the timestamp at which this task was created.
    pub fn task_created_at(&self) -> DateTime<Utc> {
        self.task.created_at
    }

    /// Get the worker id that we are currently runing on.
    ///
    /// Note that it is not safe to expose this to the workflow outside of a
    /// transaction because the worker that the workflow is running on may
    /// change out from underneath it.
    pub fn worker_id(&self) -> i64 {
        self.worker_id
    }

    /// Subscribe to notification events.
    pub fn subscribe_notifications(&self) -> Receiver<Notification> {
        self.shared.notifications.subscribe()
    }

    /// Subscribe to signals that notification events may have been lost and
    /// waiters should re-poll the database.
    pub(crate) fn subscribe_notification_resync(&self) -> Receiver<()> {
        self.shared.notification_resync.subscribe()
    }

    /// Access the database connection pool for the worker.
    pub fn pool(&self) -> &sqlx::PgPool {
        &self.shared.pool
    }

    pub(crate) fn storage(&self) -> &dyn crate::storage::Storage {
        &*self.shared.storage
    }

    /// Access the reqwest client for the worker.
    pub fn client(&self) -> &reqwest::Client {
        &self.shared.client
    }

    /// Access the durable runtime configuration.
    pub fn config(&self) -> &Config {
        &self.shared.config
    }

    /// Access the clock used by the runtime.
    pub fn clock(&self) -> &dyn crate::clock::Clock {
        &*self.shared.clock
    }

    /// Access the scheduler used by the runtime.
    pub fn scheduler(&self) -> &dyn crate::scheduler::Scheduler {
        &*self.shared.scheduler
    }

    /// Access the current transaction.
    pub fn transaction(&self) -> Option<&Transaction> {
        self.txn.as_ref()
    }

    /// Access the current transaction mutably.
    pub fn transaction_mut(&mut self) -> Option<&mut Transaction> {
        self.txn.as_mut()
    }
}

#[derive(Clone, Debug)]
pub struct TransactionOptions {
    label: Cow<'static, str>,
    database: bool,
}

impl TransactionOptions {
    pub fn new(label: impl Into<Cow<'static, str>>) -> Self {
        Self {
            label: label.into(),
            database: false,
        }
    }

    pub fn database(mut self, database: bool) -> Self {
        self.database = database;
        self
    }
}

impl TaskState {
    /// Assert that there is an active transaction right now and return said
    /// transaction.
    ///
    /// If this is run outside of a transaction then it will return an error so
    /// that the function can trap.
    pub fn assert_in_transaction(&mut self, operation: &str) -> anyhow::Result<&mut Transaction> {
        match self.transaction_mut() {
            Some(txn) => Ok(txn),
            None => {
                anyhow::bail!(
                    "attempted to run impure function `{operation}` outside of a transaction"
                )
            }
        }
    }

    /// Enter a new transaction.
    ///
    /// Returns the existing output data for this transaction, should the
    /// transaction already have been executed.
    ///
    /// # Errors
    /// This function will return an error if:
    /// * Any of the database queries result in an error.
    /// * The transaction index exceeds [`Config::max_workflow_events`] and this
    ///   transaction is not already recorded in the database.
    /// * The requested label does not match the one recorded in the database.
    pub async fn enter<T>(&mut self, mut options: TransactionOptions) -> anyhow::Result<Option<T>>
    where
        T: DeserializeOwned,
    {
        if let Some(value) = self.try_enter_cached(&options)? {
            return Ok(Some(value));
        }

        let is_db_txn = std::mem::take(&mut options.database);
        let mut tx = None;
        let mut conn;
        let conn: &mut PgConnection = if is_db_txn {
            let tx = tx.insert(self.pool().begin().await?);
            tx
        } else {
            conn = self.pool().acquire().await?;
            &mut conn
        };

        if let Some(value) = self.enter_impl(options, &mut *conn).await? {
            return Ok(Some(value));
        }

        if let Some(tx) = tx {
            let txn = self.transaction_mut().unwrap();
            txn.conn = Some(Box::new(tx));
        }

        Ok(None)
    }

    /// Return the label of the event recorded at the current transaction
    /// index, without consuming it.
    ///
    /// Returns `None` if no event has been recorded at this index yet, i.e.
    /// the workflow is executing past the end of its journal. This is used to
    /// recognize journals written by older runtimes whose sequence of events
    /// differs from the one the current runtime would record.
    ///
    /// # Errors
    /// This function will return an error if the database query fails.
    pub async fn recorded_label(&mut self) -> anyhow::Result<Option<String>> {
        if let Some(record) = self.events.last() {
            if record.index == self.txn_index {
                return Ok(Some(record.label.clone()));
            }
        }

        let mut conn = self.pool().acquire().await?;
        let record = self
            .shared
            .storage
            .fetch_event_at_index(&mut conn, self.task_id(), self.txn_index)
            .await?;

        Ok(record.map(|record| record.label))
    }

    /// Attempt to load the transaction value from the cached event history.
    fn try_enter_cached<T>(&mut self, options: &TransactionOptions) -> anyhow::Result<Option<T>>
    where
        T: DeserializeOwned,
    {
        let Some(record) = self.events.pop() else {
            return Ok(None);
        };

        if record.index != self.txn_index {
            self.events.clear();
            return Ok(None);
        }

        if record.label != options.label {
            self.events.clear();
            anyhow::bail!(
                "workflow execution is non-deterministic: stored event at index {} has label {:?} \
                 but the workflow requested {:?}",
                self.txn_index,
                record.label,
                options.label
            );
        }

        match serde_json::from_str(record.value.get()).with_context(|| {
            format!(
                "internal error: failed to deserialize internal event data of type `{}`",
                std::any::type_name::<T>()
            )
        }) {
            Ok(value) => {
                // Advance past the replayed event, mirroring the database hit
                // path in `enter_impl` (the guest does not call `exit` on
                // replay, so nothing else advances the index). Without this a
                // second cached `enter` would re-read this same event.
                self.txn_index += 1;
                Ok(Some(value))
            }
            Err(e) => {
                self.events.clear();
                Err(e)
            }
        }
    }

    async fn enter_impl<T>(
        &mut self,
        options: TransactionOptions,
        conn: &mut PgConnection,
    ) -> anyhow::Result<Option<T>>
    where
        T: DeserializeOwned,
    {
        if options.database {
            anyhow::bail!("database transactions are not supported for this operation");
        }

        if let Some(txn) = self.transaction() {
            anyhow::bail!(
                "attempted to start transaction {:?} while already within transaction {:?}",
                options.label,
                txn.label
            );
        }

        let record = self
            .shared
            .storage
            .fetch_event_at_index(&mut *conn, self.task_id(), self.txn_index)
            .await?;

        if let Some(record) = record {
            if record.label != options.label {
                anyhow::bail!(
                    "workflow execution is non-deterministic: stored event at index {} has label \
                     {:?} but the workflow requested {:?}",
                    self.txn_index,
                    record.label,
                    options.label
                );
            }

            self.txn_index += 1;
            let value: T = serde_json::from_str(record.value.get()).with_context(|| {
                format!(
                    "internal error: failed to deserialize internal event data of type `{}`",
                    std::any::type_name::<T>()
                )
            })?;

            Ok(Some(value))
        } else {
            let max_txn_index = self
                .config()
                .max_workflow_events
                .try_into()
                .unwrap_or(i32::MAX);

            if self.txn_index >= max_txn_index {
                anyhow::bail!(
                    "workflow exceeded the configured maximum number of allowed workflow \
                     transactions (configured limit is {})",
                    max_txn_index
                );
            }

            tracing::trace!(
                target: "durable_runtime::task::transaction",
                index = self.txn_index,
                label = &*options.label,
                "entering transaction"
            );

            self.txn = Some(Transaction::new(
                options.label,
                self.txn_index,
                self.shared.clone(),
            ));
            Ok(None)
        }
    }

    /// Exit the current transaction.
    ///
    /// # Errors
    /// This function will return an error if:
    /// * Any of the database queries within result in an error.
    /// * There is no current transaction.
    /// * The data could not be serialized to JSON.
    pub async fn exit<T>(&mut self, data: &T) -> anyhow::Result<()>
    where
        T: ?Sized + Serialize,
    {
        let txn = match self.transaction_mut() {
            Some(txn) => txn,
            None => anyhow::bail!("attempted to exit a transaction without having entered one"),
        };

        // If the transaction has a database connection then we need to use
        // that, otherwise grab a new connection from the pool.
        // exit_impl doesn't require that we be in a database
        // transaction, so there is no need to enter one if we are
        // not already in one.
        let mut tx = None;
        let mut conn;
        let conn: &mut PgConnection = match txn.take_conn() {
            Some(mut txn) => {
                // Check if the transaction is not in an aborted state by
                // running a query
                if sqlx::query("SELECT 1").execute(&mut *txn).await.is_ok() {
                    let tx = tx.insert(txn);
                    tx
                } else {
                    txn.rollback().await?;
                    conn = self.shared.pool.acquire().await?;
                    &mut conn
                }
            }
            _ => {
                conn = self.shared.pool.acquire().await?;
                &mut conn
            }
        };

        if let Err(e) = self.exit_impl(data, &mut *conn).await {
            if let Some(tx) = tx {
                let _ = tx.rollback().await;
            }

            return Err(e);
        }

        if let Some(tx) = tx {
            tx.commit().await?;
        }

        Ok(())
    }

    async fn exit_impl<T>(&mut self, data: &T, conn: &mut PgConnection) -> anyhow::Result<()>
    where
        T: ?Sized + Serialize,
    {
        let mut txn = match self.txn.take() {
            Some(txn) => txn,
            None => anyhow::bail!("attempted to exit a transaction without having entered one"),
        };

        if txn.conn().is_some() {
            anyhow::bail!("database transactions are not supported by this operation");
        }

        let logs;
        let message = if txn.logs.is_empty() {
            None
        } else {
            logs = std::mem::take(&mut txn.logs);

            if self.config().debug_emit_task_logs {
                eprint!("{logs}");
            }

            Some(logs)
        };

        // This complicated query here does a few different things:
        // 1. It inserts an event into the event table,
        // 2. It inserts a log event into the log table, and,
        // 3. It fetches the running_on field for the task we are currently
        //    running.
        //
        // Doing this all at once has multiple advantages:
        // - We avoid multiple roundtrips to the database.
        // - Since both inserts are conditional on running_on = worker_id, we
        //   can run this outside of a transaction with no issues.
        //
        // The task row is locked FOR SHARE, so the running_on check sees the
        // latest committed value. If our worker row is being deleted
        // concurrently, either the delete commits first and nothing is
        // inserted, or it waits for our transaction to commit and the task's
        // next owner replays the event (#133).
        let value = serde_json::value::to_raw_value(data)?;
        let running_on = self
            .shared
            .storage
            .commit_event_with_log(
                &mut *conn,
                self.task_id(),
                self.worker_id,
                self.txn_index,
                &txn.label,
                Json(&*value),
                message.as_deref(),
            )
            .await?;

        tracing::trace!(
            target: "durable_runtime::task::transaction",
            index = self.txn_index,
            label = &*txn.label,
            "exiting transaction"
        );

        if running_on != Some(self.worker_id) {
            // This task is no longer running on the current worker. Don't
            // commit anything, and abort the task.
            return Err(anyhow::Error::new(TaskStatus::NotScheduledOnWorker));
        }

        self.txn_index += 1;

        Ok(())
    }

    /// Mark the current transaction as suspended.
    ///
    /// This function will use the provided connection to do so. If the
    /// connection is part of a transaction you can ensure that other state has
    /// not been modified before committing the transaction.
    ///
    /// On success, returns a [`TaskStatus`] object that should be returned as
    /// an error. This is [`TaskStatus::NotScheduledOnWorker`] if the task is no
    /// longer running on this worker, in which case nothing was changed.
    pub async fn suspend(
        &mut self,
        conn: &mut PgConnection,
        timeout: Option<DateTime<Utc>>,
    ) -> anyhow::Result<TaskStatus> {
        let result = self
            .shared
            .storage
            .suspend_task(&mut *conn, self.task_id(), self.worker_id, timeout)
            .await?;

        if result.rows_affected() == 0 {
            return Ok(TaskStatus::NotScheduledOnWorker);
        }

        Ok(TaskStatus::Suspend)
    }

    /// Execute the provided function. If not in a transaction, then wrap it in
    /// a transaction, otherwise just executed it in the current transaction.
    pub async fn maybe_do_transaction_sync<F, T>(
        &mut self,
        options: TransactionOptions,
        func: F,
    ) -> anyhow::Result<T>
    where
        F: for<'t> FnOnce(&'t mut Self) -> anyhow::Result<T>,
        T: Serialize + DeserializeOwned + Send,
    {
        if options.database {
            anyhow::bail!("maybe_do_transaction_sync cannot request a database transaction");
        }

        if self.transaction().is_some() {
            return func(self);
        }

        let mut conn = self.pool().acquire().await?;
        if let Some(data) = self.enter_impl(options, &mut conn).await? {
            return Ok(data);
        }

        let data = func(self)?;

        self.exit_impl(&data, &mut conn).await?;

        Ok(data)
    }

    pub async fn do_transaction<F, T>(
        &mut self,
        options: TransactionOptions,
        func: F,
    ) -> anyhow::Result<T>
    where
        F: for<'t> FnOnce(&'t mut Self) -> BoxFuture<'t, anyhow::Result<T>> + Send + 'static,
        T: Serialize + DeserializeOwned + Send,
    {
        if let Some(data) = self.enter(options).await? {
            return Ok(data);
        }

        let data = match func.call((&mut *self,)).await {
            Ok(data) => data,
            Err(e) => {
                let mut txn = match self.txn.take() {
                    Some(txn) => txn,
                    None => anyhow::bail!(
                        "internal error: transaction removed the transaction data within the task \
                         context"
                    ),
                };

                if let Some(tx) = txn.take_conn() {
                    let _ = tx.rollback().await;
                }

                return Err(e);
            }
        };

        self.exit(&data).await?;
        Ok(data)
    }

    pub async fn maybe_do_transaction<F, T>(
        &mut self,
        options: TransactionOptions,
        func: F,
    ) -> anyhow::Result<T>
    where
        F: for<'t> FnOnce(&'t mut Transaction) -> BoxFuture<'t, anyhow::Result<T>> + Send + 'static,
        T: Serialize + DeserializeOwned + Send,
    {
        if let Some(txn) = self.transaction_mut() {
            return func.call((txn,)).await;
        }

        self.do_transaction(options, |task: &mut Self| {
            Box::pin(async move {
                let txn = task.transaction_mut().expect("task had no transaction");
                func.call((txn,)).await
            })
        })
        .await
    }
}

fn truncate_to_prev_char_boundary(s: &str, len: usize) -> &str {
    if len >= s.len() {
        return s;
    }

    let lower_bound = len.saturating_sub(3);
    let bytes = s.as_bytes();

    // Note that this is relative to lower_bound.
    let offset = bytes[lower_bound..=len]
        .iter()
        .copied()
        .rposition(|b| !(128..192).contains(&b))
        .unwrap();

    &s[..lower_bound + offset]
}

impl Deref for Task {
    type Target = TaskState;

    fn deref(&self) -> &Self::Target {
        &self.state
    }
}

impl DerefMut for Task {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.state
    }
}

#[cfg(test)]
mod tests {
    use super::truncate_to_prev_char_boundary;

    #[test]
    fn truncate_ascii() {
        let s = "hello world";

        assert_eq!(truncate_to_prev_char_boundary(s, 0), "");
        assert_eq!(truncate_to_prev_char_boundary(s, 2), "he");
        assert_eq!(truncate_to_prev_char_boundary(s, 8), "hello wo");
        assert_eq!(truncate_to_prev_char_boundary(s, s.len()), s);
        assert_eq!(truncate_to_prev_char_boundary(s, 100), s);
        assert_eq!(truncate_to_prev_char_boundary("", 0), "");
    }

    #[test]
    fn truncate_multibyte() {
        // Chars that are 1, 2, 3, and 4 bytes long, in various positions.
        for s in ["aé€😀", "😀€éa", "éééé", "€€€€", "😀😀😀😀"] {
            for len in 0..=s.len() {
                let expected = (0..=len).rev().find(|&i| s.is_char_boundary(i)).unwrap();

                assert_eq!(
                    truncate_to_prev_char_boundary(s, len),
                    &s[..expected],
                    "truncating {s:?} to {len} bytes"
                );
            }
        }
    }
}
