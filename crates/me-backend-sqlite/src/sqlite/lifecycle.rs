//! `impl Lifecycle for SqliteBackend` — a delivery and its effects in one transaction on the
//! write connection (#1025), over [`store::lifecycle`](crate::store::lifecycle).

use std::sync::Arc;

use async_trait::async_trait;
use me_types::types::Timestamp;

use super::SqliteBackend;
use crate::store::lifecycle::{self, ReceiptKey};
use me_storage::lifecycle::Lifecycle;
use me_types::error::Result;
use me_types::types::lifecycle::{Applied, Batch, BatchMode, DeliveryWrite, Injection, Keyed};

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
        items: Vec<Keyed>,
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
    async fn end_idle_segments(&self, idle_before: Timestamp, now: Timestamp) -> Result<usize> {
        self.block_write(move |c| lifecycle::end_idle_segments(c, idle_before, now))
            .await
    }

    // WRITE
    async fn record_injection(&self, injection: &Injection) -> Result<bool> {
        let injection = injection.clone();
        self.block_write(move |c| lifecycle::record_injection(c, &injection))
            .await
    }

    // WRITE
    async fn record_injection_or(
        &self,
        injection: &Injection,
        otherwise: me_storage::lifecycle::Otherwise,
    ) -> Result<bool> {
        let injection = injection.clone();
        self.block_write(move |c| lifecycle::record_injection_or(c, &injection, otherwise))
            .await
    }

    // READ
    async fn injection_held(&self, machine: &str, event_id: &str) -> Result<bool> {
        let (machine, event_id) = (machine.to_owned(), event_id.to_owned());
        self.block_read(move |c| lifecycle::injection_held(c, &machine, &event_id))
            .await
    }

    // READ
    async fn legacy_call_links(&self, machine: &str, rows: &[i64]) -> Result<Vec<(i64, i64)>> {
        let (machine, rows) = (machine.to_owned(), rows.to_vec());
        self.block_read(move |c| lifecycle::legacy_call_links(c, &machine, &rows))
            .await
    }
}
