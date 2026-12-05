//! MCP tools over streamable HTTP at `/mcp`: printing, previewing, and listing
//! fonts through the same catalog and printer path as the JSON API.

use std::sync::Arc;

use axum::Router;
use rmcp::{
    ServerHandler,
    handler::server::{router::tool::ToolRouter, wrapper::Parameters},
    model::{
        CallToolResult, ContentBlock as Content, Implementation, ServerCapabilities, ServerConfig,
    },
    schemars, tool, tool_handler, tool_router,
    transport::streamable_http_server::{
        StreamableHttpServerConfig, StreamableHttpService, session::never::NeverSessionManager,
    },
};
use serde::Deserialize;
use serde_json::json;

use crate::{
    FontCatalog, LabelOptions, PreviewError, PrintError, Printer, execute_print, job_from_labels,
    preview_label,
};

const INSTRUCTIONS: &str = "Brother PT-P700 label printer. Pass all labels of a batch in one \
label_print call (`labels` array) so the printer wastes only one ~24mm blank leader instead of \
one per label. Use `\\n` inside an element for multiple lines on one label. `font_scale_percent` \
is 10..=100 (API default 100; 40 is the web UI default that fits most labels cleanly). Use \
label_fonts to check available font ids and label_preview to inspect layout without printing.";

#[derive(Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct EmptyArgs {}

#[derive(Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PreviewArgs {
    /// Text of the label. Use `\n` for multiple lines.
    pub text: String,
    /// Font id from `label_fonts`. Omit or pass null for the catalog default.
    pub font: Option<String>,
    /// Shrinks the auto-fitted font size (10..=100, default 100; 40 matches the web UI default).
    pub font_scale_percent: Option<i64>,
    /// Blank tape kept free on each edge, as % of tape width (0..=49, default 5).
    pub offset_percent: Option<i64>,
    /// Tape fed before and after the label in mm (2..=127, default 2; validated, not drawn).
    pub margin_mm: Option<i64>,
    /// Alignment of shorter lines when there are several: `left` (default), `center`, or `right`.
    pub align: Option<String>,
    /// Assumed tape width in mm for preview (default 12).
    pub tape_mm: Option<i64>,
}

#[derive(Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PrintArgs {
    /// One entry per label to print in order. Multiple entries print in a single continuous job so
    /// the ~24mm leader is fed only once. Use `\n` within an entry for multiple lines on one label.
    pub labels: Vec<String>,
    /// Font id from `label_fonts`. Omit or pass null for the catalog default.
    pub font: Option<String>,
    /// Shrinks the auto-fitted font size (10..=100, default 100; 40 matches the web UI default).
    pub font_scale_percent: Option<i64>,
    /// Blank tape kept free on each edge, as % of tape width (0..=49, default 5).
    pub offset_percent: Option<i64>,
    /// Tape fed before and after every label in mm (2..=127, default 2).
    pub margin_mm: Option<i64>,
    /// Alignment of shorter lines when there are several: `left` (default), `center`, or `right`.
    pub align: Option<String>,
}

#[derive(Clone)]
struct Tools {
    printer: Arc<dyn Printer>,
    catalog: Arc<FontCatalog>,
    tool_router: ToolRouter<Self>,
}

fn json_ok(value: &serde_json::Value) -> CallToolResult {
    CallToolResult::success(vec![Content::text(
        serde_json::to_string_pretty(value).unwrap_or_default(),
    )])
}

fn tool_error(message: impl Into<String>) -> CallToolResult {
    CallToolResult::error(vec![Content::text(message.into())])
}

#[tool_router]
impl Tools {
    fn new(printer: Arc<dyn Printer>, catalog: Arc<FontCatalog>) -> Self {
        Self {
            printer,
            catalog,
            tool_router: Self::tool_router(),
        }
    }

    #[tool(description = "List loaded font ids and the default font id available for labels.")]
    async fn label_fonts(&self, Parameters(_): Parameters<EmptyArgs>) -> CallToolResult {
        json_ok(&json!({
            "fonts": self.catalog.ids(),
            "default": self.catalog.default_id(),
        }))
    }

    #[tool(
        description = "Render one label without touching the printer. Returns dimensions (`width_px`, `height_px`, `tape_px`, `length_mm`) and a PNG image."
    )]
    async fn label_preview(&self, Parameters(args): Parameters<PreviewArgs>) -> CallToolResult {
        let options = LabelOptions {
            font: args.font.as_deref(),
            offset_percent: args.offset_percent,
            font_scale_percent: args.font_scale_percent,
            margin_mm: args.margin_mm,
            align: args.align.as_deref(),
        };
        match preview_label(&self.catalog, &args.text, &options, args.tape_mm) {
            Ok(preview) => {
                let meta = json!({
                    "width_px": preview.width_px,
                    "height_px": preview.height_px,
                    "tape_px": preview.tape_px,
                    "length_mm": preview.length_mm,
                });
                CallToolResult::success(vec![
                    Content::text(serde_json::to_string_pretty(&meta).unwrap_or_default()),
                    Content::image(preview.png_base64, "image/png"),
                ])
            }
            Err(PreviewError::Invalid(message) | PreviewError::Render(message)) => {
                tool_error(message)
            }
        }
    }

    #[tool(
        description = "Print one or more labels on the connected Brother PT-P700 in a single job. Always pass multiple labels together in `labels` so the printer feeds its ~24mm blank leader once instead of once per label."
    )]
    async fn label_print(&self, Parameters(args): Parameters<PrintArgs>) -> CallToolResult {
        let options = LabelOptions {
            font: args.font.as_deref(),
            offset_percent: args.offset_percent,
            font_scale_percent: args.font_scale_percent,
            margin_mm: args.margin_mm,
            align: args.align.as_deref(),
        };
        let job = match job_from_labels(&args.labels, &options) {
            Ok(job) => job,
            Err(message) => return tool_error(message),
        };
        let label_count = job.labels.len();
        match execute_print(Arc::clone(&self.printer), &self.catalog, job).await {
            Ok(output) => json_ok(&json!({
                "output": output,
                "label_count": label_count,
            })),
            Err(PrintError::Invalid(message) | PrintError::Printer(message)) => tool_error(message),
        }
    }
}

#[tool_handler(router = self.tool_router)]
impl ServerHandler for Tools {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(Implementation::new(
                env!("CARGO_PKG_NAME"),
                env!("CARGO_PKG_VERSION"),
            ))
            .with_instructions(INSTRUCTIONS)
    }
}

/// Stateless `/mcp` endpoint: keeps no in-memory sessions so clients stay usable
/// across server restarts and release updates.
pub fn endpoint<S: Clone + Send + Sync + 'static>(
    printer: Arc<dyn Printer>,
    catalog: Arc<FontCatalog>,
) -> Router<S> {
    let tools = Tools::new(printer, catalog);
    let service = StreamableHttpService::new(
        move || Ok(tools.clone()),
        Arc::new(NeverSessionManager::default()),
        StreamableHttpServerConfig::default()
            .disable_allowed_hosts()
            .with_legacy_session_mode(false),
    );
    Router::new().nest_service("/mcp", service)
}
