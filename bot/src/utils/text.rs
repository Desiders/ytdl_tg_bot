use telers::utils::text::html_text_link;
use url::Url;

pub const CAPTION_UNITS: usize = 1_024;

pub fn truncate_text(text: &str, limit: usize) -> String {
    if text.encode_utf16().count() <= limit {
        return text.to_owned();
    }
    let mut units = 0;
    let mut truncated = String::new();
    for ch in text.chars() {
        if units + ch.len_utf16() >= limit {
            break;
        }
        truncated.push(ch);
        units += ch.len_utf16();
    }
    truncated.push('…');
    truncated
}

fn invisible_link(webpage_url: Option<&Url>) -> Option<String> {
    webpage_url.map(|url| html_text_link("&#8203;&#8203;", url))
}

pub fn prefixed(base: Option<&str>, body: &str) -> String {
    match base {
        Some(base) => format!("{base}\n\n{body}"),
        None => body.to_owned(),
    }
}

pub fn media_link(webpage_url: Option<&Url>) -> Option<String> {
    let mut text = String::new();
    if let Some(invisible_link) = invisible_link(webpage_url) {
        text.push_str(&invisible_link);
    }
    if let Some(url) = webpage_url {
        text.push_str(&html_text_link("Link", url));
    }
    if text.is_empty() {
        None
    } else {
        Some(text)
    }
}
