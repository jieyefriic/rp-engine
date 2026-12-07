//! Deterministic replies for the two prompts in the ticket-routing example.
use serde_json::{json, Value};
use std::path::Path;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, Request, ResponseTemplate};

pub fn dir() -> &'static Path {
    Path::new(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/examples/workflow_eval"
    ))
}

pub async fn start() -> MockServer {
    let server = MockServer::start().await;
    let prompts = [
        "Escalate uncertain support tickets to a person.",
        "Prefer self-service for account and billing tickets.",
    ];
    let tickets = [
        ("Please resend my invoice.", ["escalate", "billing"]),
        ("I forgot my password.", ["escalate", "self_service"]),
        (
            "Someone took over my account.",
            ["escalate", "self_service"],
        ),
    ];
    for (ticket, routes) in tickets {
        for (prompt, route) in prompts.into_iter().zip(routes) {
            Mock::given(method("POST"))
                .and(path("/v1/chat/completions"))
                .and(move |request: &Request| {
                    let Ok(body) = request.body_json::<Value>() else { return false };
                    let messages = &body["messages"];
                    body["model"] == "routing-fixture"
                        && messages[0]["content"] == prompt
                        && messages[1]["content"].as_str().and_then(|s| s.lines().next()) == Some(ticket)
                })
                .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                    "choices": [{"message": {"role": "assistant", "content": json!({"route":route}).to_string()}}]
                })))
                .expect(1)
                .mount(&server)
                .await;
        }
    }
    server
}
