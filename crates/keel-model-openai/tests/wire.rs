use std::sync::Arc;

use keel_core::{
    ArgValue, InteractionKind, Message, ModelRequest, ModelRoute, ParamKind, ParamSpec,
    ReasoningLevel, RiskLevel, ToolArgs, ToolCallId, ToolCallRequest, ToolSchema,
};
use keel_model_openai::{
    build_request, clamp_max_tokens, max_tokens_ceiling, parse_interaction_json, parse_tool_args,
    FinishedCall, ToolCallAccumulator, CONTROL_TOOL_NAME,
};
use serde_json::json;

fn echo_schema() -> ToolSchema {
    ToolSchema {
        name: "echo".to_owned(),
        description: "Echo text.".to_owned(),
        risk: RiskLevel::ReadOnly,
        params: vec![ParamSpec {
            name: "text".to_owned(),
            kind: ParamKind::String,
            required: true,
        }],
    }
}

fn request() -> ModelRequest {
    let mut args = ToolArgs::new();
    args.insert("text", ArgValue::String("hello".to_owned()));
    let call = ToolCallRequest {
        id: ToolCallId::new(7),
        name: "echo".to_owned(),
        args,
    };
    ModelRequest {
        messages: vec![
            Arc::new(Message::system("system")),
            Arc::new(Message::user("hi")),
            Arc::new(Message::assistant_tool_calls(vec![call])),
            Arc::new(Message::tool_result(ToolCallId::new(7), "echo", "hello")),
        ],
        tools: vec![echo_schema()],
        control_tool: true,
        thinking_budget: 0,
        max_output_tokens: 128,
        route: ModelRoute {
            provider: "openai".to_owned(),
            model: "test-model".to_owned(),
            sampling: Default::default(),
        },
        reasoning: ReasoningLevel::Low,
    }
}

#[test]
fn reasoning_effort_is_omitted_unless_configured() {
    let body = build_request(&request(), "fallback", None);
    assert!(body.get("reasoning_effort").is_none());

    let body = build_request(&request(), "fallback", Some(ReasoningLevel::Low));
    assert_eq!(body["reasoning_effort"], "low");
    let body = build_request(&request(), "fallback", Some(ReasoningLevel::High));
    assert_eq!(body["reasoning_effort"], "high");
    let body = build_request(&request(), "fallback", Some(ReasoningLevel::Max));
    assert_eq!(body["reasoning_effort"], "max");
}

#[test]
fn no_reasoning_is_sent_as_none() {
    // DeepSeek spends `max_tokens` on reasoning unless the request says none;
    // an internal summary then returns no text at the output cap.
    let body = build_request(&request(), "fallback", Some(ReasoningLevel::None));
    assert_eq!(body["reasoning_effort"], "none");
}

#[test]
fn assistant_reasoning_content_is_echoed() {
    let mut args = ToolArgs::new();
    args.insert("text", ArgValue::String("hello".to_owned()));
    let call = ToolCallRequest {
        id: ToolCallId::new(7),
        name: "echo".to_owned(),
        args,
    };
    let mut req = request();
    req.messages[2] =
        Arc::new(Message::assistant_tool_calls(vec![call]).with_reasoning("let me check the file"));

    let body = build_request(&req, "fallback", Some(ReasoningLevel::Low));

    assert_eq!(
        body["messages"][2]["reasoning_content"],
        "let me check the file"
    );
    assert!(body["messages"][0].get("reasoning_content").is_none());

    let body = build_request(&request(), "fallback", Some(ReasoningLevel::Low));
    assert_eq!(body["messages"][2]["reasoning_content"], "");

    let body = build_request(&request(), "fallback", None);
    assert!(body["messages"][2].get("reasoning_content").is_none());
}

#[test]
fn request_preserves_structured_tool_calls_and_control_tool() {
    let body = build_request(&request(), "fallback", None);
    assert_eq!(body["model"], "test-model");
    assert_eq!(body["stream"], true);
    assert_eq!(body["max_tokens"], 128);

    let tools = body["tools"].as_array().unwrap();
    assert_eq!(tools.len(), 2);
    assert!(tools
        .iter()
        .any(|tool| tool["function"]["name"] == CONTROL_TOOL_NAME));
    assert!(tools.iter().any(|tool| tool["function"]["name"] == "echo"));

    let assistant = &body["messages"][2];
    assert_eq!(assistant["role"], "assistant");
    assert_eq!(assistant["tool_calls"][0]["id"], "call-7");
    assert_eq!(assistant["tool_calls"][0]["function"]["name"], "echo");
    assert_eq!(
        assistant["tool_calls"][0]["function"]["arguments"],
        serde_json::to_string(&json!({"text": "hello"})).unwrap()
    );

    let tool_result = &body["messages"][3];
    assert_eq!(tool_result["role"], "tool");
    assert_eq!(tool_result["tool_call_id"], "call-7");
}

#[test]
fn a_request_without_the_control_tool_omits_it() {
    let mut req = request();
    req.control_tool = false;
    let body = build_request(&req, "fallback", None);
    let tools = body["tools"].as_array().unwrap();
    assert_eq!(tools.len(), 1);
    assert!(tools
        .iter()
        .all(|tool| tool["function"]["name"] != CONTROL_TOOL_NAME));

    let mut req = request();
    req.control_tool = false;
    req.tools = Vec::new();
    let body = build_request(&req, "fallback", None);
    assert!(body.get("tools").is_none());
}

#[test]
fn tool_arguments_round_trip() {
    let args = parse_tool_args(&json!({
        "text": "hello",
        "count": 3,
        "enabled": true,
        "items": ["a", "b"]
    }))
    .unwrap();
    assert_eq!(
        args.get("text"),
        Some(&ArgValue::String("hello".to_owned()))
    );
    assert_eq!(args.get("count"), Some(&ArgValue::Integer(3)));
    assert_eq!(args.get("enabled"), Some(&ArgValue::Boolean(true)));
    assert_eq!(
        args.get("items"),
        Some(&ArgValue::StringList(vec!["a".to_owned(), "b".to_owned()]))
    );
}

#[test]
fn invalid_tool_arguments_are_rejected() {
    assert!(parse_tool_args(&json!({ "count": 1.5 })).is_err());
    assert!(parse_tool_args(&json!({ "items": [1, 2] })).is_err());
    assert!(parse_tool_args(&json!("not an object")).is_err());
}

#[test]
fn control_payload_maps_to_an_interaction() {
    let interaction = parse_interaction_json(&json!({
        "kind": "clarify",
        "prompt": "Which number?",
        "options": [
            { "id": "one", "label": "One" },
            { "id": "two", "label": "Two", "description": "the second" }
        ],
        "recommended": "two",
        "timeout_ms": 5000
    }))
    .unwrap();
    assert_eq!(interaction.kind, InteractionKind::Clarify);
    assert_eq!(interaction.prompt, "Which number?");
    assert_eq!(interaction.options.len(), 2);
    assert_eq!(
        interaction.options[1].description.as_deref(),
        Some("the second")
    );
    assert_eq!(interaction.recommended.as_deref(), Some("two"));
    assert_eq!(interaction.timeout_ms, Some(5000));
}

#[test]
fn model_cannot_request_kernel_permission_interactions() {
    assert!(parse_interaction_json(&json!({
        "kind": "permission_approval",
        "prompt": "allow"
    }))
    .is_err());
    assert!(parse_interaction_json(&json!({
        "kind": "escalation",
        "prompt": "escalate"
    }))
    .is_err());
}

#[test]
fn streamed_tool_arguments_are_accumulated() {
    let mut accumulator = ToolCallAccumulator::default();
    accumulator
        .apply(&json!([{
            "index": 0,
            "function": { "name": "echo", "arguments": "{\"text\":\"he" }
        }]))
        .unwrap();
    accumulator
        .apply(&json!([{
            "index": 0,
            "function": { "arguments": "llo\"}" }
        }]))
        .unwrap();

    let calls = accumulator.finish().unwrap();
    assert_eq!(calls.len(), 1);
    match &calls[0] {
        FinishedCall::Tool(call) => {
            assert_eq!(call.name, "echo");
            assert_eq!(
                call.args.get("text"),
                Some(&ArgValue::String("hello".to_owned()))
            );
        }
        FinishedCall::Interaction(_) => panic!("expected a tool call"),
        FinishedCall::Malformed { .. } => panic!("expected a tool call"),
    }
}

#[test]
fn control_tool_call_becomes_an_interaction() {
    let mut accumulator = ToolCallAccumulator::default();
    accumulator
        .apply(&json!([{
            "index": 0,
            "function": {
                "name": CONTROL_TOOL_NAME,
                "arguments": "{\"kind\":\"choice\",\"prompt\":\"pick\"}"
            }
        }]))
        .unwrap();
    let calls = accumulator.finish().unwrap();
    assert_eq!(calls.len(), 1);
    match &calls[0] {
        FinishedCall::Interaction(interaction) => {
            assert_eq!(interaction.kind, InteractionKind::Choice);
            assert_eq!(interaction.prompt, "pick");
        }
        FinishedCall::Tool(_) => panic!("expected an interaction"),
        FinishedCall::Malformed { .. } => panic!("expected an interaction"),
    }
}

#[test]
fn the_output_ceiling_comes_out_of_an_escaped_rejection() {
    // 火山方舟 answers in this shape when the route serves a model whose cap is
    // smaller than the one the profile asked for; the raw body keeps the JSON
    // escape `\\u003c` instead of `<`.
    let body = "{\"error\":{\"code\":\"InvalidParameter\",\"param\":\"max_tokens\",\"type\":\"BadRequest\",\"message\":\"The parameter `max_tokens` specified in the request are not valid: integer above maximum value, expected a value \\u003c= 4096, but got 32768 instead.\"}}";
    assert_eq!(max_tokens_ceiling(body), Some(4096));
}

#[test]
fn a_rejection_that_names_no_ceiling_has_none() {
    assert_eq!(
        max_tokens_ceiling("{\"error\":{\"message\":\"bad request\"}}"),
        None
    );
    assert_eq!(max_tokens_ceiling("invalid max_tokens"), None);
    assert_eq!(max_tokens_ceiling("max_tokens expected a value <= "), None);
}

#[test]
fn a_cap_that_already_fits_is_left_alone() {
    let mut body = json!({"max_tokens": 4096});
    assert!(!clamp_max_tokens(&mut body, 4096));
    assert_eq!(body["max_tokens"], 4096);

    assert!(clamp_max_tokens(&mut body, 1024));
    assert_eq!(body["max_tokens"], 1024);
}

#[test]
fn a_body_without_a_cap_is_not_clamped() {
    let mut body = json!({"model": "m"});
    assert!(!clamp_max_tokens(&mut body, 1024));
    assert!(body.get("max_tokens").is_none());
}

#[test]
fn the_profiles_sampling_knobs_reach_the_body() {
    let mut request = request();
    request.route.sampling = keel_core::Sampling {
        temperature: Some(0.4),
        top_p: Some(0.9),
    };

    let body = build_request(&request, "fallback", None);

    assert_eq!(body["temperature"], 0.4);
    assert_eq!(body["top_p"], 0.9);
}

#[test]
fn an_unset_sampling_knob_stays_out_of_the_body() {
    let body = build_request(&request(), "fallback", None);

    assert!(body.get("temperature").is_none());
    assert!(body.get("top_p").is_none());
}
