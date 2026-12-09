use std::borrow::Cow;

use pulldown_cmark::{CowStr, Event, Parser, Tag, TagEnd};
use telers::utils::text::html_quote;
use url::Url;

use crate::utils::truncate_text;

enum Part<'a> {
    Text(CowStr<'a>),
    Open(Option<(Cow<'a, str>, &'static str)>),
    Close,
}

pub(super) fn render(source: &str, limit: usize) -> String {
    if limit == 0 {
        return String::new();
    }
    let parts = parse(source);
    let has_text = parts.iter().any(|part| matches!(part, Part::Text(text) if !text.trim().is_empty()));
    if !has_text {
        return html_quote(truncate_text(source, limit));
    }

    let units: usize = parts
        .iter()
        .filter_map(|part| match part {
            Part::Text(text) => Some(text.encode_utf16().count()),
            _ => None,
        })
        .sum();
    let mut remaining = limit - usize::from(units > limit);

    let mut html = String::new();
    let mut closing_tags = Vec::new();
    for part in parts {
        match part {
            Part::Text(text) => {
                let mut end = 0;
                for ch in text.chars() {
                    let Some(rest) = remaining.checked_sub(ch.len_utf16()) else {
                        break;
                    };
                    remaining = rest;
                    end += ch.len_utf8();
                }
                html.push_str(&html_quote(&text[..end]));
                if end < text.len() {
                    html.push('…');
                    break;
                }
            }
            Part::Open(tag) => {
                closing_tags.push(tag.map(|(open, close)| {
                    html.push_str(&open);
                    close
                }));
            }
            Part::Close => {
                if let Some(Some(close)) = closing_tags.pop() {
                    html.push_str(close);
                }
            }
        }
    }
    for close in closing_tags.into_iter().rev().flatten() {
        html.push_str(close);
    }
    html
}

fn parse(source: &str) -> Vec<Part<'_>> {
    let mut parts = Vec::new();
    let mut previous_end = None;
    for (event, range) in Parser::new(source).into_offset_iter() {
        let part = match event {
            Event::Text(text) | Event::Code(text) | Event::Html(text) | Event::InlineHtml(text) => Part::Text(text),
            Event::SoftBreak | Event::HardBreak => Part::Text("\n".into()),
            Event::Start(Tag::Strong) => Part::Open(Some(("<b>".into(), "</b>"))),
            Event::Start(Tag::Emphasis) => Part::Open(Some(("<i>".into(), "</i>"))),
            Event::Start(Tag::Link { dest_url, .. }) => {
                let tag = Url::parse(&dest_url)
                    .ok()
                    .filter(|url| matches!(url.scheme(), "http" | "https") && url.has_host());
                Part::Open(tag.map(|url| {
                    let href = html_quote(url).replace('"', "&quot;");
                    (format!(r#"<a href="{href}">"#).into(), "</a>")
                }))
            }
            Event::End(TagEnd::Strong | TagEnd::Emphasis | TagEnd::Link) => {
                previous_end = Some(range.end);
                parts.push(Part::Close);
                continue;
            }
            Event::End(TagEnd::Image) => {
                previous_end = Some(range.end);
                continue;
            }
            _ => continue,
        };

        // CommonMark emits the breaks inside paragraphs. Keep the original breaks between blocks, too.
        if let Some(end) = previous_end.filter(|&end| end < range.start) {
            let breaks = source[end..range.start].matches('\n').count();
            if breaks > 0 {
                parts.push(Part::Text("\n".repeat(breaks).into()));
            }
        }
        previous_end = Some(if matches!(part, Part::Open(_)) { range.start } else { range.end });
        parts.push(part);
    }
    parts
}

#[cfg(test)]
mod tests {
    use super::render;

    #[test]
    fn source_description_respects_the_visible_budget() {
        let source = "[**A😀😀Z**](https://example.test/?q=&quot;)";
        assert_eq!(render(source, 5), r#"<a href="https://example.test/?q=%22"><b>A😀…</b></a>"#);
        assert_eq!(render(source, 6), r#"<a href="https://example.test/?q=%22"><b>A😀😀Z</b></a>"#);

        let source = "[ref]: https://example.test/?a=1&b=2";
        assert_eq!(render(source, 100), "[ref]: https://example.test/?a=1&amp;b=2");
        assert_eq!(render(source, 8), "[ref]: …");
    }
}
