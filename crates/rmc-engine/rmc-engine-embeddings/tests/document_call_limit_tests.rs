use super::*;

#[test]
fn per_call_limit_ignores_the_pending_count() {
    let limit = DocumentCallLimit::PerCall(NonZeroUsize::new(64).unwrap());
    assert_eq!(limit.documents_per_call(10_000).get(), 64);
}

#[test]
fn client_bounded_limit_covers_every_pending_document() {
    let limit = DocumentCallLimit::ClientBounded;
    assert_eq!(limit.documents_per_call(14_465).get(), 14_465);
    assert_eq!(limit.documents_per_call(0).get(), 1);
}
