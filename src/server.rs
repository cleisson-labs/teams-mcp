use crate::{
    app::App,
    auth,
    cdp::{Browser, HiddenScope},
    config::{AuthSource, Config, Transport},
    error::Failure,
    lease::{DownloadKind, Lease, Mint},
    markdown::ContentFormat,
    media::{self, FileMode, FileTarget, FileVariant, GetFileArgs},
    operations::{self, ApiRequest, Operation},
    write_ops,
};
use base64::{Engine, engine::general_purpose::STANDARD};
use rmcp::{
    ErrorData, RoleServer, ServerHandler,
    model::{
        CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock as Content,
        Implementation, ListToolsResult, PaginatedRequestParams, ServerCapabilities, ServerConfig,
        Tool, ToolAnnotations,
    },
    service::RequestContext,
};
use serde_json::{Value, json};
use std::{
    sync::{Arc, OnceLock},
    time::Instant,
};

pub struct ToolOutput {
    pub data: Value,
    pub extra_content: Vec<Content>,
}

impl ToolOutput {
    pub fn json(data: Value) -> Self {
        Self {
            data,
            extra_content: Vec::new(),
        }
    }
}

#[derive(Clone)]
pub struct TeamsServer {
    browser: Browser,
    app: App,
    config: Config,
    /// Present in lease transport: tokens minted by the session, requests sent from Rust.
    lease: Option<Result<Arc<Lease>, Failure>>,
    /// Lease minting and explicit verification share one temporary hidden target.
    session_gate: Arc<tokio::sync::Mutex<()>>,
}

impl TeamsServer {
    pub fn new(config: Config) -> Self {
        let browser = Browser::new(config.clone());
        let app = App::new(config.clone());
        let session_gate = Arc::new(tokio::sync::Mutex::new(()));
        let lease = (config.transport == Transport::Lease).then(|| {
            let (source, mint_browser, app) = (config.clone(), browser.clone(), app.clone());
            let mint: Mint = Arc::new(move || {
                let (source, browser, app) = (source.clone(), mint_browser.clone(), app.clone());
                Box::pin(async move {
                    session(&source, &browser, &app, json!({"action":"lease"})).await
                })
            });
            Lease::new(mint, config.log).map(|lease| {
                Arc::new(lease.with_hidden_cleanup(browser.clone(), session_gate.clone()))
            })
        });
        Self {
            browser,
            app,
            config,
            lease,
            session_gate,
        }
    }

    /// Whether to warm the session after MCP initialization (opt-in).
    pub fn prewarm(&self) -> bool {
        self.config.prewarm
    }

    /// Explicit CLI setup only; MCP tools never open a visible browser tab.
    pub(crate) async fn open_browser_login_tab(&self) -> Result<(), Failure> {
        tokio::time::timeout(self.config.request_timeout, self.browser.open_login_tab())
            .await
            .unwrap_or_else(|_| Err(self.request_timeout()))
    }

    pub async fn execute(&self, name: &str, args: Value) -> Result<Value, Failure> {
        self.execute_with_content(name, args)
            .await
            .map(|output| output.data)
    }

    pub async fn execute_with_content(
        &self,
        name: &str,
        args: Value,
    ) -> Result<ToolOutput, Failure> {
        let started = Instant::now();
        let result = tokio::time::timeout(self.config.request_timeout, async {
            let _activity = if self.config.auth_source == AuthSource::Headless {
                crate::managed::request_guard(&self.config).await?
            } else {
                None
            };
            self.dispatch(name, args).await
        })
        .await
        .unwrap_or_else(|_| Err(self.request_timeout()))
        .map_err(|error| auth::recover(error, &self.recovery_config()));
        if self.config.log {
            // Diagnostics only: tool name, duration and error code, never content.
            let code = result
                .as_ref()
                .err()
                .map_or("ok", |error| error.code.as_str());
            eprintln!(
                "teams-mcp: tool={name} ms={} result={code}",
                started.elapsed().as_millis()
            );
        }
        result
    }

    fn request_timeout(&self) -> Failure {
        if self.config.auth_source == AuthSource::Headless
            && crate::managed::status(&self.config)
                .is_ok_and(|status| status["authentication"]["state"] == "signing_in")
        {
            return Failure::new(
                "BROWSER_BUSY",
                "Explicit Teams sign-in is still in progress. Wait for it to complete before verifying the session; do not start another login.",
            );
        }
        Failure::new(
            if self.config.auth_source == AuthSource::App {
                "APP_TIMEOUT"
            } else {
                "BROWSER_TIMEOUT"
            },
            "The Teams request exceeded its configured deadline. Check the selected session and retry.",
        )
    }

    fn recovery_config(&self) -> Config {
        let mut config = if self.config.auth_source == AuthSource::Headless {
            crate::managed::session_config(&self.config).unwrap_or_else(|_| self.config.clone())
        } else {
            self.config.clone()
        };
        let (account, tenant) =
            if config.auth_source == AuthSource::App && config.app_cdp_url.is_none() {
                self.app.selection()
            } else {
                self.browser.selection()
            };
        config.account = account.or(config.account);
        config.tenant = tenant.or(config.tenant);
        config
    }

    async fn verify_session(&self) -> Result<Value, Failure> {
        // A recovery check must observe the selected source, not an older in-memory lease.
        let scope = if self.lease.is_some() {
            Some(HiddenScope::acquire(&self.browser, &self.session_gate).await)
        } else {
            None
        };
        let result = session(
            &self.config,
            &self.browser,
            &self.app,
            json!({"action":"status"}),
        )
        .await;
        if let Some(scope) = scope {
            scope.release().await;
        }
        result
    }

    async fn dispatch(&self, name: &str, args: Value) -> Result<ToolOutput, Failure> {
        match name {
            "teams_status" | "teams_get_me" | "teams_login" => {
                if !args.as_object().is_some_and(|args| args.is_empty()) {
                    return Err(Failure::new(
                        "INVALID_INPUT",
                        "This tool accepts an empty object. Use explicit setup to sign in or change accounts.",
                    ));
                }
                let mut value = checked(if name == "teams_get_me" {
                    self.evaluate(json!({"action":"status"})).await?
                } else {
                    self.verify_session().await?
                })?;
                if name == "teams_get_me" {
                    return Ok(ToolOutput::json(json!({"profile":value["profile"].take()})));
                }
                let source = match self.config.auth_source {
                    AuthSource::Headless => "headless",
                    AuthSource::App => "existing-app",
                    AuthSource::Browser => "existing-browser",
                };
                let (transport, storage) = match self.config.transport {
                    Transport::Page => ("page", "source-session-only"),
                    Transport::Lease => (
                        "lease",
                        "source-session; short-lived access tokens in memory",
                    ),
                };
                Ok(ToolOutput::json(
                    json!({"authenticated":true,"authentication":auth::Authentication::verified(),"profile":value["profile"].take(),"capabilities":value["capabilities"].take(),"authSource":source,"transport":transport,"credentialStorage":storage}),
                ))
            }
            "teams_get_file" => self.execute_get_file(args).await,
            _ => self.execute_operation(name, args).await,
        }
    }

    async fn caller_profile(&self) -> Result<Value, Failure> {
        let mut value = checked(self.evaluate(json!({"action":"profile"})).await?)?;
        Ok(value["profile"].take())
    }

    async fn request_one(&self, request: ApiRequest) -> Result<(Value, Value), Failure> {
        let mut value = checked(
            self.evaluate(json!({"action":"request","request":request}))
                .await?,
        )?;
        Ok((value["data"].take(), value["profile"].take()))
    }

    async fn download_bytes(
        &self,
        kind: DownloadKind,
        url: &str,
    ) -> Result<(Vec<u8>, Option<String>), Failure> {
        if let Some(lease) = &self.lease {
            let lease = lease.as_ref().map_err(Clone::clone)?;
            let downloaded = lease.download(kind, url).await?;
            return Ok((downloaded.bytes, downloaded.content_type));
        }
        let value = checked(
            self.evaluate(json!({
                "action": "download",
                "download": { "kind": kind.as_str(), "url": url }
            }))
            .await?,
        )?;
        let b64 = value["data"]["base64"].as_str().ok_or_else(|| {
            Failure::new(
                "INVALID_RESPONSE",
                "Teams file download returned an unsupported response.",
            )
        })?;
        let bytes = STANDARD.decode(b64).map_err(|_| {
            Failure::new(
                "INVALID_RESPONSE",
                "Teams file download returned invalid base64 data.",
            )
        })?;
        let content_type = value["data"]["contentType"].as_str().map(ToOwned::to_owned);
        Ok((bytes, content_type))
    }

    async fn execute_get_file(&self, args: Value) -> Result<ToolOutput, Failure> {
        let parsed = GetFileArgs::parse(args)?;
        let target = media::parse_file_target(&parsed.url)?;
        let outcome = match target {
            FileTarget::Ams {
                original_url,
                preview_url,
                object_id,
            } => {
                let downloaded = if parsed.mode == FileMode::Metadata {
                    None
                } else {
                    let dl_url = match parsed.variant {
                        FileVariant::Original => &original_url,
                        FileVariant::Preview => &preview_url,
                    };
                    Some(self.download_bytes(DownloadKind::Ams, dl_url).await?)
                };
                media::build_ams_outcome(&parsed, &object_id, downloaded)?
            }
            ref graph_target => {
                let item_path = graph_target
                    .graph_item_path()
                    .ok_or_else(|| Failure::new("INVALID_INPUT", "Unsupported Graph file URL."))?;
                let (item, _) = self
                    .request_one(ApiRequest {
                        service: "graph".into(),
                        path: item_path,
                        method: "GET".into(),
                        query: vec![(
                            "$select".into(),
                            "id,name,size,webUrl,file,currentUserRole,content.downloadUrl".into(),
                        )],
                        body: None,
                    })
                    .await?;
                media::check_graph_download_policy(&item, parsed.variant, parsed.mode)?;
                let needs_dl = media::graph_needs_download(&item, parsed.mode, parsed.variant);
                let should_check_thumbs = parsed.variant == FileVariant::Preview
                    || parsed.mode == FileMode::Metadata
                    || !needs_dl;
                let thumb_url = if should_check_thumbs
                    && let Some(thumbs_path) = graph_target.graph_thumbnails_path()
                {
                    self.request_one(ApiRequest {
                        service: "graph".into(),
                        path: thumbs_path,
                        method: "GET".into(),
                        query: vec![],
                        body: None,
                    })
                    .await
                    .ok()
                    .and_then(|(resp, _)| media::select_thumbnail_url(&resp))
                } else {
                    None
                };
                let downloaded = if !needs_dl {
                    None
                } else if parsed.variant == FileVariant::Preview {
                    let url = thumb_url.as_deref().ok_or_else(|| {
                        Failure::new(
                            "UNSUPPORTED_FILE",
                            "Microsoft Graph has no thumbnail preview available for this file. Retry with variant=\"original\" or mode=\"download\".",
                        )
                    })?;
                    Some(self.download_bytes(DownloadKind::SharePoint, url).await?)
                } else {
                    let dl_url = item["@microsoft.graph.downloadUrl"]
                        .as_str()
                        .filter(|u| !u.is_empty())
                        .ok_or_else(|| {
                            Failure::new(
                                "UNSUPPORTED_FILE",
                                "Microsoft Graph did not provide a download URL for this file. Use mode=\"metadata\" to inspect it.",
                            )
                        })?;
                    Some(
                        self.download_bytes(DownloadKind::SharePoint, dl_url)
                            .await?,
                    )
                };
                media::build_graph_outcome(&parsed, &item, downloaded, thumb_url.is_some())?
            }
        };
        let extra_content = outcome
            .image
            .into_iter()
            .map(|(b64, mime)| Content::image(b64, mime))
            .collect();
        Ok(ToolOutput {
            data: outcome.data,
            extra_content,
        })
    }

    async fn execute_send_message(&self, operation: &Operation) -> Result<ToolOutput, Failure> {
        let profile = self.caller_profile().await?;
        let args = operation.args();
        let quoted = if let Some(quote_id) = args.get("quoteMessageId").and_then(Value::as_str) {
            let conv = args["conversationId"].as_str().unwrap_or("");
            let target_conv = match args.get("threadRootId").and_then(Value::as_str) {
                Some(root) => format!("{conv};messageid={root}"),
                None => conv.to_owned(),
            };
            let (msg, _) = self
                .request_one(ApiRequest {
                    service: "chat".into(),
                    path: format!(
                        "/v1/users/ME/conversations/{}/messages/{}",
                        operations::segment(&target_conv),
                        operations::segment(quote_id)
                    ),
                    method: "GET".into(),
                    query: vec![],
                    body: None,
                })
                .await?;
            Some(msg)
        } else {
            None
        };
        let req = write_ops::build_send_message_request(args, quoted.as_ref(), &profile)
            .map_err(|message| Failure::new("INVALID_INPUT", &message))?;
        let (data, _) = match self.request_one(req.clone()).await {
            Err(err) if err.code == "NOT_FOUND" && args.get("threadRootId").is_none() => {
                if let Some(thread_req) = write_ops::build_one_on_one_thread_request(
                    args["conversationId"].as_str().unwrap_or(""),
                ) {
                    let _ = self.request_one(thread_req).await?;
                    self.request_one(req).await?
                } else {
                    return Err(err);
                }
            }
            other => other?,
        };
        let result = operation
            .finish(vec![data], &profile)
            .map_err(|message| Failure::new("INVALID_RESPONSE", &message))?;
        Ok(ToolOutput::json(result))
    }

    async fn execute_update_draft(&self, operation: &Operation) -> Result<ToolOutput, Failure> {
        let profile = self.caller_profile().await?;
        let args = operation.args();
        let draft_id = args["draftId"].as_str().unwrap_or("");
        let conv_arg = args.get("conversationId").and_then(Value::as_str);
        let root_arg = args.get("threadRootId").and_then(Value::as_str);
        let sched_arg = args.get("scheduleAt").and_then(Value::as_str);
        let existing = if conv_arg.is_none() || sched_arg.is_none() {
            match self
                .request_one(write_ops::build_list_drafts_request(200))
                .await
            {
                Ok((resp, _)) => resp
                    .get("drafts")
                    .or_else(|| resp.get("messages"))
                    .and_then(Value::as_array)
                    .and_then(|items| {
                        items
                            .iter()
                            .find(|item| {
                                item["id"].as_str() == Some(draft_id)
                                    && item["properties"]["deletetime"].is_null()
                            })
                            .cloned()
                    }),
                Err(err) if err.code == "NOT_FOUND" => None,
                Err(err) => return Err(err),
            }
        } else {
            None
        };
        let format = ContentFormat::parse(args.get("contentType").and_then(Value::as_str))
            .map_err(|message| Failure::new("INVALID_INPUT", &message))?;
        let req = write_ops::build_draft_update_from_existing(
            draft_id,
            args["content"].as_str().unwrap_or(""),
            conv_arg,
            root_arg,
            format,
            args.get("subject").and_then(Value::as_str),
            sched_arg,
            existing.as_ref(),
            &profile,
        )
        .map_err(|message| Failure::new("INVALID_INPUT", &message))?;
        let (data, _) = self.request_one(req).await?;
        let mut result = operation
            .finish(vec![data], &profile)
            .map_err(|message| Failure::new("INVALID_RESPONSE", &message))?;
        if let Some(existing) = existing
            && conv_arg.is_none()
            && let Some(inner) = existing["innerThreadId"].as_str()
        {
            let (conv, root) =
                write_ops::display_draft_target(inner, profile["id"].as_str().unwrap_or(""));
            result["conversationId"] = json!(conv);
            if let Some(root) = root {
                result["threadRootId"] = json!(root);
            }
        }
        Ok(ToolOutput::json(result))
    }

    async fn execute_operation(&self, name: &str, args: Value) -> Result<ToolOutput, Failure> {
        let operation = Operation::parse(name, args)
            .map_err(|message| Failure::new("INVALID_INPUT", &message))?;
        if name == "teams_send_message" {
            return self.execute_send_message(&operation).await;
        }
        if name == "teams_update_draft" {
            return self.execute_update_draft(&operation).await;
        }
        let mut profile = if operation.needs_profile() {
            self.caller_profile().await?
        } else {
            Value::Null
        };
        let requests = operation.requests_with_profile(&profile);
        if requests.is_empty() {
            return Err(Failure::new(
                "INVALID_INPUT",
                "Could not construct Teams API request from the provided arguments.",
            ));
        }
        let mut responses = Vec::new();
        let mut warnings = Vec::new();
        for request in requests {
            match self.request_one(request).await {
                Ok((data, req_profile)) => {
                    profile = req_profile;
                    responses.push(data);
                }
                Err(err) if err.code == "NOT_FOUND" && name == "teams_list_drafts" => {
                    return Ok(ToolOutput::json(write_ops::empty_drafts_response()));
                }
                Err(err) if err.code == "NOT_FOUND" && name == "teams_list_saved" => {
                    return Ok(ToolOutput::json(write_ops::empty_saved_response()));
                }
                Err(err) => return Err(err),
            }
        }
        let follow_up = operation
            .follow_up(&responses, &profile)
            .map_err(|message| Failure::new("INVALID_RESPONSE", &message))?;
        if !follow_up.is_empty() {
            // Dependent reads run together inside the page; each item reports its own result.
            let mut value = checked(
                self.evaluate(json!({"action":"batch","requests":follow_up}))
                    .await?,
            )?;
            match value["data"].take() {
                Value::Array(items) => {
                    warnings = auth::batch_warnings(&items, &self.recovery_config());
                    responses.extend(items);
                }
                _ => {
                    return Err(Failure::new(
                        "INVALID_RESPONSE",
                        "Teams returned an unsupported batch response.",
                    ));
                }
            }
        }
        let mut result = operation
            .finish(responses, &profile)
            .map_err(|message| Failure::new("INVALID_RESPONSE", &message))?;
        if !warnings.is_empty() {
            result["warnings"] = json!(warnings);
        }
        Ok(ToolOutput::json(result))
    }

    async fn evaluate(&self, input: Value) -> Result<Value, Failure> {
        match &self.lease {
            Some(Ok(lease)) => lease.evaluate(input).await,
            Some(Err(error)) => Err(error.clone()),
            None => session(&self.config, &self.browser, &self.app, input).await,
        }
    }
}

/// Runs the fixed bridge in the configured browser or App session.
async fn session(
    config: &Config,
    browser: &Browser,
    app: &App,
    input: Value,
) -> Result<Value, Failure> {
    if config.auth_source == AuthSource::App && config.app_cdp_url.is_none() {
        app.evaluate(input).await
    } else {
        browser.evaluate(input).await
    }
}

pub fn tools() -> &'static [Tool] {
    static TOOLS: OnceLock<Vec<Tool>> = OnceLock::new();
    TOOLS.get_or_init(build_tools)
}

fn build_tools() -> Vec<Tool> {
    let mut tools = operations::tools();
    for (name, description) in [
        (
            "teams_status",
            "Verify the selected Teams session after setup or diagnose authentication. Checks the source session and cached API capabilities, not every API permission. Never opens a login window. Follow error.recovery when authentication fails.",
        ),
        (
            "teams_get_me",
            "Get the profile and tenant of the account selected in the configured Teams session.",
        ),
        (
            "teams_login",
            "Compatibility alias for teams_status: only rechecks the session; it does not log in. On failure, follow error.recovery.command for the explicit local sign-in workflow, then verify and retry the original read once. Never opens a login window or asks for credentials.",
        ),
    ] {
        let schema = json!({"type":"object","properties":{},"additionalProperties":false})
            .as_object()
            .unwrap()
            .clone();
        tools.push(
            Tool::new(name, description, schema).with_annotations(
                ToolAnnotations::new()
                    .read_only(true)
                    .destructive(false)
                    .idempotent(true)
                    .open_world(true),
            ),
        );
    }
    tools
}

fn checked(value: Value) -> Result<Value, Failure> {
    if value["ok"] == true {
        return Ok(value);
    }
    let error = &value["error"];
    Err(Failure::new(
        error["code"].as_str().unwrap_or("INVALID_RESPONSE"),
        error["message"]
            .as_str()
            .unwrap_or("Teams returned an unsupported session response."),
    ))
}

pub fn outcome(result: Result<Value, Failure>) -> Value {
    match result {
        Ok(mut value) => {
            value["success"] = json!(true);
            value
        }
        Err(error) => json!({"success":false,"error":error}),
    }
}

impl ServerHandler for TeamsServer {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(Implementation::new("teams-mcp", env!("CARGO_PKG_VERSION")))
            .with_instructions(auth::INSTRUCTIONS)
    }

    async fn list_tools(
        &self,
        _: Option<PaginatedRequestParams>,
        _: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, ErrorData> {
        Ok(ListToolsResult::with_all_items(tools().to_vec()))
    }

    fn get_tool(&self, name: &str) -> Option<Tool> {
        tools().iter().find(|tool| tool.name == name).cloned()
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, ErrorData> {
        let args = Value::Object(request.arguments.unwrap_or_default());
        let result = tokio::select! {
            biased;
            _ = context.ct.cancelled() => Err(Failure::new("CANCELLED", "The Teams request was cancelled.")),
            result = self.execute_with_content(&request.name, args) => result,
        };
        let (failed, data, extra) = match result {
            Ok(ToolOutput {
                data,
                extra_content,
            }) => (false, outcome(Ok(data)), extra_content),
            Err(error) => (true, outcome(Err(error)), Vec::new()),
        };
        let mut blocks = vec![Content::json(data.clone())?];
        blocks.extend(extra);
        let mut result = if failed {
            CallToolResult::error(blocks)
        } else {
            CallToolResult::success(blocks)
        };
        result.structured_content = Some(data);
        Ok(result.into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lease::Endpoints;
    use std::sync::{
        Mutex as StdMutex,
        atomic::{AtomicUsize, Ordering},
    };
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::TcpListener,
    };

    type Handler = Arc<dyn Fn(&str, &str, &str, &str) -> (u16, String, Vec<u8>) + Send + Sync>;

    async fn mock_http(handler: Handler) -> (String, Arc<StdMutex<Vec<String>>>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let log = Arc::new(StdMutex::new(Vec::new()));
        let seen = log.clone();
        tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    return;
                };
                let (handler, seen) = (handler.clone(), seen.clone());
                tokio::spawn(async move {
                    let mut buf = Vec::new();
                    loop {
                        let mut chunk = [0u8; 8192];
                        let Ok(n) = socket.read(&mut chunk).await else {
                            return;
                        };
                        if n == 0 {
                            return;
                        }
                        buf.extend_from_slice(&chunk[..n]);
                        while let Some(end) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                            let head = String::from_utf8_lossy(&buf[..end]).into_owned();
                            let len = head
                                .lines()
                                .find_map(|l| {
                                    l.to_ascii_lowercase()
                                        .strip_prefix("content-length:")
                                        .map(|v| v.trim().parse::<usize>().unwrap_or(0))
                                })
                                .unwrap_or(0);
                            if buf.len() < end + 4 + len {
                                break;
                            }
                            let body =
                                String::from_utf8_lossy(&buf[end + 4..end + 4 + len]).into_owned();
                            buf.drain(..end + 4 + len);
                            let line = head.lines().next().unwrap_or("").to_owned();
                            let mut parts = line.split(' ');
                            let (method, target) =
                                (parts.next().unwrap_or(""), parts.next().unwrap_or(""));
                            seen.lock().unwrap().push(format!("{method} {target}"));
                            let (status, headers, resp_body) =
                                handler(method, target, &head, &body);
                            let reply_head = format!(
                                "HTTP/1.1 {status} X\r\ncontent-length: {}\r\n{headers}\r\n",
                                resp_body.len()
                            );
                            if socket.write_all(reply_head.as_bytes()).await.is_err()
                                || socket.write_all(&resp_body).await.is_err()
                            {
                                return;
                            }
                        }
                    }
                });
            }
        });
        (origin, log)
    }

    fn server_with_lease(origin: &str) -> TeamsServer {
        let expires = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs()
            + 3600;
        let grant = json!({
            "ok": true,
            "profile": {
                "id": "11111111-1111-1111-1111-111111111111",
                "mri": "8:orgid:11111111-1111-1111-1111-111111111111",
                "tenantId": "99999999-9999-9999-9999-999999999999",
                "displayName": "Test User"
            },
            "lease": {
                "spaces": { "token": "spaces-tok", "expiresAt": expires },
                "search": { "token": "search-tok", "expiresAt": expires },
                "csa": { "token": "csa-tok", "expiresAt": expires },
                "graph": { "token": "graph-tok", "expiresAt": expires },
                "presence": { "token": "presence-tok", "expiresAt": expires }
            }
        });
        let mint: Mint = Arc::new(move || {
            let g = grant.clone();
            Box::pin(async move { Ok(g) })
        });
        let endpoints = Endpoints {
            authz: format!("{origin}/v1.0/authz"),
            substrate: origin.to_owned(),
            graph: origin.to_owned(),
            presence: origin.to_owned(),
            trusted_origins: vec![origin.to_owned()],
        };
        let lease = Arc::new(Lease::with(mint, endpoints, false).unwrap());
        let config = Config::from_env().unwrap();
        TeamsServer {
            browser: Browser::new(config.clone()),
            app: App::new(config.clone()),
            config,
            lease: Some(Ok(lease)),
            session_gate: Arc::new(tokio::sync::Mutex::new(())),
        }
    }

    #[tokio::test]
    async fn server_orchestrates_multimodal_file_404_drafts_1on1_retry_and_draft_preservation() {
        let origin_slot = Arc::new(StdMutex::new(String::new()));
        let send_attempts = Arc::new(AtomicUsize::new(0));
        let last_draft_put = Arc::new(StdMutex::new(String::new()));
        let (slot, attempts, put_slot) = (
            origin_slot.clone(),
            send_attempts.clone(),
            last_draft_put.clone(),
        );
        let png = b"\x89PNG\r\n\x1a\nPAYLOAD".to_vec();
        let handler: Handler = Arc::new(move |method, target, _head, body| {
            let origin = slot.lock().unwrap().clone();
            if target == "/v1.0/authz" {
                let resp = json!({
                    "tokens": { "skypeToken": "skype-tok", "expiresIn": 3600 },
                    "regionGtms": { "chatServiceAfd": format!("{origin}/api/chatsvc/amer") }
                });
                return (200, String::new(), resp.to_string().into_bytes());
            }
            if target.starts_with("/v1.0/shares/") && target.contains("/driveItem") {
                let resp = json!({
                    "id": "drive-item-1",
                    "name": "diagram.png",
                    "size": png.len(),
                    "webUrl": "https://contoso-my.sharepoint.com/personal/u/diagram.png",
                    "file": { "mimeType": "image/png" },
                    "@microsoft.graph.downloadUrl": format!("{origin}/sp/diagram.png")
                });
                return (200, String::new(), resp.to_string().into_bytes());
            }
            if target == "/sp/diagram.png" {
                return (200, "content-type: image/png\r\n".into(), png.clone());
            }
            if target.starts_with("/api/chatsvc/amer/v1/users/ME/drafts?") && method == "GET" {
                let resp = json!({
                    "drafts": [{
                        "id": "1700000005000",
                        "draftType": "ScheduledDraft",
                        "innerThreadId": "19:teamsstream_notes_11111111-1111-1111-1111-111111111111@thread.v2",
                        "draftDetails": { "sendAt": "1894717800000" },
                        "properties": {}
                    }]
                });
                return (200, String::new(), resp.to_string().into_bytes());
            }
            if target == "/api/chatsvc/amer/v1/users/ME/drafts/1700000005000" && method == "PUT" {
                *put_slot.lock().unwrap() = body.to_owned();
                return (200, String::new(), Vec::new());
            }
            if target.starts_with("/api/chatsvc/amer/v1/users/ME/conversations/48%3Asaved/messages")
            {
                return (404, String::new(), Vec::new());
            }
            if target.ends_with("/messages") && method == "POST" {
                if attempts.fetch_add(1, Ordering::SeqCst) == 0 {
                    return (404, String::new(), Vec::new());
                }
                return (
                    201,
                    "location: https://amer.ng.msg.teams.microsoft.com/v1/users/ME/conversations/x/messages/1700000009999\r\n".into(),
                    json!({"OriginalArrivalTime": 1700000009999u64})
                        .to_string()
                        .into_bytes(),
                );
            }
            if target == "/api/chatsvc/amer/v1/threads" && method == "POST" {
                return (
                    201,
                    String::new(),
                    json!({"threadResource": {"id": "19:ok"}})
                        .to_string()
                        .into_bytes(),
                );
            }
            (404, String::new(), Vec::new())
        });
        let (origin, log) = mock_http(handler).await;
        *origin_slot.lock().unwrap() = origin.clone();
        let server = server_with_lease(&origin);

        // 1. Multimodal image output for SharePoint PNG
        let file_out = server
            .execute_with_content(
                "teams_get_file",
                json!({"url": "https://contoso-my.sharepoint.com/personal/u/diagram.png"}),
            )
            .await
            .unwrap();
        assert_eq!(file_out.data["mimeType"], "image/png");
        assert_eq!(file_out.extra_content.len(), 1);
        let img_json = serde_json::to_value(&file_out.extra_content[0]).unwrap();
        assert_eq!(img_json["type"], "image");
        assert_eq!(img_json["mimeType"], "image/png");

        // 2. 48:saved returning 404 normalizes to an empty list
        let saved = server.execute("teams_list_saved", json!({})).await.unwrap();
        assert_eq!(saved["returned"], 0);

        // 3. 1:1 send_message returning 404 auto-creates thread via POST /v1/threads and retries once
        let sent = server
            .execute(
                "teams_send_message",
                json!({
                    "conversationId": "19:11111111-1111-1111-1111-111111111111_22222222-2222-2222-2222-222222222222@unq.gbl.spaces",
                    "content": "Hi"
                }),
            )
            .await
            .unwrap();
        assert_eq!(sent["messageId"], "1700000009999");
        assert!(
            log.lock()
                .unwrap()
                .iter()
                .any(|entry| entry == "POST /api/chatsvc/amer/v1/threads")
        );

        // 4. update_draft without conversationId/scheduleAt preserves ScheduledDraft target & sendAt
        let updated = server
            .execute(
                "teams_update_draft",
                json!({"draftId": "1700000005000", "content": "New text"}),
            )
            .await
            .unwrap();
        assert_eq!(updated["updated"], true);
        assert_eq!(updated["conversationId"], "48:notes");
        let put_json: Value = serde_json::from_str(&last_draft_put.lock().unwrap()).unwrap();
        assert_eq!(put_json["draftType"], "ScheduledDraft");
        assert_eq!(put_json["draftDetails"]["sendAt"], "1894717800000");
        assert!(
            put_json["message"]["conversationLink"]
                .as_str()
                .unwrap()
                .contains("/api/chatsvc/amer/v1/users/ME/conversations/")
        );
    }

    #[tokio::test]
    async fn server_dispatches_all_non_profile_writes_to_their_actual_http_methods_and_paths() {
        let origin_slot = Arc::new(StdMutex::new(String::new()));
        let slot = origin_slot.clone();
        let handler: Handler = Arc::new(move |_method, target, _head, _body| {
            let origin = slot.lock().unwrap().clone();
            if target == "/v1.0/authz" {
                let resp = json!({
                    "tokens": { "skypeToken": "skype-tok", "expiresIn": 3600 },
                    "regionGtms": { "chatServiceAfd": format!("{origin}/api/chatsvc/amer") }
                });
                return (200, String::new(), resp.to_string().into_bytes());
            }
            (200, String::new(), Vec::new())
        });
        let (origin, log) = mock_http(handler).await;
        *origin_slot.lock().unwrap() = origin.clone();
        let server = server_with_lease(&origin);

        server
            .execute(
                "teams_delete_message",
                json!({"conversationId": "48:notes", "messageId": "1700000000111"}),
            )
            .await
            .unwrap();
        server
            .execute("teams_delete_draft", json!({"draftId": "1700000000222"}))
            .await
            .unwrap();
        server
            .execute(
                "teams_add_reaction",
                json!({"conversationId": "48:notes", "messageId": "1700000000111", "reaction": "like"}),
            )
            .await
            .unwrap();
        server
            .execute(
                "teams_remove_reaction",
                json!({"conversationId": "48:notes", "messageId": "1700000000111", "reaction": "like"}),
            )
            .await
            .unwrap();
        server
            .execute(
                "teams_mark_read",
                json!({"conversationId": "48:notes", "messageId": "1700000000111"}),
            )
            .await
            .unwrap();
        server
            .execute(
                "teams_save_message",
                json!({"conversationId": "48:notes", "messageId": "1700000000111"}),
            )
            .await
            .unwrap();
        server
            .execute(
                "teams_unsave_message",
                json!({"conversationId": "48:notes", "messageId": "1700000000111"}),
            )
            .await
            .unwrap();

        let entries = log.lock().unwrap().clone();
        assert!(
            entries.iter().any(|e| e == "DELETE /api/chatsvc/amer/v1/users/ME/conversations/48%3Anotes/messages/1700000000111?behavior=softDelete"),
            "entries={entries:?}"
        );
        assert!(
            entries
                .iter()
                .any(|e| e == "DELETE /api/chatsvc/amer/v1/users/ME/drafts/1700000000222"),
            "entries={entries:?}"
        );
        assert!(
            entries.iter().any(|e| e == "PUT /api/chatsvc/amer/v1/users/ME/conversations/48%3Anotes/messages/1700000000111/properties?name=emotions"),
            "entries={entries:?}"
        );
        assert!(
            entries.iter().any(|e| e == "DELETE /api/chatsvc/amer/v1/users/ME/conversations/48%3Anotes/messages/1700000000111/properties?name=emotions"),
            "entries={entries:?}"
        );
        assert!(
            entries.iter().any(|e| e == "PUT /api/chatsvc/amer/v1/users/ME/conversations/48%3Anotes/properties?name=consumptionhorizon"),
            "entries={entries:?}"
        );
        assert_eq!(
            entries
                .iter()
                .filter(|e| *e == "PUT /api/chatsvc/amer/v1/users/ME/conversations/48%3Anotes/rcmetadata/1700000000111")
                .count(),
            2,
            "entries={entries:?}"
        );
        assert!(
            !entries
                .iter()
                .any(|e| e.contains("/v1/users/ME/conversations?")),
            "must never fall back to GET /conversations: {entries:?}"
        );
    }
}
