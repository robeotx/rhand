use rhand_core::ReceiptKind;

#[test]
fn receipt_kind_keeps_downstream_exhaustive_match() {
    fn name(kind: ReceiptKind) -> &'static str {
        match kind {
            ReceiptKind::Attempted => "attempted",
            ReceiptKind::Delivered => "delivered",
            ReceiptKind::Consumed => "consumed",
            ReceiptKind::Rejected => "rejected",
        }
    }
    assert_eq!(name(ReceiptKind::Rejected), "rejected");
}
