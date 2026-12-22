use super::*;

fn queue() -> (tempfile::TempDir, TaskQueue) {
    let dir = tempfile::tempdir().unwrap();
    let q = TaskQueue::new(dir.path().join("autonomy"));
    (dir, q)
}

fn add(q: &TaskQueue, prompt: &str, now: f64) -> Task {
    q.add(NewTask::new(prompt), now).unwrap().unwrap()
}

#[test]
fn priorities_and_text_checks() {
    assert_eq!(parse_priority(&json!("HIGH")).unwrap(), 2);
    assert_eq!(parse_priority(&json!(9)).unwrap(), 3);
    assert_eq!(parse_priority(&json!("")).unwrap(), 1);
    assert_eq!(parse_priority(&json!("2")).unwrap(), 2);
    assert!(parse_priority(&json!(true)).is_err());
    assert!(parse_priority(&json!("soon")).unwrap_err().0.contains("low, normal, high, urgent"));
    assert!(check_text("  ", "").is_err());
    let (prompt, title) = check_text("  first line\nsecond  ", "").unwrap();
    assert_eq!((prompt.as_str(), title.as_str()), ("first line\nsecond", "first line"));
    assert!(check_text(&"x".repeat(MAX_PROMPT_CHARS + 1), "").is_err());
    assert_eq!(backoff_seconds(1, 60.0, 3600.0), 60.0);
    assert_eq!(backoff_seconds(3, 60.0, 3600.0), 240.0);
    assert_eq!(backoff_seconds(30, 60.0, 3600.0), 3600.0);
}

#[test]
fn format_matches_python_and_dedupe_holds() {
    let (_d, q) = queue();
    let t = q
        .add(NewTask { dedupe_key: Some("k1".into()), ..NewTask::new("check the disk") }, 10.0)
        .unwrap()
        .unwrap();
    assert!(
        q.add(NewTask { dedupe_key: Some("k1".into()), ..NewTask::new("again") }, 11.0).unwrap().is_none()
    );
    let raw: Value = serde_json::from_str(&std::fs::read_to_string(&q.path).unwrap()).unwrap();
    let stored = &raw["tasks"][0];
    for key in [
        "id",
        "title",
        "prompt",
        "priority",
        "status",
        "attempts",
        "max_attempts",
        "next_attempt_at",
        "phase",
        "history",
    ] {
        assert!(stored.get(key).is_some(), "{key}");
    }
    assert_eq!(stored["status"], "pending");
    assert_eq!(id(&t).len(), 10);
    // Unknown fields from another build survive a transaction.
    let mut raw = raw;
    raw["tasks"][0]["python_only"] = json!({"x": 1});
    std::fs::write(&q.path, serde_json::to_string(&raw).unwrap()).unwrap();
    q.set_priority(id(&t), &json!("high")).unwrap();
    assert_eq!(q.get(id(&t)).unwrap()["python_only"], json!({"x": 1}));
}

#[test]
fn corrupt_file_is_kept_not_replaced() {
    let (_d, q) = queue();
    std::fs::create_dir_all(&q.directory).unwrap();
    std::fs::write(&q.path, "{not json").unwrap();
    let kept = || {
        let names = std::fs::read_dir(&q.directory).unwrap().map(|e| e.unwrap().file_name());
        names.filter(|n| n.to_string_lossy().starts_with("tasks.json.corrupt-")).count()
    };
    // Who only looks leaves it alone; the first change keeps it aside.
    assert!(q.list(None).is_empty());
    assert_eq!(kept(), 0);
    assert_eq!(std::fs::read_to_string(&q.path).unwrap(), "{not json");
    add(&q, "x", 1.0);
    add(&q, "y", 2.0);
    assert_eq!((kept(), q.list(None).len()), (1, 2));
}

#[test]
fn what_changes_nothing_writes_nothing() {
    let (_d, q) = queue();
    assert!(q.claim("w", 60.0, 1.0).unwrap().is_none());
    assert!(!q.path.exists(), "an idle queue makes no file");
    let t = add(&q, "x", 1.0);
    q.claim("w", 100.0, 2.0).unwrap();
    let before = std::fs::metadata(&q.path).unwrap().modified().unwrap();
    std::thread::sleep(std::time::Duration::from_millis(20));
    // Nothing to claim, no such task, a lease that is still fresh.
    assert!(q.claim("w2", 100.0, 3.0).unwrap().is_none());
    assert!(q.cancel("nope", 3.0).is_err());
    assert!(q.renew(id(&t), "w", 100.0, 10.0).unwrap());
    assert_eq!(std::fs::metadata(&q.path).unwrap().modified().unwrap(), before);
    // A quarter of the lease is gone: it is renewed.
    assert!(q.renew(id(&t), "w", 100.0, 30.0).unwrap());
    assert_eq!(num(&q.get(id(&t)).unwrap(), "lease_until"), 130.0);
}

#[test]
fn a_queue_that_cannot_be_written_fails_and_forgets_nothing() {
    let (_d, q) = queue();
    std::fs::create_dir_all(&q.path).unwrap(); // a directory where the file belongs
    let error = q.add(NewTask::new("x"), 1.0).unwrap_err().0;
    assert!(error.contains("cannot be changed"), "{error}");
    assert!(q.renew("x", "w", 60.0, 1.0).is_err(), "nobody knows, which is not a no");
}

#[test]
fn claim_orders_by_priority_and_aging() {
    let (_d, q) = queue();
    let low = q.add(NewTask { priority: json!("low"), ..NewTask::new("low one") }, 1.0).unwrap().unwrap();
    let high =
        q.add(NewTask { priority: json!("high"), ..NewTask::new("high one") }, 7201.0).unwrap().unwrap();
    // low has aged two levels (2.0) and high just arrived (2.0): the older one wins the tie.
    let first = q.claim("w1", 60.0, 7201.0).unwrap().unwrap();
    assert_eq!(id(&first), id(&low));
    assert_eq!((status(&first), int(&first, "attempts"), int(&first, "runs")), (RUNNING, 1, 1));
    let second = q.claim("w2", 60.0, 7201.0).unwrap().unwrap();
    assert_eq!(id(&second), id(&high));
    assert!(q.claim("w3", 60.0, 7201.0).unwrap().is_none());
}

#[test]
fn fencing_and_lease_expiry() {
    let (_d, q) = queue();
    let t = add(&q, "do it", 0.0);
    let tid = id(&t).to_string();
    q.claim("w1", 100.0, 0.0).unwrap().unwrap();
    assert!(q.renew(&tid, "w1", 100.0, 50.0).unwrap());
    assert!(!q.renew(&tid, "someone", 100.0, 50.0).unwrap());
    // w1 stalls past its lease; w2 takes the task back.
    let taken = q.claim("w2", 100.0, 200.0).unwrap().unwrap();
    assert_eq!((text(&taken, "lease_owner").as_str(), int(&taken, "attempts")), ("w2", 2));
    assert!(q.complete(&tid, "w1", "late result", Value::Null, None, 210.0).is_none());
    let done = q.complete(&tid, "w2", "result", json!({"ok": true}), Some("s1"), 220.0).unwrap();
    assert_eq!((status(&done), text(&done, "result").as_str()), (DONE, "result"));
    let events: Vec<String> = done["history"]
        .as_array()
        .unwrap()
        .iter()
        .map(|h| h["event"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(events, vec!["claimed", "lease_expired", "claimed", "done"]);
}

#[test]
fn stalling_runs_out_of_attempts() {
    let (_d, q) = queue();
    let t = q.add(NewTask { max_attempts: 1, ..NewTask::new("stall") }, 0.0).unwrap().unwrap();
    q.claim("w1", 10.0, 0.0).unwrap();
    assert!(q.claim("w2", 10.0, 20.0).unwrap().is_none());
    let t = q.get(id(&t)).unwrap();
    assert_eq!(status(&t), ESCALATED);
    assert!(text(&t, "escalation").contains("kept stalling"));
    assert!(given_up(&t));
    assert_eq!(t["history"].as_array().unwrap().last().unwrap()["event"], "escalated");
}

#[test]
fn giving_up_is_no_question_and_takes_no_default() {
    let (_d, q) = queue();
    let t = q.add(NewTask { max_attempts: 1, ..NewTask::new("deploy") }, 0.0).unwrap().unwrap();
    q.claim("w", 600.0, 0.0).unwrap();
    q.escalate(id(&t), "w", "Which host?", "", "staging", 1.0).unwrap();
    assert!(!given_up(&q.get(id(&t)).unwrap()));
    q.reply(id(&t), "web1", 2.0).unwrap();
    q.claim("w", 600.0, 3.0).unwrap().unwrap();
    let after = q.fail(id(&t), "w", Failure::new("no route"), 4.0).unwrap();
    assert!(given_up(&after));
    assert_eq!((text(&after, "escalation_default").as_str(), num(&after, "escalated_at")), ("", 0.0));
    assert_eq!(escalated_at(&after), 4.0);
}

#[test]
fn what_waits_for_a_person_is_signalled_once() {
    let (_d, q) = queue();
    let mut heard = clite_core::signals::subscribe();
    let asks = add(&q, "ask", 0.0);
    q.claim("w", 600.0, 1.0).unwrap();
    q.escalate(id(&asks), "w", "Which?", "", "", 2.0).unwrap();
    q.set_priority(id(&asks), &json!("high")).unwrap();
    let idea = q.add(NewTask { proposed: true, ..NewTask::new("idea") }, 3.0).unwrap().unwrap();
    let stalls = q.add(NewTask { max_attempts: 1, ..NewTask::new("stall") }, 4.0).unwrap().unwrap();
    q.claim("w", 10.0, 5.0).unwrap().unwrap();
    q.claim("w", 10.0, 60.0).unwrap();
    let mine = [id(&asks), id(&idea), id(&stalls)];
    let mut signals = Vec::new();
    while let Ok(signal) = heard.try_recv() {
        if signal.kind == SignalKind::TaskChanged && mine.contains(&signal.detail.as_str()) {
            signals.push(signal.detail);
        }
    }
    assert_eq!(signals, mine);
}

#[test]
fn tasks_are_taken_when_their_turn_comes() {
    let (_d, q) = queue();
    let ids: Vec<String> = (1..4).map(|n| id(&add(&q, &format!("t{n}"), f64::from(n))).to_string()).collect();
    assert_eq!(q.next(2, 10.0).unwrap(), ids[..2]);
    assert!(q.list(None).iter().all(|t| status(t) == PENDING), "only looked at");
    assert_eq!(id(&q.claim_one(&ids[1], "w", 60.0, 11.0).unwrap().unwrap()), ids[1]);
    assert!(q.claim_one(&ids[1], "w2", 60.0, 12.0).unwrap().is_none(), "somebody has it");
    q.cancel(&ids[0], 12.0).unwrap();
    assert!(q.claim_one(&ids[0], "w", 60.0, 13.0).unwrap().is_none(), "cancelled meanwhile");
    assert_eq!(q.next(5, 13.0).unwrap(), ids[2..]);
}

#[test]
fn a_task_is_claimed_by_one_of_many_workers() {
    let (_d, q) = queue();
    for n in 0..5 {
        add(&q, &format!("t{n}"), f64::from(n));
    }
    let taken: Vec<String> = std::thread::scope(|scope| {
        let workers: Vec<_> = (0..4)
            .map(|w| {
                let q = &q;
                scope.spawn(move || {
                    let name = format!("w{w}");
                    let claims = std::iter::from_fn(|| q.claim(&name, 600.0, 10.0).unwrap());
                    claims.map(|t| id(&t).to_string()).collect::<Vec<_>>()
                })
            })
            .collect();
        workers.into_iter().flat_map(|w| w.join().unwrap()).collect()
    });
    assert_eq!((taken.len(), taken.iter().collect::<HashSet<_>>().len()), (5, 5));
}

#[test]
fn agents_queue_no_more_than_they_may_even_at_once() {
    let (_d, q) = queue();
    add(&q, "the user's own", 0.0);
    let new = || NewTask { source: "agent".into(), max_by_agents: Some(3), ..NewTask::new("more work") };
    let added = std::thread::scope(|scope| {
        let agents: Vec<_> = (0..8).map(|_| scope.spawn(|| q.add(new(), 1.0).is_ok())).collect();
        agents.into_iter().filter_map(|a| a.join().unwrap().then_some(())).count()
    });
    assert_eq!((added, q.list(None).len()), (3, 4));
    assert!(q.add(new(), 2.0).unwrap_err().0.contains("open task limit reached (3)"));
    // A finished one makes room.
    let one = q.list(None).into_iter().find(|t| text(t, "source") == "agent").unwrap();
    q.cancel(id(&one), 3.0).unwrap();
    assert!(q.add(new(), 4.0).is_ok());
}

#[test]
fn failure_retries_with_backoff_then_escalates() {
    let (_d, q) = queue();
    let t = q.add(NewTask { max_attempts: 2, ..NewTask::new("flaky") }, 0.0).unwrap().unwrap();
    let tid = id(&t).to_string();
    q.claim("w", 600.0, 0.0).unwrap().unwrap();
    let failure = Failure { attempt_note: Some("tried A".into()), ..Failure::new("boom") };
    let after = q.fail(&tid, "w", failure, 10.0).unwrap();
    assert_eq!((status(&after), num(&after, "next_attempt_at")), (PENDING, 70.0));
    assert!(q.claim("w", 600.0, 69.0).unwrap().is_none());
    q.claim("w", 600.0, 70.0).unwrap().unwrap();
    let after = q
        .fail(&tid, "w", Failure { attempt_note: Some("tried B".into()), ..Failure::new("boom again") }, 80.0)
        .unwrap();
    assert_eq!(status(&after), ESCALATED);
    assert_eq!(text(&after, "escalation"), "failed after 2 attempt(s): boom again");
    assert_eq!(after["attempt_log"].as_array().unwrap().len(), 2);
    // A reply puts it back with fresh attempts.
    let replied = q.reply(&tid, "use B instead", 100.0).unwrap();
    assert_eq!((status(&replied), int(&replied, "attempts")), (PENDING, 0));
    assert_eq!(text(&replied, "human_reply"), "use B instead");
    assert!(q.reply(&tid, "again", 101.0).unwrap_err().0.contains("not waiting for a reply"));
    assert!(q.reply(&tid, "  ", 101.0).is_err());
}

#[test]
fn release_does_not_spend_an_attempt() {
    let (_d, q) = queue();
    let t = add(&q, "long job", 0.0);
    q.claim("w", 600.0, 0.0).unwrap();
    let back = q.release(id(&t), "w", "stopped", 5.0).unwrap();
    assert_eq!((status(&back), int(&back, "attempts")), (PENDING, 0));
}

#[test]
fn escalation_keeps_question_and_default() {
    let (_d, q) = queue();
    let t = add(&q, "deploy", 0.0);
    q.claim("w", 600.0, 0.0).unwrap();
    let parked = q.escalate(id(&t), "w", "Which region?", "partial", "use eu-west", 5.0).unwrap();
    assert_eq!(status(&parked), ESCALATED);
    assert_eq!(text(&parked, "escalation_default"), "use eu-west");
    assert_eq!(num(&parked, "escalated_at"), 5.0);
    assert!(q.claim_notice(id(&t), "escalation_reminded", 6.0));
    assert!(!q.claim_notice(id(&t), "escalation_reminded", 7.0));
    q.release_notice(id(&t), "escalation_reminded");
    assert!(q.claim_notice(id(&t), "escalation_reminded", 8.0));
}

#[test]
fn proposals_wait_for_a_person() {
    let (_d, q) = queue();
    let p = q
        .add(NewTask { proposed: true, max_open: Some(1), ..NewTask::new("suggested work") }, 0.0)
        .unwrap()
        .unwrap();
    assert!(q.add(NewTask { proposed: true, max_open: Some(1), ..NewTask::new("another") }, 0.0).is_err());
    assert!(q.claim("w", 60.0, 1.0).unwrap().is_none());
    q.approve(id(&p), 2.0).unwrap();
    assert!(q.approve(id(&p), 3.0).is_err());
    assert_eq!(id(&q.claim("w", 60.0, 3.0).unwrap().unwrap()), id(&p));
    let r = q.add(NewTask { proposed: true, ..NewTask::new("third") }, 0.0).unwrap().unwrap();
    let rejected = q.reject(id(&r), "not useful", false, 4.0).unwrap();
    assert_eq!((status(&rejected), text(&rejected, "error").as_str()), (CANCELLED, "rejected: not useful"));
}

#[test]
fn open_limit_and_depth_limit() {
    let (_d, q) = queue();
    let parent = add(&q, "parent", 0.0);
    let child = q
        .add(
            NewTask { parent_id: Some(id(&parent).into()), max_depth: Some(1), ..NewTask::new("child") },
            0.0,
        )
        .unwrap()
        .unwrap();
    assert_eq!(int(&child, "depth"), 1);
    let deeper =
        q.add(NewTask { parent_id: Some(id(&child).into()), max_depth: Some(1), ..NewTask::new("x") }, 0.0);
    assert!(deeper.unwrap_err().0.contains("deeper than 1"));
    assert!(
        q.add(NewTask { max_open: Some(2), ..NewTask::new("third") }, 0.0).unwrap_err().0.contains("limit 2")
    );
}

#[test]
fn dependencies_and_resources() {
    let (_d, q) = queue();
    let a = q.add(NewTask { resources: vec!["host:db".into()], ..NewTask::new("a") }, 0.5).unwrap().unwrap();
    let b = q.add(NewTask { depends_on: vec![id(&a).into()], ..NewTask::new("b") }, 1.0).unwrap().unwrap();
    let c = q.add(NewTask { resources: vec!["host:db".into()], ..NewTask::new("c") }, 2.0).unwrap().unwrap();
    assert_eq!(id(&q.claim("w1", 600.0, 10.0).unwrap().unwrap()), id(&a));
    // b waits for a, c waits for the host a holds.
    assert!(q.claim("w2", 600.0, 10.0).unwrap().is_none());
    q.complete(id(&a), "w1", "ok", Value::Null, None, 11.0).unwrap();
    let next = q.claim("w2", 600.0, 12.0).unwrap().unwrap();
    assert_eq!(id(&next), id(&b));
    assert_eq!(id(&q.claim("w3", 600.0, 12.0).unwrap().unwrap()), id(&c));
    // A task whose prerequisite was cancelled is cancelled with a reason.
    let x = add(&q, "x", 20.0);
    let y = q.add(NewTask { depends_on: vec![id(&x).into()], ..NewTask::new("y") }, 20.0).unwrap().unwrap();
    q.cancel(id(&x), 21.0).unwrap();
    assert!(q.claim("w", 600.0, 22.0).unwrap().is_none());
    let y = q.get(id(&y)).unwrap();
    assert_eq!(status(&y), CANCELLED);
    assert!(text(&y, "error").contains("prerequisite"));
}

fn steps() -> Vec<PlanStep> {
    vec![
        PlanStep { key: "s1".into(), title: "one".into(), prompt: "do one".into(), depends_on: vec![] },
        PlanStep {
            key: "s2".into(),
            title: "two".into(),
            prompt: "do two".into(),
            depends_on: vec!["s1".into()],
        },
    ]
}

#[test]
fn plans_settle_into_synthesis() {
    let (_d, q) = queue();
    let p = q.add(NewTask { plan: true, ..NewTask::new("big job") }, 0.0).unwrap().unwrap();
    assert_eq!(text(&p, "phase"), "plan");
    q.claim("w", 600.0, 0.0).unwrap();
    let kids = q.wait_for_plan(id(&p), "w", &steps(), 1.0).unwrap().unwrap();
    assert_eq!(status(&q.get(id(&p)).unwrap()), WAITING);
    assert_eq!(strings(&kids[1], "depends_on"), vec![id(&kids[0]).to_string()]);
    for kid in &kids {
        let claimed = q.claim("w", 600.0, 2.0).unwrap().unwrap();
        assert_eq!(id(&claimed), id(kid));
        q.complete(id(kid), "w", "part done", Value::Null, None, 3.0).unwrap();
    }
    let parent = q.claim("w", 600.0, 4.0).unwrap().unwrap();
    assert_eq!((id(&parent), text(&parent, "phase").as_str()), (id(&p), "synthesize"));
}

#[test]
fn a_broken_plan_is_replanned_then_escalated() {
    let (_d, q) = queue();
    let p = q.add(NewTask { plan: true, max_attempts: 1, ..NewTask::new("big job") }, 0.0).unwrap().unwrap();
    let pid = id(&p).to_string();
    for round in 0..=MAX_REPLANS {
        let now = 10.0 * round as f64;
        let claimed = q.claim("w", 600.0, now).unwrap().unwrap();
        assert_eq!(id(&claimed), pid);
        let kids = q.wait_for_plan(&pid, "w", &steps(), now).unwrap().unwrap();
        q.claim("w", 600.0, now + 1.0).unwrap().unwrap();
        q.fail(id(&kids[0]), "w", Failure::new("broken"), now + 2.0).unwrap();
        assert_eq!(status(&q.get(id(&kids[0])).unwrap()), ESCALATED); // one attempt only
        q.cancel(id(&kids[0]), now + 3.0).unwrap();
        q.claim("nobody", 600.0, now + 4.0).unwrap(); // settles the plan (then may claim the parent)
        let parent = q.get(&pid).unwrap();
        if round < MAX_REPLANS {
            assert_eq!(int(&parent, "replans"), round + 1);
            assert!(text(&parent, "feedback").contains("Part of the previous plan failed"));
            assert_eq!(status(&q.get(id(&kids[1])).unwrap()), CANCELLED);
            q.release(&pid, "nobody", "test", now + 5.0);
        } else {
            assert_eq!(status(&parent), ESCALATED);
            assert!(text(&parent, "escalation").contains("re-plans"));
        }
    }
}

#[test]
fn cancelling_a_plan_cancels_its_subtasks() {
    let (_d, q) = queue();
    let p = q.add(NewTask { plan: true, ..NewTask::new("big job") }, 0.0).unwrap().unwrap();
    q.claim("w", 600.0, 0.0).unwrap();
    let kids = q.wait_for_plan(id(&p), "w", &steps(), 1.0).unwrap().unwrap();
    q.cancel(&id(&p)[..6], 2.0).unwrap();
    for kid in kids {
        assert_eq!(status(&q.get(id(&kid)).unwrap()), CANCELLED);
    }
    assert!(q.cancel(id(&p), 3.0).unwrap_err().0.contains("already cancelled"));
}

/// Add this many finished tasks, `old0` the oldest.
fn finished_before(q: &TaskQueue, many: usize) {
    let mut stored: Stored = crate::load(&q.path);
    let old = |n: usize| json!({"id": format!("old{n}"), "status": DONE, "finished_at": 10.0 + n as f64});
    stored.tasks.extend((0..many).map(old));
    crate::write_json(&q.path, &stored).unwrap();
}

#[test]
fn finished_tasks_are_pruned() {
    let (_d, q) = queue();
    finished_before(&q, KEEP_FINISHED + 4);
    let t = add(&q, "the last one", 1000.0);
    q.cancel(id(&t), 1001.0).unwrap();
    let left = q.list(None);
    assert_eq!(left.len(), KEEP_FINISHED);
    assert!(left.iter().any(|x| id(x) == id(&t)));
    for (n, kept) in [(0, false), (4, false), (5, true)] {
        assert_eq!(left.iter().any(|x| id(x) == format!("old{n}")), kept, "old{n}");
    }
}

#[test]
fn a_finished_task_that_is_still_needed_is_not_pruned() {
    let (_d, q) = queue();
    // A step of a plan and a prerequisite, both done long ago.
    let p = q.add(NewTask { plan: true, ..NewTask::new("big job") }, 0.0).unwrap().unwrap();
    q.claim("w", 1e9, 0.0).unwrap();
    let kids = q.wait_for_plan(id(&p), "w", &steps(), 1.0).unwrap().unwrap();
    q.claim("w", 1e9, 2.0).unwrap().unwrap();
    q.complete(id(&kids[0]), "w", "part one", Value::Null, None, 3.0).unwrap();
    let first = add(&q, "first", 4.0);
    let then = q
        .add(
            NewTask { depends_on: vec![id(&first).into()], not_before: Some(1e9), ..NewTask::new("then") },
            4.0,
        )
        .unwrap()
        .unwrap();
    q.claim_one(id(&first), "w", 1e9, 5.0).unwrap().unwrap();
    q.complete(id(&first), "w", "ok", Value::Null, None, 6.0).unwrap();
    finished_before(&q, KEEP_FINISHED + 5);
    add(&q, "one more", 1000.0);
    let left = q.list(None);
    assert_eq!(left.iter().filter(|t| finished(t)).count(), KEEP_FINISHED);
    for needed in [id(&kids[0]), id(&first), id(&then), "old304"] {
        assert!(left.iter().any(|t| id(t) == needed), "{needed}");
    }
    assert!(!left.iter().any(|t| id(t) == "old0"));
}

#[test]
fn effects_are_recorded_even_for_a_run_that_lost_its_lease() {
    let (_d, q) = queue();
    let t = add(&q, "send", 0.0);
    q.claim("w", 600.0, 0.0).unwrap();
    assert!(q.record_effect(id(&t), "send_message:abc", json!({"at": 1.0, "run": 1})));
    assert!(!q.record_effect("gone", "x", json!({})));
    assert!(q.annotate(id(&t), "w", json!({"model_tier": 1})));
    assert!(!q.annotate(id(&t), "other", json!({"model_tier": 2})));
    let t = q.get(id(&t)).unwrap();
    assert_eq!(
        (t["effects"]["send_message:abc"]["run"].clone(), t["model_tier"].clone()),
        (json!(1), json!(1))
    );
}
