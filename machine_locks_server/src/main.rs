// SPDX-FileCopyrightText: 2026 UNSW
//
// SPDX-License-Identifier: BSD-2-Clause
mod auth;
mod routes;

use std::{
    collections::{HashMap, HashSet},
    str::FromStr,
    sync::{Arc, Mutex},
    time::Duration,
};

use anyhow::Result;
use axum::{http::StatusCode, middleware::from_fn_with_state, response::IntoResponse};
use chrono::Utc;
use log::{LevelFilter, error, info};
use openidconnect::{
    ClientId, IssuerUrl, JsonWebKeySetUrl,
    core::{CoreJsonWebKey, CoreJsonWebKeySet},
    reqwest::redirect::Policy,
};
use sqlx::{
    ConnectOptions, Executor, QueryBuilder, Sqlite, SqlitePool, migrate, query,
    sqlite::{SqliteConnectOptions, SqliteJournalMode, SqliteSynchronous},
};
use tokio::{net::TcpListener, sync::broadcast};

use crate::routes::router;

#[derive(Debug, Clone)]
struct AuthState {
    keys: Vec<CoreJsonWebKey>,
    client_ids: HashSet<ClientId>,
    issuer_urls: HashSet<IssuerUrl>,
}

#[derive(Debug, Clone)]
struct AppState {
    db: SqlitePool,
    /// Map from machine ID -> channel, where a broadcast indicates a change in the queue
    /// Broadcast is sent whenever a lock is released
    machine_channels: Arc<Mutex<HashMap<i64, broadcast::Sender<()>>>>,
    auth: Option<AuthState>,
}

impl AppState {
    fn get_or_create_sender(&self, machine_id: i64) -> broadcast::Sender<()> {
        let mut channels = self.machine_channels.lock().unwrap();
        let channel = channels.get(&machine_id);
        match channel {
            Some(sender) => sender.clone(),
            None => {
                let (sender, _) = broadcast::channel(4096);
                channels.insert(machine_id, sender.clone());
                sender
            }
        }
    }

    /// Advances queues corresponding to supplied machines, including
    /// broadcasting changes. It is sound to call this with queues that don't
    /// actually have released machines: this operation is idempotent.
    async fn advance_released_machines(
        &self,
        machines: impl Iterator<Item = i64>,
    ) -> AppResult<()> {
        for machine in machines {
            self.advance_queue(machine).await?;
            // Notify
            let sender = self.get_or_create_sender(machine);
            let _ = sender.send(()); // Sending may fail if there are no listeners on the channel, that is OK
        }

        Ok(())
    }

    /// Releases expired locks, advancing the queue for affected machines
    /// and broadcasting the release.
    async fn release_expired_locks(&self) -> AppResult<()> {
        let now = Utc::now().naive_utc();
        let mut tx = self.db.begin_with("BEGIN IMMEDIATE").await?;

        // release tickets
        let tickets = query!(
            "UPDATE tickets SET
                released_lock_at = ?1
                WHERE released_lock_at IS NULL
                AND acquired_lock_at IS NOT NULL
                AND datetime(?1) > datetime(acquired_lock_at, timeout || ' seconds')
            RETURNING tickets.machine_id",
            now,
        )
        .fetch_all(&mut *tx)
        .await?;

        // release jobs referencing released tickets
        query!(
            // release job if there is no ticket where not released
            "UPDATE jobs SET released_lock_at = ? WHERE jobs.released_lock_at IS NULL
                AND NOT EXISTS (
                    SELECT 1 FROM tickets WHERE
                        tickets.job_id = jobs.id
                        AND tickets.released_lock_at IS NULL
            )",
            now
        )
        .execute(&mut *tx)
        .await?;

        tx.commit().await?;

        self.advance_released_machines(tickets.iter().map(|ticket| ticket.machine_id))
            .await?;

        Ok(())
    }

    /// Atomically advances the queue
    async fn advance_queue(&self, machine_id: i64) -> AppResult<()> {
        let now = Utc::now().naive_utc();
        let mut tx = self.db.begin_with("BEGIN IMMEDIATE").await?;

        // set tickets at front of this machine's queue to waiting
        query!(
            "UPDATE tickets SET
            waiting_since = ?1
            WHERE id = ( -- next row to acquire
                SELECT id from tickets
                WHERE acquired_lock_at IS NULL AND machine_id = ?2
                    AND waiting_since IS NULL AND released_lock_at IS NULL
                ORDER BY priority DESC, job_id ASC
                LIMIT 1
            ) AND NOT EXISTS ( -- no job currently holds lock
                SELECT 1 FROM tickets
                WHERE released_lock_at IS NULL AND machine_id = ?2
                AND (acquired_lock_at IS NOT NULL OR waiting_since IS NOT NULL)
            )",
            now,
            &machine_id
        )
        .execute(&mut *tx)
        .await?;

        // acquire a job only if all tickets for that job are in waiting state.
        let jobs = query!(
            // acquire job if there is no ticket where not waiting
            "UPDATE jobs SET acquired_lock_at = ? WHERE jobs.acquired_lock_at IS NULL
                AND NOT EXISTS (
                    SELECT 1 FROM tickets WHERE
                        tickets.job_id = jobs.id
                        AND tickets.waiting_since IS NULL
            )
            RETURNING jobs.id",
            now
        )
        .fetch_all(&mut *tx)
        .await?;

        // set tickets belonging to acquired jobs to acquired
        if !jobs.is_empty() {
            let mut query_builder = QueryBuilder::new("UPDATE tickets SET acquired_lock_at = ");
            query_builder
                .push_bind(now)
                .push(" WHERE tickets.job_id IN (");

            let mut separated = query_builder.separated(", ");
            for job in jobs {
                separated.push_bind(job.id);
            }
            separated.push_unseparated(") ");
            query_builder.build().execute(&mut *tx).await?;
        }

        tx.commit().await.map(|_| ()).map_err(Into::into)
    }

    async fn validate_machine_available<'c, E>(&self, machine_id: i64, tx: E) -> AppResult<()>
    where
        E: Executor<'c, Database = Sqlite>,
    {
        query!(
            "SELECT available FROM machines WHERE id = ? AND available = TRUE",
            machine_id
        )
        .fetch_one(tx)
        .await
        .map(|_| ())
        .map_err(|_| AppError(StatusCode::NOT_FOUND))
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    let _ = dotenvy::dotenv(); // Load additional env vars from a .env file
    env_logger::init();

    // Initialise db
    let options = SqliteConnectOptions::from_str(&dotenvy::var("DATABASE_URL")?)?
        .log_slow_statements(LevelFilter::Warn, Duration::from_millis(100))
        .journal_mode(SqliteJournalMode::Wal)
        .synchronous(SqliteSynchronous::Normal)
        .create_if_missing(true);
    let pool = SqlitePool::connect_with(options).await?;
    migrate!().run(&pool).await?;

    let client = openidconnect::reqwest::ClientBuilder::new()
        .redirect(Policy::none())
        .build()?;

    let auth = if dotenvy::var("DISABLE_AUTH").ok().as_deref() != Some("true") {
        // Load keys
        info!("Loading JWKS keys");
        let mut keys = vec![];

        for url in dotenvy::var("JWKS_URLS")?.split(",") {
            let jwks =
                CoreJsonWebKeySet::fetch_async(&JsonWebKeySetUrl::new(url.to_owned())?, &client)
                    .await?;
            keys.extend(jwks.keys().iter().cloned());
        }
        Some(AuthState {
            keys,
            client_ids: dotenvy::var("CLIENT_IDS")?
                .split(",")
                .map(|id| ClientId::new(id.to_owned()))
                .collect(),
            issuer_urls: dotenvy::var("ISSUER_URLS")?
                .split(",")
                .flat_map(|url| IssuerUrl::new(url.to_owned()).into_iter())
                .collect(),
        })
    } else {
        None
    };

    let state = AppState {
        db: pool,
        machine_channels: Arc::new(Mutex::new(HashMap::new())),
        auth,
    };

    let app = router()
        .route_layer(from_fn_with_state(state.clone(), auth::layer))
        .with_state(state);

    let port = dotenvy::var("PORT")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(3000u16);

    let listener = TcpListener::bind(("0.0.0.0", port)).await?;
    info!("Serving at http://localhost:{}", port);
    axum::serve(listener, app).await?;
    Ok(())
}

struct AppError(pub StatusCode);
type AppResult<T> = Result<T, AppError>;

impl<E> From<E> for AppError
where
    E: Into<anyhow::Error>,
{
    fn from(err: E) -> Self {
        error!("error response: {}", err.into());
        Self(StatusCode::INTERNAL_SERVER_ERROR)
    }
}

impl IntoResponse for AppError {
    fn into_response(self) -> axum::response::Response {
        self.0.into_response()
    }
}
