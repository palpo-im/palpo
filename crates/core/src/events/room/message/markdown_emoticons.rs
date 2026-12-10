use std::fmt::Write as _;

use pulldown_cmark::{Event, Parser};

use super::MARKDOWN_OPTIONS;
use crate::html::Html;
use crate::html::matrix::MatrixElement;

const MARKER_START: char = '\u{E000}';
const MARKER_END: char = '\u{E001}';

/// Replace raw HTML emoticons while preserving the rest of the Markdown verbatim.
pub(super) fn replace_with_shortcodes(markdown: &str) -> Option<String> {
    // Keep ordinary Markdown on the fast path.
    if !markdown
        .as_bytes()
        .windows(b"data-mx-emoticon".len())
        .any(|window| window.eq_ignore_ascii_case(b"data-mx-emoticon"))
    {
        return None;
    }

    // Parse the raw HTML together, as inline tags such as <code> and </code> arrive as separate
    // Markdown events. Mark angle brackets with their source offsets so any matched images can
    // be replaced without reserializing the rest of the Markdown.
    let mut html = String::new();
    for (event, range) in Parser::new_ext(markdown, MARKDOWN_OPTIONS).into_offset_iter() {
        if matches!(event, Event::Html(_) | Event::InlineHtml(_)) {
            for (index, c) in markdown[range.clone()].char_indices() {
                if c == '<' {
                    write!(html, "{MARKER_START}{}{MARKER_END}", range.start + index).unwrap();
                }
                html.push(c);
                if c == '>' {
                    write!(
                        html,
                        "{MARKER_START}{}{MARKER_END}",
                        range.start + index + 1
                    )
                    .unwrap();
                }
            }
        }
    }

    let fragment = Html::parse(&html);
    let mut pending = fragment.children().collect::<Vec<_>>();
    let mut replacements = Vec::new();
    while let Some(node) = pending.pop() {
        let Some(element) = node.as_element() else {
            continue;
        };
        match element.name.local.as_ref() {
            "code" | "pre" => continue,
            "img" => {}
            _ => {
                pending.extend(node.children());
                continue;
            }
        }

        let start = node.prev_sibling().and_then(|sibling| {
            let text = sibling.as_text()?.borrow();
            text.strip_suffix(MARKER_END)?
                .rsplit_once(MARKER_START)?
                .1
                .parse::<usize>()
                .ok()
        });
        let end = node.next_sibling().and_then(|sibling| {
            let text = sibling.as_text()?.borrow();
            text.strip_prefix(MARKER_START)?
                .split_once(MARKER_END)?
                .0
                .parse::<usize>()
                .ok()
        });
        if let (Some(start), Some(end)) = (start, end)
            && let Some(source) = markdown.get(start..end)
            && let Some(shortcode) = emoticon_shortcode(source)
        {
            replacements.push((start, end, shortcode));
        }
    }

    if replacements.is_empty() {
        return None;
    }

    replacements.sort_unstable_by_key(|(start, ..)| *start);
    let mut body = String::new();
    let mut copied_until = 0;
    for (start, end, shortcode) in replacements {
        if start >= copied_until {
            body.push_str(&markdown[copied_until..start]);
            body.push(':');
            body.push_str(&shortcode);
            body.push(':');
            copied_until = end;
        }
    }
    body.push_str(&markdown[copied_until..]);
    Some(body)
}

fn emoticon_shortcode(source: &str) -> Option<String> {
    // Read the attributes from the original tag. An angle bracket in a quoted attribute may
    // have acquired an offset marker in the first parse.
    if !source.get(..4)?.eq_ignore_ascii_case("<img") || !source.ends_with('>') {
        return None;
    }
    let fragment = Html::parse(source);
    let mut nodes = fragment.children();
    let MatrixElement::Img(image) = nodes.next()?.as_element()?.to_matrix().element else {
        return None;
    };
    if !image.emoticon || nodes.next().is_some() {
        return None;
    }

    [image.title, image.alt]
        .into_iter()
        .flatten()
        .find_map(|value| {
            let shortcode = value.trim_matches(|c: char| c == ':' || c.is_whitespace());
            (!shortcode.is_empty()).then(|| shortcode.to_owned())
        })
}

#[cfg(test)]
mod tests {
    use crate::events::room::message::{
        EmoteMessageEventContent, NoticeMessageEventContent, TextMessageEventContent,
        bodies_from_markdown,
    };

    const WAVE: &str =
        r#"<img data-mx-emoticon src="mxc://example.org/wave" title=":wave:" alt="Waving hand">"#;

    #[test]
    fn markdown_bodies_keep_html_and_replace_plain_emoticons() {
        let markdown = format!("**Hi** {WAVE}!");
        let (body, formatted) = bodies_from_markdown(&markdown).unwrap();
        assert_eq!(body, "**Hi** :wave:!");
        assert_eq!(formatted.body, format!("<strong>Hi</strong> {WAVE}!"));
        assert_eq!(TextMessageEventContent::markdown(markdown).body, body);
        assert_eq!(NoticeMessageEventContent::markdown(WAVE).body, ":wave:");

        let html_block =
            format!("<div>\n{WAVE}<IMG DATA-MX-EMOTICON title=':' alt=' a>b&amp;c '>\n</div>");
        assert_eq!(
            EmoteMessageEventContent::markdown(html_block).body,
            "<div>\n:wave::a>b&c:\n</div>"
        );
    }

    #[test]
    fn markdown_leaves_non_emoticon_markup_and_code_alone() {
        let ordinary_image = r#"<img src="mxc://example.org/image" alt="image">"#;
        let missing_shortcode = r#"<img data-mx-emoticon title="">"#;
        let markdown = format!(
            "<code>{WAVE}</code> <pre>{WAVE}</pre> <!-- {WAVE} --> {ordinary_image} {missing_shortcode} `{WAVE}` *x*"
        );
        assert_eq!(TextMessageEventContent::markdown(&markdown).body, markdown);

        let markdown = format!("~~~html\n{WAVE}\n~~~\n\n{WAVE}");
        assert_eq!(
            TextMessageEventContent::markdown(markdown).body,
            format!("~~~html\n{WAVE}\n~~~\n\n:wave:")
        );
    }
}
