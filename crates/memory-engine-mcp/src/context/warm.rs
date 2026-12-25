//! Keep what a session start reads in memory (#1228). Starts can come hours apart; by then the store's
//! pages have left RAM, and the searches of a start that reads them back from disk miss its
//! deadline. Every few minutes this reads, for the Homes last worked in, what a start reads.
//!
//! It runs inside the server, because a start also needs the server's own memory. It writes
//! nothing and never calls the embedder: at most one query embed may be outstanding, and a start
//! that found the slot taken would lose its vector search.

use std::sync::Arc;
use std::time::{Duration, Instant};

use memory_engine::error::MemoryError;
use memory_engine::types::search::SearchMode;
use tokio::sync::watch;
use tokio::time::MissedTickBehavior;

use super::{Marks, Progress, Retrieval, general_query};
use crate::home::Home;
use crate::server::MemoryMcpServer;
use crate::tools::recall::fts_terms;

/// How often the Homes are read again: starts a few minutes apart kept their pages in memory
/// through a day of backups (2026-12-22), and starts an hour apart did not.
const EVERY: Duration = Duration::from_secs(300);
/// The Homes read, those with the newest work first: as many as a week's starts came from.
const HOMES: usize = 8;

/// What a cycle read.
#[derive(Debug)]
pub(super) struct Warmed {
    pub(super) homes: Vec<String>,
    /// The candidates its searches found.
    pub(super) candidates: usize,
}

/// Read the recent Homes at once, then every [`EVERY`], until the task is dropped.
pub async fn run(server: MemoryMcpServer) {
    let mut ticks = tokio::time::interval(EVERY);
    ticks.set_missed_tick_behavior(MissedTickBehavior::Delay);
    loop {
        ticks.tick().await;
        let began = Instant::now();
        match cycle(&server).await {
            // A long cycle is one that read the disk.
            Ok(warmed) => tracing::info!(
                homes = warmed.homes.len(),
                candidates = warmed.candidates,
                ms = began.elapsed().as_millis(),
                "read what a session start reads"
            ),
            Err(error) => tracing::warn!(
                class = crate::lifecycle::error_class(&error),
                "the keep-warm read failed; retrying at the next tick"
            ),
        }
    }
}

/// One read at a time, so the other read connections stay free for the starts.
pub(super) async fn cycle(server: &MemoryMcpServer) -> Result<Warmed, MemoryError> {
    let engine = &server.engine;
    let user = Home::User.path(&server.user);
    let homes = engine.recent_homes(HOMES).await?;
    let mut candidates = 0;
    for home in &homes {
        let retrieval = Retrieval {
            server: server.clone(),
            marks: Arc::new(Marks::new(Instant::now())),
        };
        let (seed, _) = retrieval
            .seed(home, &watch::channel(Progress::default()).0)
            .await?;
        // The general search reads all that the durable one does.
        if let Some(terms) = fts_terms(&seed) {
            let query = general_query(home, &user).text(terms);
            let found = engine
                .execute_query(&query.search_mode(SearchMode::Fts))
                .await?;
            candidates += found.results.len();
        }
        if server.embedder.is_some() {
            // Any vector reads every vector of the Home.
            let query = general_query(home, &user).embedding(vec![1.0; engine.embed_dim()]);
            let found = engine
                .execute_query(&query.search_mode(SearchMode::Vector))
                .await?;
            candidates += found.results.len();
        }
    }
    Ok(Warmed { homes, candidates })
}
