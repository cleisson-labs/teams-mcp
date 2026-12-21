//! Lease transport: the browser session only mints short-lived access tokens; this
//! process calls Teams over HTTPS with them.
//!
//! Tokens live in this process's memory only. They are never written to disk, logged,
//! returned to MCP clients or included in errors. Refresh tokens and cookies stay in
//! the browser. Requests use the same allowlist, origin checks and size limits as the
//! in-page bridge.

use crate::{
    cdp::{Browser, HiddenScope},
    error::Failure,
    operations::ApiRequest,
};
use futures_util::{StreamExt, stream};
use reqwest::{Client, Method, StatusCode, header::HeaderMap, redirect::Policy};
use serde_json::{Value, json};
use std::{
    future::Future,
    pin::Pin,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use tokio::{sync::Mutex, time::sleep};
use url::Url;

/// Re-mint a token before Teams would reject it.
const MARGIN_SECS: u64 = 300;
/// How long a fresh browser start may take to renew an about-to-expire token.
const FRESHNESS_WAIT: Duration = Duration::from_secs(30);
const MAX_RESPONSE: usize = 2 * 1024 * 1024;
pub const MAX_DOWNLOAD_BYTES: usize = 8 * 1024 * 1024;
const MAX_BATCH: usize = 3 * 1024 * 1024 + 512 * 1024;
const ORIGINS: [&str; 2] = [
    "https://teams.microsoft.com",
    "https://teams.cloud.microsoft",
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DownloadKind {
    Ams,
    SharePoint,
}

impl DownloadKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Ams => "ams",
            Self::SharePoint => "sharepoint",
        }
    }
}

#[derive(Debug)]
pub struct DownloadedFile {
    pub bytes: Vec<u8>,
    pub content_type: Option<String>,
    pub profile: Value,
}

pub type Mint =
    Arc<dyn Fn() -> Pin<Box<dyn Future<Output = Result<Value, Failure>> + Send>> + Send + Sync>;

/// A bearer credential whose value is never printed.
#[derive(Clone)]
struct Secret {
    token: String,
    expires_at: u64,
}

impl std::fmt::Debug for Secret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Secret(expires_at={})", self.expires_at)
    }
}

impl Secret {
    fn usable(&self) -> bool {
        self.expires_at > now() + MARGIN_SECS
    }
}

#[derive(Clone, Debug)]
struct Grant {
    generation: u64,
    profile: Value,
    spaces: Option<Secret>,
    search: Option<Secret>,
    csa: Option<Secret>,
    graph: Option<Secret>,
    presence: Option<Secret>,
}

/// Which leased token a request needs.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Need {
    Identity,
    Spaces,
    Search,
    Channels,
    Graph,
    Presence,
}

impl Grant {
    fn usable(secret: &Option<Secret>) -> bool {
        secret.as_ref().is_some_and(Secret::usable)
    }

    fn covers(&self, need: Need) -> bool {
        match need {
            Need::Identity | Need::Spaces => Self::usable(&self.spaces),
            Need::Search => Self::usable(&self.search),
            Need::Channels => Self::usable(&self.csa) && Self::usable(&self.spaces),
            // Optional capabilities: wait for renewal only if an expiring token exists;
            // if the session simply lacks it while Spaces is fresh, fail fast as FEATURE_UNAVAILABLE.
            Need::Graph => {
                Self::usable(&self.graph) || (self.graph.is_none() && Self::usable(&self.spaces))
            }
            Need::Presence => {
                Self::usable(&self.presence)
                    || (self.presence.is_none() && Self::usable(&self.spaces))
            }
        }
    }
}

#[derive(Clone, Debug)]
struct Skype {
    generation: u64,
    secret: Secret,
    regions: Value,
}

/// Fixed service roots. Only tests construct other values.
#[derive(Clone)]
pub(crate) struct Endpoints {
    pub(crate) authz: String,
    pub(crate) substrate: String,
    pub(crate) graph: String,
    pub(crate) presence: String,
    pub(crate) trusted_origins: Vec<String>,
}

impl Default for Endpoints {
    fn default() -> Self {
        Self {
            authz: "https://authsvc.teams.microsoft.com/v1.0/authz".into(),
            substrate: "https://substrate.office.com".into(),
            graph: "https://graph.microsoft.com".into(),
            presence: "https://presence.teams.microsoft.com".into(),
            trusted_origins: ORIGINS.iter().map(|origin| (*origin).into()).collect(),
        }
    }
}

pub struct Lease {
    mint: Mint,
    log: bool,
    https_only: bool,
    http: Client,
    endpoints: Endpoints,
    grant: Mutex<Option<Grant>>,
    skype: Mutex<Option<Skype>>,
    next_generation: AtomicU64,
    hidden: Option<(Browser, Arc<Mutex<()>>)>,
    timezone: String,
}

impl Lease {
    pub fn new(mint: Mint, log: bool) -> Result<Self, Failure> {
        let mut lease = Self::with(mint, Endpoints::default(), true)?;
        lease.log = log;
        Ok(lease)
    }

    pub(crate) fn with_hidden_cleanup(mut self, browser: Browser, gate: Arc<Mutex<()>>) -> Self {
        self.hidden = Some((browser, gate));
        self
    }

    pub(crate) fn with(
        mint: Mint,
        endpoints: Endpoints,
        https_only: bool,
    ) -> Result<Self, Failure> {
        let mut builder = Client::builder()
            .redirect(Policy::none())
            .https_only(https_only)
            .connect_timeout(Duration::from_secs(10))
            .timeout(Duration::from_secs(15))
            .user_agent(concat!("teams-mcp/", env!("CARGO_PKG_VERSION")));
        if !https_only {
            // Synthetic local HTTP test peers must not route loopback traffic through env proxies.
            builder = builder.no_proxy();
        }
        let http = builder
            .build()
            .map_err(|_| failure("LEASE_UNAVAILABLE", "The HTTPS client could not start."))?;
        Ok(Self {
            mint,
            log: false,
            https_only,
            http,
            endpoints,
            grant: Mutex::new(None),
            skype: Mutex::new(None),
            next_generation: AtomicU64::new(1),
            hidden: None,
            timezone: local_timezone(),
        })
    }

    /// Answers the bridge's actions (`status`, `request`, `batch`) with the same shapes.
    pub async fn evaluate(&self, input: Value) -> Result<Value, Failure> {
        match input["action"].as_str() {
            Some("status" | "profile") => {
                let grant = self.grant(Need::Identity).await?;
                let usable = |secret: &Option<Secret>| Grant::usable(secret);
                Ok(json!({"ok":true,"profile":grant.profile,"capabilities":{
                    "search":usable(&grant.search),"chat":usable(&grant.spaces),
                    "channels":usable(&grant.csa) && usable(&grant.spaces),
                    "files":usable(&grant.graph),"presence":usable(&grant.presence)}}))
            }
            Some("request") => {
                let request: ApiRequest = serde_json::from_value(input["request"].clone())
                    .map_err(|_| failure("INVALID_INPUT", "Unsupported request."))?;
                let grant = self.grant(need(&request)).await?;
                Ok(match self.perform(&grant, &request).await {
                    Ok(data) => json!({"ok":true,"profile":grant.profile,"data":data}),
                    Err(error) => json!({"ok":false,"error":error}),
                })
            }
            Some("batch") => self.batch(&input["requests"]).await,
            _ => Err(failure("INVALID_INPUT", "Unsupported operation.")),
        }
    }

    async fn batch(&self, requests: &Value) -> Result<Value, Failure> {
        let requests: Vec<ApiRequest> = serde_json::from_value(requests.clone())
            .ok()
            .filter(|requests: &Vec<ApiRequest>| (1..=20).contains(&requests.len()))
            .ok_or_else(|| failure("INVALID_INPUT", "A batch requires 1–20 requests."))?;
        let mut grant = self.grant(Need::Identity).await?;
        for request in &requests {
            grant = self.grant(need(request)).await?;
        }
        let pending: Vec<_> = requests
            .iter()
            .map(|request| self.item(&grant, request))
            .collect();
        let results: Vec<Value> = stream::iter(pending).buffered(4).collect().await;
        if serde_json::to_vec(&results).map_or(0, |bytes| bytes.len()) > MAX_BATCH {
            return Ok(
                json!({"ok":false,"error":failure("RESPONSE_TOO_LARGE","Teams responses exceed the size limit. Use a smaller page.")}),
            );
        }
        Ok(json!({"ok":true,"profile":grant.profile,"data":results}))
    }

    async fn item(&self, grant: &Grant, request: &ApiRequest) -> Value {
        match self.perform(grant, request).await {
            Ok(data) => json!({"ok":true,"data":data}),
            Err(error) => json!({"ok":false,"error":error}),
        }
    }

    /// A grant that covers `need`, minting through the browser session only when required.
    async fn grant(&self, need: Need) -> Result<Grant, Failure> {
        let mut current = self.grant.lock().await;
        if let Some(grant) = current.as_ref()
            && grant.covers(need)
        {
            return Ok(grant.clone());
        }
        let scope = match &self.hidden {
            Some((browser, gate)) => Some(HiddenScope::acquire(browser, gate).await),
            None => None,
        };
        let started = Instant::now();
        let result = async {
            loop {
                let mut grant = parse_grant((self.mint)().await?)?;
                grant.generation = self.next_generation.fetch_add(1, Ordering::Relaxed);
                let fresh = grant.covers(need);
                if self.log {
                    let expirations = [&grant.spaces, &grant.search, &grant.csa]
                        .map(|entry| entry.as_ref().map(|value| value.expires_at));
                    eprintln!("{}", lease_diagnostic(expirations, now(), fresh));
                }
                if let Some(previous) = current.as_ref()
                    && previous.profile["id"] != grant.profile["id"]
                {
                    // A different identity invalidates everything derived from the old one.
                    *self.skype.lock().await = None;
                }
                *current = Some(grant.clone());
                // A just-started browser may hold a token about to expire; Teams renews it
                // shortly after loading, so wait briefly for a fresher one.
                if fresh || started.elapsed() >= FRESHNESS_WAIT {
                    return Ok(grant);
                }
                sleep(Duration::from_secs(2)).await;
            }
        }
        .await;
        if let Some(scope) = scope {
            scope.release().await;
        }
        result
    }

    async fn invalidate_if(&self, generation: u64) {
        let mut current = self.grant.lock().await;
        if current
            .as_ref()
            .is_some_and(|grant| grant.generation == generation)
        {
            *current = None;
            *self.skype.lock().await = None;
        }
    }

    async fn invalidate_skype_if(&self, generation: u64) {
        let mut current = self.skype.lock().await;
        if current
            .as_ref()
            .is_some_and(|skype| skype.generation == generation)
        {
            *current = None;
        }
    }

    async fn perform(&self, grant: &Grant, request: &ApiRequest) -> Result<Value, Failure> {
        match self.send(grant, request).await {
            Err(error) if error.code == "AUTH_EXPIRED" => {
                // Teams rejected a leased token early; mint a new lease once and retry.
                self.invalidate_if(grant.generation).await;
                let renewed = self.grant(need(request)).await?;
                self.send(&renewed, request).await
            }
            result => result,
        }
    }

    pub async fn download(
        &self,
        kind: DownloadKind,
        raw_url: &str,
    ) -> Result<DownloadedFile, Failure> {
        let url = validate_download_url(kind, raw_url, &self.endpoints, self.https_only)?;
        let grant = self.grant(Need::Spaces).await?;
        let (bytes, content_type) = match self.attempt_download(&grant, kind, &url).await {
            Err(error) if error.code == "AUTH_EXPIRED" && kind == DownloadKind::Ams => {
                self.invalidate_if(grant.generation).await;
                let renewed = self.grant(Need::Spaces).await?;
                self.attempt_download(&renewed, kind, &url).await?
            }
            result => result?,
        };
        Ok(DownloadedFile {
            bytes,
            content_type,
            profile: grant.profile,
        })
    }

    async fn attempt_download(
        &self,
        grant: &Grant,
        kind: DownloadKind,
        url: &Url,
    ) -> Result<(Vec<u8>, Option<String>), Failure> {
        let skype = match kind {
            DownloadKind::Ams => Some(self.skype(grant).await?),
            DownloadKind::SharePoint => None,
        };
        match self.fetch_download(url.clone(), skype.as_ref()).await {
            Err(error) if error.code == "AUTH_EXPIRED" && kind == DownloadKind::Ams => {
                if let Some(used) = skype.as_ref() {
                    self.invalidate_skype_if(used.generation).await;
                }
                let renewed = self.skype(grant).await?;
                self.fetch_download(url.clone(), Some(&renewed)).await
            }
            result => result,
        }
    }

    async fn fetch_download(
        &self,
        url: Url,
        skype: Option<&Skype>,
    ) -> Result<(Vec<u8>, Option<String>), Failure> {
        let mut builder = self.http.get(url).timeout(Duration::from_secs(30));
        if let Some(skype) = skype {
            builder = builder.header(
                "Authorization",
                format!("skype_token {}", skype.secret.token),
            );
        }
        let response = builder.send().await.map_err(|_| {
            failure(
                "NETWORK_ERROR",
                "Teams file download failed or timed out. Check the connection, then retry.",
            )
        })?;
        let status = response.status();
        if !status.is_success() {
            return Err(status_failure(status));
        }
        let content_type = response
            .headers()
            .get("content-type")
            .and_then(|value| value.to_str().ok())
            .map(ToOwned::to_owned);
        let bytes = read_limited(response, MAX_DOWNLOAD_BYTES).await?;
        Ok((bytes, content_type))
    }

    async fn send(&self, grant: &Grant, request: &ApiRequest) -> Result<Value, Failure> {
        let needs_skype = matches!(request.service.as_str(), "chat" | "csa" | "profile");
        let bearer = match request.service.as_str() {
            "substrate" => grant.search.as_ref(),
            "csa" => grant.csa.as_ref(),
            "graph" => grant.graph.as_ref(),
            "presence" => grant.presence.as_ref(),
            _ => grant.spaces.as_ref(),
        };
        let bearer = bearer.filter(|secret| secret.expires_at > now()).ok_or_else(|| {
            match request.service.as_str() {
                "graph" => failure(
                    "FEATURE_UNAVAILABLE",
                    "Microsoft Graph file access is unavailable in the current Teams session.",
                ),
                "presence" => failure(
                    "FEATURE_UNAVAILABLE",
                    "Teams presence access is unavailable in the current Teams session.",
                ),
                _ => failure(
                    "AUTH_REQUIRED",
                    "The Teams session has no valid access token for this operation. Open Teams and retry.",
                ),
            }
        })?;
        let skype = if needs_skype {
            Some(self.skype(grant).await?)
        } else {
            None
        };
        let regions = skype
            .as_ref()
            .map_or(Value::Null, |skype| skype.regions.clone());
        let url = resolve(request, &regions, &self.endpoints)?;
        let method =
            Method::from_bytes(request.method.as_bytes()).map_err(|_| unsafe_endpoint())?;
        let mut body = request.body.clone();
        if request.service == "substrate"
            && request.method == "POST"
            && let Some(object) = body.as_mut().and_then(Value::as_object_mut)
        {
            object.insert("cvid".into(), json!(uuid::Uuid::new_v4().to_string()));
            object.insert("logicalId".into(), json!(uuid::Uuid::new_v4().to_string()));
            if request.path == "/searchservice/api/v2/query" {
                object.insert("timezone".into(), json!(self.timezone));
            }
        }
        if request.service == "chat"
            && matches!(request.method.as_str(), "POST" | "PUT")
            && request.path.starts_with("/v1/users/ME/drafts")
            && let Some(inner) = body
                .as_ref()
                .and_then(|b| b["innerThreadId"].as_str())
                .map(ToOwned::to_owned)
            && let Some(chat_base) = regions["chatServiceAfd"].as_str()
            && let Some(msg) = body
                .as_mut()
                .and_then(|b| b.get_mut("message"))
                .and_then(Value::as_object_mut)
            && !msg.contains_key("conversationLink")
        {
            msg.insert(
                "conversationLink".into(),
                json!(format!(
                    "{chat_base}/v1/users/ME/conversations/{}",
                    crate::operations::segment(&inner)
                )),
            );
        }
        let redeem_share = request.service == "graph" && request.path.starts_with("/v1.0/shares/");
        let headers = |skype: Option<&Skype>| {
            let mut headers = vec![("Authorization", format!("Bearer {}", bearer.token))];
            if redeem_share {
                headers.push(("Prefer", "redeemSharingLink".into()));
            }
            if let Some(skype) = skype {
                headers.push((
                    "Authentication",
                    format!("skypetoken={}", skype.secret.token),
                ));
            }
            headers
        };
        let result = self
            .fetch(
                method.clone(),
                url.clone(),
                &headers(skype.as_ref()),
                body.as_ref(),
            )
            .await;
        match result {
            Err(error) if error.code == "AUTH_EXPIRED" && needs_skype => {
                // The Skype token may have been revoked before its stated expiry.
                if let Some(used) = skype.as_ref() {
                    self.invalidate_skype_if(used.generation).await;
                }
                let renewed = self.skype(grant).await?;
                self.fetch(method, url, &headers(Some(&renewed)), body.as_ref())
                    .await
            }
            result => result,
        }
    }

    /// One Skype token per lease, renewed shortly before Teams says it expires.
    async fn skype(&self, grant: &Grant) -> Result<Skype, Failure> {
        let mut current = self.skype.lock().await;
        if let Some(skype) = current.as_ref()
            && skype.secret.expires_at > now() + 60
        {
            return Ok(skype.clone());
        }
        let spaces = grant
            .spaces
            .as_ref()
            .filter(|secret| secret.expires_at > now())
            .ok_or_else(|| {
                failure(
                    "AUTH_REQUIRED",
                    "The Teams session has no valid Skype Spaces access token. Open Teams and retry.",
                )
            })?;
        let url = Url::parse(&self.endpoints.authz).map_err(|_| unsafe_endpoint())?;
        let data = self
            .fetch(
                Method::POST,
                url,
                &[("Authorization", format!("Bearer {}", spaces.token))],
                Some(&json!({})),
            )
            .await?;
        let token = data["tokens"]["skypeToken"]
            .as_str()
            .filter(|token| !token.is_empty())
            .ok_or_else(|| {
                failure(
                    "AUTH_REQUIRED",
                    "Teams could not supply its chat session token.",
                )
            })?;
        let lifetime = data["tokens"]["expiresIn"]
            .as_u64()
            .filter(|seconds| *seconds > 0)
            .unwrap_or(900)
            .min(86_400);
        let skype = Skype {
            generation: self.next_generation.fetch_add(1, Ordering::Relaxed),
            secret: Secret {
                token: token.into(),
                expires_at: now() + lifetime,
            },
            regions: data["regionGtms"].clone(),
        };
        *current = Some(skype.clone());
        Ok(skype)
    }

    async fn fetch(
        &self,
        method: Method,
        url: Url,
        headers: &[(&str, String)],
        body: Option<&Value>,
    ) -> Result<Value, Failure> {
        let mut retried = false;
        loop {
            let mut builder = self
                .http
                .request(method.clone(), url.clone())
                .header("Accept", "application/json");
            for (name, value) in headers {
                builder = builder.header(*name, value);
            }
            if let Some(body) = body {
                builder = builder
                    .header("Content-Type", "application/json")
                    .body(body.to_string());
            }
            let response = match builder.send().await {
                Ok(response) => response,
                Err(_) if !retried => {
                    retried = true;
                    sleep(Duration::from_millis(400)).await;
                    continue;
                }
                Err(_) => {
                    return Err(failure(
                        "NETWORK_ERROR",
                        "Teams request failed or timed out. Check the connection, then retry.",
                    ));
                }
            };
            let status = response.status();
            if status.is_success() {
                let location = if method == Method::POST {
                    response
                        .headers()
                        .get("location")
                        .and_then(|value| value.to_str().ok())
                        .filter(|value| !value.is_empty())
                        .map(ToOwned::to_owned)
                } else {
                    None
                };
                let bytes = read_limited(response, MAX_RESPONSE).await?;
                let parsed = serde_json::from_slice::<Value>(&bytes)
                    .ok()
                    .filter(Value::is_object);
                let allow_ack = status == StatusCode::NO_CONTENT
                    || matches!(method, Method::PUT | Method::DELETE)
                    || (method == Method::POST && bytes.iter().all(u8::is_ascii_whitespace));
                let mut value = match parsed {
                    Some(object) => object,
                    None if allow_ack => json!({}),
                    None => {
                        return Err(failure(
                            "INVALID_RESPONSE",
                            "Teams returned an unsupported response.",
                        ));
                    }
                };
                if let Some(location) = location
                    && let Some(object) = value.as_object_mut()
                {
                    object.insert("_location".into(), json!(location));
                }
                return Ok(value);
            }
            if !retried && let Some(delay) = retry_delay(status, response.headers()) {
                retried = true;
                sleep(delay).await;
                continue;
            }
            if status == StatusCode::BAD_REQUEST && url.path() == "/search/api/v1/suggestions" {
                let body = read_limited(response, 16 * 1024).await.unwrap_or_default();
                let body = String::from_utf8_lossy(&body);
                if body.contains("No providers were enabled") && body.contains("GuestAccess: True")
                {
                    return Err(failure(
                        "FEATURE_UNAVAILABLE",
                        "Teams people search is unavailable for this guest account. Use a known person ID or search in the Teams interface.",
                    ));
                }
            }
            return Err(status_failure(status));
        }
    }
}

fn need(request: &ApiRequest) -> Need {
    match request.service.as_str() {
        "substrate" => Need::Search,
        "csa" => Need::Channels,
        "graph" => Need::Graph,
        "presence" => Need::Presence,
        _ => Need::Spaces,
    }
}

fn parse_grant(value: Value) -> Result<Grant, Failure> {
    if value["ok"] != true {
        let error = &value["error"];
        return Err(failure(
            error["code"].as_str().unwrap_or("SESSION_UNAVAILABLE"),
            error["message"]
                .as_str()
                .unwrap_or("Teams session data is unavailable. Finish loading or signing in to Teams, then retry."),
        ));
    }
    let secret = |name: &str| {
        let entry = &value["lease"][name];
        Some(Secret {
            token: entry["token"]
                .as_str()
                .filter(|token| !token.is_empty())?
                .to_owned(),
            expires_at: entry["expiresAt"].as_u64()?,
        })
    };
    if !value["profile"]["id"].is_string() {
        return Err(failure(
            "INVALID_RESPONSE",
            "Teams returned an unsupported session response.",
        ));
    }
    Ok(Grant {
        generation: 0,
        profile: value["profile"].clone(),
        spaces: secret("spaces"),
        search: secret("search"),
        csa: secret("csa"),
        graph: secret("graph"),
        presence: secret("presence"),
    })
}

fn is_safe_segment(value: &str) -> bool {
    !value.is_empty() && !value.contains(['/', '?', '#', '\\']) && !matches!(value, "." | "..")
}

fn is_uuid(value: &str) -> bool {
    value.len() == 36
        && value.char_indices().all(|(index, c)| {
            if [8, 13, 18, 23].contains(&index) {
                c == '-'
            } else {
                c.is_ascii_hexdigit()
            }
        })
}

fn is_all_files_path(path: &str) -> bool {
    let Some(inner) = path
        .strip_prefix("/AllFiles/api/users('OID")
        .and_then(|rest| rest.strip_suffix("')/AllShared"))
    else {
        return false;
    };
    let Some(after_colon) = inner
        .strip_prefix(':')
        .or_else(|| inner.strip_prefix("%3A"))
    else {
        return false;
    };
    let Some((oid, tid)) = after_colon
        .split_once('@')
        .or_else(|| after_colon.split_once("%40"))
    else {
        return false;
    };
    is_uuid(oid) && is_uuid(tid)
}

fn is_graph_path(path: &str, parts: &[&str]) -> bool {
    if let Some(rest) = path.strip_prefix("/v1.0/shares/u!") {
        let token = rest
            .strip_suffix("/driveItem/thumbnails")
            .or_else(|| rest.strip_suffix("/driveItem"));
        return token.is_some_and(|encoded| {
            !encoded.is_empty()
                && encoded
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
        });
    }
    matches!(
        parts,
        ["v1.0", "drives", drive, "items", item]
            | ["v1.0", "drives", drive, "items", item, "thumbnails"]
            if is_safe_segment(drive) && is_safe_segment(item)
    )
}

fn exact_query(query: &[(String, String)], key: &str, value: &str) -> bool {
    query.len() == 1 && query[0].0 == key && query[0].1 == value
}

fn is_ams_host(host: &str) -> bool {
    let Some(prefix) = host
        .strip_suffix(".asm.skype.com")
        .or_else(|| host.strip_suffix(".asyncgw.teams.microsoft.com"))
    else {
        return false;
    };
    !prefix.is_empty()
        && prefix
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

fn is_ams_path(path: &str) -> bool {
    let parts: Vec<&str> = path.strip_prefix('/').unwrap_or("").split('/').collect();
    let (obj, view) = match parts.as_slice() {
        ["v1", "objects", obj, "views", view] => (*obj, *view),
        ["v1", tenant, "objects", obj, "views", view] if is_uuid(tenant) => (*obj, *view),
        _ => return false,
    };
    !obj.is_empty()
        && obj
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
        && !view.is_empty()
        && view.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

fn is_sharepoint_host(host: &str) -> bool {
    if let Some(prefix) = host.strip_suffix("-mediap.svc.ms") {
        return !prefix.is_empty()
            && prefix
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-');
    }
    for suffix in [
        ".sharepoint.com",
        ".sharepoint.us",
        ".sharepoint.de",
        ".sharepoint.cn",
        ".sharepoint-mil.us",
    ] {
        if let Some(prefix) = host.strip_suffix(suffix) {
            return !prefix.is_empty()
                && prefix
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-');
        }
    }
    false
}

pub(crate) fn validate_download_url(
    kind: DownloadKind,
    raw_url: &str,
    endpoints: &Endpoints,
    https_only: bool,
) -> Result<Url, Failure> {
    let url = Url::parse(raw_url).map_err(|_| unsafe_endpoint())?;
    if !url.username().is_empty() || url.password().is_some() || url.fragment().is_some() {
        return Err(unsafe_endpoint());
    }
    let test_origin = !https_only
        && endpoints
            .trusted_origins
            .contains(&url.origin().ascii_serialization());
    if !test_origin {
        if url.scheme() != "https" || url.port().is_some() {
            return Err(unsafe_endpoint());
        }
        let host = url.host_str().unwrap_or("");
        match kind {
            DownloadKind::Ams => {
                if !is_ams_host(host) || !is_ams_path(url.path()) {
                    return Err(unsafe_endpoint());
                }
            }
            DownloadKind::SharePoint => {
                if !is_sharepoint_host(host) {
                    return Err(unsafe_endpoint());
                }
            }
        }
    } else if kind == DownloadKind::Ams && !is_ams_path(url.path()) {
        return Err(unsafe_endpoint());
    }
    Ok(url)
}

/// Builds the exact request URL after checking the service, method, path and region root.
pub(crate) fn resolve(
    request: &ApiRequest,
    regions: &Value,
    endpoints: &Endpoints,
) -> Result<Url, Failure> {
    let parts: Vec<&str> = request
        .path
        .strip_prefix('/')
        .unwrap_or("")
        .split('/')
        .collect();
    let (base, root, fixed_origin): (String, fn(&str) -> bool, bool) =
        match request.service.as_str() {
            "substrate" => {
                let allowed = match request.method.as_str() {
                    "POST" => matches!(
                        request.path.as_str(),
                        "/searchservice/api/v2/query" | "/search/api/v1/suggestions"
                    ),
                    "GET" => is_all_files_path(&request.path),
                    _ => false,
                };
                if !allowed {
                    return Err(unsafe_endpoint());
                }
                (endpoints.substrate.clone(), |_| true, true)
            }
            "chat" => {
                let allowed = match (request.method.as_str(), parts.as_slice()) {
                    ("POST", ["v1", "threads"]) => true,
                    ("GET" | "POST", ["v1", "users", "ME", "drafts"]) => true,
                    ("PUT" | "DELETE", ["v1", "users", "ME", "drafts", id]) => is_safe_segment(id),
                    ("GET", ["v1", "users", "ME", "conversations"]) => true,
                    ("GET", ["v1", "users", "ME", "conversations", id]) => is_safe_segment(id),
                    ("GET" | "POST", ["v1", "users", "ME", "conversations", id, "messages"]) => {
                        is_safe_segment(id)
                    }
                    (
                        "GET" | "PUT" | "DELETE",
                        [
                            "v1",
                            "users",
                            "ME",
                            "conversations",
                            id,
                            "messages",
                            message,
                        ],
                    ) => is_safe_segment(id) && is_safe_segment(message),
                    (
                        "PUT" | "DELETE",
                        [
                            "v1",
                            "users",
                            "ME",
                            "conversations",
                            id,
                            "messages",
                            message,
                            "properties",
                        ],
                    ) => {
                        is_safe_segment(id)
                            && is_safe_segment(message)
                            && exact_query(&request.query, "name", "emotions")
                    }
                    ("PUT", ["v1", "users", "ME", "conversations", id, "properties"]) => {
                        is_safe_segment(id)
                            && exact_query(&request.query, "name", "consumptionhorizon")
                    }
                    (
                        "PUT",
                        [
                            "v1",
                            "users",
                            "ME",
                            "conversations",
                            id,
                            "rcmetadata",
                            root_id,
                        ],
                    ) => is_safe_segment(id) && is_safe_segment(root_id),
                    _ => false,
                };
                if !allowed {
                    return Err(unsafe_endpoint());
                }
                (
                    region(regions, "chatServiceAfd")?,
                    |path| root_matches(path, "/api/chatsvc/", false),
                    false,
                )
            }
            "csa" => {
                let allowed = request.method == "GET"
                    && matches!(
                        parts.as_slice(),
                        ["api", "v3", "teams", "users", "me"]
                            | ["api", "v1", "teams", "users", "me", "conversationFolders"]
                    );
                if !allowed {
                    return Err(unsafe_endpoint());
                }
                (
                    region(regions, "chatSvcAggAfd")?,
                    |path| root_matches(path, "/api/csa/", false),
                    false,
                )
            }
            "profile" => {
                if request.method != "POST" || request.path != "/beta/users/fetchShortProfile" {
                    return Err(unsafe_endpoint());
                }
                (
                    region(regions, "middleTier")?,
                    |path| {
                        root_matches(path, "/api/mt/part/", true)
                            || root_matches(path, "/api/mt/", true)
                    },
                    false,
                )
            }
            "graph" => {
                if request.method != "GET" || !is_graph_path(&request.path, &parts) {
                    return Err(unsafe_endpoint());
                }
                (endpoints.graph.clone(), |_| true, true)
            }
            "presence" => {
                if request.method != "GET" || request.path != "/v1/me/presence" {
                    return Err(unsafe_endpoint());
                }
                (endpoints.presence.clone(), |_| true, true)
            }
            _ => return Err(unsafe_endpoint()),
        };
    let root_url = Url::parse(&base).map_err(|_| unsafe_endpoint())?;
    let origin = root_url.origin().ascii_serialization();
    let trusted = if fixed_origin {
        true
    } else {
        endpoints.trusted_origins.contains(&origin)
            && root_url.username().is_empty()
            && root_url.password().is_none()
            && root_url.query().is_none()
            && root_url.fragment().is_none()
            && root(root_url.path())
    };
    if !trusted {
        return Err(unsafe_endpoint());
    }
    let joined = format!("{base}{}", request.path);
    let mut url = Url::parse(&joined).map_err(|_| unsafe_endpoint())?;
    if url.as_str() != joined {
        return Err(unsafe_endpoint());
    }
    if !request.query.is_empty() {
        url.query_pairs_mut().extend_pairs(&request.query);
    }
    Ok(url)
}

/// `/api/chatsvc/emea`-style roots: a fixed prefix plus one lower-case region label,
/// optionally followed by `-<digits>`.
fn root_matches(path: &str, prefix: &str, numbered: bool) -> bool {
    let Some(label) = path.strip_prefix(prefix) else {
        return false;
    };
    let (name, number) = match label.split_once('-') {
        Some((name, number)) if numbered => (name, Some(number)),
        Some(_) => return false,
        None => (label, None),
    };
    !name.is_empty()
        && name.bytes().all(|byte| byte.is_ascii_lowercase())
        && number.is_none_or(|number| {
            !number.is_empty() && number.bytes().all(|byte| byte.is_ascii_digit())
        })
}

fn region(regions: &Value, key: &str) -> Result<String, Failure> {
    regions[key].as_str().map(String::from).ok_or_else(|| {
        failure(
            "REGION_UNAVAILABLE",
            "Teams region discovery is unavailable. Retry shortly.",
        )
    })
}

async fn read_limited(mut response: reqwest::Response, limit: usize) -> Result<Vec<u8>, Failure> {
    let mut bytes = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|_| failure("NETWORK_ERROR", "Teams response was interrupted. Retry."))?
    {
        if bytes.len() + chunk.len() > limit {
            return Err(failure(
                "RESPONSE_TOO_LARGE",
                "Teams response exceeds the size limit. Use a smaller page.",
            ));
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

fn retry_delay(status: StatusCode, headers: &HeaderMap) -> Option<Duration> {
    if status.is_server_error() {
        return Some(Duration::from_millis(400));
    }
    if status != StatusCode::TOO_MANY_REQUESTS {
        return None;
    }
    let Some(value) = headers
        .get("Retry-After")
        .and_then(|value| value.to_str().ok())
    else {
        return Some(Duration::from_secs(1));
    };
    let seconds: u64 = value.trim().parse().ok()?;
    (seconds <= 5).then(|| Duration::from_secs(seconds))
}

fn status_failure(status: StatusCode) -> Failure {
    let code = match status.as_u16() {
        401 => "AUTH_EXPIRED",
        403 => "ACCESS_DENIED",
        404 => "NOT_FOUND",
        429 => "RATE_LIMITED",
        _ => "API_ERROR",
    };
    let hint = if status == StatusCode::UNAUTHORIZED {
        "The Teams session must be renewed."
    } else if status == StatusCode::NOT_FOUND {
        "The requested resource was not found."
    } else {
        "Retry later or check access in Teams."
    };
    failure(
        code,
        &format!("Teams returned HTTP {}. {hint}", status.as_u16()),
    )
}

fn unsafe_endpoint() -> Failure {
    failure("UNSAFE_ENDPOINT", "Unsupported Teams endpoint.")
}

fn failure(code: &str, message: &str) -> Failure {
    Failure::new(code, message)
}

fn lease_diagnostic(expirations: [Option<u64>; 3], observed_at: u64, fresh: bool) -> String {
    let [spaces, search, channels] = expirations
        .map(|expiry| expiry.map_or(-1, |at| (i128::from(at) - i128::from(observed_at)) / 60));
    format!(
        "teams-mcp: lease minted spacesMin={spaces} searchMin={search} channelsMin={channels} fresh={fresh}"
    )
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |time| time.as_secs())
}

/// The IANA time zone name used by Teams search, from the OS when available.
fn local_timezone() -> String {
    std::fs::read_link("/etc/localtime")
        .ok()
        .and_then(|path| {
            let path = path.to_string_lossy().into_owned();
            path.split_once("zoneinfo/")
                .map(|(_, zone)| zone.to_owned())
        })
        .filter(|zone| {
            !zone.is_empty()
                && zone
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || "/_+-".contains(c))
        })
        .unwrap_or_else(|| "UTC".into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{
        Mutex as StdMutex,
        atomic::{AtomicUsize, Ordering},
    };
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::TcpListener,
    };

    type Handler = Arc<dyn Fn(&str, &str, &str) -> (u16, String, String) + Send + Sync>;
    type Data = Arc<dyn Fn(&str) -> (u16, String, String) + Send + Sync>;

    /// Minimal HTTP/1.1 peer: records `METHOD path` plus headers and answers via `handler`.
    async fn server(handler: Handler) -> (String, Arc<StdMutex<Vec<String>>>) {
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
                    let mut buffer = Vec::new();
                    loop {
                        let mut chunk = [0u8; 8192];
                        let Ok(read) = socket.read(&mut chunk).await else {
                            return;
                        };
                        if read == 0 {
                            return;
                        }
                        buffer.extend_from_slice(&chunk[..read]);
                        while let Some(end) = buffer.windows(4).position(|w| w == b"\r\n\r\n") {
                            let head = String::from_utf8_lossy(&buffer[..end]).into_owned();
                            let length = head
                                .lines()
                                .find_map(|line| {
                                    line.to_ascii_lowercase()
                                        .strip_prefix("content-length:")
                                        .map(|v| v.trim().parse::<usize>().unwrap_or(0))
                                })
                                .unwrap_or(0);
                            if buffer.len() < end + 4 + length {
                                break;
                            }
                            buffer.drain(..end + 4 + length);
                            let line = head.lines().next().unwrap_or("").to_owned();
                            let mut parts = line.split(' ');
                            let (method, target) =
                                (parts.next().unwrap_or(""), parts.next().unwrap_or(""));
                            seen.lock()
                                .unwrap()
                                .push(format!("{method} {target}\n{head}"));
                            let (status, headers, body) = handler(method, target, &head);
                            let reply = format!(
                                "HTTP/1.1 {status} X\r\ncontent-length: {}\r\n{headers}\r\n{body}",
                                body.len()
                            );
                            if socket.write_all(reply.as_bytes()).await.is_err() {
                                return;
                            }
                        }
                    }
                });
            }
        });
        (origin, log)
    }

    fn lease_with(origin: &str, grants: Vec<Value>, mints: Arc<AtomicUsize>) -> Lease {
        let grants = Arc::new(StdMutex::new(grants));
        let mint: Mint = Arc::new(move || {
            let (grants, mints) = (grants.clone(), mints.clone());
            Box::pin(async move {
                mints.fetch_add(1, Ordering::SeqCst);
                let mut grants = grants.lock().unwrap();
                Ok(if grants.len() > 1 {
                    grants.remove(0)
                } else {
                    grants[0].clone()
                })
            })
        });
        let endpoints = Endpoints {
            authz: format!("{origin}/v1.0/authz"),
            substrate: origin.to_owned(),
            graph: origin.to_owned(),
            presence: origin.to_owned(),
            trusted_origins: vec![origin.to_owned()],
        };
        Lease::with(mint, endpoints, false).unwrap()
    }

    fn grant(seconds: u64) -> Value {
        let expires = now() + seconds;
        json!({"ok":true,"profile":{"id":"user-one","tenantId":"tenant-one"},"lease":{
            "spaces":{"token":"spaces-secret","expiresAt":expires},
            "search":{"token":"search-secret","expiresAt":expires},
            "csa":{"token":"csa-secret","expiresAt":expires}}})
    }

    fn chat(path: &str) -> Value {
        json!({"action":"request","request":{"service":"chat","path":path,"method":"GET","query":[["pageSize","5"]],"body":null}})
    }

    fn teams_handler(origin: String, data: Data) -> Handler {
        Arc::new(move |method, target, head| {
            if target == "/v1.0/authz" {
                assert_eq!(method, "POST");
                assert!(head.contains("Bearer spaces-secret"));
                let body = json!({"tokens":{"skypeToken":"skype-secret","expiresIn":3600},"regionGtms":{"chatServiceAfd":format!("{origin}/api/chatsvc/amer"),"chatSvcAggAfd":format!("{origin}/api/csa/amer"),"middleTier":format!("{origin}/api/mt/part/amer-02")}});
                return (200, String::new(), body.to_string());
            }
            data(target)
        })
    }

    #[tokio::test]
    async fn one_mint_and_one_skype_exchange_serve_many_calls_without_exposing_tokens() {
        let origin_slot = Arc::new(StdMutex::new(String::new()));
        let slot = origin_slot.clone();
        let handler: Handler = Arc::new(move |method, target, head| {
            let origin = slot.lock().unwrap().clone();
            teams_handler(
                origin,
                Arc::new(|_| (200, String::new(), json!({"conversations":[]}).to_string())),
            )(method, target, head)
        });
        let (origin, log) = server(handler).await;
        *origin_slot.lock().unwrap() = origin.clone();
        let mints = Arc::new(AtomicUsize::new(0));
        let lease = lease_with(&origin, vec![grant(3600)], mints.clone());
        for _ in 0..3 {
            let result = lease
                .evaluate(chat("/v1/users/ME/conversations"))
                .await
                .unwrap();
            assert_eq!(result["ok"], true, "{result}");
            assert!(!result.to_string().contains("secret"));
        }
        let status = lease.evaluate(json!({"action":"status"})).await.unwrap();
        assert_eq!(
            status["capabilities"],
            json!({"search":true,"chat":true,"channels":true,"files":false,"presence":false})
        );
        assert_eq!(mints.load(Ordering::SeqCst), 1);
        let log = log.lock().unwrap();
        assert_eq!(
            log.iter()
                .filter(|entry| entry.starts_with("POST /v1.0/authz"))
                .count(),
            1
        );
        let data: Vec<_> = log
            .iter()
            .filter(|entry| {
                entry.starts_with("GET /api/chatsvc/amer/v1/users/ME/conversations?pageSize=5")
            })
            .collect();
        assert_eq!(data.len(), 3);
        assert!(
            data.iter()
                .all(|entry| entry.contains("skypetoken=skype-secret")
                    && entry.contains("Bearer spaces-secret"))
        );
    }

    #[tokio::test]
    async fn tokens_near_expiry_are_reminted_and_rejected_skype_tokens_renewed_once() {
        let origin_slot = Arc::new(StdMutex::new(String::new()));
        let rejected = Arc::new(AtomicUsize::new(0));
        let (slot, reject) = (origin_slot.clone(), rejected.clone());
        let handler: Handler = Arc::new(move |method, target, head| {
            let origin = slot.lock().unwrap().clone();
            let reject = reject.clone();
            teams_handler(
                origin,
                Arc::new(move |_| {
                    if reject.fetch_add(1, Ordering::SeqCst) == 0 {
                        (401, String::new(), "secret-body".into())
                    } else {
                        (200, String::new(), "{}".into())
                    }
                }),
            )(method, target, head)
        });
        let (origin, log) = server(handler).await;
        *origin_slot.lock().unwrap() = origin.clone();
        let mints = Arc::new(AtomicUsize::new(0));
        // The first grant expires inside the safety margin, so the call mints again.
        let lease = lease_with(&origin, vec![grant(60), grant(3600)], mints.clone());
        let result = lease
            .evaluate(chat("/v1/users/ME/conversations"))
            .await
            .unwrap();
        assert_eq!(result["ok"], true, "{result}");
        assert_eq!(mints.load(Ordering::SeqCst), 2);
        assert_eq!(
            log.lock()
                .unwrap()
                .iter()
                .filter(|entry| entry.starts_with("POST /v1.0/authz"))
                .count(),
            2
        );
    }

    #[tokio::test]
    async fn transient_failures_retry_once_and_redirects_or_large_bodies_fail_closed() {
        let calls = Arc::new(AtomicUsize::new(0));
        let counter = calls.clone();
        let handler: Handler = Arc::new(move |_, target, _| {
            let n = counter.fetch_add(1, Ordering::SeqCst);
            match target {
                "/searchservice/api/v2/query" if n == 0 => {
                    (429, "retry-after: 0\r\n".into(), String::new())
                }
                "/searchservice/api/v2/query" => {
                    (200, String::new(), json!({"EntitySets":[]}).to_string())
                }
                "/search/api/v1/suggestions" => (
                    302,
                    "location: https://attacker.test/\r\n".into(),
                    String::new(),
                ),
                _ => (500, String::new(), String::new()),
            }
        });
        let (origin, log) = server(handler).await;
        let lease = lease_with(&origin, vec![grant(3600)], Arc::new(AtomicUsize::new(0)));
        let search = |path: &str| json!({"action":"request","request":{"service":"substrate","path":path,"method":"POST","query":[],"body":{"entityRequests":[]}}});
        let ok = lease
            .evaluate(search("/searchservice/api/v2/query"))
            .await
            .unwrap();
        assert_eq!(ok["ok"], true, "{ok}");
        let redirected = lease
            .evaluate(search("/search/api/v1/suggestions"))
            .await
            .unwrap();
        assert_eq!(redirected["error"]["code"], "API_ERROR");
        assert!(
            log.lock()
                .unwrap()
                .iter()
                .all(|entry| !entry.contains("attacker"))
        );
        let entries = log.lock().unwrap().clone();
        assert!(entries[1].contains("\"cvid\"") || entries[1].contains("POST /searchservice"));
    }

    #[tokio::test]
    async fn oversized_and_server_error_responses_return_sanitized_errors() {
        let handler: Handler = Arc::new(move |_, target, _| match target {
            "/searchservice/api/v2/query" => (
                200,
                String::new(),
                format!("{{\"x\":\"{}\"}}", "a".repeat(MAX_RESPONSE)),
            ),
            _ => (500, String::new(), "upstream-secret".into()),
        });
        let (origin, log) = server(handler).await;
        let lease = lease_with(&origin, vec![grant(3600)], Arc::new(AtomicUsize::new(0)));
        let request = |path: &str| json!({"action":"request","request":{"service":"substrate","path":path,"method":"POST","query":[],"body":{}}});
        let large = lease
            .evaluate(request("/searchservice/api/v2/query"))
            .await
            .unwrap();
        assert_eq!(large["error"]["code"], "RESPONSE_TOO_LARGE");
        let failed = lease
            .evaluate(request("/search/api/v1/suggestions"))
            .await
            .unwrap();
        assert_eq!(failed["error"]["code"], "API_ERROR");
        assert!(!failed.to_string().contains("upstream-secret"));
        assert_eq!(
            log.lock()
                .unwrap()
                .iter()
                .filter(|entry| entry.starts_with("POST /search/api/v1/suggestions"))
                .count(),
            2
        );
    }

    #[test]
    fn endpoint_url_parser_requires_ascii_hostnames() {
        assert!(Url::parse("https://example.test").is_ok());
        assert!(Url::parse("https://café.example").is_err());
    }

    #[test]
    fn requests_resolve_only_to_allowlisted_paths_under_trusted_region_roots() {
        let endpoints = Endpoints::default();
        let regions = json!({"chatServiceAfd":"https://teams.microsoft.com/api/chatsvc/emea","chatSvcAggAfd":"https://teams.cloud.microsoft/api/csa/emea","middleTier":"https://teams.microsoft.com/api/mt/part/emea-02"});
        let request = |service: &str, path: &str, method: &str| ApiRequest {
            service: service.into(),
            path: path.into(),
            method: method.into(),
            query: vec![("pageSize".into(), "5".into())],
            body: None,
        };
        let url = resolve(
            &request("chat", "/v1/users/ME/conversations/19%3Aa/messages", "GET"),
            &regions,
            &endpoints,
        )
        .unwrap();
        assert_eq!(
            url.as_str(),
            "https://teams.microsoft.com/api/chatsvc/emea/v1/users/ME/conversations/19%3Aa/messages?pageSize=5"
        );
        assert!(
            resolve(
                &request("csa", "/api/v1/teams/users/me/conversationFolders", "GET"),
                &regions,
                &endpoints
            )
            .is_ok()
        );
        assert!(
            resolve(
                &request("profile", "/beta/users/fetchShortProfile", "POST"),
                &regions,
                &endpoints
            )
            .is_ok()
        );
        assert_eq!(
            resolve(
                &request("substrate", "/searchservice/api/v2/query", "POST"),
                &regions,
                &endpoints
            )
            .unwrap()
            .host_str(),
            Some("substrate.office.com")
        );
        for (service, path, method) in [
            ("chat", "/v1/users/ME/conversations/a/messages/b/c", "GET"),
            ("chat", "/v1/users/ME/conversations/..", "GET"),
            ("chat", "/v1/users/ME/conversations", "POST"),
            ("chat", "/v1/users/other/conversations", "GET"),
            ("chat", "/v1/threads/19%3Aa/consumptionhorizons", "GET"),
            ("csa", "/api/v1/teams/users/me/other", "GET"),
            ("substrate", "/other", "POST"),
            ("unknown", "/", "GET"),
        ] {
            assert_eq!(
                resolve(&request(service, path, method), &regions, &endpoints)
                    .unwrap_err()
                    .code,
                "UNSAFE_ENDPOINT",
                "{service} {path}"
            );
        }
        for root in [
            "https://attacker.test/api/chatsvc/emea",
            "https://teams.microsoft.com/api/other/emea",
            "https://teams.microsoft.com/api/chatsvc/emea?x=1",
            "https://user@teams.microsoft.com/api/chatsvc/emea",
            "http://teams.microsoft.com/api/chatsvc/emea",
        ] {
            let regions = json!({"chatServiceAfd":root});
            assert_eq!(
                resolve(
                    &request("chat", "/v1/users/ME/conversations", "GET"),
                    &regions,
                    &endpoints
                )
                .unwrap_err()
                .code,
                "UNSAFE_ENDPOINT",
                "{root}"
            );
        }
    }

    #[test]
    fn lease_diagnostic_reports_only_expiry_minutes_and_freshness() {
        assert_eq!(
            lease_diagnostic([Some(1_125), Some(879), None], 1_000, false),
            "teams-mcp: lease minted spacesMin=2 searchMin=-2 channelsMin=-1 fresh=false"
        );
    }

    #[tokio::test]
    async fn concurrent_batch_401_renews_skype_and_grant_only_once() {
        // 1) Skype token rejected simultaneously by 4 batch requests: only one extra authz call.
        let origin_slot = Arc::new(StdMutex::new(String::new()));
        let authz_calls = Arc::new(AtomicUsize::new(0));
        let (slot, authz) = (origin_slot.clone(), authz_calls.clone());
        let handler: Handler = Arc::new(move |method, target, head| {
            let origin = slot.lock().unwrap().clone();
            if target == "/v1.0/authz" {
                assert_eq!(method, "POST");
                let n = authz.fetch_add(1, Ordering::SeqCst) + 1;
                let body = json!({"tokens":{"skypeToken":format!("skype-{n}"),"expiresIn":3600},
                    "regionGtms":{"chatServiceAfd":format!("{origin}/api/chatsvc/amer")}});
                return (200, String::new(), body.to_string());
            }
            if head.contains("skypetoken=skype-1") {
                (401, String::new(), String::new())
            } else {
                (200, String::new(), json!({"messages":[]}).to_string())
            }
        });
        let (origin, _) = server(handler).await;
        *origin_slot.lock().unwrap() = origin.clone();
        let mints = Arc::new(AtomicUsize::new(0));
        let lease = lease_with(&origin, vec![grant(3600)], mints.clone());
        let batch = json!({"action":"batch","requests":[
            {"service":"chat","path":"/v1/users/ME/conversations/a/messages","method":"GET","query":[],"body":null},
            {"service":"chat","path":"/v1/users/ME/conversations/b/messages","method":"GET","query":[],"body":null},
            {"service":"chat","path":"/v1/users/ME/conversations/c/messages","method":"GET","query":[],"body":null},
            {"service":"chat","path":"/v1/users/ME/conversations/d/messages","method":"GET","query":[],"body":null}
        ]});
        let result = lease.evaluate(batch).await.unwrap();
        assert_eq!(result["ok"], true, "{result}");
        assert!(
            result["data"]
                .as_array()
                .unwrap()
                .iter()
                .all(|item| item["ok"] == true)
        );
        assert_eq!(authz_calls.load(Ordering::SeqCst), 2);
        assert_eq!(mints.load(Ordering::SeqCst), 1);

        // 2) Substrate bearer rejected simultaneously by 4 batch requests: only one re-mint.
        let handler: Handler = Arc::new(move |_, _, head| {
            if head.contains("Bearer old-search") {
                (401, String::new(), String::new())
            } else {
                (200, String::new(), json!({"EntitySets":[]}).to_string())
            }
        });
        let (origin, _) = server(handler).await;
        let expires = now() + 3600;
        let old = json!({"ok":true,"profile":{"id":"user-one","tenantId":"tenant-one"},"lease":{
            "spaces":{"token":"spaces-secret","expiresAt":expires},
            "search":{"token":"old-search","expiresAt":expires}}});
        let fresh = json!({"ok":true,"profile":{"id":"user-one","tenantId":"tenant-one"},"lease":{
            "spaces":{"token":"spaces-secret","expiresAt":expires},
            "search":{"token":"fresh-search","expiresAt":expires}}});
        let mints = Arc::new(AtomicUsize::new(0));
        let lease = lease_with(&origin, vec![old, fresh], mints.clone());
        let search_batch = json!({"action":"batch","requests":[
            {"service":"substrate","path":"/searchservice/api/v2/query","method":"POST","query":[],"body":{}},
            {"service":"substrate","path":"/searchservice/api/v2/query","method":"POST","query":[],"body":{}},
            {"service":"substrate","path":"/searchservice/api/v2/query","method":"POST","query":[],"body":{}},
            {"service":"substrate","path":"/searchservice/api/v2/query","method":"POST","query":[],"body":{}}
        ]});
        let result = lease.evaluate(search_batch).await.unwrap();
        assert_eq!(result["ok"], true, "{result}");
        assert!(
            result["data"]
                .as_array()
                .unwrap()
                .iter()
                .all(|item| item["ok"] == true)
        );
        assert_eq!(mints.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn secrets_never_appear_in_debug_output() {
        let secret = Secret {
            token: "bearer-value".into(),
            expires_at: 1,
        };
        assert!(!format!("{secret:?}").contains("bearer-value"));
    }

    #[tokio::test]
    async fn writes_drafts_graph_presence_and_404_not_found_work_over_lease() {
        let origin_slot = Arc::new(StdMutex::new(String::new()));
        let slot = origin_slot.clone();
        let handler: Handler = Arc::new(move |method, target, head| {
            let origin = slot.lock().unwrap().clone();
            if target == "/v1.0/authz" {
                let body = json!({
                    "tokens":{"skypeToken":"skype-secret","expiresIn":3600},
                    "regionGtms":{"chatServiceAfd":format!("{origin}/api/chatsvc/amer")}
                });
                return (200, String::new(), body.to_string());
            }
            if target.ends_with("/messages") && method == "POST" {
                return (
                    201,
                    "location: https://amer.ng.msg.teams.microsoft.com/v1/users/ME/conversations/48:notes/messages/1700000000123\r\n".into(),
                    json!({"OriginalArrivalTime":1700000000123u64}).to_string(),
                );
            }
            if method == "PUT" {
                return (200, String::new(), "null".into());
            }
            if method == "DELETE" {
                return (200, String::new(), "OK".into());
            }
            if target.ends_with("/drafts") && method == "GET" {
                return (404, String::new(), String::new());
            }
            if target.starts_with("/v1.0/shares/") {
                assert!(
                    head.to_ascii_lowercase()
                        .contains("prefer: redeemsharinglink")
                );
                assert!(head.contains("Bearer graph-secret"));
                assert!(!head.contains("skypetoken="));
                return (200, String::new(), json!({"name":"spec.pdf"}).to_string());
            }
            if target == "/v1/me/presence" {
                assert!(head.contains("Bearer presence-secret"));
                assert!(!head.contains("skypetoken="));
                return (
                    200,
                    String::new(),
                    json!({"availability":"Available"}).to_string(),
                );
            }
            (200, String::new(), json!({}).to_string())
        });
        let (origin, _) = server(handler).await;
        *origin_slot.lock().unwrap() = origin.clone();
        let expires = now() + 3600;
        let full_grant = json!({"ok":true,"profile":{"id":"user-one","tenantId":"tenant-one"},"lease":{
            "spaces":{"token":"spaces-secret","expiresAt":expires},
            "search":{"token":"search-secret","expiresAt":expires},
            "csa":{"token":"csa-secret","expiresAt":expires},
            "graph":{"token":"graph-secret","expiresAt":expires},
            "presence":{"token":"presence-secret","expiresAt":expires}
        }});
        let endpoints = Endpoints {
            authz: format!("{origin}/v1.0/authz"),
            substrate: origin.clone(),
            graph: origin.clone(),
            presence: origin.clone(),
            trusted_origins: vec![origin.clone()],
        };
        let mints = Arc::new(AtomicUsize::new(0));
        let grants = Arc::new(StdMutex::new(vec![full_grant]));
        let mint: Mint = Arc::new(move || {
            let (grants, mints) = (grants.clone(), mints.clone());
            Box::pin(async move {
                mints.fetch_add(1, Ordering::SeqCst);
                Ok(grants.lock().unwrap()[0].clone())
            })
        });
        let lease = Lease::with(mint, endpoints, false).unwrap();

        let status = lease.evaluate(json!({"action":"status"})).await.unwrap();
        assert_eq!(
            status["capabilities"],
            json!({"search":true,"chat":true,"channels":true,"files":true,"presence":true})
        );

        let sent = lease
            .evaluate(json!({"action":"request","request":{
                "service":"chat","path":"/v1/users/ME/conversations/48%3Anotes/messages",
                "method":"POST","query":[],"body":{"content":"hello"}
            }}))
            .await
            .unwrap();
        assert_eq!(sent["ok"], true, "{sent}");
        assert!(
            sent["data"]["_location"]
                .as_str()
                .unwrap()
                .ends_with("/1700000000123")
        );

        let edited = lease
            .evaluate(json!({"action":"request","request":{
                "service":"chat","path":"/v1/users/ME/conversations/48%3Anotes/messages/1700000000123",
                "method":"PUT","query":[],"body":{"content":"edited"}
            }}))
            .await
            .unwrap();
        assert_eq!(edited["ok"], true, "{edited}");
        assert_eq!(edited["data"], json!({}));

        let drafts_404 = lease
            .evaluate(json!({"action":"request","request":{
                "service":"chat","path":"/v1/users/ME/drafts",
                "method":"GET","query":[],"body":null
            }}))
            .await
            .unwrap();
        assert_eq!(drafts_404["error"]["code"], "NOT_FOUND");

        let graph = lease
            .evaluate(json!({"action":"request","request":{
                "service":"graph","path":"/v1.0/shares/u!aHR0cHM6Ly9leGFtcGxl/driveItem",
                "method":"GET","query":[],"body":null
            }}))
            .await
            .unwrap();
        assert_eq!(graph["ok"], true, "{graph}");
        assert_eq!(graph["data"]["name"], "spec.pdf");

        let presence = lease
            .evaluate(json!({"action":"request","request":{
                "service":"presence","path":"/v1/me/presence",
                "method":"GET","query":[],"body":null
            }}))
            .await
            .unwrap();
        assert_eq!(presence["ok"], true, "{presence}");
        assert_eq!(presence["data"]["availability"], "Available");
    }

    #[tokio::test]
    async fn missing_graph_or_presence_returns_feature_unavailable_and_downloads_enforce_rules() {
        let origin_slot = Arc::new(StdMutex::new(String::new()));
        let slot = origin_slot.clone();
        let handler: Handler = Arc::new(move |_method, target, head| {
            let origin = slot.lock().unwrap().clone();
            if target == "/v1.0/authz" {
                let body = json!({
                    "tokens":{"skypeToken":"skype-dl","expiresIn":3600},
                    "regionGtms":{"chatServiceAfd":format!("{origin}/api/chatsvc/amer")}
                });
                return (200, String::new(), body.to_string());
            }
            if target == "/v1/objects/0-eus-d1-abc/views/imgo" {
                assert!(
                    head.to_ascii_lowercase()
                        .contains("authorization: skype_token skype-dl")
                );
                return (200, "content-type: image/png\r\n".into(), "PNGDATA".into());
            }
            if target == "/personal/u/file.txt" {
                assert!(!head.to_ascii_lowercase().contains("authorization:"));
                return (200, "content-type: text/plain\r\n".into(), "hello".into());
            }
            if target == "/personal/u/redirect" {
                return (
                    302,
                    "location: https://attacker.test/\r\n".into(),
                    String::new(),
                );
            }
            (404, String::new(), String::new())
        });
        let (origin, _) = server(handler).await;
        *origin_slot.lock().unwrap() = origin.clone();
        let lease = lease_with(&origin, vec![grant(3600)], Arc::new(AtomicUsize::new(0)));

        let no_graph = lease
            .evaluate(json!({"action":"request","request":{
                "service":"graph","path":"/v1.0/shares/u!aHR0cHM6Ly9leGFtcGxl/driveItem",
                "method":"GET","query":[],"body":null
            }}))
            .await
            .unwrap();
        assert_eq!(no_graph["error"]["code"], "FEATURE_UNAVAILABLE");

        let ams = lease
            .download(
                DownloadKind::Ams,
                &format!("{origin}/v1/objects/0-eus-d1-abc/views/imgo"),
            )
            .await
            .unwrap();
        assert_eq!(ams.bytes, b"PNGDATA");
        assert_eq!(ams.content_type.as_deref(), Some("image/png"));

        let sp = lease
            .download(
                DownloadKind::SharePoint,
                &format!("{origin}/personal/u/file.txt"),
            )
            .await
            .unwrap();
        assert_eq!(sp.bytes, b"hello");

        let redir = lease
            .download(
                DownloadKind::SharePoint,
                &format!("{origin}/personal/u/redirect"),
            )
            .await
            .unwrap_err();
        assert_eq!(redir.code, "API_ERROR");

        let foreign = lease
            .download(
                DownloadKind::Ams,
                "https://us-api.asm.skype.com.evil.test/v1/objects/a/views/imgo",
            )
            .await
            .unwrap_err();
        assert_eq!(foreign.code, "UNSAFE_ENDPOINT");
    }
}
