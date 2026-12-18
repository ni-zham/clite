use super::*;

#[test]
fn button_labels_fit_the_platform_without_splitting_a_character() {
    assert_eq!(button_label("mock", false, None), "mock");
    assert_eq!(button_label("mock", true, None), "✓ mock");
    assert_eq!(button_label("abcdef", false, Some(6)), "abcdef");
    assert_eq!(button_label("abcdef", false, Some(5)), "ab…");
    // "✓ " takes four bytes and "…" three; "é" is two bytes and is never cut in half.
    assert_eq!(button_label("éééé", false, Some(6)), "é…");
    assert_eq!(button_label("héllo wörld", true, Some(10)), "✓ hé…");
    for limit in 0..20 {
        let label = button_label("ünïcödé-länger-name", true, Some(limit.max(7)));
        assert!(label.len() <= limit.max(7), "{label:?} exceeds {limit}");
    }
}

#[test]
fn groups_and_visible_models() {
    let models: Vec<String> = ["b/y", "a/x", "flat", "a/z"].iter().map(|s| s.to_string()).collect();
    assert_eq!(groups_from_models(&models), vec!["a", "b"]);
    assert!(groups_from_models(&["one".to_string()]).is_empty());
    let mut picker = ModelPicker { models: models.clone(), ..ModelPicker::default() };
    assert_eq!(visible_models(&picker), models);
    picker.groups = groups_from_models(&models);
    picker.group = Some("a".into());
    assert_eq!(visible_models(&picker), vec!["a/x", "a/z"]);
}

#[test]
fn the_model_picker_view_pages_and_marks_the_current_choice() {
    let providers: Vec<String> = (0..17).map(|i| format!("p{i}")).collect();
    let mut picker = ModelPicker { key: "k1".into(), providers, page: 99, ..ModelPicker::default() };
    let (text, rows) = model_picker_view(&mut picker, "p16", "m", Some(64));
    assert_eq!(picker.page, 2, "the page is clamped");
    assert_eq!(text, "Model: m\nChoose a provider (3/3).");
    assert_eq!(rows[0][0].text, "✓ p16");
    assert_eq!(rows[0][0].data.as_deref(), Some("mp:k1:provider:16"));
    let nav: Vec<&str> = rows[1].iter().map(|b| b.text.as_str()).collect();
    assert_eq!(nav, vec!["◀ Prev", "3/3"]);
    assert_eq!(rows[1][1].data.as_deref(), Some("mp:k1:noop"));
    assert_eq!(rows.last().unwrap()[0].text, "Cancel");
    assert!(!rows.iter().flatten().any(|b| b.text == "◀ Back"), "no way back from the first step");

    picker.page = 0;
    let (_, rows) = model_picker_view(&mut picker, "p16", "m", None);
    assert_eq!(rows.iter().take(4).map(Vec::len).collect::<Vec<_>>(), vec![2, 2, 2, 2]);
    let nav: Vec<&str> = rows[4].iter().map(|b| b.text.as_str()).collect();
    assert_eq!(nav, vec!["1/3", "Next ▶"]);
    assert_eq!(rows[4][1].data.as_deref(), Some("mp:k1:page:1"));

    // Inside a group the group prefix is dropped from the labels.
    let models: Vec<String> = ["a/x", "b/y", "a/z"].iter().map(|s| s.to_string()).collect();
    let mut picker = ModelPicker {
        key: "k2".into(),
        provider: Some("router".into()),
        groups: groups_from_models(&models),
        models,
        ..ModelPicker::default()
    };
    let (text, rows) = model_picker_view(&mut picker, "router", "a/z", None);
    assert_eq!(text, "Provider: router\nChoose a group (1/1).");
    assert_eq!(rows[0].iter().map(|b| b.text.as_str()).collect::<Vec<_>>(), vec!["a", "b"]);
    picker.group = Some("a".into());
    let (text, rows) = model_picker_view(&mut picker, "router", "a/z", None);
    assert_eq!(text, "Provider: router / a\nChoose a model (1/1).");
    assert_eq!(rows[0].iter().map(|b| b.text.as_str()).collect::<Vec<_>>(), vec!["x", "✓ z"]);
    assert_eq!(rows[0][1].data.as_deref(), Some("mp:k2:select:1"));
    assert_eq!(rows[1][0].text, "◀ Back");
}

#[test]
fn the_reasoning_picker_view() {
    let (text, rows) = reasoning_picker_view("k", "", None);
    assert_eq!(text, "Reasoning effort: model default. Pick one:");
    assert_eq!(rows.len(), 3);
    assert_eq!(rows[0].len(), 4);
    assert_eq!(rows[0][0].text, "✓ default");
    assert_eq!(rows[0][0].data.as_deref(), Some("rp:k:set:default"));
    assert_eq!(rows[2][0].text, "Cancel");
    let (text, rows) = reasoning_picker_view("k", "high", None);
    assert_eq!(text, "Reasoning effort: high. Pick one:");
    assert!(rows.iter().flatten().any(|b| b.text == "✓ high"));
    assert!(rows.iter().flatten().any(|b| b.text == "default"));
}

#[tokio::test]
async fn model_is_answered_in_text_where_buttons_are_not_shown() {
    let h = harness_with(PICKER_PROVIDERS, LocalAdapter::build(&["alice"], false, false)).await;
    h.local.inject("alice", "/model");
    let texts = h.local.wait_for("Switch with /model", WAIT).await.expect("text answer");
    assert!(!has(&texts, "Choose a provider"));
    h.local.inject("alice", "/reasoning");
    h.local.wait_for("Set with /reasoning", WAIT).await.expect("text answer");
    assert!(h.local.outbox().iter().all(|m| m.buttons.is_none()));
}

#[tokio::test]
async fn a_model_with_arguments_still_switches_directly() {
    let h = harness_with(PICKER_PROVIDERS, LocalAdapter::new(&["alice"])).await;
    h.local.inject("alice", "/model wide:w3");
    h.local.wait_for("Switched to w3 via wide.", WAIT).await.expect("switched");
    assert!(!has(&h.local.texts(), "Choose a provider"));
}

#[tokio::test]
async fn the_model_picker_goes_provider_then_page_then_model() {
    let h = harness_with(PICKER_PROVIDERS, LocalAdapter::new(&["alice"])).await;
    let picker = open_picker(&h, "/model", "Choose a provider").await;
    assert!(picker.text.starts_with("Model: mock-1\n"), "{}", picker.text);
    assert!(labels(&picker).contains(&"✓ mock".to_string()), "{:?}", labels(&picker));
    let id = picker.message_id.clone();

    assert_eq!(tap(&h, alice(), &button(&picker, "wide"), &id).await, "");
    let view = sent(&h, &id);
    assert_eq!(view.text, "Provider: wide\nChoose a model (1/2).");
    assert!(labels(&view).contains(&"w7".to_string()));
    assert!(!labels(&view).contains(&"w8".to_string()));
    assert_eq!(tap(&h, alice(), &button(&view, "1/2"), &id).await, "", "the page number is a silent no-op");

    assert_eq!(tap(&h, alice(), &button(&view, "Next ▶"), &id).await, "");
    let view = sent(&h, &id);
    assert_eq!(view.text, "Provider: wide\nChoose a model (2/2).");
    assert_eq!(labels(&view), vec!["w8", "w9", "◀ Prev", "2/2", "◀ Back", "Cancel"]);

    assert_eq!(tap(&h, alice(), &button(&view, "w9"), &id).await, "Model switched.");
    let done = sent(&h, &id);
    assert_eq!(done.text, "Switched to w9.");
    assert!(done.buttons.unwrap().is_empty(), "the buttons are removed");
    assert_eq!(
        tap(&h, alice(), &button(&view, "w8"), &id).await,
        "This model picker has expired. Run /model again."
    );

    let again = open_picker(&h, "/model", "Choose a provider").await;
    assert!(again.text.starts_with("Model: w9\n"), "{}", again.text);
    assert!(labels(&again).contains(&"✓ wide".to_string()));
    assert!(labels(&again).contains(&"mock".to_string()));
}

#[tokio::test]
async fn back_and_cancel_in_the_model_picker() {
    let h = harness_with(PICKER_PROVIDERS, LocalAdapter::new(&["alice"])).await;
    let picker = open_picker(&h, "/model", "Choose a provider").await;
    let id = picker.message_id.clone();
    tap(&h, alice(), &button(&picker, "✓ mock"), &id).await;
    let view = sent(&h, &id);
    assert_eq!(view.text, "Provider: mock\nChoose a model (1/1).");
    assert!(labels(&view).contains(&"✓ mock-1".to_string()), "{:?}", labels(&view));

    tap(&h, alice(), &button(&view, "◀ Back"), &id).await;
    let view = sent(&h, &id);
    assert!(view.text.contains("Choose a provider"), "{}", view.text);

    assert_eq!(tap(&h, alice(), &button(&view, "Cancel"), &id).await, "");
    let done = sent(&h, &id);
    assert_eq!(done.text, "Model selection cancelled.");
    assert!(done.buttons.unwrap().is_empty());
    assert_eq!(
        tap(&h, alice(), &button(&view, "wide"), &id).await,
        "This model picker has expired. Run /model again."
    );
}

#[tokio::test]
async fn a_grouped_provider_is_picked_by_group_first() {
    let h = harness_with(PICKER_PROVIDERS, LocalAdapter::new(&["alice"])).await;
    let picker = open_picker(&h, "/model", "Choose a provider").await;
    let id = picker.message_id.clone();
    tap(&h, alice(), &button(&picker, "router"), &id).await;
    let view = sent(&h, &id);
    assert_eq!(view.text, "Provider: router\nChoose a group (1/1).");
    assert_eq!(labels(&view), vec!["a", "b", "◀ Back", "Cancel"]);

    tap(&h, alice(), &button(&view, "a"), &id).await;
    let view = sent(&h, &id);
    assert_eq!(view.text, "Provider: router / a\nChoose a model (1/1).");
    assert_eq!(labels(&view), vec!["x", "z", "◀ Back", "Cancel"]);

    // Back goes to the groups, and a group picked again still lists its models.
    tap(&h, alice(), &button(&view, "◀ Back"), &id).await;
    let view = sent(&h, &id);
    assert_eq!(view.text, "Provider: router\nChoose a group (1/1).");
    tap(&h, alice(), &button(&view, "a"), &id).await;
    let view = sent(&h, &id);
    assert_eq!(labels(&view), vec!["x", "z", "◀ Back", "Cancel"]);

    assert_eq!(tap(&h, alice(), &button(&view, "z"), &id).await, "Model switched.");
    assert_eq!(sent(&h, &id).text, "Switched to a/z.");

    // From the groups, back returns to the providers.
    let picker = open_picker(&h, "/model", "Choose a provider").await;
    let id = picker.message_id.clone();
    assert!(labels(&picker).contains(&"✓ router".to_string()));
    tap(&h, alice(), &button(&picker, "✓ router"), &id).await;
    let view = sent(&h, &id);
    tap(&h, alice(), &button(&view, "◀ Back"), &id).await;
    assert!(sent(&h, &id).text.contains("Choose a provider"));
}

#[tokio::test]
async fn model_picker_taps_from_others_or_elsewhere_are_refused() {
    let h = harness_with(PICKER_PROVIDERS, LocalAdapter::new(&["alice", "carol"])).await;
    let picker = open_picker(&h, "/model", "Choose a provider").await;
    let id = picker.message_id.clone();
    let wide = button(&picker, "wide");
    let expired = "This model picker has expired. Run /model again.";

    let stranger = LocalAdapter::source("mallory", ChatType::Dm, Some("alice"));
    assert_eq!(tap(&h, stranger, &wide, &id).await, "You are not authorized.");
    let carol = LocalAdapter::source("carol", ChatType::Dm, Some("alice"));
    assert_eq!(tap(&h, carol, &wide, &id).await, expired);
    let other_chat = LocalAdapter::source("alice", ChatType::Group, Some("room"));
    assert_eq!(tap(&h, other_chat, &wide, &id).await, expired);
    let mut in_thread = alice();
    in_thread.thread_id = Some("t1".into());
    assert_eq!(tap(&h, in_thread, &wide, &id).await, expired);
    assert_eq!(tap(&h, alice(), &wide, "999").await, expired, "another message");
    assert_eq!(tap(&h, alice(), "mp:nope:provider:0", &id).await, expired);
    assert_eq!(tap(&h, alice(), "mp:broken", &id).await, "Invalid model selection.");
    let key = wide.split(':').nth(1).unwrap().to_string();
    assert_eq!(tap(&h, alice(), &format!("mp:{key}:provider:99"), &id).await, "Invalid provider selection.");
    assert_eq!(tap(&h, alice(), &format!("mp:{key}:select:0"), &id).await, "Invalid model selection.");
    assert_eq!(tap(&h, alice(), &format!("mp:{key}:page:x"), &id).await, "Invalid model page.");
    assert_eq!(tap(&h, alice(), &format!("mp:{key}:explode"), &id).await, "Invalid model selection.");
    assert_eq!(sent(&h, &id).text, picker.text, "nothing changed the picker");

    assert_eq!(tap(&h, alice(), &wide, &id).await, "");
    assert!(sent(&h, &id).text.starts_with("Provider: wide"));
}

#[tokio::test]
async fn a_picker_tap_waits_for_the_turn_to_end() {
    let h = harness_with(PICKER_PROVIDERS, LocalAdapter::new(&["alice"])).await;
    let picker = open_picker(&h, "/model", "Choose a provider").await;
    let reasoning = open_picker(&h, "/reasoning", "Pick one:").await;
    h.local.inject("alice", "!sleep 3");
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(
        tap(&h, alice(), &button(&picker, "wide"), &picker.message_id).await,
        "The model change has to wait until the current turn ends."
    );
    assert_eq!(
        tap(&h, alice(), &button(&reasoning, "high"), &reasoning.message_id).await,
        "The change has to wait until the current turn ends."
    );
    h.local.inject("alice", "/model");
    h.local.wait_for("/model has to wait: I am still working.", WAIT).await.expect("busy refusal");
    h.local.inject("alice", "/stop");
    tokio::time::sleep(Duration::from_millis(300)).await;
}

#[tokio::test]
async fn the_reasoning_picker_sets_or_leaves_the_level() {
    let h = harness_with("", LocalAdapter::new(&["alice", "carol"])).await;
    let picker = open_picker(&h, "/reasoning", "Pick one:").await;
    assert_eq!(picker.text, "Reasoning effort: model default. Pick one:");
    assert!(labels(&picker).contains(&"✓ default".to_string()));
    let id = picker.message_id.clone();
    let high = button(&picker, "high");

    let carol = LocalAdapter::source("carol", ChatType::Dm, Some("alice"));
    assert_eq!(tap(&h, carol, &high, &id).await, "This picker has expired. Run /reasoning again.");
    let key = high.split(':').nth(1).unwrap().to_string();
    assert_eq!(tap(&h, alice(), &format!("rp:{key}:set:extreme"), &id).await, "Invalid reasoning selection.");

    assert_eq!(tap(&h, alice(), &high, &id).await, "Reasoning effort set.");
    let done = sent(&h, &id);
    assert_eq!(done.text, "Reasoning effort for this session: high");
    assert!(done.buttons.unwrap().is_empty());
    assert_eq!(tap(&h, alice(), &high, &id).await, "This picker has expired. Run /reasoning again.");

    let again = open_picker(&h, "/reasoning", "Pick one:").await;
    assert_eq!(again.text, "Reasoning effort: high. Pick one:");
    assert!(labels(&again).contains(&"✓ high".to_string()));
    assert_eq!(tap(&h, alice(), &button(&again, "Cancel"), &again.message_id).await, "");
    assert_eq!(sent(&h, &again.message_id).text, "Reasoning effort unchanged.");
    h.local.inject("alice", "/reasoning low");
    h.local.wait_for("Reasoning effort for this session: low", WAIT).await.expect("typed form still works");
}
