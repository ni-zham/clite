//! Pictures a tool hands the model with `ToolContext::attach_image`: they ride on the call's
//! own tool message, and nothing is left behind in the session state.

use super::*;

fn picture(tag: &str) -> Value {
    json!({"type": "image_url", "image_url": {"url": format!("data:image/png;base64,{tag}")}})
}

/// Read-only: attaches one picture per tag in `pictures`, then returns `text`. With `hang`
/// it waits for an interrupt after attaching; with `ghost` it also attaches a picture under
/// a call id that no message answers (work that outlived its call).
struct Snap;

#[async_trait]
impl Tool for Snap {
    fn name(&self) -> &str {
        "snap"
    }
    fn toolset(&self) -> &str {
        "file"
    }
    fn description(&self) -> &str {
        "attach pictures"
    }
    fn parameters(&self) -> Value {
        json!({"type": "object", "properties": {"pictures": {"type": "array"}, "text": {"type": "string"}}})
    }
    fn read_only(&self) -> bool {
        true
    }
    async fn call(&self, args: Value, ctx: &ToolContext) -> String {
        for tag in args["pictures"].as_array().cloned().unwrap_or_default() {
            ctx.attach_image(picture(tag.as_str().unwrap_or("")));
        }
        if args["ghost"].as_bool() == Some(true) {
            let mut stray = ctx.clone();
            stray.tool_call_id = "ghost".into();
            stray.attach_image(picture("ghost"));
        }
        if args["hang"].as_bool() == Some(true) {
            futures::future::pending::<()>().await;
        }
        json!({"text": args["text"].as_str().unwrap_or("")}).to_string()
    }
}

fn agent_with_snap(h: &Harness, provider: Arc<Scripted>) -> Arc<Agent> {
    let source = Arc::new(Source { providers: vec![("test".into(), provider.clone())], fallbacks: vec![] });
    let mut setup = h.setup(config(QUIET), source);
    setup.tools.push(Arc::new(Snap));
    Agent::new(setup, None, route("test"), provider)
}

fn tool_message<'a>(messages: &'a [Message], id: &str) -> &'a Message {
    messages.iter().find(|m| m.role == Role::Tool && m.tool_call_id.as_deref() == Some(id)).unwrap()
}

#[tokio::test]
async fn attached_pictures_go_on_their_own_tool_message() {
    let h = harness();
    let provider = Scripted::new(vec![
        // Two read-only calls: the parallel path, each with its own pictures.
        Step::Reply(calls(&[
            ("a", "snap", json!({"pictures": ["one", "two"], "text": "shot a"})),
            ("b", "snap", json!({"pictures": ["three"], "text": "shot b"})),
        ])),
        // Then one call alone, and a tool that attaches nothing.
        Step::Reply(calls(&[("c", "snap", json!({"text": "no picture"}))])),
        Step::Reply(calls(&[("d", "write", json!({"tag": "w"}))])),
        Step::Reply(text("done")),
    ]);
    let agent = agent_with_snap(&h, provider.clone());
    let report = agent.run_turn(Message::user("take pictures"), EventSink::none(), TurnControl::new()).await;
    assert!(report.completed, "{report:?}");

    let requests = provider.requests.lock().unwrap().clone();
    // The request after the first round carries the text and the pictures, in order.
    let a = tool_message(&requests[1].messages, "a");
    let parts = a.parts.clone().expect("parts on a tool message with pictures");
    assert_eq!(parts.len(), 3);
    assert_eq!(parts[0]["type"], "text");
    assert_eq!(parts[0]["text"].as_str(), a.content.as_deref(), "the text part matches the content");
    assert!(a.text().contains("shot a"), "{}", a.text());
    assert_eq!(parts[1], picture("one"));
    assert_eq!(parts[2], picture("two"));
    let b = tool_message(&requests[1].messages, "b");
    assert_eq!(b.parts.clone().unwrap()[1..], [picture("three")]);

    // A call that attached nothing is the plain text message it always was.
    let c = tool_message(&requests[2].messages, "c");
    assert!(c.parts.is_none());
    assert!(c.text().contains("no picture"));
    let d = tool_message(&requests[3].messages, "d");
    assert!(d.parts.is_none());

    // The transcript keeps them, and nothing waits in the session state.
    assert!(tool_message(&agent.messages(), "a").parts.is_some());
    for id in ["a", "b", "c", "d"] {
        assert!(agent.session_state.take_attached_images(id).is_empty(), "{id} left pictures behind");
    }
    assert_paired(&agent.messages());
}

#[tokio::test]
async fn an_interrupted_call_and_stray_pictures_leave_nothing_behind() {
    let h = harness();
    let provider = Scripted::new(vec![Step::Reply(calls(&[(
        "a",
        "snap",
        json!({"pictures": ["before"], "ghost": true, "hang": true}),
    )]))]);
    let agent = agent_with_snap(&h, provider);
    let (sink, mut rx) = EventSink::channel();
    let (task, turn) = start_turn(&agent, "snap and wait", sink);
    loop {
        match rx.recv().await {
            Some(AgentEvent::ToolStart { name, .. }) if name == "snap" => break,
            Some(_) => {}
            None => panic!("turn ended before the tool started"),
        }
    }
    // Let the tool attach before the interrupt.
    tokio::time::sleep(Duration::from_millis(50)).await;
    turn.cancel().cancel();
    let report = tokio::time::timeout(Duration::from_secs(5), task).await.expect("interrupt hung").unwrap();
    assert!(report.interrupted);
    let messages = agent.messages();
    assert_paired(&messages);
    // What the call attached before it was cut short goes with its result.
    let a = tool_message(&messages, "a");
    assert_eq!(a.parts.clone().unwrap()[1..], [picture("before")]);
    // The stray picture had no call to go on: the end of the turn dropped it.
    assert!(agent.session_state.take_attached_images("a").is_empty());
    assert!(agent.session_state.take_attached_images("ghost").is_empty());
}

#[tokio::test]
async fn a_call_closed_without_running_drops_its_pictures() {
    let h = harness();
    let provider = Scripted::new(vec![Step::Reply(text("ok"))]);
    let agent = agent_with_snap(&h, provider);
    // An earlier process died in the middle of call "x", which had attached a picture.
    let mut open = Message::assistant("");
    open.tool_calls.push(ToolCall {
        id: "x".into(),
        name: "snap".into(),
        arguments: "{}".into(),
        cut_off: false,
    });
    agent.append_message(Message::user("snap"));
    agent.append_message(open);
    let ctx = agent.tool_context("x", &CancellationToken::new());
    ctx.attach_image(picture("lost"));

    let report = agent.run_turn(Message::user("again"), EventSink::none(), TurnControl::new()).await;
    assert!(report.completed, "{report:?}");
    let messages = agent.messages();
    assert_paired(&messages);
    assert!(tool_message(&messages, "x").parts.is_none(), "a lost result carries no picture");
    assert!(agent.session_state.take_attached_images("x").is_empty());
}

#[tokio::test]
async fn a_tool_message_with_pictures_is_stored_compressed_and_compacted_whole() {
    let h = harness();
    let provider = Scripted::new(vec![
        Step::Reply(calls(&[("a", "snap", json!({"pictures": ["one"], "text": "shot"}))])),
        Step::Reply(text("done")),
    ]);
    let agent = agent_with_snap(&h, provider.clone());
    agent.run_turn(Message::user("take a picture"), EventSink::none(), TurnControl::new()).await;
    let stored = tool_message(&agent.messages(), "a").clone();

    // The request sends the compacted text in both places.
    let sent = tool_message(&provider.requests.lock().unwrap()[1].messages, "a").clone();
    assert_eq!(sent.text(), "text: shot");
    assert_eq!(sent.parts.clone().unwrap()[0]["text"], "text: shot");

    // The session store keeps the parts (the in-memory store and SQLite alike).
    assert_eq!(tool_message(&h.store.load_messages(&agent.session_id).unwrap(), "a"), &stored);
    let db = clite_state::SessionDb::open_in_memory().unwrap();
    db.create_session("s", "cli", "m", None).unwrap();
    db.append_messages("s", std::slice::from_ref(&stored)).unwrap();
    assert_eq!(db.load_messages("s").unwrap(), vec![stored.clone()]);

    // Older pictures are pruned to plain text, and a summary reads the text alone.
    let mut history = agent.messages();
    history.extend((0..4).map(|i| Message::user(format!("later {i}"))));
    let (pruned, dropped) = crate::compress::prune_images(&history, 2);
    assert_eq!(dropped, 1);
    let a = tool_message(&pruned, "a");
    assert!(a.parts.is_none());
    assert!(a.text().ends_with(crate::compress::DROPPED_IMAGE_MARKER), "{}", a.text());
    let summary = crate::compress::serialize_for_summary(&history);
    assert!(summary.contains("[TOOL RESULT snap]") && !summary.contains("base64"), "{summary}");

    // A large old result is replaced in the text part too.
    let mut big = stored.clone();
    crate::messages::set_tool_text(&mut big, "x".repeat(5_000));
    let mut long = vec![Message::user("u"), big];
    long.extend((0..4).map(|i| Message::user(format!("later {i}"))));
    let (pruned, _) = crate::compress::prune_tool_outputs(&long, 2);
    assert_eq!(pruned[1].text(), crate::compress::PRUNED_MARKER);
    assert_eq!(pruned[1].parts.clone().unwrap()[0]["text"], crate::compress::PRUNED_MARKER);
}
