use crate::{config::BlacklistedConfig, entities::MediaOptions};

use froodi::async_impl::Container;
use psl::Psl;
use std::{convert::Infallible, future::Future, str::FromStr};
use telers::{
    types::{Message, MessageEntity, TextQuote},
    FilterResult, Request,
};
use tracing::info;
use url::{Host, Url};

fn start_timestamp(url: &Url) -> Option<i64> {
    let value = url
        .query_pairs()
        .find(|(key, _)| key == "t")
        .map(|(_, value)| value)
        .or_else(|| url.fragment()?.strip_prefix("t=").map(Into::into))?;
    let mut rest = value.as_ref();
    let mut seconds = 0_i64;
    for (unit, multiplier) in [('h', 3600), ('m', 60), ('s', 1)] {
        if let Some((number, suffix)) = rest.split_once(unit) {
            let n = number.parse::<u32>().ok()?;
            seconds += i64::from(n) * multiplier;
            rest = suffix;
        }
    }
    if rest == value {
        seconds = rest.parse::<i64>().ok()?;
    } else if !rest.is_empty() {
        return None;
    }
    // Some sites use t for a Unix timestamp or a tracking token.
    (1..=7 * 86400).contains(&seconds).then_some(seconds)
}

fn select_link(text: &str, entities: &[MessageEntity], quote: Option<&TextQuote>) -> Option<(Url, MediaOptions)> {
    // All Telegram offsets are UTF-16 code units. A quote position is approximate,
    // so match its actual text and use proximity to distinguish repeated links.
    let quoted = quote.filter(|q| !q.text.is_empty()).and_then(|q| {
        let position = usize::try_from(q.position).unwrap_or_default();
        let start = text
            .match_indices(q.text.as_ref())
            .map(|(byte, _)| text[..byte].encode_utf16().count())
            .min_by_key(|&offset| offset.abs_diff(position))?;
        Some(start..start + q.text.encode_utf16().count())
    });

    // Prefer Telegram's exact URL boundaries, excluding surrounding punctuation.
    // Inline queries and unformatted text may have no URL entities.
    let mut units = Vec::new();
    let urls = entities.iter().filter_map(|entity| {
        let MessageEntity::Url(link) = entity else { return None };
        let start = usize::try_from(link.offset).ok()?;
        let end = start.checked_add(usize::try_from(link.length).ok()?)?;
        if units.is_empty() {
            units.extend(text.encode_utf16());
        }
        let literal = String::from_utf16(units.get(start..end)?).ok()?;
        Some((Url::parse(&literal).ok()?, start..end))
    });
    let words = text
        .split_inclusive(char::is_whitespace)
        .scan(0, |offset, part| {
            let start = *offset;
            *offset += part.encode_utf16().count();
            Some((part.trim_end(), start))
        })
        .filter_map(|(word, start)| Some((Url::parse(word).ok()?, start..start + word.encode_utf16().count())));

    let (url, span) = urls
        .chain(words)
        .filter(|(url, _)| url.origin().is_tuple() && url.domain().is_some())
        .min_by_key(|(_, span)| {
            let in_quote = quoted
                .as_ref()
                .is_some_and(|range| range.start <= span.start && span.end <= range.end);
            (!in_quote, span.start)
        })?;
    let has_spoiler = entities.iter().any(|entity| {
        let MessageEntity::Spoiler(spoiler) = entity else { return false };
        let (Ok(pos), Ok(len)) = (usize::try_from(spoiler.offset), usize::try_from(spoiler.length)) else {
            return false;
        };
        len > 0 && pos < span.end && pos.saturating_add(len) > span.start
    });
    let options = MediaOptions {
        has_spoiler,
        start_timestamp: start_timestamp(&url),
        ..MediaOptions::default()
    };
    Some((url, options))
}

pub fn get_host_from_text(text: &str) -> Option<Host> {
    let words: Vec<&str> = text.split_whitespace().collect();
    for word in words {
        if let Ok(url) = Url::parse(word) {
            if let Some(host) = url.host() {
                let host = host.to_owned();
                if let Some(suffix) = psl::List.suffix(host.to_string().as_bytes()) {
                    if suffix.is_known() && suffix.typ().unwrap() == psl::Type::Icann {
                        return Some(host);
                    }
                }
            }
        }
        if let Ok(host) = Host::parse(word) {
            if let Some(suffix) = psl::List.suffix(host.to_string().as_bytes()) {
                if suffix.is_known() && suffix.typ().unwrap() == psl::Type::Icann {
                    return Some(host);
                }
            }
        }
    }
    None
}

fn find_link(request: &mut Request, with_reply: bool) -> bool {
    let update = &request.update;
    let Some(text) = update.text().or(update.query()).or_else(|| update.guest_message()?.caption()) else {
        return false;
    };
    let entities = update.entities().or_else(|| update.caption_entities()).unwrap_or_default();
    let selected = select_link(text, entities, None).or_else(|| {
        if !with_reply {
            return None;
        }
        let reply = update.reply_to_message()?;
        let text = reply.text().or_else(|| reply.caption())?;
        let entities = reply.entities().or_else(|| reply.caption_entities()).unwrap_or_default();
        select_link(text, entities, update.quote())
    });
    let Some((url, options)) = selected else { return false };
    request.extensions.insert(url);
    request.extensions.insert(options);
    true
}

pub fn text_contains_url(request: &mut Request) -> impl Future<Output = FilterResult<Infallible>> {
    let found = find_link(request, false);
    async move { Ok(found) }
}

#[allow(clippy::module_name_repetitions)]
pub fn text_contains_url_with_reply(request: &mut Request) -> impl Future<Output = FilterResult<Infallible>> {
    let found = find_link(request, true);
    async move { Ok(found) }
}

#[allow(clippy::module_name_repetitions)]
pub fn text_contains_host_with_reply(request: &mut Request) -> impl Future<Output = FilterResult<Infallible>> {
    let result = if let Some(text) = request.update.text().or(request.update.query()) {
        let mut host_found = false;
        if let Some(host) = get_host_from_text(text) {
            host_found = true;
            request.extensions.insert(host);
        }
        if !host_found {
            if let Some(text) = request.update.reply_to_message().and_then(Message::text) {
                if let Some(host) = get_host_from_text(text) {
                    host_found = true;
                    request.extensions.insert(host);
                }
            }
        }
        host_found
    } else {
        false
    };
    async move { Ok(result) }
}

pub fn url_is_blacklisted(request: &mut Request) -> impl Future<Output = FilterResult<Infallible>> {
    let url_option = request.extensions.get::<Url>().cloned();
    let container_option = request.extensions.get::<Container>().cloned();
    let chat_id = request.update.chat().map(telers::types::Chat::id);
    async move {
        let Some(url) = url_option else {
            return Ok(false);
        };
        let Some(domain) = url.domain() else {
            return Ok(false);
        };
        let Some(container) = container_option else {
            return Ok(false);
        };
        let cfg = container.get::<BlacklistedConfig>().await.unwrap();
        let blacklisted = cfg.domains.iter().any(|blacklisted| blacklisted == domain);
        if blacklisted {
            info!(?chat_id, domain, "Skipping blacklisted domain");
        }
        Ok(blacklisted)
    }
}

pub fn url_is_skippable_by_param(request: &mut Request) -> impl Future<Output = FilterResult<Infallible>> {
    let mut result: bool = false;
    if let Some(url) = request.extensions.get::<Url>() {
        for (key, value) in url.query_pairs() {
            if ["yv2t", "yv2t_bot", "download"].contains(&&*key.to_lowercase()) && !bool::from_str(&value).unwrap_or(true) {
                result = true;
                break;
            }
        }
    }
    async move { Ok(result) }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn get_url_from_text(text: &str) -> Option<Url> {
        select_link(text, &[], None).map(|(url, _)| url)
    }

    #[test]
    fn replies_select_whole_quoted_links_and_use_their_own_spoilers() {
        use std::sync::Arc;
        use telers::{
            types::{ChatPrivate, MessageEntitySpoiler, MessageEntityUrl, MessageText, Update, UpdateMessage},
            Bot, Context, Extensions,
        };

        let first = "https://example.test/one";
        let second = "https://example.test/two?t=2m5s";
        let reply = format!("😀 {first} and ({second}).");
        let offset = i64::try_from(format!("😀 {first} and (").encode_utf16().count()).unwrap();
        let length = i64::try_from(second.len()).unwrap();
        let reply = MessageText::new(1, 1, ChatPrivate::new(3), reply).entities(vec![
            MessageEntityUrl::new(3, i64::try_from(first.len()).unwrap()).into(),
            MessageEntityUrl::new(offset, length).into(),
            MessageEntitySpoiler::new(offset, length).into(),
        ]);
        let selected = |text: &str, quote: Option<TextQuote>| {
            let message = MessageText::new(2, 1, ChatPrivate::new(3), text)
                .reply_to_message(reply.clone())
                .quote_option(quote);
            let mut request = Request {
                bot: Bot::new("1:synthetic"),
                update: Arc::new(Update::Message(UpdateMessage::new(2, message))),
                context: Context::default(),
                extensions: Extensions::default(),
            };
            assert!(find_link(&mut request, true));
            (
                request.extensions.get::<Url>().unwrap().to_string(),
                *request.extensions.get::<MediaOptions>().unwrap(),
            )
        };
        let quote = TextQuote::new(second, offset).is_manual(true);
        assert_eq!(
            selected("/vd", Some(quote.clone())),
            (
                second.to_owned(),
                MediaOptions {
                    has_spoiler: true,
                    start_timestamp: Some(125),
                    ..MediaOptions::default()
                }
            )
        );
        assert_eq!(selected("/ad", Some(quote.clone())).0, second);
        for selection in [
            selected("/vd", None),
            selected("/vd", Some(TextQuote::new("and", offset - 4))),
            selected("/vd", Some(TextQuote::new("https://example.test/tw", offset))),
            selected(&format!("/vd {first}"), Some(quote)),
        ] {
            assert_eq!(selection, (first.to_owned(), MediaOptions::default()));
        }
    }

    #[test]
    fn identical_urls_use_utf16_positions_to_select_the_spoiler() {
        use telers::types::MessageEntitySpoiler;
        let link = "https://example.test/v";
        let text = format!("{link} 😀 {link}");
        let second = i64::try_from(link.len()).unwrap() + 4;
        let entities = [MessageEntitySpoiler::new(second, 1).into()];
        assert!(!select_link(&text, &entities, None).unwrap().1.has_spoiler);
        let quote = TextQuote::new(link, second);
        assert!(select_link(&text, &entities, Some(&quote)).unwrap().1.has_spoiler);
    }

    #[test]
    fn timestamps_accept_seconds_and_ordered_units_only() {
        for (suffix, expected) in [
            ("?t=125", Some(125)),
            ("?v=x&t=125s", Some(125)),
            ("#t=1h2m5s", Some(3725)),
            ("?t=0", None),
            ("?t=-1", None),
            ("?t=2m1h", None),
            ("?t=2m5", None),
            ("?t=1700000000", None),
            ("?t=999999999999999999999h", None),
            ("?t=token", None),
        ] {
            let url = Url::parse(&format!("https://example.test/v{suffix}")).unwrap();
            assert_eq!(start_timestamp(&url), expected, "{suffix}");
        }
    }

    #[test]
    fn skips_non_network_scheme_and_returns_next_url() {
        let url = get_url_from_text("text: https://example.com/watch?v=1").expect("expected URL");

        assert_eq!(url.as_str(), "https://example.com/watch?v=1");
    }

    #[test]
    fn skips_ip_literal_hosts() {
        for text in [
            "https://127.0.0.1",
            "https://127.0.0.1:8080/x",
            "http://192.168.1.10/clip.mp4",
            "https://10",
            "https://2130706433",
            "https://0x7f.1",
            "https://[::1]/x",
        ] {
            assert!(get_url_from_text(text).is_none(), "{text}");
        }

        let url = get_url_from_text("https://10 https://example.com/x").expect("expected URL");

        assert_eq!(url.as_str(), "https://example.com/x");
    }

    #[test]
    fn skips_non_network_schemes_and_bare_hosts() {
        for text in [
            "mailto:someone@example.com",
            "file:///tmp/video.mp4",
            "javascript:alert(1)",
            "data:text/plain,hi",
            "example.com/watch?v=1",
            "www.example.com",
            "",
        ] {
            assert!(get_url_from_text(text).is_none(), "{text}");
        }
    }

    #[test]
    fn takes_first_network_url_among_words() {
        let url = get_url_from_text("look at this: https://one.example/a and https://two.example/b").expect("expected URL");

        assert_eq!(url.as_str(), "https://one.example/a");
    }

    #[test]
    fn keeps_query_fragment_port_and_userinfo() {
        let url = get_url_from_text("https://user:pw@example.com:8443/v?id=1&x=2#t=3").expect("expected URL");

        assert_eq!(url.as_str(), "https://user:pw@example.com:8443/v?id=1&x=2#t=3");
        assert_eq!(url.domain(), Some("example.com"));
    }

    #[test]
    fn normalizes_scheme_and_host_case() {
        let url = get_url_from_text("HTTPS://WWW.EXAMPLE.COM/Path").expect("expected URL");

        assert_eq!(url.as_str(), "https://www.example.com/Path");
    }

    #[test]
    fn accepts_other_network_schemes() {
        assert_eq!(get_url_from_text("http://example.com/a").unwrap().as_str(), "http://example.com/a");
        assert_eq!(get_url_from_text("ftp://example.com/a").unwrap().scheme(), "ftp");
    }

    #[test]
    fn host_from_text_requires_known_public_suffix() {
        assert_eq!(
            get_host_from_text("https://sub.example.co.uk/x").unwrap().to_string(),
            "sub.example.co.uk"
        );
        assert_eq!(get_host_from_text("block example.com please").unwrap().to_string(), "example.com");
        for text in [
            "localhost",
            "https://localhost/x",
            "127.0.0.1",
            "https://127.0.0.1/x",
            "intranet.localdomain",
            "",
        ] {
            assert!(get_host_from_text(text).is_none(), "{text}");
        }
    }

    #[test]
    fn returns_none_when_only_non_network_scheme_exists() {
        let url = get_url_from_text("text:");

        assert!(url.is_none());
    }
}
