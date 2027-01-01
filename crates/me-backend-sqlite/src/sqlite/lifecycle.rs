//! `impl Lifecycle for SqliteBackend` — a delivery and its effects in one transaction on the
//! write connection (#1025), over [`store::lifecycle`](crate::store::lifecycle).

use std::sync::Arc;

use async_trait::async_trait;
use me_types::types::Timestamp;

use super::SqliteBackend;
use crate::store::lifecycle::{self, ReceiptKey};
use crate::store::memory_folder;
use me_storage::lifecycle::Lifecycle;
use me_types::error::Result;
use me_types::types::lifecycle::{
    Applied, Batch, BatchMode, DeliveryWrite, FolderApplied, FolderWrite, Injection,
    InjectionStanding, Keyed,
};
use me_types::types::nightly::{HomeSignal, SegmentWork};

#[async_trait]
impl Lifecycle for SqliteBackend {
    // WRITE
    async fn record_delivery(
        &self,
        machine: &str,
        event_id: &str,
        body_sha256: &[u8; 32],
        received_at: Timestamp,
        write: DeliveryWrite,
    ) -> Result<Applied> {
        let machine = machine.to_owned();
        let event_id = event_id.to_owned();
        let body_sha256 = *body_sha256;
        let registry = Arc::clone(&self.upcaster_registry);
        let dim = self.embed_dim;
        self.block_write(move |c| {
            let key = ReceiptKey {
                machine: &machine,
                event_id: &event_id,
                body_sha256: &body_sha256,
                received_at,
            };
            lifecycle::record_delivery(c, &registry, dim, &key, &write)
        })
        .await
    }

    // WRITE
    async fn record_deliveries(
        &self,
        machine: &str,
        received_at: Timestamp,
        items: Arc<[Keyed]>,
        context: [u8; 32],
        mode: BatchMode,
    ) -> Result<Batch> {
        let machine = machine.to_owned();
        let registry = Arc::clone(&self.upcaster_registry);
        let dim = self.embed_dim;
        self.block_write(move |c| {
            lifecycle::record_deliveries(
                c,
                &registry,
                dim,
                &machine,
                received_at,
                &items,
                &context,
                mode,
            )
        })
        .await
    }

    // WRITE
    async fn sync_memory_folder(&self, folder: FolderWrite) -> Result<FolderApplied> {
        let registry = Arc::clone(&self.upcaster_registry);
        let dim = self.embed_dim;
        let applied = self
            .block_write(move |c| memory_folder::sync(c, &registry, dim, &folder))
            .await?;
        #[cfg(feature = "ann")]
        for id in &applied.expired {
            self.hnsw_notify_expire(*id);
        }
        Ok(applied)
    }

    // WRITE
    async fn end_idle_segments(&self, idle_before: Timestamp, now: Timestamp) -> Result<usize> {
        self.block_write(move |c| lifecycle::end_idle_segments(c, idle_before, now))
            .await
    }

    // READ
    async fn pending_segments(&self) -> Result<Vec<i64>> {
        self.block_read(lifecycle::pending_segments).await
    }

    // READ
    async fn session_work(&self, id: i64, listed: &[i64]) -> Result<Vec<SegmentWork>> {
        let listed = listed.to_vec();
        self.block_read(move |c| lifecycle::session_work(c, id, &listed))
            .await
    }

    // READ
    async fn nightly_signals(&self, homes: &[i64]) -> Result<Vec<HomeSignal>> {
        let homes = homes.to_vec();
        self.block_read(move |c| crate::store::nightly::signals(c, &homes))
            .await
    }

    // WRITE
    async fn record_injection(&self, injection: &Injection) -> Result<bool> {
        let injection = injection.clone();
        self.block_write(move |c| lifecycle::record_injection(c, &injection))
            .await
    }

    // READ
    async fn injection_standing(
        &self,
        machine: &str,
        event_id: &str,
        facts: &[i64],
    ) -> Result<InjectionStanding> {
        let (machine, event_id) = (machine.to_owned(), event_id.to_owned());
        let facts = facts.to_vec();
        self.block_read(move |c| lifecycle::injection_standing(c, &machine, &event_id, &facts))
            .await
    }

    // READ
    async fn legacy_call_links(&self, machine: &str, rows: &[i64]) -> Result<Vec<(i64, i64)>> {
        let (machine, rows) = (machine.to_owned(), rows.to_vec());
        self.block_read(move |c| lifecycle::legacy_call_links(c, &machine, &rows))
            .await
    }
}
