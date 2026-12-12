use telers::utils::text::html_text_link;
use url::Url;

pub const BODY_UNITS: usize = 4_096;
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

pub fn prefixed(base: Option<&str>, body: &str) -> String {
    match base {
        Some(base) => format!("{base}\n\n{body}"),
        None => body.to_owned(),
    }
}

pub fn media_link(url: &Url, label: &str) -> String {
    format!("{}{}", html_text_link("&#8203;&#8203;", url), html_text_link(label, url))
}
