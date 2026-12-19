// SPDX-License-Identifier: GPL-3.0-or-later
//! One working hub on a PostgreSQL database at a time. Sockets, sign-in codes and limits are in a hub's memory, so two
//! that both worked would each tell only the devices connected to it. A second hub waits (not ready, `monitor`) and
//! takes over when the first is gone: that is how a new version replaces the old one, and what a spare is for.
//!
//! The lease is an advisory lock on a connection of its own. PostgreSQL lets it go by itself when the connection ends,
//! so nothing has to be cleaned up after a hub that was killed. It needs a session of its own: not through PgBouncer
//! in transaction mode.

use std::time::Duration;

use sqlx::{Connection, PgConnection};
use tokio::sync::watch;

use crate::db::{Error, PgSettings, Result};

const EVERY: Duration = Duration::from_secs(5);
/// A database that does not answer for this long is asked on a new connection.
const ANSWER: Duration = Duration::from_secs(5);
/// How long another hub may have the lease before this one, which had it, gives up.
const LOST_AFTER: u32 = 3;

pub struct Lease {
    lost: watch::Receiver<bool>,
    stop: Option<tokio::sync::oneshot::Sender<()>>,
    task: tokio::task::JoinHandle<()>,
}

struct Holder {
    settings: PgSettings,
    /// Named in `pg_stat_activity`, so that this hub knows its own broken connection from another hub.
    name: String,
}

impl Holder {
    async fn connect(&self) -> Result<PgConnection> {
        let options = self.settings.options()?.application_name(&self.name);
        tokio::time::timeout(ANSWER, PgConnection::connect_with(&options))
            .await
            .map_err(|_| Error::from(sqlx::Error::PoolTimedOut))?
            .map_err(Error::from)
    }

    async fn lock(&self, conn: &mut PgConnection) -> Result<bool> {
        let asked = sqlx::query_scalar("SELECT pg_try_advisory_lock(hashtextextended('ondaero-hub-lease', 0))");
        Ok(asked.fetch_one(conn).await?)
    }

    /// The lock on a new connection, if it is free. One still held by a broken connection of this same hub is taken
    /// from it.
    async fn take(&self) -> Result<Option<PgConnection>> {
        let mut conn = self.connect().await?;
        if self.lock(&mut conn).await? {
            return Ok(Some(conn));
        }
        sqlx::query(
            "SELECT pg_terminate_backend(a.pid) FROM pg_stat_activity a \
             WHERE a.application_name = $1 AND a.pid <> pg_backend_pid()",
        )
        .bind(&self.name)
        .execute(&mut conn)
        .await?;
        Ok(self.lock(&mut conn).await?.then_some(conn))
    }
}

impl Lease {
    /// Waits until this hub is the one that works.
    pub async fn take(settings: PgSettings) -> std::result::Result<Lease, String> {
        let holder = Holder {
            settings,
            name: format!("ondaero-hub lease {}", crate::random::token_urlsafe(9)),
        };
        let mut said = false;
        let mut conn = loop {
            match holder.take().await {
                Ok(Some(conn)) => break conn,
                Ok(None) => {
                    if !said {
                        tracing::info!("another hub works on this database: waiting to take over");
                    }
                }
                Err(error) if error.is_unavailable() => {
                    if !said {
                        tracing::warn!("waiting for the database: {error}");
                    }
                }
                Err(error) => return Err(format!("the database: {error}")),
            }
            said = true;
            tokio::time::sleep(Duration::from_secs(1)).await;
        };
        let (tell, lost) = watch::channel(false);
        let (stop, mut stopped) = tokio::sync::oneshot::channel();
        let task = tokio::spawn(async move {
            loop {
                tokio::select! {
                    () = tokio::time::sleep(EVERY) => {}
                    _ = &mut stopped => {
                        // Let go at once, so that a waiting hub need not notice a dead connection first.
                        let _ = tokio::time::timeout(ANSWER, conn.close()).await;
                        return;
                    }
                }
                if matches!(tokio::time::timeout(ANSWER, conn.ping()).await, Ok(Ok(()))) {
                    continue;
                }
                tracing::warn!("the lease's connection broke: taking it again");
                let mut taken = 0;
                conn = loop {
                    match holder.take().await {
                        Ok(Some(conn)) => break conn,
                        Ok(None) => {
                            taken += 1;
                            if taken >= LOST_AFTER {
                                tell.send_replace(true);
                                return;
                            }
                        }
                        // While the database is away nobody else can have the lease either.
                        Err(error) => tracing::warn!("the lease waits for the database: {error}"),
                    }
                    tokio::time::sleep(Duration::from_secs(1)).await;
                };
                tracing::info!("the lease is this hub's again");
            }
        });
        Ok(Lease {
            lost,
            stop: Some(stop),
            task,
        })
    }

    /// Returns if another hub took over.
    pub async fn lost(&mut self) {
        if self.lost.wait_for(|lost| *lost).await.is_err() {
            std::future::pending::<()>().await;
        }
    }

    pub async fn give_up(mut self) {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
        let _ = tokio::time::timeout(ANSWER * 2, self.task).await;
    }
}
