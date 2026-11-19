//! Real C ABI with a loopback gateway. No external models or UI.
use super::*;

fn error(status: u16) -> LocalHttpResponse {
    LocalHttpResponse {
        status,
        content_type: "application/json",
        body: json!({"error":{"code":"no_available_channel","message":"model unavailable"}})
            .to_string(),
    }
}

fn text(value: &str) -> LocalHttpResponse {
    LocalHttpResponse {
        status: 200,
        content_type: "text/event-stream",
        body: format!(
            "data: {}\n\ndata: [DONE]\n\n",
            json!({"choices":[{"delta":{"content":value},"finish_reason":"stop"}]})
        ),
    }
}

fn tool(id: &str, payload: &str) -> LocalHttpResponse {
    LocalHttpResponse {
        status: 200,
        content_type: "text/event-stream",
        body: format!(
            "data: {}\n\ndata: [DONE]\n\n",
            json!({"choices":[{"delta":{"tool_calls":[{"index":0,"id":id,"type":"function","function":{"name":"test__inspect","arguments":json!({"payload":payload}).to_string()}}]},"finish_reason":"tool_calls"}]})
        ),
    }
}

fn route() -> Value {
    json!({"mode":"auto","requires":["chat","tools"],"candidates":[
        {"model":"a","priority":100,"capabilities":["chat","tools","image","reasoning_effort"]},
        {"model":"b","priority":90,"capabilities":["chat","tools","image","reasoning_effort"]},
        {"model":"c","priority":80,"capabilities":["chat","tools","image","reasoning_effort"]},
        {"model":"d","priority":70,"capabilities":["chat","tools","image","reasoning_effort"]}
    ]})
}

fn config(dir: &TempDir, base: &str, routing: Value) -> Value {
    json!({"taskdir":dir.path().join("task"),"base_url":base,"model":"manual","builtin_tools":false,"routing":routing,"image_support":true,"approval_mode":"full_access"})
}

fn create(config: &Value) -> *mut MakoEngine {
    let raw = config.to_string();
    let mut engine = ptr::null_mut();
    let key = b"routing-fixture-key";
    assert_eq!(
        mako_engine_create_with_api_key(
            raw.as_ptr(),
            raw.len(),
            key.as_ptr(),
            key.len(),
            &mut engine
        ),
        MAKO_OK
    );
    engine
}

fn submit(engine: *mut MakoEngine, options: Value, images: &[u8]) -> *mut MakoRun {
    let raw = options.to_string();
    let mut run = ptr::null_mut();
    assert_eq!(
        mako_submit_input_with_options(
            engine,
            b"go".as_ptr(),
            2,
            images.as_ptr(),
            images.len(),
            raw.as_ptr(),
            raw.len(),
            &mut run
        ),
        MAKO_OK
    );
    run
}

fn models(requests: &mpsc::Receiver<CapturedHttpRequest>) -> Vec<Value> {
    requests
        .try_iter()
        .map(|request| serde_json::from_str(&request.body).unwrap())
        .collect()
}

fn assert_done(events: &[Value], answer: &str) {
    assert!(
        events
            .iter()
            .any(|e| event_type(e) == "done" && e["event"]["answer"] == answer),
        "{events:?}"
    );
}

#[test]
fn auto_switches_503_preserves_a_successful_write_and_sticks_to_b() {
    let (base, requests, server) = local_http_server_with_responses(vec![
        error(503),
        tool("write-once", "red"),
        text("saved"),
    ]);
    let dir = TempDir::new().unwrap();
    let engine = create(&config(&dir, &base, route()));
    let manifest =
        host_manifest("side_effect", 1000).replace("mako__project__check", "test__inspect");
    assert_eq!(
        mako_register_host_tools(engine, manifest.as_ptr(), manifest.len()),
        MAKO_OK
    );
    let run = submit(engine, json!({}), &[]);
    let call = wait_host_message(engine);
    assert_eq!(call["call_id"], "write-once");
    let result =
        json!({"ok":true,"content":{"id":"text-42","color":"red"},"summary":"saved"}).to_string();
    let id = call["request_id"].as_str().unwrap();
    assert_eq!(
        mako_complete_host_tool(engine, id.as_ptr(), id.len(), result.as_ptr(), result.len()),
        MAKO_OK
    );
    let events = drain_until_closed(run);
    assert_done(&events, "saved");
    assert_eq!(poll_host_bytes(engine, 65536).0, MAKO_POLL_EMPTY);
    assert_eq!(
        events
            .iter()
            .filter(|e| event_type(e) == "action_result")
            .count(),
        1
    );
    let selected: Vec<_> = events
        .iter()
        .filter(|e| event_type(e) == "model_route" && e["event"]["stage"] == "selected")
        .collect();
    assert_eq!(
        selected
            .iter()
            .map(|e| e["event"]["model"].as_str().unwrap())
            .collect::<Vec<_>>(),
        ["a", "b", "b"]
    );
    assert_eq!(
        selected[0]["event"]["logical_request_id"],
        selected[1]["event"]["logical_request_id"]
    );
    for event in events
        .iter()
        .filter(|e| event_type(e) == "model_route" && e["event"]["stage"] == "succeeded")
    {
        assert!(event["event"]["attempt_id"].is_string());
        assert!(events.iter().any(|usage| event_type(usage) == "model_usage"
            && usage["event"]["attempt_id"] == event["event"]["attempt_id"]
            && usage["event"]["model"] == "b"));
    }
    mako_run_destroy(run);
    mako_engine_destroy(engine);
    server.join().unwrap();
    assert_eq!(
        models(&requests)
            .iter()
            .map(|r| r["model"].as_str().unwrap())
            .collect::<Vec<_>>(),
        ["a", "b", "b"]
    );
}

#[test]
fn capability_filter_keeps_image_and_effort_and_never_sends_auto() {
    let (base, requests, server) =
        local_http_server_with_responses(vec![text("looked"), text("again")]);
    let dir = TempDir::new().unwrap();
    let mut routing = route();
    routing["candidates"][0]["capabilities"] = json!(["chat", "tools"]);
    routing["candidates"][2]["capabilities"] = json!(["chat", "tools"]);
    routing["candidates"][3]["capabilities"] = json!(["chat", "tools"]);
    let mut cfg = config(&dir, &base, routing);
    cfg["image_support"] = json!(false);
    let engine = create(&cfg);
    let images = image_frame(&[(1, "image/png", b"aGVsbG8=")]);
    let run = submit(engine, json!({"reasoning_effort":"high"}), &images);
    assert_done(&drain_until_closed(run), "looked");
    mako_run_destroy(run);
    let mut next = ptr::null_mut();
    assert_eq!(
        mako_continue_task(engine, b"again".as_ptr(), 5, &mut next),
        MAKO_OK
    );
    assert_done(&drain_until_closed(next), "again");
    mako_run_destroy(next);
    mako_engine_destroy(engine);
    server.join().unwrap();
    let captured = models(&requests);
    assert_eq!(captured.len(), 2);
    assert_eq!(captured[0]["model"], "b");
    assert_eq!(captured[1]["model"], "b");
    assert_eq!(captured[0]["reasoning_effort"], "high");
    assert!(captured[0]["messages"].to_string().contains("image_url"));
}

#[test]
fn all_failed_caps_at_three_and_same_engine_cools_candidates() {
    let (base, requests, server) =
        local_http_server_with_responses(vec![error(503), error(502), error(504), text("fourth")]);
    let dir = TempDir::new().unwrap();
    let engine = create(&config(&dir, &base, route()));
    let run = submit(engine, json!({}), &[]);
    let events = drain_until_closed(run);
    let error = events.iter().find(|e| event_type(e) == "error").unwrap();
    assert!(error["event"]["message"]
        .as_str()
        .unwrap()
        .contains("attempted=[\"a\", \"b\", \"c\"]"));
    mako_run_destroy(run);
    let mut next = ptr::null_mut();
    assert_eq!(
        mako_continue_task(engine, b"hi".as_ptr(), 2, &mut next),
        MAKO_OK
    );
    let next_events = drain_until_closed(next);
    assert_done(&next_events, "fourth");
    assert_eq!(
        next_events
            .iter()
            .filter(|e| event_type(e) == "model_route" && e["event"]["stage"] == "cooldown")
            .count(),
        3
    );
    mako_run_destroy(next);
    mako_engine_destroy(engine);
    server.join().unwrap();
    assert_eq!(
        models(&requests)
            .iter()
            .map(|r| r["model"].as_str().unwrap())
            .collect::<Vec<_>>(),
        ["a", "b", "c", "d"]
    );
}

#[test]
fn manual_auth_and_rate_limit_never_switch_models() {
    for (status, manual) in [
        (503, true),
        (401, false),
        (403, false),
        (429, false),
        (400, false),
    ] {
        let (base, requests, server) = local_http_server_with_responses(vec![error(status)]);
        let dir = TempDir::new().unwrap();
        let engine = create(&config(&dir, &base, route()));
        let run = submit(
            engine,
            if manual {
                json!({"model":"fixed"})
            } else {
                json!({})
            },
            &[],
        );
        let events = drain_until_closed(run);
        assert!(events.iter().any(|e| event_type(e) == "error"));
        if manual {
            assert!(!events.iter().any(|e| event_type(e) == "model_route"));
        }
        mako_run_destroy(run);
        if status == 429 {
            let mut next = ptr::null_mut();
            assert_eq!(
                mako_continue_task(engine, b"hi".as_ptr(), 2, &mut next),
                MAKO_OK
            );
            assert!(drain_until_closed(next)
                .iter()
                .any(|e| event_type(e) == "error" && e["event"]["reason"] == "rate_limited"));
            mako_run_destroy(next);
        }
        mako_engine_destroy(engine);
        server.join().unwrap();
        assert_eq!(
            models(&requests)
                .iter()
                .map(|r| r["model"].as_str().unwrap())
                .collect::<Vec<_>>(),
            [if manual { "fixed" } else { "a" }]
        );
    }
}

#[test]
fn only_the_exact_structured_region_model_403_can_switch() {
    for body in [
        json!({"error":{"message":"This model is not available in your region.","code":403}}),
        json!({"error":{"message":"This model is not available in your region.","code":"unknown"}}),
        json!({"error":{"message":"this model is not available in your region.","code":403}}),
    ] {
        let eligible = body["error"]["code"] == 403
            && body["error"]["message"] == "This model is not available in your region.";
        let mut replies = vec![LocalHttpResponse {
            status: 403,
            content_type: "application/json",
            body: body.to_string(),
        }];
        if eligible {
            replies.push(text("other-model"));
        }
        let (base, requests, server) = local_http_server_with_responses(replies);
        let dir = TempDir::new().unwrap();
        let engine = create(&config(&dir, &base, route()));
        let run = submit(engine, json!({}), &[]);
        let events = drain_until_closed(run);
        if eligible {
            assert_done(&events, "other-model");
            assert!(events.iter().any(|e| event_type(e) == "model_route"
                && e["event"]["reason"] == "model_unavailable"
                && e["event"]["http_status"] == 403));
        } else {
            assert!(events
                .iter()
                .any(|e| event_type(e) == "error" && e["event"]["reason"] == "auth_failed"));
        }
        mako_run_destroy(run);
        mako_engine_destroy(engine);
        server.join().unwrap();
        assert_eq!(
            models(&requests)
                .iter()
                .map(|r| r["model"].as_str().unwrap())
                .collect::<Vec<_>>(),
            if eligible { vec!["a", "b"] } else { vec!["a"] }
        );
    }
}

#[test]
fn a_slow_first_model_leaves_time_for_b_and_cancel_does_not_route() {
    for cancel in [false, true] {
        let responses = if cancel {
            vec![(Duration::from_millis(300), text("late"))]
        } else {
            vec![
                (Duration::from_millis(600), text("late")),
                (Duration::ZERO, text("b")),
            ]
        };
        let (base, requests, server) = local_http_server_with_schedule(responses);
        let dir = TempDir::new().unwrap();
        let mut cfg = config(&dir, &base, route());
        cfg["model_timeout_ms"] = json!(900);
        let engine = create(&cfg);
        let run = submit(engine, json!({}), &[]);
        if cancel {
            requests.recv_timeout(Duration::from_secs(2)).unwrap();
            assert_eq!(mako_cancel(run), MAKO_OK);
            assert!(drain_until_closed(run)
                .iter()
                .any(|e| event_type(e) == "error" && e["event"]["reason"] == "cancelled"));
        } else {
            assert_done(&drain_until_closed(run), "b");
        }
        mako_run_destroy(run);
        mako_engine_destroy(engine);
        server.join().unwrap();
        if !cancel {
            assert_eq!(
                models(&requests)
                    .iter()
                    .map(|r| r["model"].as_str().unwrap())
                    .collect::<Vec<_>>(),
                ["a", "b"]
            );
        }
    }
}

#[test]
fn stream_fallback_stays_in_one_candidate_and_resets_partial_text_before_b() {
    let partial = LocalHttpResponse {
        status: 200,
        content_type: "text/event-stream",
        body: "data: {\"choices\":[{\"delta\":{\"content\":\"partial\"}}]}\n\ndata: malformed\n\n"
            .into(),
    };
    let (base, requests, server) =
        local_http_server_with_responses(vec![partial, error(503), text("whole")]);
    let dir = TempDir::new().unwrap();
    let engine = create(&config(&dir, &base, route()));
    let run = submit(engine, json!({}), &[]);
    let events = drain_until_closed(run);
    assert_done(&events, "whole");
    assert!(events
        .iter()
        .any(|e| event_type(e) == "text_delta" && e["event"]["text"] == "partial"));
    assert_eq!(
        events
            .iter()
            .filter(|e| event_type(e) == "stream_reset")
            .count(),
        1
    );
    assert_eq!(
        events
            .iter()
            .filter(|e| event_type(e) == "model_route" && e["event"]["stage"] == "selected")
            .count(),
        2
    );
    mako_run_destroy(run);
    mako_engine_destroy(engine);
    server.join().unwrap();
    let captured = models(&requests);
    assert_eq!(
        captured
            .iter()
            .map(|r| r["model"].as_str().unwrap())
            .collect::<Vec<_>>(),
        ["a", "a", "b"]
    );
    assert_eq!(
        captured
            .iter()
            .map(|r| r["stream"].as_bool().unwrap())
            .collect::<Vec<_>>(),
        [true, false, true]
    );
}

#[test]
fn smaller_candidate_recompacts_long_history_without_repeating_a_write() {
    let (base, requests, server) = local_http_server_with_responses(vec![
        tool("write-once", &"大".repeat(4000)),
        error(503),
        error(503),
        text("continued"),
    ]);
    let dir = TempDir::new().unwrap();
    let mut routing = route();
    routing["candidates"][0]["context_profile"] = json!({"effective_context_tokens":32768,"reserved_output_tokens":1024,"estimator_id":"compat_bytes_v1","safety_margin_tokens":256});
    let engine = create(&config(&dir, &base, routing));
    let manifest =
        host_manifest("side_effect", 1000).replace("mako__project__check", "test__inspect");
    assert_eq!(
        mako_register_host_tools(engine, manifest.as_ptr(), manifest.len()),
        MAKO_OK
    );
    let run = submit(engine, json!({}), &[]);
    let call = wait_host_message(engine);
    let id = call["request_id"].as_str().unwrap();
    let result =
        json!({"ok":true,"content":{"id":"text-42","state":"saved"},"summary":"saved"}).to_string();
    assert_eq!(
        mako_complete_host_tool(engine, id.as_ptr(), id.len(), result.as_ptr(), result.len()),
        MAKO_OK
    );
    let events = drain_until_closed(run);
    assert_done(&events, "continued");
    assert_eq!(
        events
            .iter()
            .filter(|e| event_type(e) == "action_result")
            .count(),
        1
    );
    let memo: crate::Envelope = serde_json::from_str(&export_envelope(engine)).unwrap();
    assert!(memo
        .payload
        .taskline
        .iter()
        .any(|e| matches!(&e.event, TaskEvent::ContextCompacted { .. })));
    assert!(memo.payload.taskline.iter().any(|e| matches!(&e.event, TaskEvent::RequestSnapshot { run_options, .. } if run_options.model.as_deref() == Some("b") && run_options.context_profile.effective_context_tokens == 8192)));
    mako_run_destroy(run);
    mako_engine_destroy(engine);
    server.join().unwrap();
    let captured = models(&requests);
    assert_eq!(
        captured
            .iter()
            .map(|r| r["model"].as_str().unwrap())
            .collect::<Vec<_>>(),
        ["a", "a", "b", "b"]
    );
    assert_eq!(captured[2]["stream"], false);
    assert!(captured[2].get("tools").is_none());
    assert!(captured[3]["messages"].to_string().contains("succeeded"));
}

#[test]
fn export_reload_resumes_frozen_route_and_completed_write_with_fresh_engine_health() {
    let (base, _captured, server) =
        local_http_server_with_responses(vec![error(503), tool("write-once", "red"), text("done")]);
    let dir = TempDir::new().unwrap();
    let engine = create(&config(&dir, &base, route()));
    let manifest =
        host_manifest("side_effect", 1000).replace("mako__project__check", "test__inspect");
    assert_eq!(
        mako_register_host_tools(engine, manifest.as_ptr(), manifest.len()),
        MAKO_OK
    );
    let run = submit(engine, json!({}), &[]);
    let call = wait_host_message(engine);
    let id = call["request_id"].as_str().unwrap();
    let result = r#"{"ok":true,"content":{"saved":true},"summary":"saved"}"#;
    assert_eq!(
        mako_complete_host_tool(engine, id.as_ptr(), id.len(), result.as_ptr(), result.len()),
        MAKO_OK
    );
    assert_done(&drain_until_closed(run), "done");
    let mut memo: crate::Envelope = serde_json::from_str(&export_envelope(engine)).unwrap();
    mako_run_destroy(run);
    mako_engine_destroy(engine);
    server.join().unwrap();
    let cutoff = memo
        .payload
        .taskline
        .iter()
        .position(|e| matches!(e.event, TaskEvent::ToolResulted { .. }))
        .unwrap()
        + 1;
    memo.payload.taskline.truncate(cutoff);
    memo.payload.snapshot_upto_seq = memo.payload.taskline.last().unwrap().seq;
    let raw = serde_json::to_string(&memo).unwrap();
    let (base, requests, server) =
        local_http_server_with_responses(vec![text("resumed"), text("fresh-health")]);
    let loaded_dir = TempDir::new().unwrap();
    let mut cfg = config(&loaded_dir, &base, route());
    cfg["context_profile"] = json!({"effective_context_tokens":16384,"reserved_output_tokens":1024,"estimator_id":"compat_bytes_v1","safety_margin_tokens":256});
    let cfg = cfg.to_string();
    let key = b"different-engine-fixture-key";
    let mut loaded = ptr::null_mut();
    assert_eq!(
        mako_load_with_api_key(
            cfg.as_ptr(),
            cfg.len(),
            raw.as_ptr(),
            raw.len(),
            key.as_ptr(),
            key.len(),
            &mut loaded
        ),
        MAKO_OK
    );
    assert_eq!(
        mako_register_host_tools(loaded, manifest.as_ptr(), manifest.len()),
        MAKO_OK
    );
    let mut run = ptr::null_mut();
    assert_eq!(mako_resume(loaded, &mut run), MAKO_OK);
    let events = drain_until_closed(run);
    assert_done(&events, "resumed");
    assert!(events
        .iter()
        .any(|e| event_type(e) == "model_route" && e["event"]["restored"] == true));
    assert!(!events.iter().any(|e| event_type(e) == "action_request"));
    mako_run_destroy(run);
    let mut next = ptr::null_mut();
    assert_eq!(
        mako_continue_task(loaded, b"hi".as_ptr(), 2, &mut next),
        MAKO_OK
    );
    assert_done(&drain_until_closed(next), "fresh-health");
    let reexport: crate::Envelope = serde_json::from_str(&export_envelope(loaded)).unwrap();
    assert!(reexport.payload.taskline.iter().any(|e| matches!(&e.event, TaskEvent::RequestSnapshot { run_options, .. } if run_options.model.as_deref() == Some("b") && run_options.context_profile.effective_context_tokens == 8192)));
    assert_eq!(
        reexport
            .payload
            .taskline
            .iter()
            .filter(|e| matches!(e.event, TaskEvent::ToolResulted { .. }))
            .count(),
        1
    );
    mako_run_destroy(next);
    mako_engine_destroy(loaded);
    server.join().unwrap();
    assert_eq!(
        models(&requests)
            .iter()
            .map(|r| r["model"].as_str().unwrap())
            .collect::<Vec<_>>(),
        ["b", "a"]
    );
}
