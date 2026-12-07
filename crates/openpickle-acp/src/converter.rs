//! Conversion layer from Pickle wire/content types into structured ACP v1 updates.
//!
//! Shares `openpickle_api::content` (the exact same parser used by `openpickle-desktop`)
//! so structured `<bubble>`, fenced ```` ```card ````, `RoomLink`, inline attachments,
//! `reply_to` quotes, handoff plans/logs, and live phone-call transcripts translate cleanly
//! into native ACP v1 `agent_message_chunk`, `resource_link`, `plan`, and `tool_call_update`
//! events.

use std::collections::{BTreeMap, HashSet};

use openpickle_api::content::{
    Block, Card, CardRow, LinkTarget, RichText, SpanKind, parse_message,
};
use openpickle_api::{FileMeta, HandoffScreen, HistoryItem, PhoneCallTranscript, ReplyTo};

use crate::acp::{PlanEntry, SessionHandle};
use crate::format::clean_pickle_text;

/// Normalized attachment metadata extracted from a Pickle `HistoryItem`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PickleAttachment {
    pub path: String,
    pub uri: String,
    pub name: String,
    pub detail: Option<String>,
    pub mime_type: Option<String>,
    pub size: Option<i64>,
    pub is_image: bool,
}

/// Converts a Pickle message body into clean Markdown suitable for ACP clients.
///
/// - When the text contains structured ```` ```card ```` blocks or `pickle://chat` room links,
///   uses `openpickle_api::content::parse_message` to render cards as clean Markdown tables /
///   key-value fields and rewrites internal `pickle://` links into readable labels.
/// - For plain/streaming text without cards, falls back to `clean_pickle_text` so SSE
///   `AssistantPartial` chunks keep monotone prefix growth without jitter.
pub fn render_pickle_message(
    raw: &str,
    app_references: Option<&BTreeMap<String, String>>,
) -> String {
    if raw.trim().is_empty() {
        return String::new();
    }

    let has_structured = raw.contains("```card")
        || raw.contains("pickle://chat")
        || raw.contains("handoff:")
        || raw.contains("attachment:");
    if !has_structured {
        return clean_pickle_text(raw);
    }

    let blocks = parse_message(raw);
    if blocks.is_empty() {
        return clean_pickle_text(raw);
    }

    let mut rendered = Vec::new();
    for block in blocks {
        match block {
            Block::Bubble(rich) => {
                let text = render_rich_text(&rich, app_references);
                let cleaned = clean_pickle_text(&text);
                if !cleaned.is_empty() {
                    rendered.push(cleaned);
                }
            }
            Block::Card(card) => {
                let md = render_card_markdown(&card, app_references);
                if !md.is_empty() {
                    rendered.push(md);
                }
            }
            Block::RoomLink(room_id) => {
                let url = LinkTarget::Room(room_id.clone()).into_link();
                let label = app_references
                    .and_then(|refs| refs.get(&url))
                    .map(String::as_str)
                    .filter(|s| !s.is_empty())
                    .unwrap_or(&room_id);
                rendered.push(format!("> **Chat room:** {label}"));
            }
        }
    }

    rendered.join("\n\n")
}

fn render_rich_text(rich: &RichText, app_references: Option<&BTreeMap<String, String>>) -> String {
    if rich.spans.is_empty() {
        return rich.text.clone();
    }

    let text = &rich.text;
    let mut out = String::with_capacity(text.len() + 32);
    let mut cursor = 0usize;

    // `parse_message` emits spans ordered by start offset; guard against overlaps defensively.
    let mut spans = rich.spans.clone();
    spans.sort_by_key(|s| (s.range.start, std::cmp::Reverse(s.range.end)));

    for span in spans {
        if span.range.start < cursor || span.range.end > text.len() {
            continue;
        }
        if !text.is_char_boundary(span.range.start) || !text.is_char_boundary(span.range.end) {
            continue;
        }
        out.push_str(&text[cursor..span.range.start]);
        let slice = &text[span.range.start..span.range.end];
        match &span.kind {
            SpanKind::Bold => {
                out.push_str("**");
                out.push_str(slice);
                out.push_str("**");
            }
            SpanKind::Italic => {
                out.push('*');
                out.push_str(slice);
                out.push('*');
            }
            SpanKind::Code => {
                out.push('`');
                out.push_str(slice);
                out.push('`');
            }
            SpanKind::Muted => {
                out.push_str(slice);
            }
            SpanKind::Link(target) => match LinkTarget::parse(target) {
                Some(LinkTarget::Web(url)) => {
                    out.push('[');
                    out.push_str(slice);
                    out.push_str("](");
                    out.push_str(&url);
                    out.push(')');
                }
                Some(LinkTarget::Room(room_id)) => {
                    let label = app_references
                        .and_then(|refs| refs.get(target))
                        .map(String::as_str)
                        .filter(|s| !s.is_empty())
                        .unwrap_or(if slice.is_empty() { &room_id } else { slice });
                    out.push_str(&format!("**{label}**"));
                }
                Some(LinkTarget::PhoneTask(path)) => {
                    let label = if slice.is_empty() {
                        path.as_str()
                    } else {
                        slice
                    };
                    out.push_str(&format!("*{label}* (`{path}`)"));
                }
                Some(LinkTarget::Attachment(path)) => {
                    let label = if slice.is_empty() {
                        path.rsplit('/').next().unwrap_or(&path)
                    } else {
                        slice
                    };
                    out.push_str(&format!("`{label}`"));
                }
                None => out.push_str(slice),
            },
        }
        cursor = span.range.end;
    }

    if cursor < text.len() {
        out.push_str(&text[cursor..]);
    }
    out
}

fn render_card_markdown(card: &Card, app_references: Option<&BTreeMap<String, String>>) -> String {
    let mut lines: Vec<String> = Vec::new();
    if let Some(title) = &card.title {
        let t = clean_pickle_text(&render_rich_text(title, app_references));
        if !t.is_empty() {
            lines.push(format!("### {t}"));
        }
    }
    if let Some(subtitle) = &card.subtitle {
        let s = clean_pickle_text(&render_rich_text(subtitle, app_references));
        if !s.is_empty() {
            lines.push(format!("*{s}*"));
        }
    }

    let mut in_table = false;
    for row in &card.rows {
        match row {
            CardRow::Table { cells, header } => {
                let rendered_cells: Vec<String> = cells
                    .iter()
                    .map(|c| {
                        clean_pickle_text(&render_rich_text(c, app_references))
                            .replace('|', "\\|")
                            .replace('\n', " ")
                    })
                    .collect();
                lines.push(format!("| {} |", rendered_cells.join(" | ")));
                if *header {
                    let sep = vec!["---"; rendered_cells.len().max(1)].join(" | ");
                    lines.push(format!("| {sep} |"));
                }
                in_table = true;
            }
            other => {
                if in_table {
                    lines.push(String::new());
                    in_table = false;
                }
                match other {
                    CardRow::Field { label, value } => {
                        let l = clean_pickle_text(&render_rich_text(label, app_references));
                        let v = clean_pickle_text(&render_rich_text(value, app_references));
                        if !l.is_empty() && !v.is_empty() {
                            lines.push(format!("- **{l}:** {v}"));
                        } else if !v.is_empty() {
                            lines.push(format!("- {v}"));
                        }
                    }
                    CardRow::Heading(h) => {
                        let t = clean_pickle_text(&render_rich_text(h, app_references));
                        if !t.is_empty() {
                            lines.push(format!("#### {t}"));
                        }
                    }
                    CardRow::Text(t) => {
                        let s = clean_pickle_text(&render_rich_text(t, app_references));
                        if !s.is_empty() {
                            lines.push(s);
                        }
                    }
                    CardRow::Table { .. } => {}
                }
            }
        }
    }

    lines.join("\n").trim().to_owned()
}

/// Formats a `reply_to` reference as a concise Markdown blockquote prefix.
pub fn format_reply_quote(reply: &ReplyTo) -> Option<String> {
    let snippet = clean_pickle_text(&reply.text);
    let snippet = snippet.trim();
    if snippet.is_empty() {
        return None;
    }
    let quoted: Vec<String> = snippet.lines().take(3).map(|l| format!("> {l}")).collect();
    Some(quoted.join("\n"))
}

/// Extracts all unique image and file attachments from a `HistoryItem`.
pub fn extract_history_attachments(item: &HistoryItem) -> Vec<PickleAttachment> {
    let mut seen = HashSet::new();
    let mut ordered: Vec<(String, Option<String>)> = Vec::new();

    // Inline maps carry signed download URLs directly (`path -> url`).
    if let Some(images) = &item.inline_images {
        for (path, url) in images {
            if seen.insert(path.clone()) {
                ordered.push((path.clone(), Some(url.clone())));
            }
        }
    }
    if let Some(files) = &item.inline_files {
        for (path, url) in files {
            if seen.insert(path.clone()) {
                ordered.push((path.clone(), Some(url.clone())));
            }
        }
    }
    for path in item
        .attachments
        .iter()
        .flatten()
        .chain(item.files.iter().flatten())
    {
        if seen.insert(path.clone()) {
            ordered.push((path.clone(), None));
        }
    }

    ordered
        .into_iter()
        .map(|(path, signed_url)| {
            let file_meta = item.file_meta.as_ref().and_then(|m| m.get(&path));
            let has_image_meta = item
                .image_meta
                .as_ref()
                .is_some_and(|m| m.contains_key(&path));
            let name = file_meta
                .map(|f| f.name.as_str())
                .filter(|n| !n.is_empty())
                .map(str::to_owned)
                .unwrap_or_else(|| path.rsplit('/').next().unwrap_or(&path).to_owned());
            let is_image = has_image_meta || (file_meta.is_none() && is_image_filename(&name));
            let mime_type = guess_mime_type(&name, is_image).map(str::to_owned);
            let detail = file_meta.map(format_file_detail).filter(|s| !s.is_empty());
            let size = file_meta.map(|f| f.size).filter(|&s| s >= 0);
            let uri = signed_url
                .filter(|u| !u.trim().is_empty())
                .unwrap_or_else(|| format!("pickle://attachment/{path}"));
            PickleAttachment {
                path,
                uri,
                name,
                detail,
                mime_type,
                size,
                is_image,
            }
        })
        .collect()
}

/// Emits ACP `resource_link` content blocks for every attachment carried by a `HistoryItem`.
pub fn emit_history_attachments(
    item: &HistoryItem,
    handle: &SessionHandle,
    message_id: Option<&str>,
) -> usize {
    let attachments = extract_history_attachments(item);
    for att in &attachments {
        let title = match &att.detail {
            Some(detail) => format!("{} ({detail})", att.name),
            None => att.name.clone(),
        };
        handle.send_resource_link(
            &att.uri,
            &att.name,
            Some(&title),
            att.detail.as_deref(),
            att.mime_type.as_deref(),
            att.size,
            message_id,
        );
    }
    attachments.len()
}

/// Emits a clickable ACP `resource_link` for a Pickle Live View / browser auth URL.
pub fn emit_live_view_link(
    handle: &SessionHandle,
    url: &str,
    kind: &str,
    title: &str,
    message_id: Option<&str>,
) {
    let name = format!("pickle-{kind}-live-view");
    handle.send_resource_link(
        url,
        &name,
        Some(title),
        Some("Open Pickle Live View in browser"),
        Some("text/html"),
        None,
        message_id,
    );
}

/// Maps a Pickle `HandoffLogNode.kind` to a standard ACP v1 `ToolKind`.
pub fn handoff_kind_to_acp_tool_kind(kind: &str) -> &'static str {
    match kind.to_ascii_lowercase().as_str() {
        "shell" | "exec" | "command" | "bash" => "execute",
        "search" | "web" | "web_search" => "search",
        "page" | "browser" | "fetch" | "url" => "fetch",
        "read" | "file_read" => "read",
        "edit" | "write" | "file_write" => "edit",
        "delete" => "delete",
        "move" => "move",
        "think" | "plan" | "report" => "think",
        _ => "other",
    }
}

/// Converts a `HandoffScreen` (plan markdown + log nodes + state) into ACP v1 `PlanEntry` items.
pub fn handoff_to_plan_entries(screen: &HandoffScreen) -> Vec<PlanEntry> {
    let terminal_done = matches!(
        screen.state.as_str(),
        "done" | "completed" | "finished" | "succeeded"
    );
    let mut entries = Vec::new();

    for block in &screen.plan_blocks {
        let Some(md) = block.markdown.as_deref() else {
            continue;
        };
        for raw_line in md.lines() {
            let trimmed = raw_line.trim();
            if trimmed.is_empty() || trimmed.starts_with('#') {
                continue;
            }
            let (status_hint, body) = if let Some(rest) = trimmed
                .strip_prefix("- [x] ")
                .or_else(|| trimmed.strip_prefix("- [X] "))
                .or_else(|| trimmed.strip_prefix("* [x] "))
                .or_else(|| trimmed.strip_prefix("* [X] "))
            {
                (Some("completed"), rest.trim())
            } else if let Some(rest) = trimmed
                .strip_prefix("- [ ] ")
                .or_else(|| trimmed.strip_prefix("* [ ] "))
            {
                (Some("pending"), rest.trim())
            } else if let Some(rest) = trimmed
                .strip_prefix("- ")
                .or_else(|| trimmed.strip_prefix("* "))
            {
                (None, rest.trim())
            } else if let Some(rest) = strip_numbered_prefix(trimmed) {
                (None, rest)
            } else {
                continue;
            };

            let content = clean_pickle_text(body);
            if content.is_empty() {
                continue;
            }
            let status = if terminal_done {
                "completed"
            } else {
                status_hint.unwrap_or("pending")
            };
            entries.push(PlanEntry {
                content,
                priority: "medium".to_owned(),
                status: status.to_owned(),
            });
        }
    }

    // Fallback: if no explicit plan checklist items were present, synthesize from `log_nodes`.
    if entries.is_empty() {
        let total = screen.log_nodes.len();
        for (idx, node) in screen.log_nodes.iter().enumerate() {
            let Some(text) = node
                .text
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            else {
                continue;
            };
            let status = if terminal_done || idx + 1 < total {
                "completed"
            } else {
                "in_progress"
            };
            entries.push(PlanEntry {
                content: clean_pickle_text(text),
                priority: "medium".to_owned(),
                status: status.to_owned(),
            });
        }
    } else if !terminal_done
        && !entries.iter().any(|e| e.status == "in_progress")
        && let Some(first_pending) = entries.iter_mut().find(|e| e.status == "pending")
    {
        first_pending.status = "in_progress".to_owned();
    }

    entries
}

/// Formats a live or completed `PhoneCallTranscript` for ACP `tool_call_update` output.
pub fn format_phone_call_transcript(call: &PhoneCallTranscript) -> String {
    let mut lines = Vec::new();
    let header_status = if call.live {
        "Live"
    } else {
        call.outcome.as_deref().unwrap_or("Completed")
    };
    let mut header = format!("**{}** ({header_status}", call.title);
    if let Some(dur) = call.duration_s {
        header.push_str(&format!(", {dur}s"));
    }
    header.push(')');
    lines.push(header);

    if !call.counterpart_label.trim().is_empty() {
        lines.push(format!("Counterpart: {}", call.counterpart_label.trim()));
    }

    if !call.lines.is_empty() {
        lines.push(String::new());
        for line in &call.lines {
            let speaker = match line.speaker.as_str() {
                "me" => "Pickle",
                "them" => {
                    if call.counterpart_label.trim().is_empty() {
                        "Counterpart"
                    } else {
                        call.counterpart_label.trim()
                    }
                }
                other => other,
            };
            let text = clean_pickle_text(&line.text);
            if let Some(keys) = line.keys.as_deref().filter(|k| !k.trim().is_empty()) {
                if text.is_empty() {
                    lines.push(format!("- **{speaker}:** [keypad: `{keys}`]"));
                } else {
                    lines.push(format!("- **{speaker}:** {text} [keypad: `{keys}`]"));
                }
            } else if !text.is_empty() {
                lines.push(format!("- **{speaker}:** {text}"));
            }
        }
    }

    if !call.footer.trim().is_empty() {
        lines.push(String::new());
        lines.push(format!("*{}*", call.footer.trim()));
    }

    lines.join("\n")
}

fn strip_numbered_prefix(line: &str) -> Option<&str> {
    let bytes = line.as_bytes();
    let mut i = 0;
    while i < bytes.len() && bytes[i].is_ascii_digit() {
        i += 1;
    }
    if i == 0 || i + 1 >= bytes.len() {
        return None;
    }
    if (bytes[i] == b'.' || bytes[i] == b')') && bytes[i + 1] == b' ' {
        Some(line[i + 2..].trim())
    } else {
        None
    }
}

fn is_image_filename(name: &str) -> bool {
    let ext = name.rsplit_once('.').map(|(_, e)| e.to_ascii_lowercase());
    matches!(
        ext.as_deref(),
        Some("jpg" | "jpeg" | "png" | "gif" | "heic" | "webp")
    )
}

fn guess_mime_type(name: &str, is_image: bool) -> Option<&'static str> {
    let ext = name.rsplit_once('.').map(|(_, e)| e.to_ascii_lowercase());
    match ext.as_deref() {
        Some("png") => Some("image/png"),
        Some("jpg" | "jpeg") => Some("image/jpeg"),
        Some("gif") => Some("image/gif"),
        Some("webp") => Some("image/webp"),
        Some("heic") => Some("image/heic"),
        Some("pdf") => Some("application/pdf"),
        Some("txt" | "log") => Some("text/plain"),
        Some("md") => Some("text/markdown"),
        Some("csv") => Some("text/csv"),
        Some("json") => Some("application/json"),
        Some("zip") => Some("application/zip"),
        _ if is_image => Some("image/png"),
        _ => Some("application/octet-stream"),
    }
}

fn format_file_detail(file: &FileMeta) -> String {
    let mut detail = Vec::new();
    if let Some((_, extension)) = file.name.rsplit_once('.') {
        detail.push(extension.to_ascii_uppercase());
    }
    match file.pages {
        Some(1) => detail.push("1 page".to_owned()),
        Some(pages) if pages > 1 => detail.push(format!("{pages} pages")),
        _ => {}
    }
    let size = file.size.max(0) as f64;
    detail.push(match size {
        _ if size < 1024. => format!("{size} B"),
        _ if size < 1024. * 1024. => format!("{:.0} KB", size / 1024.),
        _ => format!("{:.1} MB", size / (1024. * 1024.)),
    });
    detail.join(" · ")
}

#[cfg(test)]
mod tests {
    use super::*;
    use openpickle_api::{HandoffLogNode, HandoffPlanBlock, PhoneCallLine};

    #[test]
    fn converts_card_fence_and_room_link_to_clean_markdown() {
        let raw = "<bubble>예약 정리해뒀어!</bubble>\n\n```card\n# 강남 식당 예약\n*내일 오후 7시*\n- **인원** 2명\n| 메뉴 | 가격 |\n| --- | --- |\n| 파스타 | 18,000원 |\n```\n\n```card\npickle://chat?room_id=room_abc\n```";
        let mut refs = BTreeMap::new();
        refs.insert(
            "pickle://chat?room_id=room_abc".to_owned(),
            "민수와의 대화".to_owned(),
        );
        let out = render_pickle_message(raw, Some(&refs));
        assert!(out.contains("예약 정리해뒀어!"));
        assert!(out.contains("### 강남 식당 예약"));
        assert!(out.contains("- **인원:** 2명"));
        assert!(out.contains("| 메뉴 | 가격 |"));
        assert!(out.contains("| 파스타 | 18,000원 |"));
        assert!(out.contains("> **Chat room:** 민수와의 대화"));
        assert!(!out.contains("```card"));
        assert!(!out.contains("pickle://chat"));
    }

    #[test]
    fn extracts_inline_images_and_files_with_metadata() {
        let mut inline_images = BTreeMap::new();
        inline_images.insert(
            "attachments/2026-12-08/photo-1.png".to_owned(),
            "https://cdn.example.com/photo-1.png?sig=abc".to_owned(),
        );
        let mut inline_files = BTreeMap::new();
        inline_files.insert(
            "attachments/2026-12-08/receipt-2.pdf".to_owned(),
            "https://cdn.example.com/receipt-2.pdf?sig=def".to_owned(),
        );
        let mut file_meta = BTreeMap::new();
        file_meta.insert(
            "attachments/2026-12-08/receipt-2.pdf".to_owned(),
            FileMeta {
                name: "receipt.pdf".to_owned(),
                size: 204_800,
                pages: Some(3),
            },
        );
        let item = HistoryItem {
            role: "assistant".to_owned(),
            id: "m1".to_owned(),
            text: Some("영수증 보냈어".to_owned()),
            at: 1.0,
            seq: 10,
            channel: None,
            parts: None,
            mine: None,
            request: None,
            state: None,
            context: None,
            reply_to: None,
            path: None,
            title: None,
            attachments: None,
            inline_images: Some(inline_images),
            image_meta: None,
            files: None,
            inline_files: Some(inline_files),
            file_meta: Some(file_meta),
            app_references: None,
            app_reference_cards: None,
            notice: None,
            reactions: None,
        };

        let atts = extract_history_attachments(&item);
        assert_eq!(atts.len(), 2);
        assert!(atts[0].is_image);
        assert_eq!(atts[0].mime_type.as_deref(), Some("image/png"));
        assert!(!atts[1].is_image);
        assert_eq!(atts[1].name, "receipt.pdf");
        assert_eq!(atts[1].mime_type.as_deref(), Some("application/pdf"));
        assert_eq!(atts[1].detail.as_deref(), Some("PDF · 3 pages · 200 KB"));
    }

    #[test]
    fn converts_handoff_plan_and_nodes_to_acp_plan_entries() {
        let screen = HandoffScreen {
            kind: "handoff".to_owned(),
            state: "running".to_owned(),
            title: "식당 예약".to_owned(),
            requested_at_epoch_ms: 0.0,
            latest_log_text: Some("전화 연결 중".to_owned()),
            latest_log_kind: Some("browser".to_owned()),
            handoff_estimate_pct: Some(50.0),
            plan_blocks: vec![HandoffPlanBlock {
                r#type: "prose".to_owned(),
                markdown: Some(
                    "- [x] 영업시간 확인\n- [ ] 전화 예약 진행\n- [ ] 결과 정리".to_owned(),
                ),
            }],
            log_entries: vec![],
            log_nodes: vec![HandoffLogNode {
                kind: "search".to_owned(),
                text: Some("검색 완료".to_owned()),
            }],
        };

        let plan = handoff_to_plan_entries(&screen);
        assert_eq!(plan.len(), 3);
        assert_eq!(plan[0].status, "completed");
        assert_eq!(plan[1].status, "in_progress");
        assert_eq!(plan[2].status, "pending");
        assert_eq!(handoff_kind_to_acp_tool_kind("shell"), "execute");
        assert_eq!(handoff_kind_to_acp_tool_kind("browser"), "fetch");
    }

    #[test]
    fn formats_live_phone_call_transcript() {
        let call = PhoneCallTranscript {
            kind: "phone_call".to_owned(),
            call_id: "call_1".to_owned(),
            title: "식당 예약 통화".to_owned(),
            subtitle_lead: "".to_owned(),
            counterpart_label: "레스토랑".to_owned(),
            subtitle_tail: "".to_owned(),
            started_label: "".to_owned(),
            live: true,
            hangup_requested: false,
            footer: "통화 진행 중".to_owned(),
            lines: vec![
                PhoneCallLine {
                    id: "1".to_owned(),
                    line_id: "l1".to_owned(),
                    speaker: "me".to_owned(),
                    text: "내일 저녁 7시 2명 예약 가능할까요?".to_owned(),
                    keys: None,
                    joins_previous: false,
                    joins_next: false,
                },
                PhoneCallLine {
                    id: "2".to_owned(),
                    line_id: "l2".to_owned(),
                    speaker: "them".to_owned(),
                    text: "네 가능합니다!".to_owned(),
                    keys: Some("1".to_owned()),
                    joins_previous: false,
                    joins_next: false,
                },
            ],
            started_at_epoch_ms: None,
            answered_at_epoch_ms: None,
            ended_at_epoch_ms: None,
            duration_s: Some(32),
            outcome: None,
        };

        let text = format_phone_call_transcript(&call);
        assert!(text.contains("**식당 예약 통화** (Live, 32s)"));
        assert!(text.contains("- **Pickle:** 내일 저녁 7시 2명 예약 가능할까요?"));
        assert!(text.contains("- **레스토랑:** 네 가능합니다! [keypad: `1`]"));
    }
}
