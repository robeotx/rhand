use rhand_core::ModelInfo;
use serde_json::json;

#[test]
fn model_info_reads_old_results_and_omits_absent_evidence() {
    let old = json!({"requested":"alias","served":"provider-model"});
    let model: ModelInfo = serde_json::from_value(old.clone()).unwrap();
    assert!(model.selected.is_none());
    assert!(model.served_unverified.is_none());
    assert_eq!(serde_json::to_value(model).unwrap(), old);
}

#[test]
fn model_info_round_trips_client_selection_separately_from_serving() {
    let value = json!({"requested":"alias","selected":"client-model","served_unverified":"client-side configuration evidence; not proof of serving"});
    let model: ModelInfo = serde_json::from_value(value.clone()).unwrap();
    assert!(model.served.is_none());
    assert_eq!(model.selected.as_deref(), Some("client-model"));
    assert_eq!(serde_json::to_value(model).unwrap(), value);
}
