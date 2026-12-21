//! Safe Markdown-to-Teams-HTML renderer, mention builder, and quote-reply helper.

use serde_json::{Value, json};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ContentFormat {
    Auto,
    Markdown,
    Text,
    Html,
}

impl ContentFormat {
    pub fn parse(raw: Option<&str>) -> Result<Self, String> {
        match raw {
            None | Some("auto") => Ok(Self::Auto),
            Some("markdown") => Ok(Self::Markdown),
            Some("text") => Ok(Self::Text),
            Some("html") => Ok(Self::Html),
            Some(_) => Err("contentType must be auto, markdown, text, or html".into()),
        }
    }
}

#[derive(Clone, Debug)]
pub struct RenderedContent {
    pub content: String,
    pub message_type: &'static str,
    pub mentions: Vec<Value>,
    pub qtd_msgs: Option<String>,
}

pub fn render_content(raw: &str, format: ContentFormat) -> RenderedContent {
    match format {
        ContentFormat::Text => RenderedContent {
            content: raw.to_owned(),
            message_type: "Text",
            mentions: Vec::new(),
            qtd_msgs: None,
        },
        ContentFormat::Html => RenderedContent {
            content: raw.to_owned(),
            message_type: "RichText/Html",
            mentions: Vec::new(),
            qtd_msgs: None,
        },
        ContentFormat::Markdown => render_markdown(raw),
        ContentFormat::Auto => {
            if looks_like_markdown(raw) {
                render_markdown(raw)
            } else {
                RenderedContent {
                    content: raw.to_owned(),
                    message_type: "Text",
                    mentions: Vec::new(),
                    qtd_msgs: None,
                }
            }
        }
    }
}

pub fn build_quote_reply(target: &Value, body: &RenderedContent) -> RenderedContent {
    let msg_id = target["id"].as_str().unwrap_or("");
    let sender_name = target["imdisplayname"]
        .as_str()
        .or_else(|| target["displayName"].as_str())
        .unwrap_or("");
    let from = target["from"].as_str().unwrap_or("");
    let from_mri = from.rsplit_once("/contacts/").map_or(from, |(_, m)| m);
    let raw_preview = if target["messagetype"].as_str() == Some("Text") {
        target["content"].as_str().unwrap_or("").to_owned()
    } else {
        strip_tags_brief(target["content"].as_str().unwrap_or(""))
    };
    let preview: String = raw_preview.chars().take(200).collect();
    let quote_html = format!(
        "<blockquote itemtype=\"http://schema.skype.com/Reply\" itemid=\"{id}\"><strong itemprop=\"mri\" itemid=\"{mri}\">{sender}</strong><span itemprop=\"time\" itemid=\"{id}\"></span><p itemprop=\"preview\">{preview}</p></blockquote>",
        id = escape_html(msg_id),
        mri = escape_html(from_mri),
        sender = escape_html(sender_name),
        preview = escape_html(&preview),
    );
    let body_html = if body.message_type == "Text" {
        format!(
            "<p>{}</p>",
            escape_html(&body.content).replace('\n', "<br>")
        )
    } else {
        body.content.clone()
    };
    RenderedContent {
        content: format!("{quote_html}{body_html}"),
        message_type: "RichText/Html",
        mentions: body.mentions.clone(),
        qtd_msgs: Some(json!([{"messageId": msg_id}]).to_string()),
    }
}

fn looks_like_markdown(text: &str) -> bool {
    text.contains("**")
        || text.contains("~~")
        || text.contains('`')
        || text.contains("](")
        || text.lines().any(|line| {
            let trimmed = line.trim_start();
            trimmed.starts_with("# ")
                || trimmed.starts_with("## ")
                || trimmed.starts_with("### ")
                || trimmed.starts_with("> ")
                || trimmed.starts_with("- ")
                || trimmed.starts_with("* ")
                || is_ordered_item(trimmed).is_some()
        })
        || has_delimited_italic(text)
}

fn has_delimited_italic(text: &str) -> bool {
    let bytes = text.as_bytes();
    for (i, &b) in bytes.iter().enumerate() {
        if b == b'*' || b == b'_' {
            let prev_ok = i == 0 || !bytes[i - 1].is_ascii_alphanumeric();
            if prev_ok && find_closing_marker(text, i + 1, b as char).is_some() {
                return true;
            }
        }
    }
    false
}

fn render_markdown(raw: &str) -> RenderedContent {
    let mut mentions = Vec::new();
    let mut blocks = Vec::new();
    let lines: Vec<&str> = raw.replace("\r\n", "\n").lines().map(|_| "").collect();
    let _ = lines;
    let normalized = raw.replace("\r\n", "\n");
    let src_lines: Vec<&str> = normalized.split('\n').collect();
    let mut i = 0;

    while i < src_lines.len() {
        let line = src_lines[i];
        let trimmed = line.trim();
        if trimmed.is_empty() {
            i += 1;
            continue;
        }
        if trimmed.starts_with("```") {
            let mut code_lines = Vec::new();
            i += 1;
            while i < src_lines.len() && !src_lines[i].trim().starts_with("```") {
                code_lines.push(escape_html(src_lines[i]));
                i += 1;
            }
            if i < src_lines.len() {
                i += 1;
            }
            blocks.push(format!("<pre><code>{}</code></pre>", code_lines.join("\n")));
            continue;
        }
        if let Some((level, rest)) = parse_heading(trimmed) {
            let inner = render_inline(rest, &mut mentions);
            blocks.push(format!("<h{level}>{inner}</h{level}>"));
            i += 1;
            continue;
        }
        if trimmed.starts_with("> ") || trimmed == ">" {
            let mut quote_lines = Vec::new();
            while i < src_lines.len() {
                let t = src_lines[i].trim_start();
                if let Some(rest) = t.strip_prefix("> ") {
                    quote_lines.push(render_inline(rest, &mut mentions));
                    i += 1;
                } else if t == ">" {
                    quote_lines.push(String::new());
                    i += 1;
                } else {
                    break;
                }
            }
            blocks.push(format!(
                "<blockquote>{}</blockquote>",
                quote_lines.join("<br>")
            ));
            continue;
        }
        if is_unordered_item(trimmed).is_some() {
            let mut items = Vec::new();
            while i < src_lines.len() {
                if let Some(rest) = is_unordered_item(src_lines[i].trim_start()) {
                    items.push(format!("<li>{}</li>", render_inline(rest, &mut mentions)));
                    i += 1;
                } else {
                    break;
                }
            }
            blocks.push(format!("<ul>{}</ul>", items.join("")));
            continue;
        }
        if is_ordered_item(trimmed).is_some() {
            let mut items = Vec::new();
            while i < src_lines.len() {
                if let Some(rest) = is_ordered_item(src_lines[i].trim_start()) {
                    items.push(format!("<li>{}</li>", render_inline(rest, &mut mentions)));
                    i += 1;
                } else {
                    break;
                }
            }
            blocks.push(format!("<ol>{}</ol>", items.join("")));
            continue;
        }
        let mut para = Vec::new();
        while i < src_lines.len() {
            let cur = src_lines[i];
            let t = cur.trim();
            if t.is_empty()
                || t.starts_with("```")
                || parse_heading(t).is_some()
                || t.starts_with("> ")
                || is_unordered_item(t).is_some()
                || is_ordered_item(t).is_some()
            {
                break;
            }
            para.push(render_inline(cur, &mut mentions));
            i += 1;
        }
        blocks.push(format!("<p>{}</p>", para.join("<br>")));
    }

    RenderedContent {
        content: blocks.join(""),
        message_type: "RichText/Html",
        mentions,
        qtd_msgs: None,
    }
}

fn parse_heading(line: &str) -> Option<(u8, &str)> {
    if let Some(rest) = line.strip_prefix("### ") {
        Some((3, rest))
    } else if let Some(rest) = line.strip_prefix("## ") {
        Some((2, rest))
    } else {
        line.strip_prefix("# ").map(|rest| (1, rest))
    }
}

fn is_unordered_item(line: &str) -> Option<&str> {
    line.strip_prefix("- ").or_else(|| line.strip_prefix("* "))
}

fn is_ordered_item(line: &str) -> Option<&str> {
    let digits = line.bytes().take_while(u8::is_ascii_digit).count();
    if digits == 0 {
        return None;
    }
    line[digits..].strip_prefix(". ")
}

fn render_inline(input: &str, mentions: &mut Vec<Value>) -> String {
    let mut out = String::with_capacity(input.len());
    let bytes = input.as_bytes();
    let mut i = 0;

    while i < bytes.len() {
        // Inline code span
        if bytes[i] == b'`'
            && let Some(end) = input[i + 1..].find('`')
            && end > 0
        {
            out.push_str("<code>");
            out.push_str(&escape_html(&input[i + 1..i + 1 + end]));
            out.push_str("</code>");
            i += end + 2;
            continue;
        }
        // Mention: @[Display Name](8:...)
        if input[i..].starts_with("@[")
            && let Some((name, mri, consumed)) = parse_bracket_paren(&input[i + 1..])
            && mri.starts_with("8:")
            && !mri.chars().any(char::is_control)
            && !name.trim().is_empty()
        {
            let id = mentions.len();
            mentions.push(json!({
                "id": id,
                "mentionText": name,
                "mentioned": {
                    "id": mri,
                    "displayName": name,
                    "userIdentityType": "aadUser"
                }
            }));
            out.push_str(&format!("<at id=\"{id}\">{}</at>", escape_html(name)));
            i += 1 + consumed;
            continue;
        }
        // Link: [label](url)
        if bytes[i] == b'['
            && let Some((label, href, consumed)) = parse_bracket_paren(&input[i..])
        {
            if is_safe_link_url(href) {
                out.push_str(&format!(
                    "<a href=\"{}\">{}</a>",
                    escape_html(href),
                    render_inline(label, mentions)
                ));
            } else {
                out.push_str(&escape_html(label));
                out.push_str(" (");
                out.push_str(&escape_html(href));
                out.push(')');
            }
            i += consumed;
            continue;
        }
        // Bold **text**
        if input[i..].starts_with("**")
            && let Some(end) = input[i + 2..].find("**")
            && end > 0
        {
            out.push_str("<strong>");
            out.push_str(&render_inline(&input[i + 2..i + 2 + end], mentions));
            out.push_str("</strong>");
            i += end + 4;
            continue;
        }
        // Strikethrough ~~text~~
        if input[i..].starts_with("~~")
            && let Some(end) = input[i + 2..].find("~~")
            && end > 0
        {
            out.push_str("<s>");
            out.push_str(&render_inline(&input[i + 2..i + 2 + end], mentions));
            out.push_str("</s>");
            i += end + 4;
            continue;
        }
        // Italic *text* or _text_ (respecting word boundaries for underscores)
        if (bytes[i] == b'*' || bytes[i] == b'_')
            && (i == 0 || !bytes[i - 1].is_ascii_alphanumeric())
            && let Some(end) = find_closing_marker(input, i + 1, bytes[i] as char)
        {
            out.push_str("<em>");
            out.push_str(&render_inline(&input[i + 1..end], mentions));
            out.push_str("</em>");
            i = end + 1;
            continue;
        }
        let ch = input[i..].chars().next().unwrap();
        push_escaped_char(&mut out, ch);
        i += ch.len_utf8();
    }
    out
}

fn parse_bracket_paren(slice: &str) -> Option<(&str, &str, usize)> {
    let rest = slice.strip_prefix('[')?;
    let close_bracket = rest.find(']')?;
    let label = &rest[..close_bracket];
    let after = rest[close_bracket + 1..].strip_prefix('(')?;
    let close_paren = after.find(')')?;
    let target = after[..close_paren].trim();
    if target.is_empty() {
        return None;
    }
    let consumed = 1 + close_bracket + 1 + 1 + close_paren + 1;
    Some((label, target, consumed))
}

fn find_closing_marker(input: &str, start: usize, marker: char) -> Option<usize> {
    let bytes = input.as_bytes();
    let m = marker as u8;
    if start >= bytes.len() || bytes[start].is_ascii_whitespace() {
        return None;
    }
    let mut pos = start;
    while pos < bytes.len() {
        if bytes[pos] == m && pos > start && !bytes[pos - 1].is_ascii_whitespace() {
            let next_ok = pos + 1 >= bytes.len() || !bytes[pos + 1].is_ascii_alphanumeric();
            if next_ok {
                return Some(pos);
            }
        }
        pos += 1;
    }
    None
}

fn is_safe_link_url(raw: &str) -> bool {
    let lower = raw.trim().to_ascii_lowercase();
    lower.starts_with("https://") || lower.starts_with("http://") || lower.starts_with("mailto:")
}

pub fn escape_html(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        push_escaped_char(&mut out, ch);
    }
    out
}

fn push_escaped_char(out: &mut String, ch: char) {
    match ch {
        '&' => out.push_str("&amp;"),
        '<' => out.push_str("&lt;"),
        '>' => out.push_str("&gt;"),
        '"' => out.push_str("&quot;"),
        '\'' => out.push_str("&#39;"),
        _ => out.push(ch),
    }
}

fn strip_tags_brief(html: &str) -> String {
    let mut out = String::new();
    let mut in_tag = false;
    for ch in html.chars() {
        match ch {
            '<' => in_tag = true,
            '>' => in_tag = false,
            _ if !in_tag => out.push(ch),
            _ => {}
        }
    }
    out.replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .trim()
        .to_owned()
}
