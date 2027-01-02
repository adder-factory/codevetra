//! Only the block cache crosses project boundaries. A writer must be able
//! to drain its own write-buffer manager even when every other DB is idle.

use super::{
    Arc, Cache, Mutex, Result, RocksError, StorePolicy, WriteBufferManager, block_cache, operation,
};
use std::sync::Weak;

pub(super) fn shared_cache(policy: StorePolicy) -> Result<Arc<Cache>> {
    // A store retains the handle through DB close. No open, recovery, read
    // or write runs under this lock, and the last close releases the cache.
    static LIVE: Mutex<Weak<Cache>> = Mutex::new(Weak::new());
    let mut live = LIVE.lock().map_err(|_| operation("native_memory"))?;
    if let Some(cache) = live.upgrade() {
        if cache.get_capacity() != policy.cache_bytes {
            return Err(RocksError::InvalidInput {
                field: "process_memory_policy",
            });
        }
        return Ok(cache);
    }
    let cache = Arc::new(block_cache(policy.cache_bytes));
    *live = Arc::downgrade(&cache);
    Ok(cache)
}

pub(super) fn write_buffers(policy: StorePolicy) -> WriteBufferManager {
    // Charging idle memtables to the shared cache can evict every project's
    // index and filter blocks. Stall only on this database's own buffers.
    WriteBufferManager::new_write_buffer_manager(policy.memtable_bytes, true)
}
