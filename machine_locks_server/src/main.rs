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
    sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions, SqliteSynchronous},
};
use tokio::{net::TcpListener, sync::broadcast, task, time};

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
        self.advance_queue().await?;
        for machine in machines {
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
    async fn advance_queue(&self) -> AppResult<()> {
        let now = Utc::now().naive_utc();
        let mut tx = self.db.begin_with("BEGIN IMMEDIATE").await?;

        // When all tickets for the job are in the "wavefront" (all of them are
        // at the front of their respective queues), then set the job to acquired.
        let acquired_jobs = query!(
            "UPDATE jobs
                SET acquired_lock_at = ?
            WHERE
                NOT EXISTS (
                    SELECT id FROM tickets
                    WHERE tickets.job_id = jobs.id
                    EXCEPT SELECT id FROM wavefront
            ) RETURNING id",
            now
        )
        .fetch_all(&mut *tx)
        .await?;

        // set tickets belonging to acquired jobs to acquired
        if !acquired_jobs.is_empty() {
            let mut query_builder = QueryBuilder::new("UPDATE tickets SET acquired_lock_at = ");
            query_builder
                .push_bind(now)
                .push(" WHERE tickets.job_id IN (");

            let mut separated = query_builder.separated(", ");
            for job in acquired_jobs {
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
    let pool = SqlitePoolOptions::new()
        // A single connection is used to simplify reasoning about database-specific
        // locking semantics. It also means that `BEGIN IMMEDIATE` can never fail.
        .max_connections(1)
        .connect_with(options)
        .await?;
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

    // Setup background task to clean up timed out jobs
    let state_cloned = state.clone();
    task::spawn(async move {
        let mut interval = time::interval(Duration::from_secs(5));
        interval.set_missed_tick_behavior(time::MissedTickBehavior::Delay);

        loop {
            interval.tick().await;
            let _ = state_cloned.release_expired_locks().await;
        }
    });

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
