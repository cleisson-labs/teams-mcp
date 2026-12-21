//! Media and file inspection (`teams_get_file`) for Teams AMS inline images and
//! Microsoft Graph SharePoint/OneDrive files.

use crate::{error::Failure, lease::MAX_DOWNLOAD_BYTES, normalize};
use base64::{
    Engine,
    engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD},
};
use serde_json::{Value, json};
use std::{
    fs::{self, OpenOptions},
    io::Write,
    path::PathBuf,
};
use url::Url;
use uuid::Uuid;

const MAX_FILENAME_LEN: usize = 120;
const DEFAULT_MAX_CHARS: usize = 20_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FileMode {
    Auto,
    Metadata,
    Download,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FileVariant {
    Original,
    Preview,
}

impl FileVariant {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Original => "original",
            Self::Preview => "preview",
        }
    }
}

#[derive(Clone, Debug)]
pub struct GetFileArgs {
    pub url: String,
    pub mode: FileMode,
    pub variant: FileVariant,
    pub max_chars: usize,
}

impl GetFileArgs {
    pub fn parse(args: Value) -> Result<Self, Failure> {
        let map = args
            .as_object()
            .ok_or_else(|| Failure::new("INVALID_INPUT", "Arguments must be an object."))?;
        for key in map.keys() {
            if !matches!(key.as_str(), "url" | "mode" | "variant" | "maxChars") {
                return Err(Failure::new(
                    "INVALID_INPUT",
                    "Unexpected argument; consult teams_get_file input schema.",
                ));
            }
        }
        let url = map
            .get("url")
            .and_then(Value::as_str)
            .filter(|u| !u.trim().is_empty() && u.len() <= 8192 && !u.chars().any(char::is_control))
            .ok_or_else(|| {
                Failure::new(
                    "INVALID_INPUT",
                    "url must be a nonempty Teams AMS, SharePoint, or Graph drive-item HTTPS URL.",
                )
            })?
            .to_owned();
        let mode = match map.get("mode").and_then(Value::as_str) {
            None | Some("auto") => FileMode::Auto,
            Some("metadata") => FileMode::Metadata,
            Some("download") => FileMode::Download,
            Some(_) => {
                return Err(Failure::new(
                    "INVALID_INPUT",
                    "mode must be auto, metadata, or download.",
                ));
            }
        };
        let variant = match map.get("variant").and_then(Value::as_str) {
            None | Some("original") => FileVariant::Original,
            Some("preview") => FileVariant::Preview,
            Some(_) => {
                return Err(Failure::new(
                    "INVALID_INPUT",
                    "variant must be original or preview.",
                ));
            }
        };
        let max_chars = match map.get("maxChars") {
            None => DEFAULT_MAX_CHARS,
            Some(value) => match value.as_u64() {
                Some(n) if (100..=100_000).contains(&n) => n as usize,
                _ => {
                    return Err(Failure::new(
                        "INVALID_INPUT",
                        "maxChars must be an integer between 100 and 100000.",
                    ));
                }
            },
        };
        Ok(Self {
            url,
            mode,
            variant,
            max_chars,
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FileTarget {
    Ams {
        original_url: String,
        preview_url: String,
        object_id: String,
    },
    GraphDriveItem {
        drive_id: String,
        item_id: String,
    },
    SharePointUrl {
        url: String,
        share_id: String,
    },
}

impl FileTarget {
    pub fn graph_item_path(&self) -> Option<String> {
        match self {
            Self::SharePointUrl { share_id, .. } => {
                Some(format!("/v1.0/shares/{share_id}/driveItem"))
            }
            Self::GraphDriveItem { drive_id, item_id } => {
                Some(format!("/v1.0/drives/{drive_id}/items/{item_id}"))
            }
            Self::Ams { .. } => None,
        }
    }

    pub fn graph_thumbnails_path(&self) -> Option<String> {
        self.graph_item_path()
            .map(|path| format!("{path}/thumbnails"))
    }
}

#[derive(Debug)]
pub struct MediaOutcome {
    pub data: Value,
    /// Native MCP image attachment `(base64_data, mime_type)`.
    pub image: Option<(String, String)>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum FileKind {
    Image,
    Text,
    Binary,
}

pub fn parse_file_target(raw: &str) -> Result<FileTarget, Failure> {
    let url = Url::parse(raw)
        .map_err(|_| Failure::new("INVALID_INPUT", "url must be a valid HTTPS URL."))?;
    if url.scheme() != "https"
        || !url.username().is_empty()
        || url.password().is_some()
        || url.port().is_some()
        || url.fragment().is_some()
    {
        return Err(Failure::new(
            "INVALID_INPUT",
            "url must be a plain HTTPS URL without credentials, custom port, or fragment.",
        ));
    }
    let host = url.host_str().unwrap_or("");
    if is_ams_host(host) {
        let (prefix, object_id) = parse_ams_object_prefix(url.path())
            .ok_or_else(|| Failure::new("INVALID_INPUT", "Unsupported Teams AMS image path."))?;
        let origin = url.origin().ascii_serialization();
        return Ok(FileTarget::Ams {
            original_url: format!("{origin}{prefix}/views/imgpsh_fullsize"),
            preview_url: format!("{origin}{prefix}/views/imgo"),
            object_id,
        });
    }
    if host == "graph.microsoft.com" {
        let parts: Vec<&str> = url
            .path()
            .strip_prefix('/')
            .unwrap_or("")
            .split('/')
            .collect();
        if let ["v1.0", "drives", drive_id, "items", item_id] = parts.as_slice()
            && is_safe_segment(drive_id)
            && is_safe_segment(item_id)
        {
            return Ok(FileTarget::GraphDriveItem {
                drive_id: (*drive_id).to_owned(),
                item_id: (*item_id).to_owned(),
            });
        }
        return Err(Failure::new(
            "INVALID_INPUT",
            "Graph URL must match https://graph.microsoft.com/v1.0/drives/{driveId}/items/{itemId}.",
        ));
    }
    if is_sharepoint_host(host) {
        let canonical = url.as_str().to_owned();
        let share_id = format!("u!{}", URL_SAFE_NO_PAD.encode(canonical.as_bytes()));
        return Ok(FileTarget::SharePointUrl {
            url: canonical,
            share_id,
        });
    }
    Err(Failure::new(
        "INVALID_INPUT",
        "url must point to a Teams AMS image (*.asm.skype.com, *.asyncgw.teams.microsoft.com), SharePoint/OneDrive (*.sharepoint.com), or Microsoft Graph drive item.",
    ))
}

pub fn select_thumbnail_url(thumbnails_response: &Value) -> Option<String> {
    let first = thumbnails_response["value"].as_array()?.first()?;
    for key in ["large", "medium", "small"] {
        if let Some(url) = first[key]["url"].as_str().filter(|u| !u.is_empty()) {
            return Some(url.to_owned());
        }
    }
    None
}

pub fn check_graph_download_policy(
    item: &Value,
    variant: FileVariant,
    mode: FileMode,
) -> Result<(), Failure> {
    if mode == FileMode::Metadata {
        return Ok(());
    }
    let blocked = item["blocksDownload"].as_bool() == Some(true)
        || item["currentUserRole"]["blocksDownload"].as_bool() == Some(true);
    if blocked {
        return Err(Failure::new(
            "ACCESS_DENIED",
            "SharePoint policy blocks downloading this file. Use mode=\"metadata\" to inspect its metadata.",
        ));
    }
    if variant == FileVariant::Original
        && let Some(size) = item["size"].as_u64()
        && size > MAX_DOWNLOAD_BYTES as u64
    {
        return Err(Failure::new(
            "RESPONSE_TOO_LARGE",
            &format!(
                "File exceeds the 8 MiB safety limit ({size} bytes). Retry with variant=\"preview\" or mode=\"metadata\"."
            ),
        ));
    }
    Ok(())
}

pub fn graph_needs_download(item: &Value, mode: FileMode, variant: FileVariant) -> bool {
    match mode {
        FileMode::Metadata => false,
        FileMode::Download => true,
        FileMode::Auto => {
            if variant == FileVariant::Preview {
                return true;
            }
            let mime = item["file"]["mimeType"].as_str().unwrap_or("");
            let name = item["name"].as_str().unwrap_or("");
            !matches!(classify_file(mime, name), FileKind::Binary)
        }
    }
}

pub fn build_ams_outcome(
    args: &GetFileArgs,
    object_id: &str,
    downloaded: Option<(Vec<u8>, Option<String>)>,
) -> Result<MediaOutcome, Failure> {
    let base_meta = || {
        json!({
            "source": "ams",
            "objectId": object_id,
            "url": args.url,
            "variant": args.variant.as_str(),
            "availableVariants": ["original", "preview"],
            "kind": "image",
        })
    };
    if args.mode == FileMode::Metadata {
        return Ok(MediaOutcome {
            data: normalize::compact(base_meta()),
            image: None,
        });
    }
    let (bytes, raw_ct) = downloaded.ok_or_else(|| {
        Failure::new(
            "API_ERROR",
            "Teams image download did not return image bytes.",
        )
    })?;
    guard_not_html_login(raw_ct.as_deref(), "image/png", "")?;
    let mime = detect_image_mime(raw_ct.as_deref(), &bytes).ok_or_else(|| {
        Failure::new(
            "UNSUPPORTED_FILE",
            "Teams returned an unsupported image format. Use mode=\"download\" to inspect it locally.",
        )
    })?;
    let mut data = base_meta();
    data["mimeType"] = json!(mime);
    data["size"] = json!(bytes.len());
    if args.mode == FileMode::Download {
        let ext = mime_extension(mime);
        let file_name = sanitize_filename(&format!("{object_id}.{ext}"), object_id, Some(ext));
        let path = save_private_temp_file(&file_name, &bytes)?;
        data["localPath"] = json!(path.to_string_lossy());
        data["fileName"] = json!(file_name);
        return Ok(MediaOutcome {
            data: normalize::compact(data),
            image: None,
        });
    }
    Ok(MediaOutcome {
        data: normalize::compact(data),
        image: Some((STANDARD.encode(&bytes), mime.to_owned())),
    })
}

pub fn build_graph_outcome(
    args: &GetFileArgs,
    item: &Value,
    downloaded: Option<(Vec<u8>, Option<String>)>,
    has_preview: bool,
) -> Result<MediaOutcome, Failure> {
    check_graph_download_policy(item, args.variant, args.mode)?;
    let name = item["name"].as_str().unwrap_or("");
    let item_id = item["id"].as_str().unwrap_or("file");
    let expected_mime = item["file"]["mimeType"].as_str().unwrap_or("");
    let size = item["size"].as_u64();
    let kind = if args.variant == FileVariant::Preview && has_preview {
        FileKind::Image
    } else {
        classify_file(expected_mime, name)
    };
    let mut variants = vec!["original"];
    if has_preview {
        variants.push("preview");
    }
    let mut data = json!({
        "source": "graph",
        "id": item_id,
        "name": name,
        "size": size,
        "mimeType": expected_mime,
        "webUrl": item["webUrl"],
        "variant": args.variant.as_str(),
        "availableVariants": variants,
        "kind": match kind {
            FileKind::Image => "image",
            FileKind::Text => "text",
            FileKind::Binary => "binary",
        },
        "blocksDownload": item["blocksDownload"]
            .as_bool()
            .or_else(|| item["currentUserRole"]["blocksDownload"].as_bool()),
    });
    if args.mode == FileMode::Metadata {
        return Ok(MediaOutcome {
            data: normalize::compact(data),
            image: None,
        });
    }
    let Some((bytes, raw_ct)) = downloaded else {
        if args.mode == FileMode::Auto && kind == FileKind::Binary {
            data["note"] = json!(if has_preview {
                "Binary file metadata returned. Use mode=\"download\" to save a local copy or variant=\"preview\" to view its thumbnail."
            } else {
                "Binary file metadata returned. Use mode=\"download\" to save a local copy."
            });
            return Ok(MediaOutcome {
                data: normalize::compact(data),
                image: None,
            });
        }
        return Err(Failure::new(
            "UNSUPPORTED_FILE",
            "Microsoft Graph did not provide a downloadable URL for this file. Use mode=\"metadata\" to inspect it.",
        ));
    };
    guard_not_html_login(raw_ct.as_deref(), expected_mime, file_extension(name))?;
    data["downloadedBytes"] = json!(bytes.len());
    if args.mode == FileMode::Download {
        let ext = file_extension(name);
        let fallback_ext = (!ext.is_empty()).then_some(ext);
        let safe_name = sanitize_filename(name, item_id, fallback_ext);
        let path = save_private_temp_file(&safe_name, &bytes)?;
        data["localPath"] = json!(path.to_string_lossy());
        data["fileName"] = json!(safe_name);
        return Ok(MediaOutcome {
            data: normalize::compact(data),
            image: None,
        });
    }
    if kind == FileKind::Image {
        let mime = detect_image_mime(raw_ct.as_deref(), &bytes)
            .or_else(|| normalize_image_mime(expected_mime))
            .ok_or_else(|| {
                Failure::new(
                    "UNSUPPORTED_FILE",
                    "Image format is not supported for inline rendering. Use mode=\"download\" instead.",
                )
            })?;
        data["mimeType"] = json!(mime);
        return Ok(MediaOutcome {
            data: normalize::compact(data),
            image: Some((STANDARD.encode(&bytes), mime.to_owned())),
        });
    }
    if kind == FileKind::Text
        && !bytes.contains(&0)
        && let Ok(text) = std::str::from_utf8(&bytes)
    {
        let mut content = text.to_owned();
        let truncated = truncate_chars(&mut content, args.max_chars);
        data["content"] = json!(content);
        if truncated {
            data["truncated"] = json!(true);
        }
        return Ok(MediaOutcome {
            data: normalize::compact(data),
            image: None,
        });
    }
    data["kind"] = json!("binary");
    data["note"] = json!(
        "File contains binary data and was not inlined as text. Use mode=\"download\" to save a local copy."
    );
    Ok(MediaOutcome {
        data: normalize::compact(data),
        image: None,
    })
}

pub fn sanitize_filename(raw: &str, fallback_id: &str, ext: Option<&str>) -> String {
    let base = raw.rsplit(['/', '\\']).next().unwrap_or_default();
    let cleaned: String = base
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') {
                c
            } else {
                '_'
            }
        })
        .collect();
    let mut collapsed = String::with_capacity(cleaned.len());
    let mut prev_dot = false;
    for c in cleaned.chars() {
        if c == '.' && prev_dot {
            continue;
        }
        prev_dot = c == '.';
        collapsed.push(c);
    }
    let trimmed = collapsed.trim_start_matches('.').trim_matches('_');
    let safe_id: String = fallback_id
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-'))
        .take(32)
        .collect();
    let id = if safe_id.is_empty() {
        "file"
    } else {
        safe_id.as_str()
    };
    if trimmed.is_empty() {
        if let Some(ext) = ext.map(str::trim).filter(|e| {
            !e.is_empty() && e.len() <= 12 && e.bytes().all(|b| b.is_ascii_alphanumeric())
        }) {
            return format!("{id}.{}", ext.to_ascii_lowercase());
        }
        return id.to_owned();
    }
    let candidate = format!("{id}-{trimmed}");
    if candidate.len() <= MAX_FILENAME_LEN {
        return candidate;
    }
    if let Some((stem, extension)) = trimmed.rsplit_once('.')
        && !extension.is_empty()
        && extension.len() <= 16
    {
        let keep = MAX_FILENAME_LEN.saturating_sub(id.len() + 2 + extension.len());
        if keep > 0 {
            return format!("{id}-{}.{extension}", &stem[..keep.min(stem.len())]);
        }
    }
    candidate[..MAX_FILENAME_LEN].to_owned()
}

fn save_private_temp_file(file_name: &str, bytes: &[u8]) -> Result<PathBuf, Failure> {
    let dir = std::env::temp_dir().join(format!("teams-mcp-file-{}", Uuid::new_v4()));
    create_private_dir(&dir)?;
    let path = dir.join(file_name);
    if let Err(err) = write_private_file(&path, bytes) {
        let _ = fs::remove_dir_all(&dir);
        return Err(err);
    }
    Ok(path)
}

#[cfg(unix)]
fn create_private_dir(dir: &std::path::Path) -> Result<(), Failure> {
    use std::os::unix::fs::DirBuilderExt;
    fs::DirBuilder::new().mode(0o700).create(dir).map_err(|_| {
        Failure::new(
            "IO_ERROR",
            "Could not create a private temporary directory for the Teams file.",
        )
    })
}

#[cfg(not(unix))]
fn create_private_dir(dir: &std::path::Path) -> Result<(), Failure> {
    fs::create_dir(dir).map_err(|_| {
        Failure::new(
            "IO_ERROR",
            "Could not create a temporary directory for the Teams file.",
        )
    })
}

#[cfg(unix)]
fn write_private_file(path: &std::path::Path, bytes: &[u8]) -> Result<(), Failure> {
    use std::os::unix::fs::OpenOptionsExt;
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
        .map_err(|_| {
            Failure::new(
                "IO_ERROR",
                "Could not create the temporary Teams download file.",
            )
        })?;
    file.write_all(bytes)
        .map_err(|_| Failure::new("IO_ERROR", "Could not write the downloaded Teams file."))
}

#[cfg(not(unix))]
fn write_private_file(path: &std::path::Path, bytes: &[u8]) -> Result<(), Failure> {
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
        .map_err(|_| {
            Failure::new(
                "IO_ERROR",
                "Could not create the temporary Teams download file.",
            )
        })?;
    file.write_all(bytes)
        .map_err(|_| Failure::new("IO_ERROR", "Could not write the downloaded Teams file."))
}

fn guard_not_html_login(
    downloaded_ct: Option<&str>,
    expected_mime: &str,
    ext: &str,
) -> Result<(), Failure> {
    let base_ct = downloaded_ct
        .and_then(|ct| ct.split(';').next())
        .map(|s| s.trim().to_ascii_lowercase());
    if base_ct.as_deref() != Some("text/html") {
        return Ok(());
    }
    let expected = expected_mime.to_ascii_lowercase();
    let ext = ext.to_ascii_lowercase();
    if matches!(expected.as_str(), "text/html" | "application/xhtml+xml")
        || matches!(ext.as_str(), "html" | "htm")
    {
        return Ok(());
    }
    Err(Failure::new(
        "AUTH_REQUIRED",
        "Teams returned an HTML sign-in page instead of the requested file. Renew your Teams session and retry.",
    ))
}

fn classify_file(mime: &str, name: &str) -> FileKind {
    if normalize_image_mime(mime).is_some() {
        return FileKind::Image;
    }
    if is_text_file(mime, file_extension(name)) {
        return FileKind::Text;
    }
    if matches!(
        file_extension(name).to_ascii_lowercase().as_str(),
        "png" | "jpg" | "jpeg" | "gif" | "webp"
    ) {
        return FileKind::Image;
    }
    FileKind::Binary
}

fn normalize_image_mime(mime: &str) -> Option<&'static str> {
    let base = mime.split(';').next()?.trim().to_ascii_lowercase();
    match base.as_str() {
        "image/png" => Some("image/png"),
        "image/jpeg" | "image/jpg" => Some("image/jpeg"),
        "image/gif" => Some("image/gif"),
        "image/webp" => Some("image/webp"),
        _ => None,
    }
}

fn detect_image_mime(header_ct: Option<&str>, bytes: &[u8]) -> Option<&'static str> {
    if let Some(ct) = header_ct
        && let Some(mime) = normalize_image_mime(ct)
    {
        return Some(mime);
    }
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some("image/png")
    } else if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        Some("image/jpeg")
    } else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        Some("image/gif")
    } else if bytes.len() >= 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        Some("image/webp")
    } else {
        None
    }
}

fn mime_extension(mime: &str) -> &'static str {
    match mime {
        "image/png" => "png",
        "image/jpeg" => "jpg",
        "image/gif" => "gif",
        "image/webp" => "webp",
        _ => "bin",
    }
}

fn file_extension(name: &str) -> &str {
    name.rsplit_once('.').map_or("", |(_, ext)| ext)
}

fn is_text_file(mime: &str, ext: &str) -> bool {
    let base = mime
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    if base.starts_with("text/")
        || base.ends_with("+json")
        || base.ends_with("+xml")
        || matches!(
            base.as_str(),
            "application/json"
                | "application/xml"
                | "application/javascript"
                | "application/typescript"
                | "application/x-javascript"
                | "application/x-yaml"
                | "application/yaml"
                | "application/toml"
                | "application/sql"
                | "application/x-sh"
                | "application/csv"
                | "application/ndjson"
                | "application/graphql"
        )
    {
        return true;
    }
    if base.is_empty() || base == "application/octet-stream" {
        return matches!(
            ext.to_ascii_lowercase().as_str(),
            "txt"
                | "log"
                | "md"
                | "markdown"
                | "json"
                | "yaml"
                | "yml"
                | "toml"
                | "csv"
                | "tsv"
                | "xml"
                | "sql"
                | "sh"
                | "rs"
                | "py"
                | "js"
                | "ts"
                | "tsx"
                | "jsx"
                | "go"
                | "java"
                | "c"
                | "h"
                | "cpp"
                | "hpp"
                | "diff"
                | "ini"
                | "cfg"
                | "html"
                | "htm"
                | "css"
        );
    }
    false
}

fn truncate_chars(content: &mut String, max: usize) -> bool {
    match content.char_indices().nth(max) {
        Some((index, _)) => {
            content.truncate(index);
            true
        }
        None => false,
    }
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

pub(crate) fn is_ams_host(host: &str) -> bool {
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

pub(crate) fn parse_ams_object_prefix(path: &str) -> Option<(String, String)> {
    let parts: Vec<&str> = path.strip_prefix('/')?.split('/').collect();
    let (prefix, obj, view) = match parts.as_slice() {
        ["v1", "objects", obj, "views", view] => (format!("/v1/objects/{obj}"), *obj, *view),
        ["v1", tenant, "objects", obj, "views", view] if is_uuid(tenant) => {
            (format!("/v1/{tenant}/objects/{obj}"), *obj, *view)
        }
        _ => return None,
    };
    let valid_obj = !obj.is_empty()
        && obj
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'));
    let valid_view =
        !view.is_empty() && view.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_');
    (valid_obj && valid_view).then(|| (prefix, obj.to_owned()))
}

fn is_sharepoint_host(host: &str) -> bool {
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
