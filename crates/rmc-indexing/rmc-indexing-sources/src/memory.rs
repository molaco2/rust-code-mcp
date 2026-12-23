//! Memory usage monitoring
//!
//! Tracks system memory usage for indexing operations

use sysinfo::System;

/// Monitor for tracking memory usage
pub struct MemoryMonitor {
    system: System,
}

impl MemoryMonitor {
    /// Create a new memory monitor
    pub fn new() -> Self {
        let mut system = System::new();
        system.refresh_memory();
        Self { system }
    }

    /// Refresh memory statistics
    pub fn refresh(&mut self) {
        self.system.refresh_memory();
    }

    /// Get used memory in bytes
    pub fn used_bytes(&self) -> u64 {
        self.system.used_memory()
    }

    /// Get total memory in bytes
    pub fn total_bytes(&self) -> u64 {
        self.system.total_memory()
    }

    /// Get available memory in bytes
    pub fn available_bytes(&self) -> u64 {
        self.system.available_memory()
    }

    /// Get memory usage as percentage
    pub fn usage_percent(&self) -> f64 {
        100.0 * (self.used_bytes() as f64 / self.total_bytes() as f64)
    }
}

impl Default for MemoryMonitor {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
#[path = "../tests/memory_tests.rs"]
mod tests;
