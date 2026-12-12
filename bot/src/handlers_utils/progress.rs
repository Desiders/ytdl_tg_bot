use std::future::Future;

use rust_i18n::t;
use serde::Deserialize;
use telers::utils::text::{html_quote, html_text_link};
use url::Url;

use crate::{
    services::messenger::{
        AnswerInlineErrorRequest, DeleteMessageRequest, EditTarget, EditTextRequest, MessengerError, MessengerPort, SendTextRequest,
        SentMessage, TextFormat,
    },
    utils::prefixed,
};

/// Optional edits cannot delay the operation or outlive its final result.
pub async fn with_optional_updates<T>(operation: impl Future<Output = T>, updates: impl Future<Output = ()>) -> T {
    tokio::pin!(operation);
    tokio::select! {
        biased;
        result = &mut operation => result,
        () = updates => operation.await,
    }
}

pub async fn while_sending<T>(
    upload: impl Future<Output = T>,
    messenger: &(impl MessengerPort + ?Sized),
    target: EditTarget<'_>,
    locale: &str,
    base: Option<&str>,
) -> T {
    let text = prefixed(base, &t!("progress.sending", locale = locale));
    with_optional_updates(upload, async {
        let _ = messenger
            .edit_text(EditTextRequest {
                is_progress: false,
                target,
                text: &text,
                format: Some(TextFormat::Html),
                disable_link_preview: true,
                clear_inline_keyboard: false,
            })
            .await;
    })
    .await
}

pub async fn new(
    messenger: &(impl MessengerPort + ?Sized),
    text: &str,
    chat_id: i64,
    reply_to_message_id: Option<i64>,
    format: Option<TextFormat>,
) -> Result<SentMessage, MessengerError> {
    messenger
        .send_text(SendTextRequest {
            chat_id,
            text,
            reply_to_message_id,
            ephemeral: None,
            format,
            disable_link_preview: true,
        })
        .await
}

pub async fn is_preparing(
    messenger: &(impl MessengerPort + ?Sized),
    chat_id: i64,
    message_id: i64,
    locale: &str,
    base: Option<&str>,
) -> Result<(), MessengerError> {
    let text = prefixed(base, &t!("download.preparing", locale = locale));
    messenger
        .edit_text(EditTextRequest {
            is_progress: false,
            target: EditTarget::ChatMessage { chat_id, message_id },
            text: &text,
            format: Some(TextFormat::Html),
            disable_link_preview: true,
            clear_inline_keyboard: false,
        })
        .await
}

pub async fn is_sending(
    messenger: &(impl MessengerPort + ?Sized),
    chat_id: i64,
    message_id: i64,
    locale: &str,
    base: Option<&str>,
) -> Result<(), MessengerError> {
    let text = prefixed(base, &t!("progress.sending", locale = locale));
    messenger
        .edit_text(EditTextRequest {
            is_progress: false,
            target: EditTarget::ChatMessage { chat_id, message_id },
            text: &text,
            format: Some(TextFormat::Html),
            disable_link_preview: true,
            clear_inline_keyboard: false,
        })
        .await
}

#[derive(Deserialize)]
struct DownloadProgress {
    downloaded_bytes: Option<f64>,
    total_bytes: Option<f64>,
    total_bytes_estimate: Option<f64>,
    speed: Option<f64>,
    eta: Option<u64>,
}

fn megabytes(bytes: f64, locale: &str) -> String {
    let value = format!("{:.1}", bytes / 1_000_000.0);
    match locale {
        "ru" | "uk" | "es" | "pt" | "id" | "vi" => value.replace('.', ","),
        "ar" | "fa" => value.replace('.', "٫"),
        _ => value,
    }
}

fn progress_line(progress: &str, locale: &str) -> String {
    let Ok(data) = serde_json::from_str::<DownloadProgress>(progress) else {
        // Older nodes send a human-readable yt-dlp progress line.
        return t!("progress.media_progress", locale = locale, progress = progress).into_owned();
    };
    let mut fields = vec![];
    if let Some(done) = data.downloaded_bytes {
        let amount = megabytes(done, locale);
        let unit = t!("units.mb", locale = locale);
        if let Some(total) = data.total_bytes.or(data.total_bytes_estimate).filter(|total| *total > 0.0) {
            let percent = (100.0 * done / total).clamp(0.0, 100.0);
            let approx = if data.total_bytes.is_some() { "" } else { "≈" };
            fields.push(format!("{percent:.0}%"));
            fields.push(format!("{amount} / {approx}{} {unit}", megabytes(total, locale)));
        } else {
            fields.push(format!("{amount} {unit}"));
        }
    }
    if let Some(speed) = data.speed.filter(|speed| *speed > 0.0) {
        fields.push(t!("units.speed", locale = locale, value = megabytes(speed, locale)).into_owned());
    }
    let mut text = fields.join(" · ");
    if let Some(seconds) = data.eta.filter(|seconds| *seconds > 0) {
        if !text.is_empty() {
            text.push('\n');
        }
        text.push_str(&t!("units.remaining", locale = locale, seconds = seconds));
    }
    text
}

pub struct PlaylistItem<'a> {
    pub current_media_index: usize,
    pub playlist_len: usize,
    pub webpage_url: &'a Url,
}

pub async fn is_downloading_with_progress(
    messenger: &(impl MessengerPort + ?Sized),
    chat_id: i64,
    message_id: i64,
    progress: String,
    item: PlaylistItem<'_>,
    locale: &str,
    base: Option<&str>,
) -> Result<(), MessengerError> {
    let PlaylistItem {
        current_media_index,
        playlist_len,
        webpage_url,
    } = item;
    let format = base.map(|_| TextFormat::Html);
    let header = if playlist_len > 1 {
        let url = link_text(webpage_url, format);
        let playlist_header = t!(
            "progress.downloading_playlist",
            locale = locale,
            current = current_media_index,
            total = playlist_len
        );
        format!("{playlist_header}\n{url}")
    } else {
        t!("progress.downloading", locale = locale).into_owned()
    };
    // With a base text the message is HTML, so escape the dynamic progress value.
    let progress = progress_line(&progress, locale);
    let progress_line = if base.is_some() { html_quote(&progress) } else { progress };
    let text = prefixed(base, &format!("{header}\n\n{progress_line}"));
    messenger
        .edit_text(EditTextRequest {
            is_progress: true,
            target: EditTarget::ChatMessage { chat_id, message_id },
            text: &text,
            format,
            disable_link_preview: true,
            clear_inline_keyboard: false,
        })
        .await
}

pub async fn is_downloading_with_progress_in_chosen_inline(
    messenger: &(impl MessengerPort + ?Sized),
    inline_message_id: &str,
    progress: String,
    locale: &str,
) -> Result<(), MessengerError> {
    let header = t!("progress.downloading", locale = locale);
    let progress_line = progress_line(&progress, locale);
    let text = format!("{header}\n\n{progress_line}");
    messenger
        .edit_text(EditTextRequest {
            is_progress: true,
            target: EditTarget::InlineMessage { inline_message_id },
            text: &text,
            format: None,
            disable_link_preview: true,
            clear_inline_keyboard: true,
        })
        .await
}

fn link_text(url: &Url, format: Option<TextFormat>) -> String {
    match format {
        Some(TextFormat::Html) if url.as_str().len() > 3500 => html_text_link(url.host_str().unwrap_or("…"), html_quote(url.as_str())),
        Some(TextFormat::Html) => html_quote(url.as_str()),
        None => url.to_string(),
    }
}

/// Every download error ends with the link the user sent, so the link survives even when the user's own message is gone.
pub fn with_link(text: &str, original_url: &Url, format: Option<TextFormat>) -> String {
    format!("{text}\n\n{}", link_text(original_url, format))
}

/// `None` when the text already names the link, as the `/shazam` caption does.
pub fn with_optional_link(text: &str, original_url: Option<&Url>, format: Option<TextFormat>) -> String {
    match original_url {
        Some(original_url) => with_link(text, original_url, format),
        None => text.to_owned(),
    }
}

pub async fn is_error_in_progress(
    messenger: &(impl MessengerPort + ?Sized),
    chat_id: i64,
    message_id: i64,
    text: &str,
    original_url: Option<&Url>,
    format: Option<TextFormat>,
) -> Result<(), MessengerError> {
    messenger
        .edit_text(EditTextRequest {
            is_progress: false,
            target: EditTarget::ChatMessage { chat_id, message_id },
            text: &with_optional_link(text, original_url, format),
            format,
            disable_link_preview: true,
            clear_inline_keyboard: false,
        })
        .await
}

pub async fn is_error_in_chosen_inline(
    messenger: &(impl MessengerPort + ?Sized),
    inline_message_id: &str,
    text: &str,
    original_url: &Url,
    format: Option<TextFormat>,
) -> Result<(), MessengerError> {
    messenger
        .edit_text(EditTextRequest {
            is_progress: false,
            target: EditTarget::InlineMessage { inline_message_id },
            text: &with_link(text, original_url, format),
            format,
            disable_link_preview: true,
            clear_inline_keyboard: true,
        })
        .await
}

pub async fn is_error_in_inline_query(messenger: &(impl MessengerPort + ?Sized), query_id: &str, text: &str) -> Result<(), MessengerError> {
    messenger.answer_inline_error(AnswerInlineErrorRequest { query_id, text }).await
}

pub async fn delete(messenger: &(impl MessengerPort + ?Sized), chat_id: i64, message_id: i64) -> Result<(), MessengerError> {
    messenger.delete_message(DeleteMessageRequest { chat_id, message_id }).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn progress_localizes_estimates_and_handles_unknown_totals_and_legacy_nodes() {
        let mut progress =
            serde_json::json!({"downloaded_bytes": 7_800_000, "total_bytes_estimate": 18_500_000, "speed": 2_100_000, "eta": 5});
        let line = progress_line(&progress.to_string(), "ru");
        assert!(line.starts_with("42% · 7,8 / ≈18,5 МБ · 2,1 МБ/с\n"));
        progress["total_bytes_estimate"] = serde_json::Value::Null;
        assert!(progress_line(&progress.to_string(), "en").starts_with("7.8 MB · 2.1 MB/s\n"));
        assert!(progress_line("42% at 2MiB/s", "ru").contains("42% at 2MiB/s"));
    }
}
