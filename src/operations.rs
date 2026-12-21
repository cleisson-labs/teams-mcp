use rmcp::model::{Tool, ToolAnnotations};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use crate::{
    markdown::ContentFormat,
    media,
    normalize::{self, Options},
    write_ops,
};

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ApiRequest {
    pub service: String,
    pub path: String,
    pub method: String,
    pub query: Vec<(String, String)>,
    pub body: Option<Value>,
}

#[derive(Clone, Copy)]
enum Access {
    ReadOnly,
    WriteAdditive,
    WriteIdempotent,
    WriteOverwrite,
    DestructiveIdempotent,
}

/// Argument kinds. Each tool's JSON schema and validation are derived from these.
#[derive(Clone, Copy)]
enum Field {
    Query,
    Id,
    NumericId,
    Cursor,
    Count { max: u64, default: u64 },
    Bound,
    Offset,
    Flag,
    Mris,
    GroupMembers,
    Day,
    Time,
    ScheduleTime,
    Sender,
    Person,
    Link,
    FileUrl,
    FileMode,
    FileVariant,
    MaxFileChars,
    Chars,
    Body,
    ContentType,
    Subject,
    Importance,
    Reaction,
    Topic,
}

struct Spec {
    name: &'static str,
    description: &'static str,
    access: Access,
    fields: &'static [(&'static str, Field)],
    required: &'static [&'static str],
}

const fn count(max: u64, default: u64) -> Field {
    Field::Count { max, default }
}

const SPECS: &[Spec] = &[
    Spec {
        name: "teams_search",
        description: "Search Teams messages. Supports Teams search operators; sender, after and before add filters. Returns message IDs, links and offset pagination.",
        access: Access::ReadOnly,
        fields: &[
            ("query", Field::Query),
            ("from", Field::Offset),
            ("size", count(200, 10)),
            ("maxResults", Field::Bound),
            ("sender", Field::Sender),
            ("after", Field::Day),
            ("before", Field::Day),
        ],
        required: &["query"],
    },
    Spec {
        name: "teams_search_people",
        description: "Find people by name or email.",
        access: Access::ReadOnly,
        fields: &[("query", Field::Query), ("limit", count(200, 10))],
        required: &["query"],
    },
    Spec {
        name: "teams_find_channel",
        description: "Find matching channels among teams you belong to. Organisation-wide discovery is not included.",
        access: Access::ReadOnly,
        fields: &[("query", Field::Query), ("limit", count(200, 10))],
        required: &["query"],
    },
    Spec {
        name: "teams_get_person",
        description: "Resolve 1–100 Teams MRIs to people profiles.",
        access: Access::ReadOnly,
        fields: &[("mris", Field::Mris)],
        required: &["mris"],
    },
    Spec {
        name: "teams_list_chats",
        description: "List recent conversations (up to 200), including chats, meetings and channels.",
        access: Access::ReadOnly,
        fields: &[("limit", count(200, 20))],
        required: &[],
    },
    Spec {
        name: "teams_get_message",
        description: "Read one message by conversation and message ID.",
        access: Access::ReadOnly,
        fields: &[
            ("conversationId", Field::Id),
            ("messageId", Field::Id),
            ("maxContentChars", Field::Chars),
        ],
        required: &["conversationId", "messageId"],
    },
    Spec {
        name: "teams_get_thread",
        description: "Read a page of conversation messages without marking them read. Use threadRootId for channel replies; pass olderCursor back as cursor to read older messages.",
        access: Access::ReadOnly,
        fields: &[
            ("conversationId", Field::Id),
            ("threadRootId", Field::Id),
            ("limit", count(200, 20)),
            ("cursor", Field::Cursor),
            ("since", Field::Time),
            ("until", Field::Time),
            ("maxContentChars", Field::Chars),
        ],
        required: &["conversationId"],
    },
    Spec {
        name: "teams_get_unread",
        description: "Inspect unread status within the 200 most recent conversations. includeMessages also returns up to messageLimit unread messages and their count for up to maxConversations conversations.",
        access: Access::ReadOnly,
        fields: &[
            ("conversationId", Field::Id),
            ("includeMessages", Field::Flag),
            ("messageLimit", count(50, 10)),
            ("maxConversations", count(20, 10)),
        ],
        required: &[],
    },
    Spec {
        name: "teams_get_activity",
        description: "Read the activity feed: mentions, replies and reactions. mentionsOnly limits it to mentions.",
        access: Access::ReadOnly,
        fields: &[
            ("limit", count(200, 20)),
            ("mentionsOnly", Field::Flag),
            ("cursor", Field::Cursor),
        ],
        required: &[],
    },
    Spec {
        name: "teams_get_followed_threads",
        description: "List threads you follow.",
        access: Access::ReadOnly,
        fields: &[("limit", count(200, 20))],
        required: &[],
    },
    Spec {
        name: "teams_get_favorites",
        description: "List pinned (favorite) conversations.",
        access: Access::ReadOnly,
        fields: &[],
        required: &[],
    },
    Spec {
        name: "teams_get_chat",
        description: "Find the 1:1 chat conversation ID for a person (MRI or user ID) among recent conversations.",
        access: Access::ReadOnly,
        fields: &[("person", Field::Person)],
        required: &["person"],
    },
    Spec {
        name: "teams_list_teams",
        description: "List the teams you belong to and their channels.",
        access: Access::ReadOnly,
        fields: &[("limit", count(200, 50))],
        required: &[],
    },
    Spec {
        name: "teams_get_frequent_contacts",
        description: "List people you chat with most, from recent conversations.",
        access: Access::ReadOnly,
        fields: &[("limit", count(50, 10))],
        required: &[],
    },
    Spec {
        name: "teams_get_shared_files",
        description: "List files and links shared in a conversation. Default scans one page of messages (pass olderCursor back as cursor); set indexed=true to query Teams' Substrate AllFiles index directly.",
        access: Access::ReadOnly,
        fields: &[
            ("conversationId", Field::Id),
            ("threadRootId", Field::Id),
            ("limit", count(200, 100)),
            ("cursor", Field::Cursor),
            ("indexed", Field::Flag),
        ],
        required: &["conversationId"],
    },
    Spec {
        name: "teams_open_link",
        description: "Read the message behind a Teams message link (https://teams.microsoft.com/l/message/...).",
        access: Access::ReadOnly,
        fields: &[("url", Field::Link), ("maxContentChars", Field::Chars)],
        required: &["url"],
    },
    Spec {
        name: "teams_get_file",
        description: "Inspect or download a Teams inline image (*.asm.skype.com, *.asyncgw.teams.microsoft.com) or SharePoint/OneDrive file (via Microsoft Graph). In auto mode: images return native MCP image blocks, text/code files return bounded UTF-8 text, and binary files return metadata. Use mode=\"download\" to save a private local file (up to 8 MiB) or variant=\"preview\" for scaled thumbnails.",
        access: Access::ReadOnly,
        fields: &[
            ("url", Field::FileUrl),
            ("mode", Field::FileMode),
            ("variant", Field::FileVariant),
            ("maxChars", Field::MaxFileChars),
        ],
        required: &["url"],
    },
    Spec {
        name: "teams_get_presence",
        description: "Get the current user's Teams availability and activity status.",
        access: Access::ReadOnly,
        fields: &[],
        required: &[],
    },
    Spec {
        name: "teams_list_saved",
        description: "List messages you have saved (bookmarked) in Teams.",
        access: Access::ReadOnly,
        fields: &[("limit", count(200, 20)), ("cursor", Field::Cursor)],
        required: &[],
    },
    Spec {
        name: "teams_list_drafts",
        description: "List active Teams drafts (both regular roamed drafts and scheduled drafts).",
        access: Access::ReadOnly,
        fields: &[("limit", count(200, 50))],
        required: &[],
    },
    Spec {
        name: "teams_send_message",
        description: "Send a message to a Teams chat or channel. Supports Markdown formatting (bold, italic, code, lists, links, @[Name](8:orgid:...) mentions), channel thread replies (threadRootId), and quote-replies (quoteMessageId). Prefer teams_create_draft when the user has not explicitly asked to send immediately.",
        access: Access::WriteAdditive,
        fields: &[
            ("conversationId", Field::Id),
            ("content", Field::Body),
            ("threadRootId", Field::Id),
            ("quoteMessageId", Field::Id),
            ("contentType", Field::ContentType),
            ("subject", Field::Subject),
            ("importance", Field::Importance),
        ],
        required: &["conversationId", "content"],
    },
    Spec {
        name: "teams_update_message",
        description: "Edit the content of an existing message you sent in Teams.",
        access: Access::DestructiveIdempotent,
        fields: &[
            ("conversationId", Field::Id),
            ("messageId", Field::Id),
            ("content", Field::Body),
            ("threadRootId", Field::Id),
            ("contentType", Field::ContentType),
            ("subject", Field::Subject),
        ],
        required: &["conversationId", "messageId", "content"],
    },
    Spec {
        name: "teams_delete_message",
        description: "Soft-delete a message you sent in Teams.",
        access: Access::DestructiveIdempotent,
        fields: &[
            ("conversationId", Field::Id),
            ("messageId", Field::Id),
            ("threadRootId", Field::Id),
        ],
        required: &["conversationId", "messageId"],
    },
    Spec {
        name: "teams_create_draft",
        description: "Create a native Teams draft visible in the Teams client. Without scheduleAt, creates a RegularDraft that is NOT sent automatically. WARNING: passing scheduleAt (RFC 3339 timestamp) creates a ScheduledDraft that Teams automatically sends at that time unless edited or deleted.",
        access: Access::WriteAdditive,
        fields: &[
            ("conversationId", Field::Id),
            ("content", Field::Body),
            ("threadRootId", Field::Id),
            ("contentType", Field::ContentType),
            ("subject", Field::Subject),
            ("scheduleAt", Field::ScheduleTime),
        ],
        required: &["conversationId", "content"],
    },
    Spec {
        name: "teams_update_draft",
        description: "Update an existing Teams draft's content, target, or schedule. Preserves the existing draft's target conversation and schedule when conversationId or scheduleAt are omitted.",
        access: Access::WriteOverwrite,
        fields: &[
            ("draftId", Field::Id),
            ("content", Field::Body),
            ("conversationId", Field::Id),
            ("threadRootId", Field::Id),
            ("contentType", Field::ContentType),
            ("subject", Field::Subject),
            ("scheduleAt", Field::ScheduleTime),
        ],
        required: &["draftId", "content"],
    },
    Spec {
        name: "teams_delete_draft",
        description: "Delete a Teams draft by draftId.",
        access: Access::DestructiveIdempotent,
        fields: &[("draftId", Field::Id)],
        required: &["draftId"],
    },
    Spec {
        name: "teams_add_reaction",
        description: "Add an emoji reaction (e.g., like, heart, laugh, surprised, sad, angry) to a Teams message.",
        access: Access::WriteIdempotent,
        fields: &[
            ("conversationId", Field::Id),
            ("messageId", Field::Id),
            ("reaction", Field::Reaction),
            ("threadRootId", Field::Id),
        ],
        required: &["conversationId", "messageId", "reaction"],
    },
    Spec {
        name: "teams_remove_reaction",
        description: "Remove your emoji reaction from a Teams message.",
        access: Access::DestructiveIdempotent,
        fields: &[
            ("conversationId", Field::Id),
            ("messageId", Field::Id),
            ("reaction", Field::Reaction),
            ("threadRootId", Field::Id),
        ],
        required: &["conversationId", "messageId", "reaction"],
    },
    Spec {
        name: "teams_mark_read",
        description: "Mark a conversation as read up to the specified numeric messageId.",
        access: Access::WriteIdempotent,
        fields: &[
            ("conversationId", Field::Id),
            ("messageId", Field::NumericId),
        ],
        required: &["conversationId", "messageId"],
    },
    Spec {
        name: "teams_save_message",
        description: "Save (bookmark) a Teams message to your Saved list.",
        access: Access::WriteIdempotent,
        fields: &[
            ("conversationId", Field::Id),
            ("messageId", Field::NumericId),
            ("threadRootId", Field::Id),
        ],
        required: &["conversationId", "messageId"],
    },
    Spec {
        name: "teams_unsave_message",
        description: "Remove a Teams message from your Saved (bookmarked) list.",
        access: Access::DestructiveIdempotent,
        fields: &[
            ("conversationId", Field::Id),
            ("messageId", Field::NumericId),
            ("threadRootId", Field::Id),
        ],
        required: &["conversationId", "messageId"],
    },
    Spec {
        name: "teams_create_group_chat",
        description: "Create a new Teams group chat with 2 or more other people (MRIs or user IDs) and an optional topic.",
        access: Access::WriteAdditive,
        fields: &[("members", Field::GroupMembers), ("topic", Field::Topic)],
        required: &["members"],
    },
];

const MESSAGE_VIEW: &str = "msnp24Equivalent|supportsMessageProperties";

pub struct Operation {
    spec: &'static Spec,
    args: Map<String, Value>,
}

impl Operation {
    pub fn parse(name: &str, args: Value) -> Result<Self, String> {
        let spec = SPECS
            .iter()
            .find(|spec| spec.name == name)
            .ok_or("Unknown Teams tool")?;
        let args = args
            .as_object()
            .ok_or("Arguments must be an object")?
            .clone();
        if args
            .keys()
            .any(|key| !spec.fields.iter().any(|(field, _)| field == key))
        {
            return Err("Unexpected argument; consult the tool's input schema".into());
        }
        if spec.required.iter().any(|key| !args.contains_key(*key)) {
            return Err("Missing required argument; consult the tool's input schema".into());
        }
        let indexed_shared = spec.name == "teams_get_shared_files"
            && args.get("indexed").and_then(Value::as_bool) == Some(true);
        for (key, field) in spec.fields {
            if let Some(value) = args.get(*key) {
                if indexed_shared && *key == "cursor" {
                    let text = value.as_str().ok_or("Text arguments must be strings")?;
                    if text.trim().is_empty()
                        || text.len() > 8192
                        || text.chars().any(char::is_control)
                    {
                        return Err(
                            "cursor must be a bounded string without control characters".into()
                        );
                    }
                    continue;
                }
                validate(*field, value)?;
            }
        }
        Ok(Self { spec, args })
    }

    pub fn name(&self) -> &'static str {
        self.spec.name
    }

    pub fn args(&self) -> &Map<String, Value> {
        &self.args
    }

    /// Whether building the initial API request requires the caller's profile (`oid`, `tid`, `displayName`).
    pub fn needs_profile(&self) -> bool {
        matches!(
            self.spec.name,
            "teams_send_message"
                | "teams_update_message"
                | "teams_create_draft"
                | "teams_update_draft"
                | "teams_create_group_chat"
        ) || (self.spec.name == "teams_get_shared_files" && self.flag("indexed"))
    }

    /// Builds the first request(s) using the caller's profile when required.
    /// Single source of truth for request dispatch — no wildcard fallback.
    pub fn requests_with_profile(&self, profile: &Value) -> Vec<ApiRequest> {
        match self.spec.name {
            "teams_search" => vec![self.search_request()],
            "teams_search_people" => vec![self.people_request()],
            "teams_find_channel" | "teams_list_teams" => vec![teams_request()],
            "teams_get_person" => vec![profiles_request(self.args["mris"].clone())],
            "teams_get_message" => {
                vec![self.message_request(self.text("conversationId"), self.text("messageId"))]
            }
            "teams_open_link" => {
                let (conversation, message) = parse_link(self.text("url")).unwrap_or_default();
                vec![self.message_request(&conversation, &message)]
            }
            "teams_get_thread" => vec![self.thread_request()],
            "teams_get_shared_files" if self.flag("indexed") => {
                let oid = profile["id"].as_str().unwrap_or("");
                let tid = profile["tenantId"].as_str().unwrap_or("");
                let mut query = vec![
                    ("ThreadId".into(), self.text("conversationId").to_owned()),
                    ("ItemTypes".into(), "File".into()),
                    ("ItemTypes".into(), "Link".into()),
                    ("PageSize".into(), self.number("limit").to_string()),
                ];
                let cursor = self.text("cursor");
                if !cursor.is_empty() {
                    query.push(("SkipToken".into(), cursor.to_owned()));
                }
                vec![request(
                    "substrate",
                    &format!("/AllFiles/api/users('OID%3A{oid}%40{tid}')/AllShared"),
                    "GET",
                    query,
                    None,
                )]
            }
            "teams_get_shared_files" => vec![self.thread_request()],
            "teams_get_activity" => {
                let feed = if self.flag("mentionsOnly") {
                    "48:mentions"
                } else {
                    "48:notifications"
                };
                vec![self.feed_request(feed)]
            }
            "teams_get_followed_threads" => vec![self.feed_request("48:threads")],
            "teams_get_favorites" => vec![request(
                "csa",
                "/api/v1/teams/users/me/conversationFolders",
                "GET",
                vec![
                    (
                        "supportsAdditionalSystemGeneratedFolders".into(),
                        "true".into(),
                    ),
                    ("supportsSliceItems".into(), "true".into()),
                ],
                None,
            )],
            "teams_list_chats" => vec![conversations_request(self.number("limit"))],
            "teams_get_unread" | "teams_get_chat" | "teams_get_frequent_contacts" => {
                vec![conversations_request(200)]
            }
            "teams_get_presence" => {
                vec![request("presence", "/v1/me/presence", "GET", vec![], None)]
            }
            "teams_list_saved" => vec![self.feed_request("48:saved")],
            "teams_list_drafts" => vec![write_ops::build_list_drafts_request(self.number("limit"))],
            "teams_send_message" => {
                write_ops::build_send_message_request(&self.args, None, profile)
                    .map(|r| vec![r])
                    .unwrap_or_default()
            }
            "teams_update_message" => write_ops::build_update_message_request(&self.args, profile)
                .map(|r| vec![r])
                .unwrap_or_default(),
            "teams_delete_message" => vec![write_ops::build_delete_message_request(&self.args)],
            "teams_create_draft" => write_ops::build_create_draft_request(&self.args, profile)
                .map(|r| vec![r])
                .unwrap_or_default(),
            "teams_update_draft" => {
                let format =
                    ContentFormat::parse(self.args.get("contentType").and_then(Value::as_str))
                        .unwrap_or(ContentFormat::Auto);
                write_ops::build_draft_update_from_existing(
                    self.text("draftId"),
                    self.text("content"),
                    self.args.get("conversationId").and_then(Value::as_str),
                    self.args.get("threadRootId").and_then(Value::as_str),
                    format,
                    self.args.get("subject").and_then(Value::as_str),
                    self.args.get("scheduleAt").and_then(Value::as_str),
                    None,
                    profile,
                )
                .map(|r| vec![r])
                .unwrap_or_default()
            }
            "teams_delete_draft" => {
                vec![write_ops::build_delete_draft_request(self.text("draftId"))]
            }
            "teams_add_reaction" => vec![write_ops::build_reaction_request(&self.args, true)],
            "teams_remove_reaction" => vec![write_ops::build_reaction_request(&self.args, false)],
            "teams_mark_read" => vec![write_ops::build_mark_read_request(&self.args)],
            "teams_save_message" => vec![write_ops::build_save_message_request(&self.args, true)],
            "teams_unsave_message" => {
                vec![write_ops::build_save_message_request(&self.args, false)]
            }
            "teams_create_group_chat" => {
                write_ops::build_create_group_chat_request(&self.args, profile)
                    .map(|r| vec![r])
                    .unwrap_or_default()
            }
            _ => Vec::new(),
        }
    }

    /// The first request. Delegates to `requests_with_profile(&Value::Null)`.
    pub fn requests(&self) -> Vec<ApiRequest> {
        self.requests_with_profile(&Value::Null)
    }

    /// Dependent reads, sent together in one bridge batch after the first response.
    pub fn follow_up(
        &self,
        responses: &[Value],
        profile: &Value,
    ) -> Result<Vec<ApiRequest>, String> {
        let Some(first) = responses.first() else {
            return Ok(Vec::new());
        };
        Ok(match self.spec.name {
            "teams_get_unread" if self.flag("includeMessages") => normalize::unread_targets(
                first,
                profile,
                self.args.get("conversationId").and_then(Value::as_str),
            )?
            .into_iter()
            .take(self.number("maxConversations"))
            .map(|(conversation, read)| {
                let mut query = message_query(self.number("messageLimit"));
                query.push(("startTime".into(), read.saturating_add(1).to_string()));
                request(
                    "chat",
                    &format!("{}/messages", conversation_path(conversation)),
                    "GET",
                    query,
                    None,
                )
            })
            .collect(),
            "teams_get_favorites" if normalize::favorite_ids(first)?.next().is_some() => {
                vec![conversations_request(200)]
            }
            "teams_get_frequent_contacts" => {
                let mris = normalize::contact_candidates(first, profile, self.number("limit"))?;
                if mris.is_empty() {
                    Vec::new()
                } else {
                    vec![profiles_request(json!(mris))]
                }
            }
            _ => Vec::new(),
        })
    }

    pub fn finish(&self, responses: Vec<Value>, profile: &Value) -> Result<Value, String> {
        let (first, rest) = responses
            .split_first()
            .ok_or("Expected a Teams API response")?;
        let options = Options {
            max_chars: self
                .args
                .get("maxContentChars")
                .and_then(Value::as_u64)
                .map(|n| n as usize),
            since: self
                .args
                .get("since")
                .and_then(Value::as_str)
                .and_then(epoch_millis),
            until: self
                .args
                .get("until")
                .and_then(Value::as_str)
                .and_then(epoch_millis),
        };
        let result = match self.spec.name {
            "teams_search" => normalize::search(first, self.number("from"), self.search_size()),
            "teams_search_people" => normalize::people(first, self.number("limit")),
            "teams_find_channel" => {
                normalize::channels(first, self.text("query"), self.number("limit"))
            }
            "teams_get_person" => {
                normalize::profiles(first, self.args["mris"].as_array().map_or(0, Vec::len))
            }
            "teams_list_chats" => normalize::chats(first, self.number("limit")),
            "teams_get_message" => {
                normalize::message(first, self.text("conversationId"), &options, true)
            }
            "teams_open_link" => {
                let (conversation, _) = parse_link(self.text("url")).ok_or("Invalid Teams link")?;
                normalize::message(first, &conversation, &options, true)
            }
            "teams_get_thread" => normalize::thread(
                first,
                self.text("conversationId"),
                self.number("limit"),
                &options,
            ),
            "teams_get_unread" => normalize::unread(
                first,
                profile,
                self.args.get("conversationId").and_then(Value::as_str),
                rest,
                self.number("messageLimit"),
            ),
            "teams_get_activity" | "teams_get_followed_threads" => {
                normalize::activity(first, self.number("limit"))
            }
            "teams_get_favorites" => normalize::favorites(first, rest.first()),
            "teams_get_chat" => normalize::one_on_one(first, profile, self.text("person")),
            "teams_list_teams" => normalize::teams(first, self.number("limit")),
            "teams_get_frequent_contacts" => {
                normalize::contacts(first, profile, self.number("limit"), rest.first())
            }
            "teams_get_shared_files" => {
                if self.flag("indexed") {
                    normalize::all_files(first, self.text("conversationId"))
                } else {
                    normalize::shared_files(first, self.text("conversationId"))
                }
            }
            "teams_get_presence" => write_ops::normalize_presence(first),
            "teams_list_saved" => {
                normalize::thread(first, "48:saved", self.number("limit"), &options)
            }
            "teams_list_drafts" => {
                write_ops::normalize_drafts(first, profile, self.number("limit"))
            }
            "teams_send_message" => {
                let message_id = write_ops::extract_created_id(first);
                let conv = self.text("conversationId");
                let root = self.args.get("threadRootId").and_then(Value::as_str);
                let link = message_id
                    .as_deref()
                    .map(|id| normalize::web_url(conv, id, root));
                Ok(json!({
                    "conversationId": conv,
                    "threadRootId": root,
                    "messageId": message_id,
                    "webUrl": link,
                }))
            }
            "teams_update_message" => Ok(json!({
                "conversationId": self.text("conversationId"),
                "threadRootId": self.args.get("threadRootId").and_then(Value::as_str),
                "messageId": self.text("messageId"),
                "updated": true,
            })),
            "teams_delete_message" => Ok(json!({
                "conversationId": self.text("conversationId"),
                "threadRootId": self.args.get("threadRootId").and_then(Value::as_str),
                "messageId": self.text("messageId"),
                "deleted": true,
            })),
            "teams_create_draft" => {
                let draft_id = write_ops::extract_created_id(first);
                let scheduled = self.args.get("scheduleAt").and_then(Value::as_str);
                Ok(json!({
                    "draftId": draft_id,
                    "draftType": if scheduled.is_some() { "ScheduledDraft" } else { "RegularDraft" },
                    "conversationId": self.text("conversationId"),
                    "threadRootId": self.args.get("threadRootId").and_then(Value::as_str),
                    "scheduledAt": scheduled,
                }))
            }
            "teams_update_draft" => Ok(json!({
                "draftId": self.text("draftId"),
                "conversationId": self.args.get("conversationId").and_then(Value::as_str),
                "threadRootId": self.args.get("threadRootId").and_then(Value::as_str),
                "scheduledAt": self.args.get("scheduleAt").and_then(Value::as_str),
                "updated": true,
            })),
            "teams_delete_draft" => Ok(json!({
                "draftId": self.text("draftId"),
                "deleted": true,
            })),
            "teams_add_reaction" => Ok(json!({
                "conversationId": self.text("conversationId"),
                "messageId": self.text("messageId"),
                "reaction": self.text("reaction"),
                "added": true,
            })),
            "teams_remove_reaction" => Ok(json!({
                "conversationId": self.text("conversationId"),
                "messageId": self.text("messageId"),
                "reaction": self.text("reaction"),
                "removed": true,
            })),
            "teams_mark_read" => Ok(json!({
                "conversationId": self.text("conversationId"),
                "readUpTo": self.text("messageId"),
            })),
            "teams_save_message" => Ok(json!({
                "conversationId": self.text("conversationId"),
                "messageId": self.text("messageId"),
                "saved": true,
            })),
            "teams_unsave_message" => Ok(json!({
                "conversationId": self.text("conversationId"),
                "messageId": self.text("messageId"),
                "saved": false,
            })),
            "teams_create_group_chat" => {
                let conversation_id = write_ops::extract_created_id(first)
                    .ok_or("Teams did not return the created group chat ID")?;
                Ok(json!({
                    "conversationId": conversation_id,
                    "topic": self.args.get("topic").and_then(Value::as_str),
                }))
            }
            _ => Err("Unknown Teams tool".into()),
        }?;
        Ok(normalize::compact(result))
    }

    fn text(&self, key: &str) -> &str {
        self.args.get(key).and_then(Value::as_str).unwrap_or("")
    }

    fn flag(&self, key: &str) -> bool {
        self.args.get(key).and_then(Value::as_bool).unwrap_or(false)
    }

    /// A validated integer argument, or the schema default for the tool.
    fn number(&self, key: &str) -> usize {
        let default = self
            .spec
            .fields
            .iter()
            .find_map(|(name, field)| match field {
                Field::Count { default, .. } if *name == key => Some(*default),
                Field::Bound if *name == key => Some(200),
                _ => None,
            })
            .unwrap_or(0);
        self.args
            .get(key)
            .and_then(Value::as_u64)
            .unwrap_or(default) as usize
    }

    fn search_size(&self) -> usize {
        self.number("size").min(self.number("maxResults"))
    }

    fn search_request(&self) -> ApiRequest {
        let query = self.text("query");
        let mut filters = String::new();
        if let Some(sender) = self.args.get("sender").and_then(Value::as_str) {
            filters.push_str(&format!(" AND from:\"{sender}\""));
        }
        for (key, operator) in [("after", ">="), ("before", "<=")] {
            if let Some(day) = self.args.get(key).and_then(Value::as_str) {
                filters.push_str(&format!(" AND sent{operator}{day}"));
            }
        }
        let body = json!({"entityRequests":[{"entityType":"Message", "contentSources":["Teams"], "propertySet":"Optimized", "fields":["Extension_SkypeSpaces_ConversationPost_Extension_FromSkypeInternalId_String", "Extension_SkypeSpaces_ConversationPost_Extension_ThreadType_String", "Extension_SkypeSpaces_ConversationPost_Extension_SkypeGroupId_String"], "query":{"queryString":format!("({query}){filters} AND NOT (isClientSoftDeleted:TRUE)"),"displayQueryString":query}, "from":self.number("from"),"size":self.search_size(),"topResultsCount":0}], "scenario":{"Name":"powerbar","Dimensions":[{"DimensionName":"QueryType","DimensionValue":"Messages"},{"DimensionName":"FormFactor","DimensionValue":"general.web.reactSearch"}]},"timezone":"UTC"});
        request(
            "substrate",
            "/searchservice/api/v2/query",
            "POST",
            vec![],
            Some(body),
        )
    }

    fn people_request(&self) -> ApiRequest {
        let query = self.text("query");
        let body = json!({"EntityRequests":[{"Query":{"QueryString":query,"DisplayQueryString":query},"EntityType":"People","Size":self.number("limit"),"Fields":["Id","MRI","DisplayName","EmailAddresses","GivenName","Surname","JobTitle","Department","CompanyName"]}]});
        request(
            "substrate",
            "/search/api/v1/suggestions",
            "POST",
            vec![("scenario".into(), "powerbar".into())],
            Some(body),
        )
    }

    fn message_request(&self, conversation: &str, message: &str) -> ApiRequest {
        request(
            "chat",
            &format!(
                "{}/messages/{}",
                conversation_path(conversation),
                segment(message)
            ),
            "GET",
            vec![("view".into(), MESSAGE_VIEW.into())],
            None,
        )
    }

    fn thread_request(&self) -> ApiRequest {
        let id = match self.args.get("threadRootId").and_then(Value::as_str) {
            Some(root) => format!("{};messageid={root}", self.text("conversationId")),
            None => self.text("conversationId").to_owned(),
        };
        let mut query = cursor_query(self.text("cursor")).unwrap_or_default();
        query.extend(message_query(self.number("limit")));
        if let Some(since) = self
            .args
            .get("since")
            .and_then(Value::as_str)
            .and_then(epoch_millis)
        {
            query.retain(|(key, _)| key != "startTime");
            query.push(("startTime".into(), since.to_string()));
        }
        request(
            "chat",
            &format!("{}/messages", conversation_path(&id)),
            "GET",
            query,
            None,
        )
    }

    fn feed_request(&self, feed: &str) -> ApiRequest {
        let mut query = cursor_query(self.text("cursor")).unwrap_or_default();
        query.extend(message_query(self.number("limit")));
        request(
            "chat",
            &format!("{}/messages", conversation_path(feed)),
            "GET",
            query,
            None,
        )
    }
}

fn validate(field: Field, value: &Value) -> Result<(), String> {
    let text = || -> Result<&str, String> {
        let text = value.as_str().ok_or("Text arguments must be strings")?;
        if text.trim().is_empty() || text.chars().any(char::is_control) {
            return Err(
                "Text arguments must be nonempty, bounded, and contain no control characters"
                    .into(),
            );
        }
        Ok(text)
    };
    let bounded = |max: usize| -> Result<&str, String> {
        let text = text()?;
        if text.len() > max {
            return Err(
                "Text arguments must be nonempty, bounded, and contain no control characters"
                    .into(),
            );
        }
        Ok(text)
    };
    match field {
        Field::Query => bounded(4000).map(drop),
        Field::Id => match bounded(8192)? {
            "." | ".." => Err(
                "Text arguments must be nonempty, bounded, and contain no control characters"
                    .into(),
            ),
            _ => Ok(()),
        },
        Field::NumericId => {
            let id = bounded(32)?;
            if !id.bytes().all(|b| b.is_ascii_digit()) {
                return Err("messageId must be a numeric Teams message ID".into());
            }
            Ok(())
        }
        Field::Cursor => cursor_query(bounded(8192)?).map(drop),
        Field::Count { max, .. } => integer(value, 1, max),
        Field::Bound => integer(value, 1, 200),
        Field::Offset => integer(value, 0, 1_000_000),
        Field::Chars => integer(value, 50, 100_000),
        Field::MaxFileChars => integer(value, 100, 100_000),
        Field::Flag => value
            .as_bool()
            .map(drop)
            .ok_or_else(|| "Flags must be true or false".into()),
        Field::Mris => validate_mris(value),
        Field::GroupMembers => validate_group_members(value),
        Field::Day => match bounded(10)? {
            day if parse_day(day).is_some() => Ok(()),
            _ => Err("Dates must use YYYY-MM-DD".into()),
        },
        Field::Time => epoch_millis(bounded(40)?)
            .map(drop)
            .ok_or_else(|| "Times must use YYYY-MM-DD or ISO 8601".into()),
        Field::ScheduleTime => {
            let raw = bounded(40)?;
            raw.parse::<jiff::Timestamp>().map(drop).map_err(|_| {
                "scheduleAt must be an RFC 3339 timestamp (e.g. 2026-12-25T15:00:00Z)".into()
            })
        }
        Field::Sender => match bounded(200)? {
            sender if sender.contains(['"', '\\']) => {
                Err("sender must not contain quotes or backslashes".into())
            }
            _ => Ok(()),
        },
        Field::Person => person_id(bounded(300)?)
            .map(drop)
            .ok_or_else(|| "person must be an 8:orgid: MRI or a user ID".into()),
        Field::Link => parse_link(bounded(8192)?)
            .map(drop)
            .ok_or_else(|| "url must be a https://teams.microsoft.com/l/message/... link".into()),
        Field::FileUrl => media::parse_file_target(bounded(8192)?)
            .map(drop)
            .map_err(|e| e.message),
        Field::FileMode => match bounded(16)? {
            "auto" | "metadata" | "download" => Ok(()),
            _ => Err("mode must be auto, metadata, or download".into()),
        },
        Field::FileVariant => match bounded(16)? {
            "original" | "preview" => Ok(()),
            _ => Err("variant must be original or preview".into()),
        },
        Field::Body => {
            let body = value.as_str().ok_or("content must be a string")?;
            if body.trim().is_empty()
                || body.len() > 28_000
                || body
                    .chars()
                    .any(|c| c.is_control() && !matches!(c, '\n' | '\r' | '\t'))
            {
                return Err(
                    "content must be nonempty, at most 28000 bytes, and contain no disallowed control characters"
                        .into(),
                );
            }
            Ok(())
        }
        Field::ContentType => ContentFormat::parse(Some(bounded(16)?)).map(drop),
        Field::Subject => bounded(300).map(drop),
        Field::Importance => match bounded(16)? {
            "normal" | "high" | "urgent" => Ok(()),
            _ => Err("importance must be normal, high, or urgent".into()),
        },
        Field::Reaction => {
            let rx = bounded(64)?;
            if rx.chars().any(char::is_whitespace) {
                return Err("reaction must not contain whitespace".into());
            }
            Ok(())
        }
        Field::Topic => bounded(250).map(drop),
    }
}

fn validate_group_members(value: &Value) -> Result<(), String> {
    let items = value.as_array().ok_or("members must be an array")?;
    if items.len() < 2 || items.len() > 50 {
        return Err("Provide 2–50 distinct member IDs or MRIs for a group chat".into());
    }
    let mut seen = Vec::new();
    for item in items {
        let Some(raw) = item.as_str() else {
            return Err("Each member must be a string MRI or user ID".into());
        };
        let id = person_id(raw).ok_or("Each member must be an 8:orgid: MRI or a user ID")?;
        if !seen.contains(&id) {
            seen.push(id);
        }
    }
    if seen.len() < 2 {
        return Err("Provide at least 2 distinct members for a group chat".into());
    }
    Ok(())
}

fn integer(value: &Value, min: u64, max: u64) -> Result<(), String> {
    let number = value
        .as_u64()
        .ok_or("Numeric arguments must be nonnegative integers")?;
    if !(min..=max).contains(&number) {
        return Err(format!("Numeric argument must be {min}–{max}"));
    }
    Ok(())
}

fn validate_mris(value: &Value) -> Result<(), String> {
    let mris = value.as_array().ok_or("mris must be an array")?;
    if mris.is_empty() || mris.len() > 100 {
        return Err("Provide 1–100 MRIs".into());
    }
    if mris.iter().any(|mri| {
        mri.as_str().is_none_or(|mri| {
            !mri.starts_with("8:") || mri.len() > 300 || mri.chars().any(char::is_control)
        })
    }) {
        return Err("Each MRI must start with 8: and contain at most 300 characters".into());
    }
    Ok(())
}

fn parse_day(value: &str) -> Option<jiff::civil::Date> {
    let bytes = value.as_bytes();
    if bytes.len() != 10
        || bytes[4] != b'-'
        || bytes[7] != b'-'
        || !bytes[..4]
            .iter()
            .chain(&bytes[5..7])
            .chain(&bytes[8..10])
            .all(u8::is_ascii_digit)
    {
        return None;
    }
    value.parse().ok()
}

/// Milliseconds since the epoch for `YYYY-MM-DD` (UTC midnight) or an RFC 3339 time.
pub(crate) fn epoch_millis(value: &str) -> Option<i64> {
    if !value.contains('[')
        && let Ok(time) = value.parse::<jiff::Timestamp>()
    {
        return Some(time.as_millisecond());
    }
    let day = parse_day(value)?;
    jiff::tz::Offset::UTC
        .to_timestamp(day.at(0, 0, 0, 0))
        .ok()
        .map(jiff::Timestamp::as_millisecond)
}

/// A lower-case user ID from `8:orgid:<id>` or `<id>`.
pub(crate) fn person_id(value: &str) -> Option<String> {
    let id = value.strip_prefix("8:orgid:").unwrap_or(value);
    let valid = id.len() == 36
        && id.char_indices().all(|(index, c)| {
            if [8, 13, 18, 23].contains(&index) {
                c == '-'
            } else {
                c.is_ascii_hexdigit()
            }
        });
    valid.then(|| id.to_ascii_lowercase())
}

/// Conversation ID and message ID from a Teams message link.
pub(crate) fn parse_link(value: &str) -> Option<(String, String)> {
    let url = url::Url::parse(value).ok()?;
    if url.scheme() != "https"
        || !url.username().is_empty()
        || url.password().is_some()
        || url.port().is_some()
        || !matches!(
            url.host_str(),
            Some("teams.microsoft.com" | "teams.cloud.microsoft")
        )
    {
        return None;
    }
    let mut segments = url.path_segments()?;
    if segments.next()? != "l" || segments.next()? != "message" {
        return None;
    }
    let conversation = decode_path_segment(segments.next()?)?;
    let message = segments.next()?.to_owned();
    let usable = |text: &str| {
        !text.is_empty()
            && text.len() <= 8192
            && !text.chars().any(char::is_control)
            && !matches!(text, "." | "..")
    };
    if !usable(&conversation) || !message.bytes().all(|b| b.is_ascii_digit()) || message.is_empty()
    {
        return None;
    }
    Some((conversation, message))
}

fn decode_path_segment(value: &str) -> Option<String> {
    let bytes = value.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' {
            let hi = (bytes.get(index + 1).copied()? as char).to_digit(16)?;
            let lo = (bytes.get(index + 2).copied()? as char).to_digit(16)?;
            decoded.push(((hi << 4) | lo) as u8);
            index += 3;
        } else {
            decoded.push(bytes[index]);
            index += 1;
        }
    }
    String::from_utf8(decoded).ok()
}

fn request(
    service: &str,
    path: &str,
    method: &str,
    query: Vec<(String, String)>,
    body: Option<Value>,
) -> ApiRequest {
    ApiRequest {
        service: service.into(),
        path: path.into(),
        method: method.into(),
        query,
        body,
    }
}

fn conversations_request(page_size: usize) -> ApiRequest {
    request(
        "chat",
        "/v1/users/ME/conversations",
        "GET",
        vec![
            ("view".into(), "msnp24Equivalent".into()),
            ("pageSize".into(), page_size.to_string()),
        ],
        None,
    )
}

fn teams_request() -> ApiRequest {
    request(
        "csa",
        "/api/v3/teams/users/me",
        "GET",
        vec![
            ("isPrefetch".into(), "false".into()),
            ("enableMembershipSummary".into(), "true".into()),
        ],
        None,
    )
}

fn profiles_request(mris: Value) -> ApiRequest {
    request(
        "profile",
        "/beta/users/fetchShortProfile",
        "POST",
        vec![
            ("isMailAddress".into(), "false".into()),
            ("enableGuest".into(), "true".into()),
            ("skypeTeamsInfo".into(), "true".into()),
        ],
        Some(mris),
    )
}

fn message_query(page_size: usize) -> Vec<(String, String)> {
    vec![
        ("view".into(), MESSAGE_VIEW.into()),
        ("pageSize".into(), page_size.to_string()),
    ]
}

fn conversation_path(id: &str) -> String {
    format!("/v1/users/ME/conversations/{}", segment(id))
}

pub(crate) fn segment(value: &str) -> String {
    value
        .bytes()
        .map(|b| {
            if b.is_ascii_alphanumeric() || b"-_.~".contains(&b) {
                (b as char).to_string()
            } else {
                format!("%{b:02X}")
            }
        })
        .collect()
}

pub(crate) fn cursor_query(cursor: &str) -> Result<Vec<(String, String)>, String> {
    if cursor.contains("://") || cursor.contains(['#', '?', '\r', '\n']) {
        return Err("Cursor must contain query parameters only".into());
    }
    let pairs: Vec<_> = url::form_urlencoded::parse(cursor.as_bytes())
        .filter(|(key, _)| !matches!(key.as_ref(), "view" | "pageSize"))
        .map(|(key, value)| (key.into_owned(), value.into_owned()))
        .collect();
    if pairs.len() > 20 {
        return Err("Cursor contains too many parameters".into());
    }
    Ok(pairs)
}

pub fn tools() -> Vec<Tool> {
    SPECS.iter().map(definition).collect()
}

fn definition(spec: &Spec) -> Tool {
    let properties: Map<String, Value> = spec
        .fields
        .iter()
        .map(|(name, field)| ((*name).to_owned(), schema(*field)))
        .collect();
    let schema = json!({"type":"object", "properties":properties, "required":spec.required, "additionalProperties":false});
    let annotations = match spec.access {
        Access::ReadOnly => ToolAnnotations::new()
            .read_only(true)
            .destructive(false)
            .idempotent(true)
            .open_world(true),
        Access::WriteAdditive => ToolAnnotations::new()
            .read_only(false)
            .destructive(false)
            .idempotent(false)
            .open_world(true),
        Access::WriteIdempotent => ToolAnnotations::new()
            .read_only(false)
            .destructive(false)
            .idempotent(true)
            .open_world(true),
        Access::WriteOverwrite | Access::DestructiveIdempotent => ToolAnnotations::new()
            .read_only(false)
            .destructive(true)
            .idempotent(true)
            .open_world(true),
    };
    Tool::new(
        spec.name,
        spec.description,
        schema.as_object().cloned().unwrap_or_default(),
    )
    .with_annotations(annotations)
}

fn schema(field: Field) -> Value {
    let text = |max: usize| json!({"type":"string", "minLength":1, "maxLength":max});
    let number = |min: u64, max: u64| json!({"type":"integer", "minimum":min, "maximum":max});
    match field {
        Field::Query => text(4000),
        Field::Id | Field::Cursor => text(8192),
        Field::NumericId => {
            json!({"type":"string","minLength":1,"maxLength":32,"pattern":"^[0-9]+$"})
        }
        Field::Count { max, default } => {
            let mut schema = number(1, max);
            schema["default"] = json!(default);
            schema
        }
        Field::Bound => number(1, 200),
        Field::Offset => number(0, 1_000_000),
        Field::Chars => number(50, 100_000),
        Field::MaxFileChars => {
            let mut schema = number(100, 100_000);
            schema["default"] = json!(20_000);
            schema
        }
        Field::Flag => json!({"type":"boolean","default":false}),
        Field::Mris => {
            json!({"type":"array","minItems":1,"maxItems":100,"items":{"type":"string","minLength":3,"maxLength":300}})
        }
        Field::GroupMembers => {
            json!({"type":"array","minItems":2,"maxItems":50,"items":{"type":"string","minLength":3,"maxLength":300}})
        }
        Field::Day => json!({"type":"string","format":"date"}),
        Field::Time => {
            json!({"type":"string","minLength":10,"maxLength":40,"description":"YYYY-MM-DD or ISO 8601"})
        }
        Field::ScheduleTime => {
            json!({"type":"string","format":"date-time","minLength":10,"maxLength":40,"description":"RFC 3339 timestamp when Teams should automatically send this ScheduledDraft"})
        }
        Field::Sender => text(200),
        Field::Person => text(300),
        Field::Link | Field::FileUrl => text(8192),
        Field::FileMode => {
            json!({"type":"string","enum":["auto","metadata","download"],"default":"auto"})
        }
        Field::FileVariant => {
            json!({"type":"string","enum":["original","preview"],"default":"original"})
        }
        Field::Body => text(28_000),
        Field::ContentType => {
            json!({"type":"string","enum":["auto","markdown","text","html"],"default":"auto"})
        }
        Field::Subject => text(300),
        Field::Importance => {
            json!({"type":"string","enum":["normal","high","urgent"],"default":"normal"})
        }
        Field::Reaction => text(64),
        Field::Topic => text(250),
    }
}
