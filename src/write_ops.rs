//! Write, draft, reaction, bookmark, mark-read, group-chat, and presence helpers.

use crate::{
    markdown::{ContentFormat, RenderedContent, build_quote_reply, render_content},
    normalize,
    operations::{ApiRequest, epoch_millis, person_id, segment},
};
use serde_json::{Map, Value, json};
use std::time::{SystemTime, UNIX_EPOCH};
use uuid::Uuid;

const MESSAGE_VIEW: &str = "msnp24Equivalent|supportsMessageProperties";

pub fn now_millis() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

pub fn now_iso() -> String {
    jiff::Timestamp::now().to_string()
}

pub fn client_message_id() -> String {
    let suffix = (Uuid::new_v4().as_u128() % 1_000_000) as u64;
    format!("{}{suffix:06}", now_millis())
}

/// Resolves a conversation/thread target into the `innerThreadId` expected by `/v1/users/ME/drafts`.
/// Teams rejects the virtual alias `48:notes` with `404 ThreadNotFound`; its real stream ID is
/// `19:teamsstream_notes_{oid}@thread.v2`.
pub fn resolve_draft_thread_id(
    conversation_id: &str,
    thread_root_id: Option<&str>,
    my_oid: &str,
) -> String {
    let base = if conversation_id == "48:notes" && !my_oid.is_empty() {
        format!("19:teamsstream_notes_{my_oid}@thread.v2")
    } else {
        conversation_id.to_owned()
    };
    match thread_root_id.filter(|r| !r.is_empty()) {
        Some(root) => format!("{base};messageid={root}"),
        None => base,
    }
}

pub fn display_draft_target(inner_thread_id: &str, my_oid: &str) -> (String, Option<String>) {
    let (base, root) = match inner_thread_id.split_once(";messageid=") {
        Some((b, r)) if !r.is_empty() => (b, Some(r.to_owned())),
        _ => (inner_thread_id, None),
    };
    let notes_thread =
        (!my_oid.is_empty()).then(|| format!("19:teamsstream_notes_{my_oid}@thread.v2"));
    let conversation = if notes_thread.as_deref() == Some(base) {
        "48:notes".to_owned()
    } else {
        base.to_owned()
    };
    (conversation, root)
}

pub fn extract_created_id(response: &Value) -> Option<String> {
    if let Some(location) = response["_location"].as_str()
        && let Some(last) = location.trim_end_matches('/').rsplit('/').next()
        && !last.is_empty()
    {
        return Some(decode_percent(last));
    }
    if let Some(id) = response["threadResource"]["id"].as_str()
        && !id.is_empty()
    {
        return Some(id.to_owned());
    }
    match &response["OriginalArrivalTime"] {
        Value::Number(n) => Some(n.to_string()),
        Value::String(s) if !s.is_empty() => Some(s.clone()),
        _ => None,
    }
}

/// Builds a `POST /v1/threads` request to materialize a brand-new 1:1 chat thread when
/// posting to `19:<a>_<b>@unq.gbl.spaces` returns 404.
pub fn build_one_on_one_thread_request(conversation_id: &str) -> Option<ApiRequest> {
    let inner = conversation_id
        .strip_prefix("19:")?
        .strip_suffix("@unq.gbl.spaces")?;
    let (a, b) = inner.split_once('_')?;
    let a = person_id(a)?;
    let b = person_id(b)?;
    Some(ApiRequest {
        service: "chat".into(),
        path: "/v1/threads".into(),
        method: "POST".into(),
        query: vec![],
        body: Some(json!({
            "members": [
                {"id": format!("8:orgid:{a}"), "role": "Admin"},
                {"id": format!("8:orgid:{b}"), "role": "Admin"}
            ],
            "properties": {
                "threadType": "chat",
                "fixedRoster": "true",
                "uniquerosterthread": "true"
            }
        })),
    })
}

pub fn build_send_message_request(
    args: &Map<String, Value>,
    quoted_target: Option<&Value>,
    profile: &Value,
) -> Result<ApiRequest, String> {
    let conv_id = target_conversation(args);
    let raw = args["content"].as_str().unwrap_or("");
    let format = ContentFormat::parse(args.get("contentType").and_then(Value::as_str))?;
    let mut rendered = render_content(raw, format);
    if let Some(target) = quoted_target {
        rendered = build_quote_reply(target, &rendered);
    }
    let props = build_message_properties(args, &rendered);
    let mut body = json!({
        "content": rendered.content,
        "messagetype": rendered.message_type,
        "contenttype": "text",
        "imdisplayname": profile["displayName"].as_str().unwrap_or(""),
        "clientmessageid": client_message_id(),
    });
    if !props.is_empty() {
        body["properties"] = Value::Object(props);
    }
    Ok(ApiRequest {
        service: "chat".into(),
        path: format!("/v1/users/ME/conversations/{}/messages", segment(&conv_id)),
        method: "POST".into(),
        query: vec![],
        body: Some(body),
    })
}

pub fn build_update_message_request(
    args: &Map<String, Value>,
    profile: &Value,
) -> Result<ApiRequest, String> {
    let conv_id = target_conversation(args);
    let message_id = args["messageId"].as_str().unwrap_or("");
    let raw = args["content"].as_str().unwrap_or("");
    let format = ContentFormat::parse(args.get("contentType").and_then(Value::as_str))?;
    let rendered = render_content(raw, format);
    let props = build_message_properties(args, &rendered);
    let mut body = json!({
        "id": message_id,
        "type": "Message",
        "conversationid": conv_id,
        "content": rendered.content,
        "messagetype": rendered.message_type,
        "contenttype": "text",
        "imdisplayname": profile["displayName"].as_str().unwrap_or(""),
    });
    if !props.is_empty() {
        body["properties"] = Value::Object(props);
    }
    Ok(ApiRequest {
        service: "chat".into(),
        path: format!(
            "/v1/users/ME/conversations/{}/messages/{}",
            segment(&conv_id),
            segment(message_id)
        ),
        method: "PUT".into(),
        query: vec![],
        body: Some(body),
    })
}

pub fn build_delete_message_request(args: &Map<String, Value>) -> ApiRequest {
    let conv_id = target_conversation(args);
    let message_id = args["messageId"].as_str().unwrap_or("");
    ApiRequest {
        service: "chat".into(),
        path: format!(
            "/v1/users/ME/conversations/{}/messages/{}",
            segment(&conv_id),
            segment(message_id)
        ),
        method: "DELETE".into(),
        query: vec![("behavior".into(), "softDelete".into())],
        body: None,
    }
}

pub fn build_reaction_request(args: &Map<String, Value>, add: bool) -> ApiRequest {
    let conv_id = target_conversation(args);
    let message_id = args["messageId"].as_str().unwrap_or("");
    let key = args["reaction"].as_str().unwrap_or("");
    let body = if add {
        json!({"emotions": {"key": key, "value": now_millis()}})
    } else {
        json!({"emotions": {"key": key}})
    };
    ApiRequest {
        service: "chat".into(),
        path: format!(
            "/v1/users/ME/conversations/{}/messages/{}/properties",
            segment(&conv_id),
            segment(message_id)
        ),
        method: if add { "PUT" } else { "DELETE" }.into(),
        query: vec![("name".into(), "emotions".into())],
        body: Some(body),
    }
}

pub fn build_mark_read_request(args: &Map<String, Value>) -> ApiRequest {
    let conv_id = args["conversationId"].as_str().unwrap_or("");
    let message_id = args["messageId"].as_str().unwrap_or("");
    ApiRequest {
        service: "chat".into(),
        path: format!("/v1/users/ME/conversations/{}/properties", segment(conv_id)),
        method: "PUT".into(),
        query: vec![("name".into(), "consumptionhorizon".into())],
        body: Some(json!({
            "consumptionhorizon": format!("{message_id};{message_id};{message_id}")
        })),
    }
}

pub fn build_save_message_request(args: &Map<String, Value>, save: bool) -> ApiRequest {
    let conv_id = args["conversationId"].as_str().unwrap_or("");
    let message_id = args["messageId"].as_str().unwrap_or("");
    let root_id = args
        .get("threadRootId")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or(message_id);
    let mid: u64 = message_id.parse().unwrap_or(0);
    ApiRequest {
        service: "chat".into(),
        path: format!(
            "/v1/users/ME/conversations/{}/rcmetadata/{}",
            segment(conv_id),
            segment(root_id)
        ),
        method: "PUT".into(),
        query: vec![],
        body: Some(json!({"s": u8::from(save), "mid": mid})),
    }
}

pub fn build_list_drafts_request(page_size: usize) -> ApiRequest {
    ApiRequest {
        service: "chat".into(),
        path: "/v1/users/ME/drafts".into(),
        method: "GET".into(),
        query: vec![
            ("view".into(), MESSAGE_VIEW.into()),
            ("pageSize".into(), page_size.to_string()),
            ("startTime".into(), "1".into()),
        ],
        body: None,
    }
}

pub fn build_create_draft_request(
    args: &Map<String, Value>,
    profile: &Value,
) -> Result<ApiRequest, String> {
    let my_oid = profile["id"].as_str().unwrap_or("");
    let conv_id = args["conversationId"].as_str().unwrap_or("");
    let thread_root = args.get("threadRootId").and_then(Value::as_str);
    let inner_thread = resolve_draft_thread_id(conv_id, thread_root, my_oid);
    let format = ContentFormat::parse(args.get("contentType").and_then(Value::as_str))?;
    let rendered = render_content(args["content"].as_str().unwrap_or(""), format);
    let subject = args.get("subject").and_then(Value::as_str);
    let send_at = parse_schedule_ms(args.get("scheduleAt").and_then(Value::as_str))?;
    let body = build_draft_payload(
        None,
        None,
        &inner_thread,
        &rendered,
        subject,
        send_at,
        profile,
    );
    Ok(ApiRequest {
        service: "chat".into(),
        path: "/v1/users/ME/drafts".into(),
        method: "POST".into(),
        query: vec![],
        body: Some(body),
    })
}

#[allow(clippy::too_many_arguments)]
pub fn build_draft_update_from_existing(
    draft_id: &str,
    content: &str,
    conversation_id: Option<&str>,
    thread_root_id: Option<&str>,
    format: ContentFormat,
    subject: Option<&str>,
    schedule_at: Option<&str>,
    existing: Option<&Value>,
    profile: &Value,
) -> Result<ApiRequest, String> {
    let my_oid = profile["id"].as_str().unwrap_or("");
    let inner_thread = if let Some(conv) = conversation_id {
        resolve_draft_thread_id(conv, thread_root_id, my_oid)
    } else if let Some(existing_thread) = existing
        .and_then(|d| d["innerThreadId"].as_str())
        .filter(|s| !s.is_empty())
    {
        existing_thread.to_owned()
    } else {
        return Err(
            "Draft target conversation could not be resolved. Provide conversationId explicitly."
                .into(),
        );
    };
    let send_at = if let Some(raw_schedule) = schedule_at {
        parse_schedule_ms(Some(raw_schedule))?
    } else {
        existing
            .and_then(|d| d["draftDetails"]["sendAt"].as_str())
            .and_then(|s| s.parse::<i64>().ok())
    };
    let existing_cid = existing
        .and_then(|d| d["clientmessageid"].as_str())
        .filter(|s| !s.is_empty());
    let rendered = render_content(content, format);
    let body = build_draft_payload(
        Some(draft_id),
        existing_cid,
        &inner_thread,
        &rendered,
        subject,
        send_at,
        profile,
    );
    Ok(ApiRequest {
        service: "chat".into(),
        path: format!("/v1/users/ME/drafts/{}", segment(draft_id)),
        method: "PUT".into(),
        query: vec![],
        body: Some(body),
    })
}

pub fn build_delete_draft_request(draft_id: &str) -> ApiRequest {
    ApiRequest {
        service: "chat".into(),
        path: format!("/v1/users/ME/drafts/{}", segment(draft_id)),
        method: "DELETE".into(),
        query: vec![],
        body: None,
    }
}

pub fn build_create_group_chat_request(
    args: &Map<String, Value>,
    profile: &Value,
) -> Result<ApiRequest, String> {
    let me_id = profile["id"].as_str().unwrap_or("").to_ascii_lowercase();
    let mut others = Vec::new();
    for item in args["members"].as_array().into_iter().flatten() {
        if let Some(id) = item.as_str().and_then(person_id)
            && id != me_id
            && !others.contains(&id)
        {
            others.push(id);
        }
    }
    if others.len() < 2 {
        return Err(
            "Group chats require at least 2 distinct members besides the current user.".into(),
        );
    }
    let mut members = Vec::with_capacity(others.len() + 1);
    if !me_id.is_empty() {
        members.push(json!({"id": format!("8:orgid:{me_id}"), "role": "Admin"}));
    }
    for id in others {
        members.push(json!({"id": format!("8:orgid:{id}"), "role": "Admin"}));
    }
    let mut props = Map::new();
    props.insert("threadType".into(), json!("chat"));
    if let Some(topic) = args
        .get("topic")
        .and_then(Value::as_str)
        .filter(|t| !t.trim().is_empty())
    {
        props.insert("topic".into(), json!(topic));
    }
    Ok(ApiRequest {
        service: "chat".into(),
        path: "/v1/threads".into(),
        method: "POST".into(),
        query: vec![],
        body: Some(json!({"members": members, "properties": Value::Object(props)})),
    })
}

pub fn normalize_drafts(response: &Value, profile: &Value, limit: usize) -> Result<Value, String> {
    let my_oid = profile["id"].as_str().unwrap_or("");
    let raw_items = response
        .get("drafts")
        .or_else(|| response.get("messages"))
        .and_then(Value::as_array)
        .ok_or_else(|| "Teams drafts response has an incompatible shape".to_owned())?;
    let mut drafts = Vec::new();
    for item in raw_items {
        if !item["properties"]["deletetime"].is_null() {
            continue;
        }
        let Some(id) = item["id"].as_str().filter(|id| !id.is_empty()) else {
            continue;
        };
        let inner = item["innerThreadId"].as_str().unwrap_or("");
        let (conv_id, thread_root) = display_draft_target(inner, my_oid);
        let content = normalize::message(item, &conv_id, &normalize::Options::default(), false)
            .map(|m| m["content"].as_str().unwrap_or("").to_owned())
            .unwrap_or_default();
        let send_at_iso = item["draftDetails"]["sendAt"]
            .as_str()
            .and_then(|s| s.parse::<i64>().ok())
            .and_then(|ms| jiff::Timestamp::from_millisecond(ms).ok())
            .map(|ts| ts.to_string());
        drafts.push(json!({
            "draftId": id,
            "draftType": item["draftType"].as_str().unwrap_or("RegularDraft"),
            "conversationId": conv_id,
            "threadRootId": thread_root,
            "content": content,
            "subject": item["properties"]["subject"],
            "updatedAt": draft_updated_at(item),
            "scheduledAt": send_at_iso,
        }));
    }
    drafts.truncate(limit);
    Ok(normalize::compact(json!({
        "drafts": drafts,
        "count": drafts.len(),
    })))
}

pub fn normalize_presence(response: &Value) -> Result<Value, String> {
    if !response.is_object() {
        return Err("Teams presence response has an incompatible shape".into());
    }
    let status_message = response["statusMessage"]["message"]["content"]
        .as_str()
        .filter(|s| !s.is_empty());
    Ok(normalize::compact(json!({
        "availability": response["availability"],
        "activity": response["activity"],
        "statusMessage": status_message,
        "outOfOffice": response["outOfOfficeSettings"]["isOutOfOffice"],
    })))
}

pub fn empty_drafts_response() -> Value {
    json!({"drafts": [], "count": 0})
}

pub fn empty_saved_response() -> Value {
    json!({"conversationId": "48:saved", "messages": [], "returned": 0})
}

fn target_conversation(args: &Map<String, Value>) -> String {
    let base = args["conversationId"].as_str().unwrap_or("");
    match args
        .get("threadRootId")
        .and_then(Value::as_str)
        .filter(|r| !r.is_empty())
    {
        Some(root) => format!("{base};messageid={root}"),
        None => base.to_owned(),
    }
}

fn build_message_properties(
    args: &Map<String, Value>,
    rendered: &RenderedContent,
) -> Map<String, Value> {
    let mut props = Map::new();
    if let Some(subject) = args
        .get("subject")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
    {
        props.insert("subject".into(), json!(subject));
    }
    if let Some(importance) = args
        .get("importance")
        .and_then(Value::as_str)
        .filter(|imp| *imp != "normal")
    {
        props.insert("importance".into(), json!(importance));
    }
    if !rendered.mentions.is_empty() {
        props.insert(
            "mentions".into(),
            json!(json!(rendered.mentions).to_string()),
        );
    }
    if let Some(qtd) = &rendered.qtd_msgs {
        props.insert("qtdMsgs".into(), json!(qtd));
    }
    props
}

fn parse_schedule_ms(raw: Option<&str>) -> Result<Option<i64>, String> {
    let Some(raw) = raw else {
        return Ok(None);
    };
    let ms = epoch_millis(raw).ok_or("scheduleAt must be an RFC 3339 timestamp")?;
    if ms <= 0 {
        return Err("scheduleAt must be a positive timestamp".into());
    }
    Ok(Some(ms))
}

const MIN_EPOCH_MS: i64 = 946_684_800_000;

fn parse_epoch_ms(value: &Value) -> Option<i64> {
    let ms = match value {
        Value::Number(n) => n.as_i64()?,
        Value::String(s) => s.trim().parse::<i64>().ok()?,
        _ => return None,
    };
    (ms >= MIN_EPOCH_MS).then_some(ms)
}

fn draft_updated_at(item: &Value) -> Option<String> {
    if let Some(ms) = parse_epoch_ms(&item["properties"]["edittime"])
        && let Ok(ts) = jiff::Timestamp::from_millisecond(ms)
    {
        return Some(ts.to_string());
    }
    let created = item["originalarrivaltime"]
        .as_str()
        .filter(|s| !s.is_empty())
        .or_else(|| item["composetime"].as_str().filter(|s| !s.is_empty()));
    let created_ms = created
        .and_then(|s| s.parse::<jiff::Timestamp>().ok())
        .map(jiff::Timestamp::as_millisecond);
    if let Some(version_ms) = parse_epoch_ms(&item["version"])
        && created_ms.is_none_or(|base| version_ms > base)
        && let Ok(ts) = jiff::Timestamp::from_millisecond(version_ms)
    {
        return Some(ts.to_string());
    }
    created.map(ToOwned::to_owned)
}

fn build_draft_payload(
    draft_id: Option<&str>,
    existing_client_id: Option<&str>,
    inner_thread: &str,
    rendered: &RenderedContent,
    subject: Option<&str>,
    send_at_ms: Option<i64>,
    profile: &Value,
) -> Value {
    let cid = existing_client_id
        .map(ToOwned::to_owned)
        .unwrap_or_else(client_message_id);
    let iso_now = now_iso();
    let user_mri = profile["mri"]
        .as_str()
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
        .unwrap_or_else(|| format!("8:orgid:{}", profile["id"].as_str().unwrap_or("")));
    let mentions_str = if rendered.mentions.is_empty() {
        "[]".to_owned()
    } else {
        json!(rendered.mentions).to_string()
    };
    let mut props = Map::from_iter([
        ("importance".into(), json!("")),
        ("subject".into(), json!(subject.unwrap_or(""))),
        ("title".into(), json!("")),
        ("cards".into(), json!("[]")),
        ("links".into(), json!("[]")),
        ("mentions".into(), json!(mentions_str)),
        ("files".into(), json!("[]")),
    ]);
    if let Some(id) = draft_id {
        props.insert("draftId".into(), json!(id));
    }
    let props = Value::Object(props);
    if let Some(send_at) = send_at_ms {
        let send_str = send_at.to_string();
        return json!({
            "draftDetails": { "sendAt": send_str },
            "draftType": "ScheduledDraft",
            "innerThreadId": inner_thread,
            "message": {
                "id": draft_id.unwrap_or("-1"),
                "type": "Message",
                "conversationid": inner_thread,
                "from": user_mri,
                "fromUserId": user_mri,
                "composetime": iso_now,
                "originalarrivaltime": iso_now,
                "content": rendered.content,
                "messagetype": rendered.message_type,
                "contenttype": "Text",
                "imdisplayname": "",
                "clientmessageid": cid,
                "properties": props,
                "draftDetails": { "sendAt": send_str },
                "threadtype": "streamofdrafts",
                "innerThreadId": inner_thread,
            }
        });
    }
    json!({
        "draftType": "RegularDraft",
        "innerThreadId": inner_thread,
        "message": {
            "id": draft_id.unwrap_or("-1"),
            "type": "Message",
            "conversationid": "48:drafts",
            "from": user_mri,
            "fromUserId": user_mri,
            "composetime": iso_now,
            "originalarrivaltime": iso_now,
            "content": rendered.content,
            "messagetype": rendered.message_type,
            "contenttype": "Text",
            "imdisplayname": "",
            "clientmessageid": cid,
            "properties": props,
            "draftDetails": {
                "clientDraftProperties": {
                    "clientDraftId": format!("draft.{inner_thread}"),
                    "innerThreadIdForRoamedDraftsFromAnotherClient": inner_thread
                }
            },
            "threadtype": "streamofdrafts",
            "innerThreadId": inner_thread,
            "draftType": "RegularDraft",
        }
    })
}

fn decode_percent(value: &str) -> String {
    let bytes = value.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && let Some(hi) = bytes.get(i + 1).and_then(|b| (*b as char).to_digit(16))
            && let Some(lo) = bytes.get(i + 2).and_then(|b| (*b as char).to_digit(16))
        {
            out.push(((hi << 4) | lo) as u8);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8(out).unwrap_or_else(|_| value.to_owned())
}
