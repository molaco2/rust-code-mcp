use std::sync::Arc;

pub(crate) fn arc(value: &str) -> Arc<str> {
    Arc::<str>::from(value)
}
