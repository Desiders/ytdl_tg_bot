use std::{fmt::Write as _, future::Future};

use downloader_client::outcome::ExecutionOutcome;
use proto::{
    AUDIO_NOT_FOUND, AUTHENTICATION_REQUIRED, DOWNLOAD_TIMEOUT, FILE_SIZE_LIMIT_HEADER, FILE_TOO_LARGE, FORMAT_UNAVAILABLE, GEO_RESTRICTED,
    LIVESTREAM_UNSUPPORTED, NO_FORMATS_FIT, VIDEO_NOT_FOUND,
};
use rust_i18n::t;
use serde::Deserialize;
use telers::utils::text::{html_expandable_blockquote, html_quote, html_text_link};
use tokio::sync::mpsc;
use tonic::{Code, Status};
use url::Url;

use crate::{
    entities::{Media, MediaInPlaylist, ParseRangeError},
    services::{
        download::media::DownloadMediaErrorKind,
        get_media::{GetInfoErrorKind, GetMediaByURLErrorKind, SkippedMedia},
        messenger::{
            AnswerInlineErrorRequest, DeleteMessageRequest, EditTarget, EditTextRequest, MessengerError, MessengerPort, SendTextRequest,
            SentMessage, TextFormat,
        },
        node_router::{DownloadErrorKind, GetMediaInfoErrorKind},
    },
    utils::{prefixed, truncate_text, ErrorFormatter, BODY_UNITS},
};

const MAX_URL_UNITS: usize = 3_500;

/// Stop taking updates when the download is ready. An edit that has reached
/// Telegram needs to finish before the caller can replace the same message.
pub async fn with_download_progress<T, F>(
    operation: impl Future<Output = T>,
    mut updates: mpsc::UnboundedReceiver<String>,
    mut edit: impl FnMut(String) -> F,
) -> T
where
    F: Future<Output = Result<(), MessengerError>>,
{
    tokio::pin!(operation);
    loop {
        let next = tokio::select! {
            biased;
            result = &mut operation => return result,
            next = updates.recv() => next,
        };
        let Some(next) = next else {
            return operation.await;
        };
        let editing = edit(next);
        tokio::pin!(editing);
        tokio::select! {
            biased;
            edited = &mut editing => {
                if edited.is_err() {
                    return operation.await;
                }
            }
            result = &mut operation => {
                let _ = editing.await;
                return result;
            }
        }
    }
}

pub async fn send_with_status<T>(
    upload: impl Future<Output = T>,
    messenger: &(impl MessengerPort + ?Sized),
    outcome: &ExecutionOutcome,
    target: Option<EditTarget<'_>>,
    locale: &str,
    base: Option<&str>,
) -> T {
    if let Some(target) = target {
        let _ = is_sending(messenger, outcome, target, locale, base).await;
    }
    upload.await
}

pub async fn new(
    messenger: &(impl MessengerPort + ?Sized),
    outcome: Option<&ExecutionOutcome>,
    text: &str,
    chat_id: i64,
    reply_to_message_id: Option<i64>,
    format: Option<TextFormat>,
) -> Result<SentMessage, MessengerError> {
    messenger
        .send_text(SendTextRequest {
            outcome,
            chat_id,
            message_thread_id: None,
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
    outcome: &ExecutionOutcome,
    chat_id: i64,
    message_id: i64,
    locale: &str,
    base: Option<&str>,
) -> Result<(), MessengerError> {
    let text = prefixed(base, &t!("download.preparing", locale = locale));
    messenger
        .edit_text(EditTextRequest {
            outcome: Some(outcome),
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
    outcome: &ExecutionOutcome,
    target: EditTarget<'_>,
    locale: &str,
    base: Option<&str>,
) -> Result<(), MessengerError> {
    let text = prefixed(base, &t!("progress.sending", locale = locale));
    messenger
        .edit_text(EditTextRequest {
            outcome: Some(outcome),
            is_progress: true,
            target,
            text: &text,
            format: Some(TextFormat::Html),
            disable_link_preview: true,
            clear_inline_keyboard: false,
        })
        .await
}

pub fn range_error(err: &ParseRangeError, locale: &str) -> String {
    let key = match err {
        ParseRangeError::ZeroStep => "download.zero_step",
        ParseRangeError::InvalidNumber(_) | ParseRangeError::InvalidFormat => "download.error_parse_range",
    };
    t!(key, locale = locale).into_owned()
}

#[derive(Clone)]
pub struct ErrorMessage {
    pub reason: String,
    pub details: String,
}

impl ErrorMessage {
    /// Keep HTML intact by budgeting the visible text before escaping it.
    pub fn render(&self, url: Option<&Url>, base: Option<&str>) -> String {
        let reserved =
            url.map_or(0, |url| url.as_str().len().min(MAX_URL_UNITS) + 2) + base.map_or(0, |text| text.encode_utf16().count() + 2);
        let budget = BODY_UNITS.saturating_sub(reserved);
        let reason = truncate_text(&self.reason, budget);
        let remaining = budget.saturating_sub(reason.encode_utf16().count() + 1);
        let mut text = html_quote(&reason);
        if !self.details.is_empty() && remaining > 1 {
            let details = truncate_text(&self.details, remaining);
            text.push('\n');
            text.push_str(&html_expandable_blockquote(html_quote(details)));
        }
        text
    }
}

fn size_limit(bytes: u64, locale: &str) -> String {
    t!("download.limit", locale = locale, limit = bytes.div_ceil(1_000_000)).into_owned()
}

fn rpc_reason(status: &Status, limit: u64, locale: &str) -> Option<String> {
    let key = match (status.code(), status.message()) {
        (Code::InvalidArgument, FILE_TOO_LARGE | NO_FORMATS_FIT) => {
            let bytes = status
                .metadata()
                .get(FILE_SIZE_LIMIT_HEADER)
                .and_then(|value| value.to_str().ok())
                .and_then(|value| value.parse().ok())
                .unwrap_or(limit);
            return Some(size_limit(bytes, locale));
        }
        (Code::Aborted, AUTHENTICATION_REQUIRED) => "download.auth",
        (Code::Aborted, GEO_RESTRICTED) => "download.geo",
        (Code::NotFound, VIDEO_NOT_FOUND) => "download.video_missing",
        (Code::NotFound, AUDIO_NOT_FOUND) => "download.audio_missing",
        (Code::NotFound, FORMAT_UNAVAILABLE) => "format.unavailable",
        (Code::InvalidArgument, LIVESTREAM_UNSUPPORTED) => "download.live",
        (Code::DeadlineExceeded, _) | (Code::Internal, DOWNLOAD_TIMEOUT) => "download.timeout",
        _ => return None,
    };
    Some(t!(key, locale = locale).into_owned())
}

pub fn info_reason(err: &GetMediaInfoErrorKind, limit: u64, locale: &str) -> Option<String> {
    match err {
        GetMediaInfoErrorKind::Rpc(status) => rpc_reason(status, limit, locale),
        GetMediaInfoErrorKind::NodeUnavailable => Some(t!("download.busy", locale = locale).into_owned()),
        GetMediaInfoErrorKind::Metadata(_) => None,
    }
}

pub fn info_error(err: &GetMediaByURLErrorKind, fallback: &str, limit: u64, locale: &str, formatter: &ErrorFormatter) -> ErrorMessage {
    let reason = match err {
        GetMediaByURLErrorKind::TooLarge(bytes) => Some(size_limit(*bytes, locale)),
        GetMediaByURLErrorKind::NodeUnavailable => Some(t!("download.busy", locale = locale).into_owned()),
        GetMediaByURLErrorKind::GetInfo(GetInfoErrorKind::Client(err)) => info_reason(err, limit, locale),
        GetMediaByURLErrorKind::Database(_) => {
            return ErrorMessage {
                reason: t!(fallback, locale = locale).into_owned(),
                details: String::new(),
            }
        }
        _ => None,
    };
    ErrorMessage {
        reason: reason.unwrap_or_else(|| t!(fallback, locale = locale).into_owned()),
        details: formatter.format(err).into_owned(),
    }
}

pub fn download_error(
    errors: &[DownloadErrorKind],
    fatal: Option<&DownloadMediaErrorKind>,
    limit: u64,
    locale: &str,
    formatter: &ErrorFormatter,
) -> ErrorMessage {
    let mut details = Vec::new();
    let mut reasons = Vec::new();
    let last = match fatal {
        Some(DownloadMediaErrorKind::Download(err)) => Some(err),
        _ => None,
    };
    for error in errors.iter().chain(last) {
        let reason = match error {
            DownloadErrorKind::Rpc(status) => rpc_reason(status, limit, locale),
            DownloadErrorKind::NodeUnavailable => Some(t!("download.busy", locale = locale).into_owned()),
            DownloadErrorKind::MediaTimeout => Some(t!("download.timeout", locale = locale).into_owned()),
            DownloadErrorKind::InvalidStream | DownloadErrorKind::ExecutionUncertain => {
                Some(t!("download.execution_unknown", locale = locale).into_owned())
            }
            _ => None,
        };
        if let Some(reason) = reason {
            if !reasons.contains(&reason) {
                reasons.push(reason);
            }
        }
        let detail = formatter.format(error).into_owned();
        if !details.contains(&detail) {
            details.push(detail);
        }
    }
    if let Some(error) = fatal.filter(|_| last.is_none()) {
        details.push(formatter.format(error).into_owned());
    }
    if reasons.is_empty() {
        reasons.push(t!("progress.error_downloading", locale = locale).into_owned());
    }
    if fatal.is_none() && errors.len() > 1 {
        details.insert(0, t!("download.candidates", locale = locale, count = errors.len()).into_owned());
    }
    ErrorMessage {
        reason: reasons.join(" "),
        details: details.join("\n"),
    }
}

pub fn send_error(err: &MessengerError, locale: &str, formatter: &ErrorFormatter, upload: bool) -> ErrorMessage {
    let mut reason = match err {
        MessengerError::RetryAfter(seconds) => t!("download.flood", locale = locale, seconds = seconds).into_owned(),
        _ => t!("download.error_send_media", locale = locale).into_owned(),
    };
    if upload {
        reason.push(' ');
        reason.push_str(&t!("download.upload_failed_resend", locale = locale));
    }
    ErrorMessage {
        reason,
        details: formatter.format(err).into_owned(),
    }
}

pub struct FailedMedia {
    playlist_index: i16,
    webpage_url: Option<Url>,
    error: ErrorMessage,
}

impl FailedMedia {
    pub fn new(media: Media, error: ErrorMessage) -> Self {
        Self {
            playlist_index: media.playlist_index,
            webpage_url: Some(media.webpage_url),
            error,
        }
    }
}

pub fn skipped_media(items: Vec<SkippedMedia>, limit: u64, locale: &str, formatter: &ErrorFormatter) -> Vec<FailedMedia> {
    items
        .into_iter()
        .map(|item| FailedMedia {
            playlist_index: item.playlist_index,
            webpage_url: Some(item.webpage_url),
            error: info_error(&item.error, "download.error_get_info", limit, locale, formatter),
        })
        .collect()
}

pub fn playlist_error(
    mut failed: Vec<FailedMedia>,
    total: usize,
    playlist: &[MediaInPlaylist],
    err: Option<&MessengerError>,
    locale: &str,
    formatter: &ErrorFormatter,
) -> Option<ErrorMessage> {
    let skipped = total.saturating_sub(playlist.len() + failed.len());
    let mut add_failed = |items: &[MediaInPlaylist], err: &MessengerError| {
        let message = send_error(err, locale, formatter, false);
        failed.extend(items.iter().map(|item| FailedMedia {
            playlist_index: item.playlist_index,
            webpage_url: item.webpage_url.clone(),
            error: message.clone(),
        }));
    };
    let sent = match err {
        Some(MessengerError::PartialGroup { sent, failures, .. }) => {
            for (range, err) in failures {
                add_failed(&playlist[range.clone()], err);
            }
            *sent
        }
        Some(err) => {
            add_failed(playlist, err);
            0
        }
        None => playlist.len(),
    };
    if failed.is_empty() {
        return None;
    }
    if total == 1 {
        return failed.pop().map(|item| item.error);
    }
    failed.sort_by_key(|item| item.playlist_index);
    let mut summary = t!("download.delivered", locale = locale, sent = sent, total = total).into_owned();
    let mut details = String::new();
    let mut groups: Vec<(&str, Vec<String>)> = vec![];
    let mut diagnostics = Vec::new();
    for item in &failed {
        let number = format!("#{}", item.playlist_index);
        let reason = item.error.reason.as_str();
        if let Some((_, indices)) = groups.iter_mut().find(|(text, _)| *text == reason) {
            indices.push(number);
        } else {
            groups.push((reason, vec![number]));
        }
        if let Some(url) = &item.webpage_url {
            let _ = writeln!(details, "{}. {url}", item.playlist_index);
        }
        if !item.error.details.is_empty() && !diagnostics.contains(&item.error.details.as_str()) {
            diagnostics.push(item.error.details.as_str());
        }
    }
    for (reason, indices) in groups {
        let _ = write!(summary, "\n{} — {reason}", indices.join(", "));
    }
    if skipped > 0 {
        let _ = write!(summary, "\n{}", t!("download.skipped", locale = locale, count = skipped));
    }
    details.push_str(&diagnostics.join("\n"));
    Some(ErrorMessage {
        reason: summary,
        details: details.trim_end().to_owned(),
    })
}

#[derive(Deserialize)]
struct DownloadProgress {
    downloaded_bytes: Option<f64>,
    total_bytes: Option<f64>,
    total_bytes_estimate: Option<f64>,
    speed: Option<f64>,
    eta: Option<u64>,
}

fn megabytes(bytes: f64) -> String {
    format!("{:.1}", bytes / 1_000_000.0)
}

fn progress_line(progress: &str) -> Option<String> {
    let data = serde_json::from_str::<DownloadProgress>(progress).ok()?;
    let mut fields = vec![];
    if let Some(done) = data.downloaded_bytes {
        let amount = megabytes(done);
        if let Some(total) = data.total_bytes.or(data.total_bytes_estimate).filter(|total| *total > 0.0) {
            let percent = (100.0 * done / total).clamp(0.0, 100.0);
            let approx = if data.total_bytes.is_some() { "" } else { "≈" };
            fields.push(format!("{percent:.0}%"));
            fields.push(format!("{amount} / {approx}{} MB", megabytes(total)));
        } else {
            fields.push(format!("{amount} MB"));
        }
    }
    if let Some(speed) = data.speed.filter(|speed| *speed > 0.0) {
        fields.push(format!("{} MB/s", megabytes(speed)));
    }
    if let Some(seconds) = data.eta.filter(|seconds| *seconds > 0) {
        fields.push(format!("ETA {seconds}s"));
    }
    (!fields.is_empty()).then(|| fields.join(" · "))
}

pub struct PlaylistItem<'a> {
    pub current_media_index: usize,
    pub playlist_len: usize,
    pub webpage_url: &'a Url,
}

pub async fn is_downloading_with_progress(
    messenger: &(impl MessengerPort + ?Sized),
    outcome: &ExecutionOutcome,
    target: EditTarget<'_>,
    progress: String,
    item: PlaylistItem<'_>,
    locale: &str,
    base: Option<&str>,
) -> Result<(), MessengerError> {
    let Some(progress_line) = progress_line(&progress) else {
        return Ok(());
    };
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
    let text = prefixed(base, &format!("{header}\n\n{progress_line}"));
    messenger
        .edit_text(EditTextRequest {
            outcome: Some(outcome),
            is_progress: true,
            target,
            text: &text,
            format,
            disable_link_preview: true,
            clear_inline_keyboard: false,
        })
        .await
}

pub async fn is_downloading_with_progress_in_chosen_inline(
    messenger: &(impl MessengerPort + ?Sized),
    outcome: &ExecutionOutcome,
    inline_message_id: &str,
    progress: String,
    locale: &str,
) -> Result<(), MessengerError> {
    let header = t!("progress.downloading", locale = locale);
    let Some(progress_line) = progress_line(&progress) else {
        return Ok(());
    };
    let text = format!("{header}\n\n{progress_line}");
    messenger
        .edit_text(EditTextRequest {
            outcome: Some(outcome),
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
        Some(TextFormat::Html) if url.as_str().len() > MAX_URL_UNITS => {
            html_text_link(url.host_str().unwrap_or("…"), html_quote(url.as_str()))
        }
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
    outcome: Option<&ExecutionOutcome>,
    chat_id: i64,
    message_id: i64,
    text: &str,
    original_url: Option<&Url>,
    format: Option<TextFormat>,
) -> Result<(), MessengerError> {
    messenger
        .edit_text(EditTextRequest {
            outcome,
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
    outcome: Option<&ExecutionOutcome>,
    inline_message_id: &str,
    text: &str,
    original_url: &Url,
    format: Option<TextFormat>,
) -> Result<(), MessengerError> {
    messenger
        .edit_text(EditTextRequest {
            outcome,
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

pub async fn delete(
    messenger: &(impl MessengerPort + ?Sized),
    outcome: &ExecutionOutcome,
    chat_id: i64,
    message_id: i64,
) -> Result<(), MessengerError> {
    messenger
        .delete_message(DeleteMessageRequest {
            outcome: Some(outcome),
            chat_id,
            message_id,
        })
        .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::value_objects::MediaType;

    #[tokio::test]
    async fn download_completion_waits_for_the_current_edit_and_discards_queued_updates() {
        use tokio::sync::oneshot;

        let (progress_tx, progress_rx) = mpsc::unbounded_channel();
        let (edit_started, edit_started_rx) = oneshot::channel();
        let (complete_edit, complete_edit_rx) = oneshot::channel();
        let (download_ready, download_ready_rx) = oneshot::channel();
        progress_tx.send(String::from("first")).unwrap();
        let (mut edit_started, mut complete_edit_rx) = (Some(edit_started), Some(complete_edit_rx));
        let download = async {
            edit_started_rx.await.unwrap();
            progress_tx.send(String::from("stale")).unwrap();
            download_ready.send(()).unwrap();
            42
        };
        let result = with_download_progress(download, progress_rx, |progress| {
            assert_eq!(progress, "first");
            let edit_started = edit_started.take().unwrap();
            let complete_edit_rx = complete_edit_rx.take().unwrap();
            async move {
                edit_started.send(()).unwrap();
                complete_edit_rx.await.unwrap();
                Ok(())
            }
        });
        tokio::pin!(result);
        tokio::select! {
            _ = &mut result => panic!("Download returned before the Telegram edit finished"),
            ready = download_ready_rx => ready.unwrap(),
        }
        assert!(futures_util::poll!(&mut result).is_pending());
        complete_edit.send(()).unwrap();
        assert_eq!(result.await, 42);
    }

    #[test]
    fn progress_shows_estimated_and_unknown_totals() {
        let mut progress =
            serde_json::json!({"downloaded_bytes": 7_800_000, "total_bytes_estimate": 18_500_000, "speed": 2_100_000, "eta": 5});
        assert_eq!(
            progress_line(&progress.to_string()).unwrap(),
            "42% · 7.8 / ≈18.5 MB · 2.1 MB/s · ETA 5s"
        );
        progress["total_bytes_estimate"] = serde_json::Value::Null;
        assert_eq!(progress_line(&progress.to_string()).unwrap(), "7.8 MB · 2.1 MB/s · ETA 5s");
    }

    #[test]
    fn ignores_invalid_or_empty_progress() {
        assert!(progress_line("not-json").is_none());
        assert!(progress_line(&serde_json::json!({}).to_string()).is_none());
    }

    #[test]
    fn album_maps_failed_batches_to_original_indices_and_bounds_escaped_details() {
        let url = Url::parse("https://example.test/album").unwrap();
        let ready = [1, 2, 4, 5, 6, 8, 9, 10].map(|playlist_index| MediaInPlaylist {
            source_id: None,
            media_type: MediaType::Video,
            file_id: String::new(),
            title: None,
            description: None,
            playlist_index,
            webpage_url: Some(url.clone()),
        });
        let failed = [3, 7]
            .into_iter()
            .map(|index| FailedMedia {
                playlist_index: index,
                webpage_url: Some(url.clone()),
                error: ErrorMessage {
                    reason: size_limit(50_000_000, "ru"),
                    details: String::new(),
                },
            })
            .collect();
        let err = MessengerError::PartialGroup {
            sent: 6,
            total: 8,
            failures: vec![(6..8, MessengerError::new("Synthetic <error> & 🤖".repeat(900)))],
        };
        let report = playlist_error(failed, 10, &ready, Some(&err), "ru", &ErrorFormatter::new("TOKEN")).unwrap();
        let html = report.render(Some(&url), None);
        assert!(html.contains(t!("download.delivered", locale = "ru", sent = 6, total = 10).as_ref()));
        assert!(html.contains("#3, #7 — "));
        assert!(html.contains("#9, #10 — "));
        assert_eq!(html.matches("<blockquote expandable>").count(), 1);
        assert!(html.contains("&lt;error&gt; &amp; 🤖"));
        assert!(html.ends_with("…</blockquote>"));
        let visible = html
            .replace("<blockquote expandable>", "")
            .replace("</blockquote>", "")
            .replace("&lt;", "<")
            .replace("&gt;", ">")
            .replace("&amp;", "&");
        assert!(visible.encode_utf16().count() + 2 + url.as_str().len() <= 4096);
    }

    #[test]
    fn repeated_candidate_failures_use_the_node_limit_and_one_diagnostic() {
        let mut status = Status::invalid_argument(FILE_TOO_LARGE);
        status.metadata_mut().insert(FILE_SIZE_LIMIT_HEADER, "25000000".parse().unwrap());
        let errors = [DownloadErrorKind::Rpc(status.clone()), DownloadErrorKind::Rpc(status)];
        let failure = download_error(&errors, None, 50_000_000, "en", &ErrorFormatter::new("TOKEN"));
        assert_eq!(failure.reason, size_limit(25_000_000, "en"));
        assert_eq!(failure.details.matches(FILE_TOO_LARGE).count(), 1);
        assert!(failure
            .details
            .contains(t!("download.candidates", locale = "en", count = 2).as_ref()));
    }
}
