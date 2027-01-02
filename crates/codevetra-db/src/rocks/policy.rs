use std::time::{Duration, Instant};

use super::{Result, RocksError};

const MIB: usize = 1_048_576;
const MEMORY_MIB: &str = "CODEVETRA_ROCKSDB_MEMORY_MIB";

/// Process-wide cache and project-local write-buffer and batch limits.
///
/// Concurrent projects must agree on the soft cache capacity. Iterators,
/// request buffers, native metadata and the filesystem cache need additional RAM.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StorePolicy {
    /// Soft capacity for data, index and filter blocks shared across projects.
    pub cache_bytes: usize,
    /// Separate write-buffer target across the column families of this database.
    pub memtable_bytes: usize,
    /// Maximum encoded logical bytes in one foreground atomic write.
    pub maximum_batch_bytes: usize,
    /// Maximum number of changes in one foreground batch.
    pub maximum_batch_rows: usize,
}

impl Default for StorePolicy {
    fn default() -> Self {
        static POLICY: std::sync::LazyLock<StorePolicy> = std::sync::LazyLock::new(|| {
            use std::io::Write as _;

            let Some(value) = codevetra_config::product_var_os(MEMORY_MIB) else {
                return StorePolicy::DEFAULT;
            };
            if let Some(policy) = value.to_str().and_then(StorePolicy::configured) {
                return policy;
            }
            // Never echo environment data or fail an open on a closed stderr.
            let _ = writeln!(
                std::io::stderr().lock(),
                "codevetra: warning: invalid {MEMORY_MIB}, using {} MiB",
                StorePolicy::DEFAULT.cache_mib()
            );
            StorePolicy::DEFAULT
        });
        *POLICY
    }
}

impl StorePolicy {
    const DEFAULT: Self = Self {
        cache_bytes: 64 * MIB,
        memtable_bytes: 32 * MIB,
        maximum_batch_bytes: 64 * MIB,
        maximum_batch_rows: 100_000,
    };

    /// Block-cache target in whole MiB, as reported by the serving process.
    #[must_use]
    pub const fn cache_mib(&self) -> usize {
        self.cache_bytes / MIB
    }

    fn configured(setting: &str) -> Option<Self> {
        let cache_bytes = setting.parse::<usize>().ok()?.checked_mul(MIB)?;
        Self {
            cache_bytes,
            memtable_bytes: (cache_bytes / 2).min(Self::DEFAULT.memtable_bytes),
            ..Self::DEFAULT
        }
        .validate()
        .ok()
    }

    pub(super) fn validate(self) -> Result<Self> {
        if !super::arithmetic::valid_store_policy(&self) {
            return Err(RocksError::Limit { resource: "policy" });
        }
        Ok(self)
    }
}

/// Generation fence and write capacity admitted for one state transaction.
///
/// Read-only access never acquires the mutation lock. Writable access retains
/// both row and byte limits through worker reservation and WAL publication.
#[derive(Clone, Debug)]
pub struct StateAccess {
    pub(super) expected: Option<codevetra_domain::GenerationId>,
    pub(super) maximum_write_bytes: u32,
    pub(super) maximum_write_rows: u32,
}

impl StateAccess {
    /// Read project state, optionally fenced to the current graph generation.
    #[must_use]
    pub fn read_only(expected: Option<codevetra_domain::GenerationId>) -> Self {
        Self::write(expected, 0, 0)
    }

    /// Bound writes by encoded bytes and changed rows, with an optional graph fence.
    /// Store policy and worker admission validate these limits before execution.
    #[must_use]
    pub fn write(
        expected: Option<codevetra_domain::GenerationId>,
        maximum_write_bytes: u32,
        maximum_write_rows: u32,
    ) -> Self {
        Self {
            expected,
            maximum_write_bytes,
            maximum_write_rows,
        }
    }
}

/// A consumable read allowance covering physical records, bytes, and time.
///
/// Callers reuse the same allowance across every storage lookup in a request.
pub struct ReadBudget {
    remaining_rows: usize,
    remaining_bytes: usize,
    workspace_bytes: usize,
    deadline: Instant,
    control: Option<super::StorageRequest>,
}

/// Consumable capacity carried across stages under the same parent request.
/// Each worker keeps its own live cancellation and owner controls.
pub(crate) struct ReadRemainder {
    rows: usize,
    bytes: usize,
    deadline: Instant,
}

impl ReadRemainder {
    pub(crate) fn apply_to(self, worker: &mut ReadBudget) -> Result<()> {
        worker.remaining_rows = worker.remaining_rows.min(self.rows);
        worker.remaining_bytes = worker.remaining_bytes.min(self.bytes);
        worker.deadline = worker.deadline.min(self.deadline);
        worker.checkpoint()
    }
}

/// Physical work shared by two independently admitted reads.
#[derive(Default)]
pub(crate) struct ReadCost {
    rows: usize,
    bytes: usize,
}

impl ReadCost {
    /// Meter a page load on its original allowance. Nested visitor lookups are
    /// outside this call and retain their own accounting.
    pub(crate) fn measure<T>(
        &mut self,
        budget: &mut ReadBudget,
        read: impl FnOnce(&mut ReadBudget) -> Result<T>,
    ) -> Result<T> {
        let (rows, bytes) = (budget.remaining_rows, budget.remaining_bytes);
        let value = read(budget)?;
        self.rows =
            self.rows
                .checked_add(rows - budget.remaining_rows)
                .ok_or(RocksError::Limit {
                    resource: "read_rows",
                })?;
        self.bytes = self
            .bytes
            .checked_add(bytes - budget.remaining_bytes)
            .ok_or(RocksError::Limit {
                resource: "read_bytes",
            })?;
        Ok(value)
    }

    pub(crate) fn charge_to(self, budget: &mut ReadBudget) -> Result<()> {
        budget.debit(self.rows, self.bytes)
    }
}

impl ReadBudget {
    /// Move the unspent physical allowance and its absolute deadline to a later
    /// worker. The source can no longer authorize another row.
    pub(crate) fn take_remaining(&mut self) -> ReadRemainder {
        ReadRemainder {
            rows: std::mem::take(&mut self.remaining_rows),
            bytes: std::mem::take(&mut self.remaining_bytes),
            deadline: self.deadline,
        }
    }

    #[cfg(test)]
    pub(crate) const fn remaining_bytes(&self) -> usize {
        self.remaining_bytes
    }

    const MAXIMUM_TIMEOUT: Duration = Duration::from_secs(300);
    const MAXIMUM_STREAM_ROWS: usize = 2_000_000;
    const MAXIMUM_STREAM_BYTES: usize = 8 * 1024 * MIB;
    // Both audited streaming consumers use this fixed retained workspace.
    const STREAMING_WORKSPACE_BYTES: usize = 64 * MIB;

    /// Admit a finite request. No zero/unbounded deadline is accepted.
    ///
    /// # Errors
    /// Returns a limit error for invalid rows, bytes, or deadlines.
    pub fn new(rows: usize, bytes: usize, timeout: Duration) -> Result<Self> {
        if rows == 0 || bytes == 0 || timeout.is_zero() || timeout > Self::MAXIMUM_TIMEOUT {
            return Err(RocksError::Limit {
                resource: "read_policy",
            });
        }
        let deadline = Instant::now()
            .checked_add(timeout)
            .ok_or(RocksError::Limit {
                resource: "deadline",
            })?;
        Ok(Self {
            remaining_rows: rows,
            remaining_bytes: bytes,
            workspace_bytes: bytes,
            deadline,
            control: None,
        })
    }

    /// Streaming operators retain a separately bounded workspace while charging
    /// every physical read, including repeated reads, against a finite total.
    /// Only audited native operators may use this admission contract.
    pub(crate) fn streaming(rows: usize, bytes: usize, timeout: Duration) -> Result<Self> {
        if rows > Self::MAXIMUM_STREAM_ROWS || bytes > Self::MAXIMUM_STREAM_BYTES {
            return Err(RocksError::Limit {
                resource: "streaming_read_policy",
            });
        }
        let mut budget = Self::new(rows, bytes, timeout)?;
        budget.workspace_bytes = Self::STREAMING_WORKSPACE_BYTES;
        Ok(budget)
    }

    pub(crate) fn with_control(mut self, control: super::StorageRequest) -> Self {
        self.control = Some(control);
        self
    }

    pub(super) fn reservation_bytes(&self) -> Result<u32> {
        super::arithmetic::worker_reservation(
            self.workspace_bytes,
            super::engine::MAXIMUM_RECORD_BYTES,
        )
        .ok_or(RocksError::Limit {
            resource: "worker_bytes",
        })
    }

    /// Check cancellation and time during CPU work without consuming a row.
    /// # Errors
    /// Returns cancellation, closure, or deadline errors.
    pub fn checkpoint(&self) -> Result<()> {
        if let Some(control) = &self.control {
            control.check()?;
        }
        if Instant::now() >= self.deadline {
            return Err(RocksError::Limit {
                resource: "read_deadline",
            });
        }
        Ok(())
    }

    pub(super) fn charge(&mut self, bytes: usize) -> Result<()> {
        self.debit(1, bytes)
    }

    fn debit(&mut self, rows: usize, bytes: usize) -> Result<()> {
        self.checkpoint()?;
        self.remaining_rows = self
            .remaining_rows
            .checked_sub(rows)
            .ok_or(RocksError::Limit {
                resource: "read_rows",
            })?;
        self.remaining_bytes =
            self.remaining_bytes
                .checked_sub(bytes)
                .ok_or(RocksError::Limit {
                    resource: "read_bytes",
                })?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::{MIB, StorePolicy};

    #[test]
    fn memory_setting_preserves_store_bounds_and_batch_limits() {
        for value in ["", "64MB", "7", "4097", "-1", "18446744073709551615"] {
            assert_eq!(StorePolicy::configured(value), None);
        }
        for (setting, cache, buffers) in [
            ("8", 8, 4),
            ("32", 32, 16),
            ("128", 128, 32),
            ("4096", 4096, 32),
        ] {
            assert_eq!(
                StorePolicy::configured(setting),
                Some(StorePolicy {
                    cache_bytes: cache * MIB,
                    memtable_bytes: buffers * MIB,
                    ..StorePolicy::DEFAULT
                })
            );
        }
    }
}
