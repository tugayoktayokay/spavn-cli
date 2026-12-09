use super::*;

fn ep(local: bool) -> ModelEndpoint {
    ModelEndpoint {
        key: "k".into(),
        model: "m".into(),
        base_url: "http://x/v1".into(),
        api_key: "k".into(),
        label: "l".into(),
        is_local_flag: local,
        has_quota_pool: false,
        configured_context_window: None,
    }
}

#[test]
fn model_switch_rebuilds_system_prompt_for_locality() {
    let path = std::env::temp_dir().join(format!("spavn-refresh-{}.jsonl", std::process::id()));
    let mut msgs = vec![ChatMessage::system("old"), ChatMessage::user("hi")];
    refresh_system_prompt(".", &ep(true), &path, &mut msgs);
    let compact = msgs[0].content.clone().unwrap();
    assert!(compact.contains("# Rules") && !compact.contains("Engineering Constitution"));
    refresh_system_prompt(".", &ep(false), &path, &mut msgs);
    assert!(msgs[0]
        .content
        .as_ref()
        .unwrap()
        .contains("Engineering Constitution"));
    assert_eq!(msgs.len(), 2);
    let _ = std::fs::remove_file(path);
}
