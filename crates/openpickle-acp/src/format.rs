//! Text cleanup and phone normalization helpers for Pickle messages.

/// Unwraps Pickle's `<bubble>...</bubble>` markup, converts `<br>` tags to newlines, unescapes
/// common HTML entities, strips Private Use Area glyphs (`\u{E000}`–`\u{F8FF}`), and collapses
/// excessive blank lines.
pub fn clean_pickle_text(raw: &str) -> String {
    if raw.is_empty() {
        return String::new();
    }

    let unwrapped = unwrap_bubbles(raw);
    let with_breaks = replace_br_tags(&unwrapped);
    let unescaped = unescape_html(&with_breaks);
    let no_pua: String = unescaped
        .chars()
        .filter(|&c| !('\u{E000}'..='\u{F8FF}').contains(&c))
        .collect();

    collapse_blank_lines(&no_pua).trim().to_owned()
}

fn unwrap_bubbles(raw: &str) -> String {
    if !raw.contains("<bubble>") && !raw.contains("</bubble>") {
        return raw.to_owned();
    }
    let mut parts = Vec::new();
    let mut rest = raw;
    while let Some(start) = rest.find("<bubble>") {
        let before = rest[..start].replace("</bubble>", "");
        let before_trimmed = before.trim();
        if !before_trimmed.is_empty() {
            parts.push(before_trimmed.to_owned());
        }
        let after_open = &rest[start + "<bubble>".len()..];
        if let Some(end) = after_open.find("</bubble>") {
            let inner = after_open[..end].trim();
            if !inner.is_empty() {
                parts.push(inner.to_owned());
            }
            rest = &after_open[end + "</bubble>".len()..];
        } else {
            // Keep trailing unclosed bubble while AssistantPartial is still streaming.
            let partial = after_open.trim();
            if !partial.is_empty() {
                parts.push(partial.to_owned());
            }
            rest = "";
            break;
        }
    }
    let tail = rest.replace("</bubble>", "");
    let tail_trimmed = tail.trim();
    if !tail_trimmed.is_empty() {
        parts.push(tail_trimmed.to_owned());
    }
    parts.join("\n\n")
}

/// Strips T3 Code's harness instruction envelope (`<t3_code_instructions>`, `<runtime_info>`,
/// `<pull_request_linking>`, `<t3_context>`, `<user_request>`) so only the actual user message
/// is forwarded to Pickle's chat room and Turn-1 slash commands work cleanly.
pub fn unwrap_t3_prompt_envelope(raw: &str) -> String {
    let trimmed = raw.trim();
    let has_t3_envelope = trimmed.contains("<t3_code_instructions>")
        || trimmed.contains("<runtime_info>")
        || trimmed.contains("<pull_request_linking>");
    if !has_t3_envelope {
        return trimmed.to_owned();
    }

    let mut cleaned = trimmed.to_owned();
    for tag in [
        "t3_code_instructions",
        "runtime_info",
        "pull_request_linking",
        "t3_context",
    ] {
        cleaned = strip_xml_blocks(&cleaned, tag);
    }

    if let Some(inner) = extract_xml_block(&cleaned, "user_request") {
        let inner = strip_xml_blocks(&inner, "t3_context");
        let inner_trimmed = inner.trim();
        if !inner_trimmed.is_empty() {
            return inner_trimmed.to_owned();
        }
    }

    let cleaned_trimmed = cleaned.trim();
    if cleaned_trimmed.is_empty() {
        trimmed.to_owned()
    } else {
        cleaned_trimmed.to_owned()
    }
}

fn strip_xml_blocks(input: &str, tag: &str) -> String {
    let open_prefix = format!("<{tag}");
    let close_tag = format!("</{tag}>");
    let mut out = String::with_capacity(input.len());
    let mut rest = input;

    while let Some(start) = rest.find(&open_prefix) {
        let after_prefix = &rest[start + open_prefix.len()..];
        let valid_open = after_prefix
            .chars()
            .next()
            .is_some_and(|c| c == '>' || c.is_ascii_whitespace());
        if !valid_open {
            out.push_str(&rest[..start + open_prefix.len()]);
            rest = after_prefix;
            continue;
        }
        let Some(open_end_rel) = after_prefix.find('>') else {
            break;
        };
        let after_open = &after_prefix[open_end_rel + 1..];
        let Some(close_rel) = after_open.find(&close_tag) else {
            break;
        };
        out.push_str(&rest[..start]);
        rest = &after_open[close_rel + close_tag.len()..];
    }
    out.push_str(rest);
    out
}

fn extract_xml_block(input: &str, tag: &str) -> Option<String> {
    let open_tag = format!("<{tag}>");
    let close_tag = format!("</{tag}>");
    let start = input.find(&open_tag)?;
    let after_open = &input[start + open_tag.len()..];
    let end = after_open.rfind(&close_tag)?;
    Some(after_open[..end].to_owned())
}

fn replace_br_tags(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut i = 0;
    let bytes = input.as_bytes();
    while i < bytes.len() {
        if bytes[i] == b'<'
            && let Some(close_rel) = input[i..].find('>')
        {
            let tag = &input[i + 1..i + close_rel];
            let trimmed = tag.trim().trim_end_matches('/').trim();
            if trimmed.eq_ignore_ascii_case("br") {
                out.push('\n');
                i += close_rel + 1;
                continue;
            }
        }
        let ch = input[i..].chars().next().expect("valid utf8 boundary");
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn unescape_html(input: &str) -> String {
    if !input.contains('&') {
        return input.to_owned();
    }
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(amp) = rest.find('&') {
        out.push_str(&rest[..amp]);
        let after = &rest[amp + 1..];
        if let Some(semi) = after.find(';').filter(|&idx| idx <= 10) {
            let entity = &after[..semi];
            if let Some(decoded) = decode_entity(entity) {
                out.push_str(&decoded);
                rest = &after[semi + 1..];
                continue;
            }
        }
        out.push('&');
        rest = after;
    }
    out.push_str(rest);
    out
}

fn decode_entity(entity: &str) -> Option<String> {
    match entity {
        "amp" => Some("&".into()),
        "lt" => Some("<".into()),
        "gt" => Some(">".into()),
        "quot" => Some("\"".into()),
        "apos" => Some("'".into()),
        "nbsp" => Some(" ".into()),
        _ => {
            let num = entity.strip_prefix('#')?;
            let code = if let Some(hex) = num.strip_prefix('x').or_else(|| num.strip_prefix('X')) {
                u32::from_str_radix(hex, 16).ok()?
            } else {
                num.parse::<u32>().ok()?
            };
            char::from_u32(code).map(|c| c.to_string())
        }
    }
}

fn collapse_blank_lines(input: &str) -> String {
    let normalized = input.replace("\r\n", "\n").replace('\r', "\n");
    let mut out = String::with_capacity(normalized.len());
    let mut consecutive_newlines = 0usize;
    for ch in normalized.chars() {
        if ch == '\n' {
            consecutive_newlines += 1;
            if consecutive_newlines <= 2 {
                out.push('\n');
            }
        } else {
            consecutive_newlines = 0;
            out.push(ch);
        }
    }
    out
}

/// Turns user-typed phone numbers into E.164. A leading `0` without `+` is treated as Korean (`+82`).
pub fn normalize_phone(input: &str) -> Option<String> {
    let international = input.trim_start().starts_with('+');
    let digits: String = input.chars().filter(char::is_ascii_digit).collect();
    let number = if international {
        digits
    } else {
        format!("82{}", digits.strip_prefix('0')?)
    };
    (8..=15)
        .contains(&number.len())
        .then(|| format!("+{number}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cleans_bubbles_entities_br_and_private_use_chars() {
        let raw = "<bubble>안녕 &amp; 반가워<br/>테스트 &#39;ok&#39;\u{F8FF}</bubble><bubble>두 번째\n\n\n줄</bubble>";
        assert_eq!(
            clean_pickle_text(raw),
            "안녕 & 반가워\n테스트 'ok'\n\n두 번째\n\n줄"
        );
    }

    #[test]
    fn keeps_trailing_unclosed_bubble_while_streaming() {
        let partial = "<bubble>첫 번째 문단</bubble><bubble>두 번째 문단 작성중";
        assert_eq!(
            clean_pickle_text(partial),
            "첫 번째 문단\n\n두 번째 문단 작성중"
        );
        let done = "<bubble>첫 번째 문단</bubble><bubble>두 번째 문단 작성중 완료</bubble>";
        assert_eq!(
            clean_pickle_text(done),
            "첫 번째 문단\n\n두 번째 문단 작성중 완료"
        );
        assert!(clean_pickle_text(done).starts_with(&clean_pickle_text(partial)));
    }

    #[test]
    fn unwraps_t3_code_prompt_envelope_preserving_user_request() {
        let wrapped = "<t3_code_instructions>\n## T3 Code\nLots of harness rules\n</t3_code_instructions>\n\n<user_request>\n안녕?\n</user_request>\n<runtime_info>harness info</runtime_info>\n\n<pull_request_linking>link PR</pull_request_linking>";
        assert_eq!(unwrap_t3_prompt_envelope(wrapped), "안녕?");

        let slash_wrapped = "<t3_code_instructions>rules</t3_code_instructions>\n<user_request>\n/status\n</user_request>\n<runtime_info>x</runtime_info>";
        assert_eq!(unwrap_t3_prompt_envelope(slash_wrapped), "/status");

        let plain = "업데이트가??";
        assert_eq!(unwrap_t3_prompt_envelope(plain), "업데이트가??");

        let with_context = "<t3_code_instructions>rules</t3_code_instructions>\n<user_request>\n이거 봐줘\n<t3_context version=\"1\"><context kind=\"image\" id=\"1\">meta</context></t3_context>\n</user_request>\n<runtime_info>x</runtime_info>";
        assert_eq!(unwrap_t3_prompt_envelope(with_context), "이거 봐줘");
    }

    #[test]
    fn normalizes_korean_and_international_phone_numbers() {
        assert_eq!(
            normalize_phone("010-1234-5678").as_deref(),
            Some("+821012345678")
        );
        assert_eq!(
            normalize_phone("+1 (415) 555-0132").as_deref(),
            Some("+14155550132")
        );
        assert_eq!(normalize_phone("1234"), None);
    }
}
