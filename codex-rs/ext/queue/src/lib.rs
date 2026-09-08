//! Durable, storage-neutral user-message queue and idle dispatch.

// Match codex-core's limit for structural Send/Sync proofs through ThreadManager.
#![recursion_limit = "256"]

use std::sync::Arc;

use codex_extension_api::ExtensionRegistryBuilder;

mod inventory;
mod service;

pub use service::EnqueueRequest;
pub use service::QueueServiceError;
pub use service::QueuedItem;
pub use service::QueuedItemService;

/// Registers the caller-owned queue before lower-priority idle contributors.
pub fn install<C>(registry: &mut ExtensionRegistryBuilder<C>, service: Arc<QueuedItemService>)
where
    C: Send + Sync + 'static,
{
    let watcher = Arc::downgrade(&service);
    registry.thread_lifecycle_contributor(service);
    tokio::spawn(QueuedItemService::watch_external_messages(watcher));
}

/// Registers inventory after goals using the same user-queue dispatch lease.
pub fn install_inventory_fallback<C>(
    registry: &mut ExtensionRegistryBuilder<C>,
    service: Arc<QueuedItemService>,
) where
    C: Send + Sync + 'static,
{
    registry.thread_lifecycle_contributor(Arc::new(inventory::MailboxInventoryFallback(service)));
}
