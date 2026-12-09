use encore_tail_sampler::{
    Admission, ExportPolicy, Pipeline, ShutdownReport, TailSampler, TenantId,
};

#[test]
fn public_owners_are_send_and_sync() {
    fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<Pipeline>();
    assert_send_sync::<TailSampler>();
    assert_send_sync::<Admission>();
    assert_send_sync::<ExportPolicy>();
    assert_send_sync::<TenantId>();
    assert_send_sync::<ShutdownReport>();
}
