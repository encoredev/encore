use encore_macros::Schema;

#[derive(Schema)]
struct Payload {
    #[encore(sensitive)]
    token: String,
}

#[test]
fn schema_annotations_leave_fields_unchanged() {
    let payload = Payload {
        token: "original".into(),
    };
    assert_eq!(payload.token, "original");
}
