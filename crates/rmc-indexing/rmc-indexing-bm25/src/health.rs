//! Health monitoring for production deployments
//!
//! Provides component-level health checks for:
//! - BM25 search (Tantivy)
//!
//! Health states: Healthy, Degraded, Unhealthy

use rmc_engine_search::Bm25Search;
use serde::Serialize;
use std::sync::Arc;
use std::time::Instant;

/// Overall system health status
#[derive(Debug, Clone, Serialize)]
pub struct HealthStatus {
    /// Overall system status
    pub overall: Status,
    /// BM25 search component health
    pub bm25: ComponentHealth,
    /// Semantic graph-KNN component health, when a workspace directory was checked.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub semantic: Option<ComponentHealth>,
}

/// Health status levels
#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Status {
    /// All systems operational
    Healthy,
    /// Some systems degraded but functional
    Degraded,
    /// Critical systems failing
    Unhealthy,
}

/// Individual component health
#[derive(Debug, Clone, Serialize)]
pub struct ComponentHealth {
    /// Component status
    pub status: Status,
    /// Status message
    pub message: String,
    /// Optional latency measurement in milliseconds
    #[serde(skip_serializing_if = "Option::is_none")]
    pub latency_ms: Option<u64>,
}

impl ComponentHealth {
    /// Create healthy component status
    pub fn healthy(message: impl Into<String>, latency_ms: Option<u64>) -> Self {
        Self {
            status: Status::Healthy,
            message: message.into(),
            latency_ms,
        }
    }

    /// Create degraded component status
    pub fn degraded(message: impl Into<String>) -> Self {
        Self {
            status: Status::Degraded,
            message: message.into(),
            latency_ms: None,
        }
    }

    /// Create unhealthy component status
    pub fn unhealthy(message: impl Into<String>) -> Self {
        Self {
            status: Status::Unhealthy,
            message: message.into(),
            latency_ms: None,
        }
    }
}

/// Health monitor for the search system
pub struct HealthMonitor {
    bm25: Option<Arc<Bm25Search>>,
}

impl HealthMonitor {
    /// Create a new health monitor
    pub fn new(bm25: Option<Arc<Bm25Search>>) -> Self {
        Self { bm25 }
    }

    /// Perform comprehensive health check
    pub async fn check_health(&self) -> HealthStatus {
        let bm25_health = self.check_bm25().await;
        let overall = self.calculate_overall_status(&bm25_health);

        HealthStatus {
            overall,
            bm25: bm25_health,
            semantic: None,
        }
    }

    /// Check BM25 search health
    async fn check_bm25(&self) -> ComponentHealth {
        let Some(bm25) = &self.bm25 else {
            return ComponentHealth::degraded("BM25 search not configured");
        };

        let start = Instant::now();

        // Try a simple test query (BM25 search is synchronous)
        match bm25.search("__health_check__", 1) {
            Ok(_) => {
                let latency = start.elapsed().as_millis() as u64;
                ComponentHealth::healthy("BM25 search operational", Some(latency))
            }
            Err(e) => ComponentHealth::unhealthy(format!("BM25 search error: {:?}", e)),
        }
    }

    /// Calculate overall system status from component statuses
    fn calculate_overall_status(&self, bm25: &ComponentHealth) -> Status {
        if bm25.status == Status::Unhealthy {
            return Status::Unhealthy;
        }

        if bm25.status == Status::Degraded {
            return Status::Degraded;
        }

        Status::Healthy
    }
}

#[cfg(test)]
#[path = "../tests/health_tests.rs"]
mod tests;
