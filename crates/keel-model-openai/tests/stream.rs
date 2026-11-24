use std::sync::{Arc, Mutex};
use std::time::Duration;

use keel_core::{
    CancelToken, ErrorCode, Message, ModelChunk, ModelError, ModelProvider, ModelRequest,
    ModelRoute, ModelStream, ReasoningLevel,
};
use keel_model_openai::{OpenAiConfig, OpenAiProvider};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

async fn spawn_server(
    status: &'static str,
    content_type: &'static str,
    body: &'static str,
) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let mut request = Vec::new();
        let mut buffer = [0u8; 4096];
        let headers_end = loop {
            let read = match socket.read(&mut buffer).await {
                Ok(0) | Err(_) => return,
                Ok(read) => read,
            };
            request.extend_from_slice(&buffer[..read]);
            if let Some(index) = request.windows(4).position(|window| window == b"\r\n\r\n") {
                break index + 4;
            }
        };
        let headers = String::from_utf8_lossy(&request[..headers_end]).to_ascii_lowercase();
        let content_length = headers
            .lines()
            .find_map(|line| {
                line.strip_prefix("content-length:")
                    .map(|value| value.trim().parse::<usize>().unwrap_or(0))
            })
            .unwrap_or(0);
        let mut remaining =
            content_length.saturating_sub(request.len().saturating_sub(headers_end));
        while remaining > 0 {
            let read = match socket.read(&mut buffer).await {
                Ok(0) | Err(_) => break,
                Ok(read) => read,
            };
            remaining = remaining.saturating_sub(read);
        }

        let response = format!(
            "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        let _ = socket.write_all(response.as_bytes()).await;
        let _ = socket.shutdown().await;
    });
    format!("http://{address}/v1")
}

async fn spawn_sequence(responses: Vec<(&'static str, &'static str, &'static str)>) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move {
        for (status, content_type, body) in responses {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = Vec::new();
            let mut buffer = [0u8; 4096];
            let headers_end = loop {
                let read = match socket.read(&mut buffer).await {
                    Ok(0) | Err(_) => return,
                    Ok(read) => read,
                };
                request.extend_from_slice(&buffer[..read]);
                if let Some(index) = request.windows(4).position(|window| window == b"\r\n\r\n") {
                    break index + 4;
                }
            };
            let headers = String::from_utf8_lossy(&request[..headers_end]).to_ascii_lowercase();
            let content_length = headers
                .lines()
                .find_map(|line| {
                    line.strip_prefix("content-length:")
                        .map(|value| value.trim().parse::<usize>().unwrap_or(0))
                })
                .unwrap_or(0);
            let mut remaining =
                content_length.saturating_sub(request.len().saturating_sub(headers_end));
            while remaining > 0 {
                let read = match socket.read(&mut buffer).await {
                    Ok(0) | Err(_) => break,
                    Ok(read) => read,
                };
                remaining = remaining.saturating_sub(read);
            }
            let response = format!(
                "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = socket.write_all(response.as_bytes()).await;
            let _ = socket.shutdown().await;
        }
    });
    format!("http://{address}/v1")
}

fn provider(url: String) -> OpenAiProvider {
    OpenAiProvider::new(OpenAiConfig {
        base_url: url,
        api_key: "test-key".to_owned(),
        model: "fallback-model".to_owned(),
        supports_reasoning: false,
        max_retries: 0,
    })
    .unwrap()
}

fn provider_with_retries(url: String, max_retries: u32) -> OpenAiProvider {
    OpenAiProvider::new(OpenAiConfig {
        base_url: url,
        api_key: "test-key".to_owned(),
        model: "fallback-model".to_owned(),
        supports_reasoning: false,
        max_retries,
    })
    .unwrap()
}

fn request() -> ModelRequest {
    ModelRequest {
        messages: vec![Arc::new(Message::user("hi"))],
        tools: Vec::new(),
        control_tool: true,
        thinking_budget: 0,
        max_output_tokens: 32,
        route: ModelRoute {
            provider: "openai".to_owned(),
            model: "test-model".to_owned(),
            sampling: Default::default(),
        },
        reasoning: ReasoningLevel::Low,
    }
}

async fn collect(mut stream: ModelStream) -> Vec<Result<ModelChunk, ModelError>> {
    let mut chunks = Vec::new();
    loop {
        match tokio::time::timeout(Duration::from_secs(5), stream.recv()).await {
            Ok(Some(chunk)) => {
                let terminal = matches!(&chunk, Ok(ModelChunk::Finished { .. }) | Err(_));
                chunks.push(chunk);
                if terminal {
                    break;
                }
            }
            Ok(None) => break,
            Err(_) => break,
        }
    }
    chunks
}

/// Serves `responses` in order and keeps every request body it saw.
async fn spawn_recorded(
    responses: Vec<(&'static str, &'static str, &'static str)>,
) -> (String, Arc<Mutex<Vec<String>>>) {
    let bodies = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&bodies);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move {
        for (status, content_type, body) in responses {
            let (mut socket, _) = listener.accept().await.unwrap();
            let received = read_request_body(&mut socket).await;
            sink.lock().unwrap().push(received);
            let response = format!(
                "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = socket.write_all(response.as_bytes()).await;
            let _ = socket.shutdown().await;
        }
    });
    (format!("http://{address}/v1"), bodies)
}

/// Accepts `hang_up` connections and drops each one after reading its request
/// without writing a word back; every connection after that gets `response`.
/// A server that closes the connection after reading is what a reset link looks
/// like from here: the request went out, the response head never did.
async fn spawn_hangups_then(
    hang_up: usize,
    status: &'static str,
    content_type: &'static str,
    body: &'static str,
) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let mut owed = hang_up;
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                return;
            };
            read_request_body(&mut socket).await;
            if owed > 0 {
                owed -= 1;
                drop(socket);
                continue;
            }
            let response = format!(
                "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = socket.write_all(response.as_bytes()).await;
            let _ = socket.shutdown().await;
            return;
        }
    });
    format!("http://{address}/v1")
}

/// Reads one HTTP request off `socket` and returns its body.
async fn read_request_body(socket: &mut tokio::net::TcpStream) -> String {
    let mut request = Vec::new();
    let mut buffer = [0u8; 4096];
    let headers_end = loop {
        let read = match socket.read(&mut buffer).await {
            Ok(0) | Err(_) => return String::new(),
            Ok(read) => read,
        };
        request.extend_from_slice(&buffer[..read]);
        if let Some(index) = request.windows(4).position(|window| window == b"\r\n\r\n") {
            break index + 4;
        }
    };
    let headers = String::from_utf8_lossy(&request[..headers_end]).to_ascii_lowercase();
    let content_length = headers
        .lines()
        .find_map(|line| {
            line.strip_prefix("content-length:")
                .map(|value| value.trim().parse::<usize>().unwrap_or(0))
        })
        .unwrap_or(0);
    let mut remaining = content_length.saturating_sub(request.len().saturating_sub(headers_end));
    while remaining > 0 {
        let read = match socket.read(&mut buffer).await {
            Ok(0) | Err(_) => break,
            Ok(read) => read,
        };
        request.extend_from_slice(&buffer[..read]);
        remaining = remaining.saturating_sub(read);
    }
    String::from_utf8_lossy(&request[headers_end..]).into_owned()
}

/// What 火山方舟 answers when the route serves a model whose output cap is
/// smaller than the one the profile asked for.
const ARK_CAP_REJECTION: &str = "{\"error\":{\"code\":\"InvalidParameter\",\"param\":\"max_tokens\",\"type\":\"BadRequest\",\"message\":\"The parameter `max_tokens` specified in the request are not valid: integer above maximum value, expected a value \\u003c= 4096, but got 32768 instead.\"}}";

#[tokio::test]
async fn a_rejected_output_cap_is_lowered_and_the_call_sent_again() {
    let (url, bodies) = spawn_recorded(vec![
        ("400 Bad Request", "application/json", ARK_CAP_REJECTION),
        (
            "200 OK",
            "text/event-stream",
            "data: {\"choices\":[{\"delta\":{\"content\":\"ok\"},\"finish_reason\":\"stop\"}]}\n\n\
             data: [DONE]\n\n",
        ),
    ])
    .await;
    let mut large = request();
    large.max_output_tokens = 32768;

    // The provider is built without retries: the resend is not a retry.
    let stream = provider(url)
        .stream(large, &CancelToken::new())
        .await
        .unwrap();
    let chunks = collect(stream).await;
    assert!(chunks
        .iter()
        .any(|chunk| matches!(chunk, Ok(ModelChunk::TextDelta(text)) if text == "ok")));

    let bodies = bodies.lock().unwrap();
    assert_eq!(bodies.len(), 2);
    assert!(bodies[0].contains("\"max_tokens\":32768"), "{}", bodies[0]);
    assert!(bodies[1].contains("\"max_tokens\":4096"), "{}", bodies[1]);
}

#[tokio::test]
async fn a_cap_below_the_ceiling_is_still_an_error() {
    let (url, bodies) = spawn_recorded(vec![(
        "400 Bad Request",
        "application/json",
        ARK_CAP_REJECTION,
    )])
    .await;

    let error = provider(url)
        .stream(request(), &CancelToken::new())
        .await
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::ModelProvider);
    assert!(error.message.contains("max_tokens"), "{}", error.message);
    assert_eq!(bodies.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn text_deltas_and_usage_are_forwarded() {
    let url = spawn_server(
        "200 OK",
        "text/event-stream",
        "data: {\"choices\":[{\"delta\":{\"content\":\"hel\"}}]}\n\n\
         data: {\"choices\":[{\"delta\":{\"content\":\"lo\"},\"finish_reason\":\"stop\"}]}\n\n\
         data: {\"choices\":[],\"usage\":{\"prompt_tokens\":3,\"completion_tokens\":2}}\n\n\
         data: [DONE]\n\n",
    )
    .await;
    let stream = provider(url)
        .stream(request(), &CancelToken::new())
        .await
        .unwrap();
    let chunks = collect(stream).await;

    let text: String = chunks
        .iter()
        .filter_map(|chunk| match chunk {
            Ok(ModelChunk::TextDelta(text)) => Some(text.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(text, "hello");
    let usage = chunks.iter().find_map(|chunk| match chunk {
        Ok(ModelChunk::Finished { usage }) => Some(*usage),
        _ => None,
    });
    assert_eq!(usage.map(|usage| usage.input_tokens), Some(3));
    assert_eq!(usage.map(|usage| usage.output_tokens), Some(2));
}

#[tokio::test]
async fn cached_input_tokens_are_read_from_both_wire_shapes() {
    let deepseek = spawn_server(
        "200 OK",
        "text/event-stream",
        "data: {\"choices\":[{\"delta\":{\"content\":\"ok\"},\"finish_reason\":\"stop\"}]}\n\n\
         data: {\"choices\":[],\"usage\":{\"prompt_tokens\":300,\"completion_tokens\":2,\
         \"prompt_cache_hit_tokens\":200,\"prompt_cache_miss_tokens\":100}}\n\n\
         data: [DONE]\n\n",
    )
    .await;
    let openai = spawn_server(
        "200 OK",
        "text/event-stream",
        "data: {\"choices\":[{\"delta\":{\"content\":\"ok\"},\"finish_reason\":\"stop\"}]}\n\n\
         data: {\"choices\":[],\"usage\":{\"prompt_tokens\":300,\"completion_tokens\":2,\
         \"prompt_tokens_details\":{\"cached_tokens\":120}}}\n\n\
         data: [DONE]\n\n",
    )
    .await;

    for (url, expected) in [(deepseek, 200), (openai, 120)] {
        let stream = provider(url)
            .stream(request(), &CancelToken::new())
            .await
            .unwrap();
        let chunks = collect(stream).await;
        let usage = chunks.iter().find_map(|chunk| match chunk {
            Ok(ModelChunk::Finished { usage }) => Some(*usage),
            _ => None,
        });
        assert_eq!(usage.map(|usage| usage.cached_input_tokens), Some(expected));
    }
}

#[tokio::test]
async fn streamed_tool_call_is_completed() {
    let url = spawn_server(
        "200 OK",
        "text/event-stream",
        "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"x\",\"function\":{\"name\":\"echo\",\"arguments\":\"{\\\"text\\\":\\\"he\"}}]}}]}\n\n\
         data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\"llo\\\"}\"}}]}}]}\n\n\
         data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n\n\
         data: [DONE]\n\n",
    )
    .await;
    let stream = provider(url)
        .stream(request(), &CancelToken::new())
        .await
        .unwrap();
    let chunks = collect(stream).await;

    let call = chunks.iter().find_map(|chunk| match chunk {
        Ok(ModelChunk::ToolCall(call)) => Some(call),
        _ => None,
    });
    let call = call.expect("tool call");
    assert_eq!(call.name, "echo");
    assert_eq!(call.args.require_str("text").unwrap(), "hello");
}

#[tokio::test]
async fn control_tool_becomes_an_interaction() {
    let url = spawn_server(
        "200 OK",
        "text/event-stream",
        "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"name\":\"keel_interact\",\"arguments\":\"{\\\"kind\\\":\\\"clarify\\\",\\\"prompt\\\":\\\"which?\\\"}\"}}]}}]}\n\n\
         data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n\n\
         data: [DONE]\n\n",
    )
    .await;
    let stream = provider(url)
        .stream(request(), &CancelToken::new())
        .await
        .unwrap();
    let chunks = collect(stream).await;

    let interaction = chunks.iter().find_map(|chunk| match chunk {
        Ok(ModelChunk::Interaction(interaction)) => Some(interaction),
        _ => None,
    });
    let interaction = interaction.expect("interaction");
    assert_eq!(interaction.prompt, "which?");
}

#[tokio::test]
async fn transient_500_is_retried_before_streaming() {
    let url = spawn_sequence(vec![
        ("500 Internal Server Error", "text/plain", "boom"),
        ("500 Internal Server Error", "text/plain", "boom"),
        (
            "200 OK",
            "text/event-stream",
            "data: {\"choices\":[{\"delta\":{\"content\":\"hello\"},\"finish_reason\":\"stop\"}]}\n\n\
             data: [DONE]\n\n",
        ),
    ])
    .await;

    let stream = provider_with_retries(url, 2)
        .stream(request(), &CancelToken::new())
        .await
        .unwrap();
    let chunks = collect(stream).await;

    assert!(chunks.iter().any(|chunk| matches!(
        chunk.as_ref(),
        Ok(ModelChunk::TextDelta(text)) if text == "hello"
    )));
}

#[tokio::test]
async fn http_error_is_a_provider_error() {
    let url = spawn_server("500 Internal Server Error", "text/plain", "boom").await;
    let error = provider(url)
        .stream(request(), &CancelToken::new())
        .await
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::ModelProvider);
    assert!(error.retryable);
}

#[tokio::test]
async fn missing_done_and_finish_reason_is_a_stream_cut() {
    let url = spawn_server(
        "200 OK",
        "text/event-stream",
        "data: {\"choices\":[{\"delta\":{\"content\":\"partial\"}}]}\n\n",
    )
    .await;
    let stream = provider(url)
        .stream(request(), &CancelToken::new())
        .await
        .unwrap();
    let chunks = collect(stream).await;
    let error = chunks
        .iter()
        .find_map(|chunk| chunk.as_ref().err())
        .expect("stream cut error");
    assert_eq!(error.code, ErrorCode::StreamCut);
}

#[tokio::test]
async fn cancellation_before_send_is_cancelled() {
    let url = spawn_server("200 OK", "text/event-stream", "data: [DONE]\n\n").await;
    let cancel = CancelToken::new();
    cancel.cancel();
    let error = provider(url).stream(request(), &cancel).await.unwrap_err();
    assert_eq!(error.code, ErrorCode::Cancelled);
}

#[tokio::test]
async fn an_output_limit_stop_is_reported_as_such() {
    let url = spawn_server(
        "200 OK",
        "text/event-stream",
        "data: {\"choices\":[{\"delta\":{\"content\":\"hel\"},\"finish_reason\":null}]}\n\n\
         data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"length\"}]}\n\n\
         data: [DONE]\n\n",
    )
    .await;
    let stream = provider(url)
        .stream(request(), &CancelToken::new())
        .await
        .unwrap();
    let chunks = collect(stream).await;

    assert!(chunks.iter().any(|chunk| matches!(
        chunk,
        Ok(ModelChunk::TextDelta(text)) if text == "hel"
    )));
    let error = chunks
        .iter()
        .find_map(|chunk| chunk.as_ref().err())
        .expect("a truncation error");
    assert!(
        error.message.contains("output token limit"),
        "{}",
        error.message
    );
}

#[tokio::test]
async fn a_connection_closed_before_an_answer_names_the_reason() {
    let url = spawn_hangups_then(1, "200 OK", "text/event-stream", "").await;
    let error = provider_with_retries(url, 0)
        .stream(request(), &CancelToken::new())
        .await
        .unwrap_err();

    assert_eq!(error.code, ErrorCode::ModelProvider);
    assert!(error.retryable, "{}", error.message);
    // A turn shows the message and nothing of the source chain, so the reason
    // has to be inside the message: "error sending request for url (…)" alone
    // tells a reader nothing they can act on (ADR 0074). The reason reqwest
    // keeps in its source is "connection closed before message completed".
    assert!(
        error
            .message
            .contains("error sending request for url (http://"),
        "{}",
        error.message
    );
    assert!(
        error
            .message
            .contains("connection closed before message completed"),
        "{}",
        error.message
    );
}

#[tokio::test]
async fn a_connection_closed_before_an_answer_is_sent_again() {
    let url = spawn_hangups_then(
        1,
        "200 OK",
        "text/event-stream",
        "data: {\"choices\":[{\"delta\":{\"content\":\"hello\"},\"finish_reason\":null}]}\n\n\
         data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n\
         data: [DONE]\n\n",
    )
    .await;
    let stream = provider_with_retries(url, 1)
        .stream(request(), &CancelToken::new())
        .await
        .expect("the second attempt is answered");
    let chunks = collect(stream).await;

    assert!(chunks.iter().any(|chunk| matches!(
        chunk,
        Ok(ModelChunk::TextDelta(text)) if text == "hello"
    )));
    assert!(!chunks.iter().any(|chunk| chunk.is_err()));
}
