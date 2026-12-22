use super::*;

#[tokio::test]
async fn diam_and_bicara_silence_initiative_and_the_operator_chat_is_noted() {
    let h =
        harness_with("autonomy:\n  escalate_to: local:alice\n", LocalAdapter::new(&["alice", "bob"])).await;
    let state = clite_cron::initiative::InitiativeState::for_home(&h.runner.paths);
    let quiet = || state.read().get("quiet_until").and_then(serde_json::Value::as_f64);
    h.local.inject("alice", "/diam 3h");
    h.local.wait_for("Oke, aku diam sampai", WAIT).await.expect("silenced for a while");
    assert!(quiet().is_some_and(|until| until > clite_cron::now() + 2.0 * 3600.0));
    assert!(state.read().get("last_user_at").is_some(), "a message in the operator chat is noted");
    h.local.inject("alice", "/bicara");
    h.local.wait_for("boleh memulai percakapan lagi", WAIT).await.expect("talking again");
    assert_eq!(quiet(), None);
    h.local.inject("alice", "/diam besok");
    h.local.wait_for("Durasinya tidak terbaca", WAIT).await.expect("bad duration");
    assert_eq!(quiet(), None);
    h.local.inject("alice", "/quiet");
    h.local.wait_for("sampai kamu kirim /bicara", WAIT).await.expect("silenced until /bicara");
    assert!(quiet().is_some());
}

#[tokio::test]
async fn the_operator_answers_a_proposal_from_the_chat() {
    let h =
        harness_with("autonomy:\n  escalate_to: local:alice\n", LocalAdapter::new(&["alice", "bob"])).await;
    let home = clite_cron::Autonomy::for_home(&h.runner.paths, &h.runner.config());
    let new = clite_cron::tasks::NewTask {
        title: "Tidy the downloads folder".into(),
        proposed: true,
        ..clite_cron::tasks::NewTask::new("Tidy it.")
    };
    let task = home.queue.add(new, clite_cron::now()).unwrap().unwrap();
    let id = clite_cron::tasks::id(&task).to_string();
    // Outside the operator chat the same words are an ordinary message.
    h.local.inject("bob", &format!("ya {id}"));
    h.local.wait_for(&format!("You said: ya {id}"), WAIT).await.expect("ordinary message");
    h.local.inject("alice", &format!("ya {id}"));
    h.local.wait_for(&format!("Approved — task {id}"), WAIT).await.expect("approved");
    assert_eq!(clite_cron::tasks::status(&home.queue.get(&id).unwrap()), "pending");
}

#[tokio::test]
async fn dispatch_hooks_may_drop_or_rewrite_a_message() {
    let h = harness().await;
    let bus = clite_core::hooks::bus_for(&h.runner.paths.home);
    bus.register(
        "pre_gateway_dispatch",
        "filter",
        "filter",
        Arc::new(|args| {
            let event = &args["event"];
            assert_eq!(event["source"]["platform"], "local");
            Ok(match event["text"].as_str().unwrap_or("") {
                "spam" => Some(serde_json::json!({"action": "skip"})),
                "hi" => Some(serde_json::json!({"action": "rewrite", "text": "hello there"})),
                _ => None,
            })
        }),
    )
    .unwrap();
    h.local.inject("alice", "spam");
    h.local.inject("alice", "hi");
    let texts = h.local.wait_for("You said: hello there", WAIT).await.expect("rewritten");
    bus.unregister_plugin("filter");
    assert!(!has(&texts, "spam"), "{texts:?}");
}

#[tokio::test]
async fn a_reaction_in_the_operator_chat_is_feedback_on_a_suggestion() {
    let h =
        harness_with("autonomy:\n  escalate_to: local:alice\n", LocalAdapter::new(&["alice", "bob"])).await;
    let home = clite_cron::Autonomy::for_home(&h.runner.paths, &h.runner.config());
    let reference = home.feedback.remember("proposal:idea", "Archive old mail", None, clite_cron::now());
    let source = alice();
    home.feedback.link_message(&reference, "local", &source.chat_id, "77");
    let like = vec!["👍".to_string()];
    let bob = LocalAdapter::source("bob", ChatType::Dm, None);
    assert_eq!(h.runner.handle_reaction(&bob, "77", &like), None, "not the operator chat");
    assert_eq!(h.runner.handle_reaction(&source, "78", &like), None, "not a suggestion");
    assert_eq!(h.runner.handle_reaction(&source, "77", &["🤔".to_string()]), None);
    assert_eq!(h.runner.handle_reaction(&source, "77", &like), Some("liked"));
    assert_eq!(home.feedback.stats("proposal:idea", 30.0, clite_cron::now())["liked"], 1.0);
}

#[tokio::test]
async fn only_the_operator_can_press_the_autonomous_loops_buttons() {
    let h =
        harness_with("autonomy:\n  escalate_to: local:alice\n", LocalAdapter::new(&["alice", "bob"])).await;
    let home = clite_cron::Autonomy::for_home(&h.runner.paths, &h.runner.config());
    let entry = home
        .broker
        .request("t1", "clean", "run: rm -rf build", "it deletes files", clite_cron::now())
        .unwrap();
    let request = entry["id"].as_str().unwrap().to_string();
    let buttons = clite_cron::operator::approval_buttons(&request);
    h.runner
        .deliver_job_with_buttons("local:alice", None, "needs approval", "Approval needed", &buttons)
        .await
        .unwrap();
    let message = h.local.outbox().pop().unwrap();
    let keyboard = message.buttons.clone().expect("the buttons reach the chat");
    let yes = keyboard[0][0].data.clone().unwrap();
    assert_eq!(yes, format!("op:{request}:yes"));

    // Another allowed user, in another chat, cannot answer for the operator.
    h.local.press(LocalAdapter::source("bob", ChatType::Dm, None), &yes, &message.message_id);
    assert_eq!(wait_answers(&h.local, 1).await, vec!["You are not the operator of this agent."]);
    assert_eq!(home.broker.get(&request).unwrap()["status"], "pending");
    assert!(h.local.edits().is_empty());

    h.local.press(alice(), &yes, &message.message_id);
    assert_eq!(wait_answers(&h.local, 2).await[1], "Allowed.");
    let answered = home.broker.get(&request).unwrap();
    assert_eq!(answered["status"], "approved");
    assert!(answered["by"].as_str().unwrap().contains("local:alice"), "{answered}");
    let edited = sent(&h, &message.message_id);
    assert!(edited.text.contains("rm -rf build") && edited.text.contains("Allowed"), "{}", edited.text);
    assert_eq!(edited.buttons, Some(Vec::new()), "the buttons are removed");

    // A second press changes nothing; an unknown choice is not an operator answer.
    h.local.press(alice(), &format!("op:{request}:no"), &message.message_id);
    assert_eq!(wait_answers(&h.local, 3).await[2], "Already approved.");
    h.local.press(alice(), &format!("op:{request}:maybe"), &message.message_id);
    assert_eq!(wait_answers(&h.local, 4).await[3], "Unsupported action.");
    assert_eq!(home.broker.get(&request).unwrap()["status"], "approved");
}

#[tokio::test]
async fn proposal_question_and_never_buttons_are_answered_from_the_operator_chat() {
    let h =
        harness_with("autonomy:\n  escalate_to: local:alice\n", LocalAdapter::new(&["alice", "bob"])).await;
    let home = clite_cron::Autonomy::for_home(&h.runner.paths, &h.runner.config());
    let now = clite_cron::now();
    let proposal = home
        .queue
        .add(
            clite_cron::tasks::NewTask {
                title: "Tidy the downloads folder".into(),
                proposed: true,
                ..clite_cron::tasks::NewTask::new("Tidy it.")
            },
            now,
        )
        .unwrap()
        .unwrap();
    let id = clite_cron::tasks::id(&proposal).to_string();
    h.local.press(alice(), &format!("pp:{id}:yes"), "");
    assert_eq!(wait_answers(&h.local, 1).await[0], "Approved.");
    assert_eq!(clite_cron::tasks::status(&home.queue.get(&id).unwrap()), "pending");

    let reference = home.feedback.remember("proposal:idea", "Archive old mail", None, now);
    h.local.press(alice(), &format!("fb:{reference}:never"), "");
    let answers = wait_answers(&h.local, 2).await;
    assert!(home.feedback.muted("proposal:idea", "Archive old mail", now).is_some(), "{answers:?}");

    h.local.press(alice(), "oq:no-such-task:cancel", "");
    assert_eq!(wait_answers(&h.local, 3).await[2], "This question is no longer open.");
}

#[tokio::test]
async fn c_lite_opens_the_conversation_and_the_reply_continues_from_it() {
    let h =
        harness_with("autonomy:\n  escalate_to: local:alice\n", LocalAdapter::new(&["alice", "bob"])).await;
    let question = "Deploy ke staging kemarin berhenti karena token. Mau dilanjutkan sekarang?";
    assert!(h.runner.post_initiative(question, "").await);
    let message = h.local.outbox().pop().unwrap();
    assert_eq!((message.chat_id.as_str(), message.text.as_str()), ("alice", question));
    assert_eq!(message.buttons, None, "no suggestion, no 'never again'");

    h.local.inject("alice", "ya, lanjut");
    h.local.wait_for("You said: ya, lanjut", WAIT).await.expect("the reply is a turn");
    let session = h.runner.session_for(&alice()).await.unwrap();
    let history: Vec<(clite_core::Role, String)> =
        session.runtime().history().into_iter().map(|m| (m.role, m.text().to_string())).collect();
    let asked = history.iter().position(|m| *m == (clite_core::Role::Assistant, question.to_string()));
    let replied =
        history.iter().position(|(role, text)| *role == clite_core::Role::User && text == "ya, lanjut");
    assert!(asked.is_some() && asked < replied, "{history:?}");
    let state = clite_cron::initiative::InitiativeState::for_home(&h.runner.paths);
    assert!(state.read().get("last_user_at").is_some(), "the user is now counted as active");
}

#[tokio::test]
async fn an_initiative_offers_never_again_and_a_reaction_to_it_is_an_answer() {
    let h =
        harness_with("autonomy:\n  escalate_to: local:alice\n", LocalAdapter::new(&["alice", "bob"])).await;
    let home = clite_cron::Autonomy::for_home(&h.runner.paths, &h.runner.config());
    let now = clite_cron::now();
    let reference = home.feedback.remember("initiative:context", "the user's trip to Bali", None, now);
    assert!(h.runner.post_initiative("Jadi berangkat ke Bali minggu depan?", &reference).await);
    let message = h.local.outbox().pop().unwrap();
    let keyboard = message.buttons.clone().expect("never again");
    assert_eq!(keyboard[0][0].data.as_deref(), Some(format!("fb:{reference}:never").as_str()));

    let dislike = vec!["👎".to_string()];
    let bob = LocalAdapter::source("bob", ChatType::Dm, None);
    assert_eq!(h.runner.handle_reaction(&bob, &message.message_id, &dislike), None, "not the operator chat");
    assert_eq!(h.runner.handle_reaction(&alice(), &message.message_id, &dislike), Some("disliked"));
    assert_eq!(home.feedback.stats("initiative:", 30.0, now)["disliked"], 1.0);

    // Pressing "never again" under it mutes the subject.
    h.local.press(alice(), &format!("fb:{reference}:never"), &message.message_id);
    wait_answers(&h.local, 1).await;
    assert!(home.feedback.muted("initiative:context", "the user's trip to Bali", now).is_some());
}

#[tokio::test]
async fn a_suggestion_delivered_by_the_loop_is_linked_for_reactions() {
    let h =
        harness_with("autonomy:\n  escalate_to: local:alice\n", LocalAdapter::new(&["alice", "bob"])).await;
    let home = clite_cron::Autonomy::for_home(&h.runner.paths, &h.runner.config());
    let now = clite_cron::now();
    let reference = home.feedback.remember("proposal:idea", "Archive old mail", None, now);
    let buttons = serde_json::json!([clite_cron::feedback::never_button(&reference)]);
    h.runner
        .deliver_job_with_feedback(
            "local:alice",
            None,
            "C-lite",
            "Archive old mail?",
            Some(&buttons),
            &reference,
        )
        .await
        .unwrap();
    let message = h.local.outbox().pop().unwrap();
    assert!(message.buttons.is_some());
    assert_eq!(h.runner.handle_reaction(&alice(), &message.message_id, &["👍".to_string()]), Some("liked"));
    assert_eq!(home.feedback.stats("proposal:idea", 30.0, now)["liked"], 1.0);
}

#[tokio::test]
async fn no_initiative_without_an_operator_chat_while_a_turn_waits_or_when_it_cannot_be_sent() {
    let h = harness().await;
    assert!(h.runner.operator_source().is_none());
    assert!(!h.runner.post_initiative("Hello?", "").await, "no escalate_to and no home channel");
    assert!(h.local.outbox().is_empty());

    let h =
        harness_with("autonomy:\n  escalate_to: local:alice\n", LocalAdapter::new(&["alice", "bob"])).await;
    h.local.refuse_sends(true);
    assert!(!h.runner.post_initiative("Mau dilanjutkan?", "").await);
    h.local.refuse_sends(false);
    let session = h.runner.session_for(&alice()).await.unwrap();
    assert!(
        !session.runtime().history().iter().any(|m| m.text() == "Mau dilanjutkan?"),
        "a message that never arrived is not kept"
    );

    // A turn waiting for an approval is not interrupted by a question.
    h.local.inject("alice", "!terminal {\"command\": \"rm -rf build\"}");
    h.local.wait_for("Choose an approval option.", WAIT).await.expect("prompt");
    assert!(!h.runner.post_initiative("Mau dilanjutkan?", "").await);
    assert!(!h.local.texts().iter().any(|t| t == "Mau dilanjutkan?"));
}
