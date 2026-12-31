//! Replies can mark text the owner copies or forwards with a fenced code block
//! whose info string is `copy`. Such a block goes out as its own message.

use pulldown_cmark::{CodeBlockKind, Event, Parser, Tag, TagEnd};

/// One outbound message before the channel applies its length limit.
#[derive(Debug, PartialEq, Eq)]
pub struct Part {
    pub text: String,
    /// The content of a copy block, which must be sent without formatting.
    pub copy: bool,
}

/// Splits `text` at its closed, top-level copy blocks. Returns `None` when
/// there is nothing to split, so that the reply is sent unchanged.
pub fn split(text: &str) -> Option<Vec<Part>> {
    let mut parts = Vec::new();
    let mut rest_start = 0;
    let mut depth = 0usize;
    let mut block: Option<(std::ops::Range<usize>, String)> = None;
    for (event, range) in Parser::new(text).into_offset_iter() {
        match event {
            Event::Start(Tag::CodeBlock(CodeBlockKind::Fenced(info)))
                if depth == 0 && info.as_ref() == "copy" && is_closed(&text[range.clone()]) =>
            {
                depth += 1;
                block = Some((range, String::new()));
            }
            Event::Start(_) => depth += 1,
            Event::End(end) => {
                depth -= 1;
                if depth == 0 && end == TagEnd::CodeBlock {
                    if let Some((range, content)) = block.take() {
                        push_text(&mut parts, &text[rest_start..range.start]);
                        push_copy(&mut parts, &content);
                        rest_start = range.end;
                    }
                }
            }
            Event::Text(content) => {
                if let Some((_, collected)) = &mut block {
                    collected.push_str(&content);
                }
            }
            _ => {}
        }
    }
    if rest_start == 0 {
        return None;
    }
    push_text(&mut parts, &text[rest_start..]);
    // A reply made of empty blocks only must not vanish.
    (!parts.is_empty()).then_some(parts)
}

/// The parser also ends a block at the end of the input, so look for the
/// closing fence itself.
fn is_closed(block: &str) -> bool {
    let Some(fence) = block.chars().next() else {
        return false;
    };
    let opening = block.chars().take_while(|&c| c == fence).count();
    let lines = block.trim_end().lines().skip(1);
    lines.last().is_some_and(|line| {
        // Four or more spaces make it content instead of a fence.
        let indent = line.len() - line.trim_start_matches(' ').len();
        let line = line.trim();
        indent <= 3 && line.len() >= opening && line.chars().all(|c| c == fence)
    })
}

fn push_text(parts: &mut Vec<Part>, text: &str) {
    let text = text.trim_start_matches(['\r', '\n']).trim_end();
    if !text.is_empty() {
        parts.push(Part {
            text: text.to_string(),
            copy: false,
        });
    }
}

fn push_copy(parts: &mut Vec<Part>, content: &str) {
    let content = content.strip_suffix('\n').unwrap_or(content);
    if !content.trim().is_empty() {
        parts.push(Part {
            text: content.to_string(),
            copy: true,
        });
    }
}
