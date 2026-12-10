use super::*;
use crate::cloud_stt::test_support::{auth_json, jwt, MockServer};
use std::sync::Arc;

fn manual_auth() -> Arc<CodexAuthManager> {
    let auth = Arc::new(CodexAuthManager::test_config(
        None,
        "http://127.0.0.1:1/must-not-call".into(),
    ));
    auth.set_access_token(jwt("A", "manual", true)).unwrap();
    auth
}

fn message(text: &str) -> Value {
    json!({
        "type": "message", "role": "assistant", "status": "completed",
        "phase": "final_answer",
        "content": [{"type": "output_text", "text": text}]
    })
}

fn sse(event: Value) -> String {
    format!("data: {event}\n\n")
}

fn completion(text: &str) -> String {
    sse(json!({"type": "response.completed", "response": {
        "status": "completed", "output": [message(&json!({"text": text}).to_string())]
    }}))
}

#[tokio::test]
async fn request_uses_codex_account_and_sends_only_one_fragment_with_no_tools() {
    let mut server = MockServer::start().await;
    let auth = manual_auth();
    let url = format!("{}/codex/responses", server.url);
    let task = tokio::spawn(async move {
        edit_at(&auth, "Завтра не смогу прийти.", "Сделай вежливее", &url).await
    });
    let request = server.next().await;
    assert!(request.headers.starts_with("POST /codex/responses "));
    let headers = request.headers.to_ascii_lowercase();
    assert!(headers.contains("accept: text/event-stream"));
    assert!(headers.contains("chatgpt-account-id: a"));
    assert!(headers.contains("authorization: bearer "));
    assert!(headers.contains("originator: codex desktop"));
    let body: Value = serde_json::from_slice(&request.body).unwrap();
    assert_eq!(body["model"], EDIT_MODEL);
    assert_eq!(body["store"], false);
    assert_eq!(body["stream"], true);
    assert_eq!(body["tool_choice"], "none");
    assert_eq!(body["tools"], json!([]));
    assert_eq!(body["input"].as_array().unwrap().len(), 2);
    assert_eq!(body["input"][0]["role"], "developer");
    let content: Value =
        serde_json::from_str(body["input"][1]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(content["transcript"], "Завтра не смогу прийти.");
    assert_eq!(content["instruction"], "Сделай вежливее");
    assert_eq!(body["text"]["format"]["strict"], true);
    request.respond(200, completion("К сожалению, завтра не смогу прийти."));
    assert_eq!(
        task.await.unwrap().unwrap(),
        "К сожалению, завтра не смогу прийти."
    );
}

#[test]
fn sse_handles_utf8_crlf_and_json_split_at_every_byte() {
    let event = completion("Привет 🙂\nSecond line");
    let wire = format!(
        ": heartbeat\r\nevent: response.completed\r\n{}",
        event.replace('\n', "\r\n")
    );
    let mut parser = EditStream::default();
    let mut result = None;
    for byte in wire.as_bytes() {
        if let Some(text) = parser.push(&[*byte]).unwrap() {
            result = Some(text);
        }
    }
    assert_eq!(result.as_deref(), Some("Привет 🙂\nSecond line"));
}

#[test]
fn sse_multiline_data_and_final_event_without_separator_are_supported() {
    let wire = "data: {\ndata: \"type\":\"response.completed\",\ndata: \"response\":{\"status\":\"completed\",\"output\":[]}}";
    let mut parser = EditStream::default();
    parser
        .push(
            sse(json!({"type":"response.output_text.delta","delta":"{\"text\":\"done\"}"}))
                .as_bytes(),
        )
        .unwrap();
    assert_eq!(parser.push(wire.as_bytes()).unwrap(), None);
    assert_eq!(parser.finish().unwrap(), Some("done".into()));
}

#[test]
fn final_output_is_authoritative_without_duplicating_streamed_deltas() {
    let mut parser = EditStream::default();
    parser
        .push(sse(json!({"type":"response.output_text.delta","delta":"partial"})).as_bytes())
        .unwrap();
    parser
        .push(
            sse(json!({"type":"response.output_item.done","output_index":1,
            "item":message("{\"text\":\"older\"}")}))
            .as_bytes(),
        )
        .unwrap();
    let mut commentary = message("I will edit that.");
    commentary["phase"] = json!("commentary");
    let complete = sse(json!({"type":"response.completed","response":{
        "status":"completed","output":[commentary, message("{\"text\":\"final\"}")]
    }}));
    assert_eq!(
        parser.push(complete.as_bytes()).unwrap(),
        Some("final".into())
    );
}

#[test]
fn completed_items_are_used_when_the_terminal_event_omits_output() {
    let mut parser = EditStream::default();
    parser
        .push(
            sse(json!({"type":"response.output_item.done","output_index":0,
            "item":message("{\"text\":\"done\"}")}))
            .as_bytes(),
        )
        .unwrap();
    assert_eq!(
        parser
            .push(
                sse(json!({"type":"response.completed","response":{"status":"completed"}}))
                    .as_bytes()
            )
            .unwrap(),
        Some("done".into())
    );
}

#[test]
fn explicit_deletion_succeeds_but_empty_or_malformed_output_fails() {
    assert_eq!(
        EditStream::default()
            .push(completion("").as_bytes())
            .unwrap(),
        Some(String::new())
    );
    for content in [
        "",
        "not JSON",
        "{}",
        "{\"text\":null}",
        "{\"text\":\"ok\",\"extra\":true}",
    ] {
        let event = sse(json!({"type":"response.completed","response":{
            "status":"completed","output":[message(content)]
        }}));
        assert!(EditStream::default().push(event.as_bytes()).is_err());
    }
}

#[test]
fn failures_refusals_and_partial_responses_are_never_returned_as_edits() {
    let failure_events = [
        json!({"type":"error","message":"private speech"}),
        json!({"type":"response.failed","response":{"error":{"message":"private speech"}}}),
        json!({"type":"response.incomplete","response":{"incomplete_details":{"reason":"max_output_tokens"}}}),
        json!({"type":"response.refusal.delta","delta":"private speech"}),
        json!({"type":"response.completed","response":{"status":"failed"}}),
        json!({"type":"response.completed","response":{"status":"completed", "output":[{
            "type":"message","role":"assistant","content":[{"type":"refusal","refusal":"private speech"}]
        }]}}),
    ];
    for event in failure_events {
        let mut parser = EditStream::default();
        parser
            .push(
                sse(json!({"type":"response.output_text.delta","delta":"{\"text\":\"partial\"}"}))
                    .as_bytes(),
            )
            .unwrap();
        let error = parser.push(sse(event).as_bytes()).unwrap_err();
        assert!(!error.contains("private speech"));
        assert!(!error.contains("partial"));
    }
    let mut parser = EditStream::default();
    parser.push(b"data: {\"type\":\"response.output_text.delta\",\"delta\":\"partial\"}\n\ndata: [DONE]\n\n").unwrap();
    assert_eq!(parser.finish().unwrap(), None);
}

#[test]
fn oversized_events_are_rejected() {
    let mut parser = EditStream::default();
    assert!(parser.push(&vec![b'a'; MAX_EVENT_BYTES + 1]).is_err());
}

#[tokio::test]
async fn unexpired_401_refreshes_once_and_retries_the_identical_instruction() {
    for retry_status in [200, 401] {
        let mut server = MockServer::start().await;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("auth.json");
        let old = jwt("A", "old", true);
        let new = jwt("A", "new", true);
        std::fs::write(&path, auth_json(&old, "refresh-old")).unwrap();
        let auth = Arc::new(CodexAuthManager::test_config(
            Some(path),
            format!("{}/oauth/token", server.url),
        ));
        let url = format!("{}/codex/responses", server.url);
        let task = tokio::spawn(async move { edit_at(&auth, "original", "shorten", &url).await });
        let first = server.next().await;
        assert!(first.headers.contains(&format!("Bearer {old}")));
        let body = first.body.clone();
        first.respond(401, "{}");
        let refresh = server.next().await;
        assert!(refresh.headers.starts_with("POST /oauth/token "));
        refresh.respond(
            200,
            json!({"access_token":new,"refresh_token":"new-refresh"}).to_string(),
        );
        let second = server.next().await;
        assert!(second.headers.contains(&format!("Bearer {new}")));
        assert_eq!(body, second.body);
        second.respond(retry_status, completion("edited"));
        let result = task.await.unwrap();
        if retry_status == 200 {
            assert_eq!(result.unwrap(), "edited");
        } else {
            assert!(result.unwrap_err().contains("HTTP 401"));
        }
        server.assert_no_more_requests().await;
    }
}

#[tokio::test]
async fn manual_401_never_uses_another_account_from_disk() {
    let mut server = MockServer::start().await;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("auth.json");
    let credentials = auth_json(&jwt("B", "file", true), "refresh-B");
    std::fs::write(&path, &credentials).unwrap();
    let auth = Arc::new(CodexAuthManager::test_config(
        Some(path.clone()),
        format!("{}/oauth/token", server.url),
    ));
    auth.set_access_token(jwt("A", "manual", true)).unwrap();
    let url = server.url.clone();
    let task = tokio::spawn(async move { edit_at(&auth, "text", "shorten", &url).await });
    server.next().await.respond(401, "{}");
    assert!(task
        .await
        .unwrap()
        .unwrap_err()
        .contains("manually entered"));
    assert_eq!(std::fs::read_to_string(path).unwrap(), credentials);
    server.assert_no_more_requests().await;
}

#[tokio::test]
async fn http_error_body_is_not_exposed_and_missing_completion_is_an_error() {
    for (status, body) in [(429, "private speech"), (200, "data: [DONE]\n\n")] {
        let mut server = MockServer::start().await;
        let auth = manual_auth();
        let url = server.url.clone();
        let task = tokio::spawn(async move { edit_at(&auth, "text", "shorten", &url).await });
        server.next().await.respond(status, body);
        let error = task.await.unwrap().unwrap_err();
        assert!(!error.contains("private speech"));
        assert!(error.contains(if status == 429 {
            "HTTP 429"
        } else {
            "before completion"
        }));
    }
}

#[tokio::test]
async fn deadline_includes_a_stalled_response() {
    let mut server = MockServer::start().await;
    let auth = manual_auth();
    let url = server.url.clone();
    let task = tokio::spawn(async move {
        edit_with_deadline(&auth, "text", "shorten", &url, Duration::from_secs(2)).await
    });
    let _unanswered = server.next().await;
    let error = tokio::time::timeout(Duration::from_secs(5), task)
        .await
        .unwrap()
        .unwrap()
        .unwrap_err();
    assert!(error.contains("timed out"));
}

#[tokio::test]
async fn empty_instruction_or_text_never_contacts_the_server() {
    let mut server = MockServer::start().await;
    let auth = manual_auth();
    assert_eq!(
        edit_at(&auth, "text", "  ", &server.url).await.unwrap(),
        "text"
    );
    assert_eq!(
        edit_at(&auth, "", "shorten", &server.url).await.unwrap(),
        ""
    );
    server.assert_no_more_requests().await;
}
