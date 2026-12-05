use std::sync::{Arc, Mutex};

use axum::{
    Router,
    body::{Body, to_bytes},
    http::{Request, StatusCode, header},
};
use base64::Engine;
use label_server::{FontCatalog, PrintJob, Printer, app, length_mm, render::Align, render_job};
use serde_json::{Value, json};
use tower::ServiceExt;

#[derive(Default)]
struct FakePrinter {
    jobs: Mutex<Vec<PrintJob>>,
    failure: Option<String>,
}

impl Printer for FakePrinter {
    fn print(&self, job: &PrintJob) -> Result<String, String> {
        self.jobs
            .lock()
            .expect("printer mutex must not be poisoned")
            .push(job.clone());
        match &self.failure {
            Some(message) => Err(message.clone()),
            None => Ok(format!("printed {} labels on 12mm tape", job.labels.len())),
        }
    }
}

fn catalog() -> Arc<FontCatalog> {
    Arc::new(FontCatalog::embedded().expect("embedded font must load"))
}

struct McpClient {
    router: Router,
    session_id: Option<String>,
    next_id: u64,
}

impl McpClient {
    fn bare(printer: Arc<dyn Printer>) -> Self {
        Self {
            router: app(printer, catalog()),
            session_id: None,
            next_id: 0,
        }
    }

    async fn open(printer: Arc<dyn Printer>) -> Self {
        let mut client = Self::bare(printer);
        let init = client
            .call(
                "initialize",
                json!({
                    "protocolVersion": "2025-06-18",
                    "capabilities": {},
                    "clientInfo": { "name": "test", "version": "0" }
                }),
            )
            .await;
        assert_eq!(
            init["result"]["serverInfo"]["name"], "label-server",
            "initialize must advertise server name: {init}"
        );
        client.notify("notifications/initialized", json!({})).await;
        client
    }

    async fn send(
        &mut self,
        method: &str,
        params: Value,
        is_notification: bool,
    ) -> (StatusCode, String) {
        self.next_id += 1;
        let mut body = json!({
            "jsonrpc": "2.0",
            "method": method,
            "params": params
        });
        if !is_notification {
            body["id"] = json!(self.next_id);
        }
        let mut builder = Request::builder()
            .method("POST")
            .uri("/mcp")
            .header(header::HOST, "homeserver.local:5006")
            .header(header::CONTENT_TYPE, "application/json")
            .header(header::ACCEPT, "application/json, text/event-stream");
        if let Some(id) = &self.session_id {
            builder = builder.header("mcp-session-id", id);
        }
        let request = builder
            .body(Body::from(body.to_string()))
            .expect("MCP request must build");
        let response = self
            .router
            .clone()
            .oneshot(request)
            .await
            .expect("router call is infallible");
        let status = response.status();
        let bytes = to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("response body must be readable");
        let text = String::from_utf8(bytes.to_vec()).expect("response must be UTF-8");
        (status, text)
    }

    async fn notify(&mut self, method: &str, params: Value) {
        let (status, text) = self.send(method, params, true).await;
        assert!(
            status.is_success(),
            "notification {method} must succeed: {status} {text}"
        );
    }

    async fn call(&mut self, method: &str, params: Value) -> Value {
        let (status, text) = self.send(method, params, false).await;
        assert!(
            status.is_success(),
            "MCP call {method} must return 2xx: {status} {text}"
        );
        if let Ok(json) = serde_json::from_str::<Value>(&text) {
            return json;
        }
        let line = text
            .lines()
            .rev()
            .find(|line| line.starts_with("data: {"))
            .unwrap_or_else(|| panic!("expected JSON or SSE payload for {method}, got: {text:?}"));
        serde_json::from_str(&line["data: ".len()..]).expect("SSE data line must be valid JSON")
    }

    async fn call_tool(&mut self, name: &str, arguments: Value) -> Value {
        let answer = self
            .call(
                "tools/call",
                json!({ "name": name, "arguments": arguments }),
            )
            .await;
        assert!(
            answer.get("error").is_none(),
            "JSON-RPC error calling {name}: {answer}"
        );
        answer["result"].clone()
    }
}

#[tokio::test]
async fn mcp_lists_the_three_label_tools() {
    let mut mcp = McpClient::open(Arc::new(FakePrinter::default())).await;
    let listed = mcp.call("tools/list", json!({})).await;
    let mut names: Vec<&str> = listed["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|tool| tool["name"].as_str().unwrap())
        .collect();
    names.sort_unstable();
    assert_eq!(
        names,
        ["label_fonts", "label_preview", "label_print"],
        "unexpected MCP tool list: {listed}"
    );
}

#[tokio::test]
async fn label_fonts_lists_catalog_and_default() {
    let mut mcp = McpClient::open(Arc::new(FakePrinter::default())).await;
    let result = mcp.call_tool("label_fonts", json!({})).await;
    assert_ne!(result["isError"], true, "label_fonts failed: {result}");
    let body: Value = serde_json::from_str(result["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(
        body,
        json!({
            "fonts": ["BIZUDPGothic-Regular"],
            "default": "BIZUDPGothic-Regular"
        }),
        "label_fonts response mismatch"
    );
}

#[tokio::test]
async fn label_print_sends_single_and_batch_jobs_with_options() {
    let printer = Arc::new(FakePrinter::default());
    let mut mcp = McpClient::open(printer.clone()).await;

    let batch = mcp
        .call_tool(
            "label_print",
            json!({
                "labels": ["local-llm", "agent-hub", "gaming"],
                "font_scale_percent": 40
            }),
        )
        .await;
    assert_ne!(batch["isError"], true, "batch print failed: {batch}");
    let body: Value = serde_json::from_str(batch["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(
        body["output"], "printed 3 labels on 12mm tape",
        "batch print output mismatch: {body}"
    );
    assert_eq!(body["label_count"], 3, "label_count mismatch: {body}");

    let single = mcp
        .call_tool(
            "label_print",
            json!({
                "labels": ["line 1\nline 2"],
                "font": "BIZUDPGothic-Regular",
                "font_scale_percent": 60,
                "offset_percent": 10,
                "margin_mm": 5,
                "align": "center"
            }),
        )
        .await;
    assert_ne!(single["isError"], true, "single print failed: {single}");

    let jobs = printer.jobs.lock().unwrap();
    assert_eq!(
        *jobs,
        [
            PrintJob {
                labels: vec![
                    vec!["local-llm".to_owned()],
                    vec!["agent-hub".to_owned()],
                    vec!["gaming".to_owned()],
                ],
                offset_percent: 5,
                margin_mm: 2,
                font: None,
                font_scale_percent: 40,
                align: Align::Left,
            },
            PrintJob {
                labels: vec![vec!["line 1".to_owned(), "line 2".to_owned()]],
                offset_percent: 10,
                margin_mm: 5,
                font: Some("BIZUDPGothic-Regular".to_owned()),
                font_scale_percent: 60,
                align: Align::Center,
            },
        ],
        "recorded print jobs mismatch"
    );
}

#[tokio::test]
async fn label_print_rejects_invalid_inputs_without_touching_the_printer() {
    let printer = Arc::new(FakePrinter::default());
    let mut mcp = McpClient::open(printer.clone()).await;

    for (args, expected) in [
        (json!({ "labels": [] }), "labels must not be empty"),
        (json!({ "labels": ["ok", "  \n "] }), "empty"),
        (
            json!({ "labels": ["abc"], "font": "Comic" }),
            "unknown font: Comic",
        ),
        (
            json!({ "labels": ["abc"], "font_scale_percent": 5 }),
            "font_scale_percent must be 10..=100",
        ),
        (
            json!({ "labels": ["abc"], "offset_percent": 50 }),
            "offset_percent must be 0..=49",
        ),
        (
            json!({ "labels": ["abc"], "margin_mm": 1 }),
            "margin_mm must be 2..=127",
        ),
        (
            json!({ "labels": ["abc"], "align": "justify" }),
            "align must be left, center or right",
        ),
    ] {
        let result = mcp.call_tool("label_print", args.clone()).await;
        assert_eq!(
            result["isError"], true,
            "invalid args {args} must fail: {result}"
        );
        let text = result["content"][0]["text"].as_str().unwrap();
        assert!(
            text.contains(expected),
            "error for {args} must contain {expected:?}, got {text:?}"
        );
    }

    assert!(
        printer.jobs.lock().unwrap().is_empty(),
        "invalid MCP requests must not reach the printer"
    );
}

#[tokio::test]
async fn label_print_surfaces_printer_errors() {
    let printer = Arc::new(FakePrinter {
        jobs: Mutex::default(),
        failure: Some("no PT-P700 found on USB".to_owned()),
    });
    let mut mcp = McpClient::open(printer).await;

    let result = mcp
        .call_tool("label_print", json!({ "labels": ["abc"] }))
        .await;
    assert_eq!(
        result["isError"], true,
        "printer failure must be an MCP tool error: {result}"
    );
    let text = result["content"][0]["text"].as_str().unwrap();
    assert!(
        text.contains("no PT-P700 found on USB"),
        "printer error message must be preserved: {text}"
    );
}

#[tokio::test]
async fn label_preview_returns_dimensions_and_png_matching_renderer() {
    let mut mcp = McpClient::open(Arc::new(FakePrinter::default())).await;
    let result = mcp
        .call_tool(
            "label_preview",
            json!({
                "text": "Gridfinity",
                "font_scale_percent": 40,
                "tape_mm": 12
            }),
        )
        .await;
    assert_ne!(result["isError"], true, "label_preview failed: {result}");
    let content = result["content"].as_array().unwrap();
    assert_eq!(
        content.len(),
        2,
        "preview must return metadata text and PNG image: {result}"
    );
    let meta: Value = serde_json::from_str(content[0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(
        content[1]["type"], "image",
        "second content block must be image: {result}"
    );
    assert_eq!(
        content[1]["mimeType"], "image/png",
        "preview image must be PNG: {result}"
    );

    let expected = &render_job(
        &catalog(),
        &PrintJob {
            labels: vec![vec!["Gridfinity".to_owned()]],
            offset_percent: 5,
            margin_mm: 2,
            font: None,
            font_scale_percent: 40,
            align: Align::Left,
        },
        76,
    )
    .unwrap()[0];
    assert_eq!(meta["width_px"], expected.width, "width_px mismatch");
    assert_eq!(meta["height_px"], 68, "height_px mismatch");
    assert_eq!(meta["tape_px"], 76, "tape_px mismatch");
    assert_eq!(
        meta["length_mm"],
        length_mm(expected.width),
        "length_mm mismatch"
    );

    let png_bytes = base64::engine::general_purpose::STANDARD
        .decode(content[1]["data"].as_str().unwrap())
        .unwrap();
    assert_eq!(
        &png_bytes[..8],
        b"\x89PNG\r\n\x1a\n",
        "decoded preview data must be a valid PNG"
    );

    let bad = mcp
        .call_tool("label_preview", json!({ "text": "abc", "tape_mm": 36 }))
        .await;
    assert_eq!(bad["isError"], true, "unsupported tape must fail: {bad}");
}

#[tokio::test]
async fn mcp_works_without_a_session_and_ignores_stale_session_ids() {
    let mut mcp = McpClient::bare(Arc::new(FakePrinter::default()));
    let direct = mcp.call_tool("label_fonts", json!({})).await;
    assert_ne!(
        direct["isError"], true,
        "bare tool call without initialize must work: {direct}"
    );

    mcp.session_id = Some("6f9a2c1e-4b7d-4e0a-9c3f-2d8b5e1a7c40".to_owned());
    let stale = mcp.call_tool("label_fonts", json!({})).await;
    assert_ne!(
        stale["isError"], true,
        "call carrying a stale session id after restart must work: {stale}"
    );
}
