use super::*;

#[test]
fn test_memory_monitor_creation() {
    let monitor = MemoryMonitor::new();
    assert!(monitor.total_bytes() > 0);
}

#[test]
fn test_memory_usage() {
    let mut monitor = MemoryMonitor::new();
    monitor.refresh();

    let used = monitor.used_bytes();
    let total = monitor.total_bytes();
    let available = monitor.available_bytes();

    assert!(used > 0);
    assert!(total > 0);
    assert!(available > 0);
    assert!(used <= total);
}

#[test]
fn test_usage_percent() {
    let monitor = MemoryMonitor::new();
    let percent = monitor.usage_percent();

    assert!(percent >= 0.0);
    assert!(percent <= 100.0);
}
