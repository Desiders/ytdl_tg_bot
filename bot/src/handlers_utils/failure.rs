use std::fmt::Write as _;

use proto::{
    AUTHENTICATION_REQUIRED, DOWNLOAD_TIMEOUT, FILE_SIZE_LIMIT_HEADER, FILE_TOO_LARGE, FORMAT_UNAVAILABLE, GEO_RESTRICTED,
    LIVESTREAM_UNSUPPORTED, NO_FORMATS_FIT,
};
use rust_i18n::t;
use telers::utils::text::{html_expandable_blockquote, html_quote};
use tonic::{Code, Status};
use url::Url;

use crate::{
    entities::{Media, MediaInPlaylist},
    services::{
        download::media::DownloadMediaErrorKind,
        get_media::{GetInfoErrorKind, GetMediaByURLErrorKind, SkippedMedia},
        messenger::MessengerError,
        node_router::{DownloadErrorKind, GetMediaInfoErrorKind},
    },
    utils::{truncate_text, ErrorFormatter},
};

pub struct Failure {
    reason: String,
    details: String,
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

impl Failure {
    pub fn new(reason: String, details: String) -> Self {
        Self { reason, details }
    }

    pub fn info(err: &GetMediaByURLErrorKind, fallback: &str, limit: u64, locale: &str, formatter: &ErrorFormatter) -> Self {
        let reason = match err {
            GetMediaByURLErrorKind::TooLarge(bytes) => Some(size_limit(*bytes, locale)),
            GetMediaByURLErrorKind::NodeUnavailable => Some(t!("download.busy", locale = locale).into_owned()),
            GetMediaByURLErrorKind::GetInfo(GetInfoErrorKind::Client(err)) => info_reason(err, limit, locale),
            GetMediaByURLErrorKind::Database(_) => return Self::new(t!(fallback, locale = locale).into_owned(), String::new()),
            _ => None,
        };
        Self::new(
            reason.unwrap_or_else(|| t!(fallback, locale = locale).into_owned()),
            formatter.format(err).into_owned(),
        )
    }

    pub fn download(
        errors: &[DownloadErrorKind],
        fatal: Option<&DownloadMediaErrorKind>,
        limit: u64,
        locale: &str,
        formatter: &ErrorFormatter,
    ) -> Self {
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
        Self::new(reasons.join(" "), details.join("\n"))
    }

    pub fn send(err: &MessengerError, locale: &str, formatter: &ErrorFormatter, upload: bool) -> Self {
        let mut reason = match err {
            MessengerError::RetryAfter(seconds) => t!("download.flood", locale = locale, seconds = seconds).into_owned(),
            _ => t!("download.error_send_media", locale = locale).into_owned(),
        };
        if upload {
            reason.push(' ');
            reason.push_str(&t!("download.upload_failed_resend", locale = locale));
        }
        Self::new(reason, formatter.format(err).into_owned())
    }

    /// Keep HTML intact by budgeting the visible text before escaping it.
    pub fn render(&self, url: Option<&Url>, base: Option<&str>) -> String {
        let reserved = url.map_or(0, |url| url.as_str().len().min(3500) + 2) + base.map_or(0, |text| text.encode_utf16().count() + 2);
        let budget = 4096_usize.saturating_sub(reserved);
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

pub struct FailedMedia {
    index: i16,
    url: Option<Url>,
    failure: Failure,
}

impl FailedMedia {
    pub fn new(media: &Media, failure: Failure) -> Self {
        Self {
            index: media.playlist_index,
            url: Some(media.webpage_url.clone()),
            failure,
        }
    }

    pub fn skipped(items: Vec<SkippedMedia>, limit: u64, locale: &str, formatter: &ErrorFormatter) -> Vec<Self> {
        items
            .into_iter()
            .map(|item| Self {
                index: item.playlist_index,
                url: Some(item.webpage_url),
                failure: Failure::info(&item.error, "download.error_get_info", limit, locale, formatter),
            })
            .collect()
    }
}

pub struct PlaylistReport {
    failed: Vec<FailedMedia>,
    total: usize,
    ready: Vec<(i16, Option<Url>)>,
}

impl PlaylistReport {
    pub fn new(failed: Vec<FailedMedia>, total: usize, playlist: &[MediaInPlaylist]) -> Self {
        Self {
            failed,
            total,
            ready: playlist
                .iter()
                .map(|item| (item.playlist_index, item.webpage_url.clone()))
                .collect(),
        }
    }

    pub fn finish(mut self, err: Option<&MessengerError>, locale: &str, formatter: &ErrorFormatter) -> Option<Failure> {
        let skipped = self.total.saturating_sub(self.ready.len() + self.failed.len());
        let sent = match err {
            Some(MessengerError::PartialGroup { sent, failures, .. }) => {
                for (range, error) in failures {
                    let detail = formatter.format(&MessengerError::new(error.clone())).into_owned();
                    for (index, url) in &self.ready[range.clone()] {
                        self.failed.push(FailedMedia {
                            index: *index,
                            url: url.clone(),
                            failure: Failure::new(t!("download.error_send_media", locale = locale).into_owned(), detail.clone()),
                        });
                    }
                }
                *sent
            }
            Some(err) => {
                for (index, url) in self.ready {
                    self.failed.push(FailedMedia {
                        index,
                        url,
                        failure: Failure::send(err, locale, formatter, false),
                    });
                }
                0
            }
            None => self.ready.len(),
        };
        if self.failed.is_empty() {
            return None;
        }
        if self.total == 1 {
            return self.failed.pop().map(|item| item.failure);
        }
        self.failed.sort_by_key(|item| item.index);
        let mut summary = t!("download.delivered", locale = locale, sent = sent, total = self.total).into_owned();
        let mut details = String::new();
        let mut groups: Vec<(&str, Vec<String>)> = vec![];
        let mut diagnostics = Vec::new();
        for item in &self.failed {
            let number = format!("#{}", item.index);
            let reason = item.failure.reason.as_str();
            if let Some((_, indices)) = groups.iter_mut().find(|(text, _)| *text == reason) {
                indices.push(number);
            } else {
                groups.push((reason, vec![number]));
            }
            if let Some(url) = &item.url {
                let _ = writeln!(details, "{}. {url}", item.index);
            }
            if !item.failure.details.is_empty() && !diagnostics.contains(&item.failure.details.as_str()) {
                diagnostics.push(item.failure.details.as_str());
            }
        }
        for (reason, indices) in groups {
            let _ = write!(summary, "\n{} — {reason}", indices.join(", "));
        }
        if skipped > 0 {
            let _ = write!(summary, "\n{}", t!("download.skipped", locale = locale, count = skipped));
        }
        details.push_str(&diagnostics.join("\n"));
        Some(Failure::new(summary, details.trim_end().to_owned()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn album_maps_failed_batches_to_original_indices_and_bounds_escaped_details() {
        let url = Url::parse("https://example.test/album").unwrap();
        let ready = [1, 2, 4, 5, 6, 8, 9, 10].map(|playlist_index| MediaInPlaylist {
            file_id: String::new(),
            description: None,
            playlist_index,
            webpage_url: Some(url.clone()),
        });
        let failed = [3, 7]
            .into_iter()
            .map(|index| FailedMedia {
                index,
                url: Some(url.clone()),
                failure: Failure::new(size_limit(50_000_000, "ru"), String::new()),
            })
            .collect();
        let err = MessengerError::PartialGroup {
            sent: 6,
            total: 8,
            failures: vec![(6..8, "Synthetic <error> & 🤖".repeat(900))],
        };
        let report = PlaylistReport::new(failed, 10, &ready)
            .finish(Some(&err), "ru", &ErrorFormatter::new("TOKEN"))
            .unwrap();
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
        let failure = Failure::download(&errors, None, 50_000_000, "en", &ErrorFormatter::new("TOKEN"));
        assert_eq!(failure.reason, size_limit(25_000_000, "en"));
        assert_eq!(failure.details.matches(FILE_TOO_LARGE).count(), 1);
        assert!(failure
            .details
            .contains(t!("download.candidates", locale = "en", count = 2).as_ref()));
    }
}
