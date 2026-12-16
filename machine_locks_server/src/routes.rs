// SPDX-FileCopyrightText: 2026 UNSW
//
// SPDX-License-Identifier: BSD-2-Clause

//!
//! Provided routes (not all implemented):
//! - Get pools
//! - [GET /machines]               Get machines
//! - [GET /machines/<id>/jobs]     Get jobs for a machine
//! - [GET /jobs]                   Get system job list
//! - Post job to pool
//! - [POST /jobs]                  Create a new job
//! - [GET /jobs/<id>/poll]         Poll job
//! - [POST /jobs/<id>/release]     Release job
//! - [DELETE /jobs/<id>]           Cancel job
//! - Forcibly cancel all jobs for machine
//!
//! - [POST /machines]              Create machine
//! - Edit machine
//! - [DELETE /machines/<id>]       Delete machine
//! - Create pool
//! - Edit pool
//! - Delete pool

use std::{env, time::Duration};

use axum::{
    Extension, Json, Router,
    extract::{Path, State},
    http::StatusCode,
    response::IntoResponse,
    routing::{delete, get, post},
};
use chrono::Utc;
use futures::future::select_all;
use serde_json::json;
use sqlx::{QueryBuilder, query, query_as};
use tokio::time::timeout;

use crate::{AppError, AppResult, AppState, auth::AuthContext};
use common::{Job, JobInfo, Machine, PollStatus};

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/machines", get(get_machines).post(create_machine))
        .route("/machines/locked", get(get_locked_machines))
        .route("/machines/by-name/{name}", get(get_machine_by_name))
        .route("/machines/{machine_id}", delete(delete_machine))
        .route("/machines/{machine_id}/jobs", get(get_machine_jobs))
        .route("/jobs", get(get_jobs).post(create_job))
        .route("/jobs/{job_id}", delete(cancel_job))
        .route("/jobs/{job_id}/poll", get(poll_job))
        .route("/jobs/{job_id}/release", post(release_job))
}

async fn get_machine_by_name(
    State(state): State<AppState>,
    Path((name,)): Path<(String,)>,
) -> AppResult<impl IntoResponse> {
    Ok(Json(
        query_as!(
            Machine,
            "
        SELECT * FROM machines
        WHERE name = ?
        LIMIT 1
    ",
            name
        )
        .fetch_one(&state.db)
        .await
        .map_err(|e| match e {
            sqlx::Error::RowNotFound => AppError(StatusCode::NOT_FOUND),
            e => e.into(),
        })?,
    ))
}

/// This endpoint will return jobs in the queue for the machine,
/// with the current job first in the list
async fn get_machine_jobs(
    State(state): State<AppState>,
    Path((id,)): Path<(i64,)>,
) -> AppResult<impl IntoResponse> {
    // Don't send stale data to client
    state.release_expired_locks().await?;

    Ok(Json(
        query_as!(
            Job,
            "
        SELECT jobs.* FROM jobs
        JOIN tickets ON tickets.job_id = jobs.id
        WHERE tickets.machine_id = ? AND tickets.released_lock_at IS NULL
        GROUP BY jobs.id
        ORDER BY priority DESC, jobs.id ASC
    ",
            id
        )
        .fetch_all(&state.db)
        .await?,
    ))
}

async fn get_machines(State(state): State<AppState>) -> AppResult<impl IntoResponse> {
    Ok(Json(
        query_as!(
            Machine,
            "
        SELECT * FROM machines
    "
        )
        .fetch_all(&state.db)
        .await?,
    ))
}

async fn get_locked_machines(State(state): State<AppState>) -> AppResult<impl IntoResponse> {
    Ok(Json(
        query_as!(
            Machine,
            "
        SELECT m.* FROM machines m
        JOIN tickets t ON m.id = t.machine_id
        WHERE t.released_lock_at IS NULL
            AND t.acquired_lock_at IS NOT NULL
        GROUP BY m.id
    "
        )
        .fetch_all(&state.db)
        .await?,
    ))
}

async fn create_machine(
    State(state): State<AppState>,
    Json(machine): Json<Machine>,
) -> AppResult<impl IntoResponse> {
    let machine = query!(
        "INSERT INTO machines (
            available,
            name,
            poweroff_name,
            arch,
            sel4_plat,
            isa,
            soc,
            cpu,
            cores,
            ram,
            max_clk,
            num_files,
            linux_num_files,
            pxe_linux,
            dtb
        ) VALUES
        (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
        RETURNING id",
        machine.available,
        machine.name,
        machine.poweroff_name,
        machine.arch,
        machine.sel4_plat,
        machine.isa,
        machine.soc,
        machine.cpu,
        machine.cores,
        machine.ram,
        machine.max_clk,
        machine.num_files,
        machine.linux_num_files,
        machine.pxe_linux,
        machine.dtb
    )
    .fetch_one(&state.db)
    .await?;

    Ok(Json(json!({
        "id": machine.id
    })))
}

async fn delete_machine(
    State(state): State<AppState>,
    Path((id,)): Path<(i64,)>,
) -> AppResult<impl IntoResponse> {
    query!("DELETE FROM machines WHERE id = ?", id)
        .execute(&state.db)
        .await?;
    Ok(())
}

async fn get_jobs(State(state): State<AppState>) -> AppResult<impl IntoResponse> {
    Ok(Json(
        query_as!(Job, "SELECT * FROM jobs")
            .fetch_all(&state.db)
            .await?,
    ))
}

async fn create_job(
    State(state): State<AppState>,
    ctx: Option<Extension<AuthContext>>,
    Json(job_info): Json<JobInfo>,
) -> AppResult<impl IntoResponse> {
    if job_info.machines.is_empty() {
        return Err(AppError(StatusCode::BAD_REQUEST));
    }
    // This is only None when the server has authentication disabled
    let owner = if let Some(Extension(AuthContext(claims))) = ctx {
        &claims
            .preferred_username()
            .ok_or(AppError(StatusCode::BAD_REQUEST))?
            .to_string()
    } else {
        "default"
    };

    let mut tx = state.db.begin_with("BEGIN IMMEDIATE").await?;

    for machine in &job_info.machines {
        state
            .validate_machine_available(*machine, &mut *tx)
            .await
            .map_err(|_| AppError(StatusCode::NOT_FOUND))?;
    }

    let job = query!(
        "INSERT INTO jobs (timeout, priority, job_name, owner) VALUES
        (?, ?, ?, ?)
        RETURNING id",
        job_info.job.timeout,
        job_info.job.priority,
        job_info.job.job_name,
        owner,
    )
    .fetch_one(&mut *tx)
    .await?;

    // Tickets for each machine.
    // Should be created in the same transaction as the job or
    // else the job could get released as all of the 0 tickets would
    // be considered released.
    let mut query_builder =
        QueryBuilder::new("INSERT INTO tickets (timeout, priority, job_id, machine_id) ");

    query_builder.push_values(job_info.machines.iter(), |mut b, machine| {
        b.push_bind(job_info.job.timeout)
            .push_bind(job_info.job.priority)
            .push_bind(job.id)
            .push_bind(machine);
    });

    query_builder.build().execute(&mut *tx).await?;

    tx.commit().await?;

    Ok(Json(json!({
        "id": job.id
    })))
}

async fn cancel_job(
    State(state): State<AppState>,
    Path((id,)): Path<(i64,)>,
) -> AppResult<impl IntoResponse> {
    query!(
        "DELETE FROM jobs WHERE id = ?
        AND acquired_lock_at IS NULL",
        id
    )
    .execute(&state.db)
    .await?;
    Ok(())
}

async fn release_job(
    State(state): State<AppState>,
    Path((id,)): Path<(i64,)>,
) -> AppResult<impl IntoResponse> {
    let mut tx = state.db.begin_with("BEGIN IMMEDIATE").await?;

    let now = Utc::now().naive_utc();
    let job = query_as!(
        Job,
        "UPDATE jobs
            SET released_lock_at = ?
        WHERE id = ?
        RETURNING id as \"id!\",
                    created_at,
                    acquired_lock_at,
                    released_lock_at,
                    timeout,
                    priority,
                    job_name,
                    owner",
        now,
        id
    )
    .fetch_one(&mut *tx)
    .await?;

    let tickets = query!(
        "UPDATE tickets
            SET released_lock_at = ?
            WHERE job_id = ?
            RETURNING machine_id
        ",
        now,
        id
    )
    .fetch_all(&mut *tx)
    .await?;

    tx.commit().await?;

    state
        .advance_released_machines(tickets.iter().map(|ticket| ticket.machine_id))
        .await?;

    Ok(Json(job))
}

async fn poll_job(
    State(state): State<AppState>,
    Path((id,)): Path<(i64,)>,
) -> AppResult<Json<PollStatus>> {
    let timeout_result = timeout(
        Duration::from_secs(
            env::var("SERVER_POLL_PERIOD")
                .ok()
                .and_then(|s| s.parse().ok())
                .unwrap_or(30),
        ),
        async {
            let tickets = query!("SELECT machine_id FROM tickets WHERE job_id = ?", id)
                .fetch_all(&state.db)
                .await?;

            // Cancel job immediately if any of the machines was marked as unavailable
            for ticket in &tickets {
                if state
                    .validate_machine_available(ticket.machine_id, &state.db)
                    .await
                    .is_err()
                {
                    query!("DELETE FROM jobs WHERE id = ?", id)
                        .execute(&state.db)
                        .await?;
                    return Err(AppError(StatusCode::NOT_FOUND));
                }
            }

            // Manually advance queue once at the start, rest is handled by
            // releasing expired locks.
            for ticket in &tickets {
                state.advance_queue(ticket.machine_id).await?;
            }

            let mut receivers: Vec<_> = tickets
                .iter()
                .map(|ticket| state.get_or_create_sender(ticket.machine_id).subscribe())
                .collect();

            loop {
                state.release_expired_locks().await?;

                let job = query_as!(Job, "SELECT * FROM jobs WHERE id = ?", id)
                    .fetch_one(&state.db)
                    .await
                    .map_err(|_| AppError(StatusCode::NOT_FOUND))?;

                if job.released_lock_at.is_some() {
                    return Ok(Json(PollStatus::JobTimedOut(job)));
                }

                if job.acquired_lock_at.is_some() {
                    return Ok(Json(PollStatus::JobReady(job)));
                }

                select_all(
                    receivers
                        .iter_mut()
                        .map(|receiver| Box::pin(receiver.recv())),
                )
                .await
                .0?;
            }
        },
    )
    .await;

    match timeout_result {
        Err(_) => Ok(Json(PollStatus::Waiting)), // The operation timed out
        Ok(inner) => inner,                      // Pass through the operation of the timeout
    }
}
