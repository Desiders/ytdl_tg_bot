use telers::utils::text::{html_bold, html_quote, html_text_link};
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

/// Render a title and its separator, with space for the accompanying text.
pub fn caption_title(title: Option<&str>, body: Option<&str>, limit: usize) -> (String, usize) {
    let Some(title) = title
        .map(str::trim)
        .filter(|title| !title.is_empty() && body.map(str::trim) != Some(*title))
    else {
        return (String::new(), 0);
    };
    let limit = if body.is_some() { limit.saturating_sub(2) } else { limit };
    if limit == 0 {
        return (String::new(), 0);
    }

    let title = truncate_text(title, limit);
    let mut units = title.encode_utf16().count();
    let mut html = html_bold(html_quote(title));
    if body.is_some() {
        html.push('\n');
        units += 1;
    }
    (html, units)
}

pub fn is_tiktok(url: &Url) -> bool {
    url.domain()
        .is_some_and(|host| host == "tiktok.com" || host.ends_with(".tiktok.com"))
}

pub fn media_quote_title<'a>(title: Option<&'a str>, description: Option<&str>, url: Option<&Url>) -> Option<&'a str> {
    let title = title.filter(|title| !title.trim().is_empty())?;
    if url.is_some_and(is_tiktok)
        && description.is_some_and(|text| {
            // yt-dlp copies desc into the title, truncating it to 69 characters plus "...".
            title.trim() == text.trim()
                || title
                    .strip_suffix("...")
                    .is_some_and(|prefix| prefix.chars().count() == 69 && text.starts_with(prefix) && text.chars().count() > 72)
        })
    {
        return None;
    }
    Some(title)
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
