use crate::{
    config::YtDlpConfig,
    entities::{language::Language, Playlist, Range, Sections},
    utils::{process_exit_error, ProcessGroup},
};
use proto::FORMAT_UNAVAILABLE;

use serde::de::DeserializeOwned;
use std::{
    fmt::Write as _,
    io::{self, BufRead as _, BufReader},
    path::Path,
    process::{Output, Stdio},
    time::Duration,
};
use tokio::{io::AsyncBufReadExt as _, sync::mpsc, time};
use tonic::Status;
use tracing::{debug, error, instrument, trace, warn};

pub const MAX_DEFAULT_VIDEO_HEIGHT: i64 = 1080;

const STREAM_CHUNK_SIZE: usize = 256 * 1024;
const VIDEO_FORMAT_SORT: &str = "quality,height,ext,codec,source,lang";
const FORMAT_CATALOG_TEMPLATE: &str = "%(.{id,display_id,description,webpage_url,title,language,uploader,duration,live_status,is_live,\
format_id,ext,width,height,fps,vcodec,acodec,abr,filesize,filesize_approx,playlist_index,requested_formats})j";

pub enum StreamItem {
    Data(Vec<u8>),
    Progress(String),
}

#[derive(Debug, Clone)]
pub enum FormatStrategy {
    VideoAndAudio,
    AudioOnly { audio_ext: String },
}

pub enum FormatSelection<'a> {
    Default(FormatStrategy),
    List,
    Exact(&'a str),
}

impl FormatStrategy {
    fn templates(&self) -> &[&str] {
        match self {
            Self::VideoAndAudio => &["bv{video_args}+ba{audio_args}/b{combined_args}"],
            Self::AudioOnly { .. } => &["ba{audio_args}"],
        }
    }

    fn fallbacks(&self) -> &[&str] {
        match self {
            Self::VideoAndAudio => &[
                "bv*[height<=?{max_height}]+ba",
                "b[height<=?{max_height}]",
                "w[height<=?{max_height}]",
            ],
            Self::AudioOnly { .. } => &["ba", "wa", "b*[height<={max_height}]"],
        }
    }

    /// Output file extension: for video this is the chosen container, for
    /// audio this is the requested audio codec extension (e.g. `m4a`).
    pub fn output_ext<'a>(&'a self, format_ext: &'a str) -> &'a str {
        match self {
            Self::VideoAndAudio => format_ext,
            Self::AudioOnly { audio_ext } => audio_ext,
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum ParseJsonErrorKind {
    #[error("IO error: {0}")]
    Io(#[from] io::Error),
    #[error("JSON error: {0}")]
    Json(#[from] serde_json::Error),
}

#[derive(Debug, thiserror::Error)]
pub enum GetInfoErrorKind {
    #[error("Requested format is unavailable")]
    FormatUnavailable,
    #[error(transparent)]
    Ndjson(#[from] ParseJsonErrorKind),
    #[error("Yt-dlp requires a different node context: {0}")]
    Retryable(RetryableYtdlpError),
    #[error("IO error: {0}")]
    Io(#[from] io::Error),
}

impl From<GetInfoErrorKind> for Status {
    fn from(err: GetInfoErrorKind) -> Self {
        match err {
            GetInfoErrorKind::Retryable(kind) => Status::aborted(kind.to_string()),
            GetInfoErrorKind::FormatUnavailable => Status::not_found(FORMAT_UNAVAILABLE),
            err => Status::internal(err.to_string()),
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum DownloadErrorKind {
    #[error(transparent)]
    Ndjson(#[from] ParseJsonErrorKind),
    #[error("Yt-dlp requires a different node context: {0}")]
    Retryable(RetryableYtdlpError),
    #[error("IO error: {0}")]
    Io(#[from] io::Error),
}

#[derive(Debug, Clone, Copy, thiserror::Error, PartialEq, Eq)]
pub enum RetryableYtdlpError {
    #[error("Authentication required")]
    AuthenticationRequired,
    #[error("Geo restricted")]
    GeoRestricted,
}

fn classify_retryable_error(stderr: &str) -> Option<RetryableYtdlpError> {
    let stderr = stderr.to_ascii_lowercase();

    let auth_required = [
        "only available for registered users",
        "login required",
        "sign in",
        "use --cookies",
        "use --cookies-from-browser",
        "use --username and --password",
        "authentication required",
    ]
    .iter()
    .any(|pattern| stderr.contains(pattern));
    if auth_required {
        return Some(RetryableYtdlpError::AuthenticationRequired);
    }

    let geo_restricted = [
        "geo restricted",
        "geo restriction",
        "not available from your location",
        "not available in your country",
        "this content is not available in your location",
    ]
    .iter()
    .any(|pattern| stderr.contains(pattern));
    if geo_restricted {
        return Some(RetryableYtdlpError::GeoRestricted);
    }

    None
}

// `-f a,b,c` prints the whole info once per format, and YouTube auto captions alone are ~11 MiB
//  per copy, so a response overflowed the client's `MAX_DECODING_MESSAGE_SIZE`. Downloads never request subtitles,
//  and yt-dlp reads these fields with `.get()`, so they are safe to drop.
//  https://github.com/yt-dlp/yt-dlp/blob/7fd74d10097833ebce0cb162e0ccf7825de9b768/yt_dlp/YoutubeDL.py#L2878-L2882
const UNUSED_INFO_FIELDS: [&str; 5] = [
    "automatic_captions",
    "subtitles",
    "requested_subtitles",
    "automatic_captions_table",
    "subtitles_table",
];

fn parse_ndjson<T: DeserializeOwned>(input: &[u8]) -> Result<Vec<(T, String)>, ParseJsonErrorKind> {
    let lines = BufReader::new(input).lines();
    let mut results = Vec::with_capacity(1);
    for line in lines {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }

        let mut raw: serde_json::Value = serde_json::from_str(&line)?;
        if let Some(fields) = raw.as_object_mut() {
            for field in UNUSED_INFO_FIELDS {
                fields.remove(field);
            }
        }

        let item = T::deserialize(&raw)?;
        results.push((item, raw.to_string()));
    }
    Ok(results)
}

fn build_formats_string(strategy: &FormatStrategy, heights: &[i64], audio_language: &Language) -> String {
    fn push_if_some<T>(vec: &mut Vec<T>, value: Option<T>) {
        if let Some(v) = value {
            vec.push(v);
        }
    }

    fn render_args(args: &[String]) -> String {
        let mut rendered = String::new();
        for arg in args {
            let _ = write!(rendered, "[{arg}]");
        }
        rendered
    }

    let templates = strategy.templates();
    let fallbacks = strategy.fallbacks();

    let mut formats = Vec::with_capacity(heights.len() * templates.len() + fallbacks.len());

    match strategy {
        FormatStrategy::AudioOnly { .. } => {
            let mut audio_args = vec![];
            push_if_some(
                &mut audio_args,
                audio_language.language.as_deref().map(|lang| format!("language^={lang}")),
            );

            for &template in templates {
                let format = template.replace("{audio_args}", &render_args(&audio_args));
                formats.push(format);
            }
        }

        FormatStrategy::VideoAndAudio => {
            for &height in heights {
                let mut video_args = vec!["vcodec!=none".to_owned(), "vcodec!*=av01".to_owned()];
                let mut audio_args = vec![];
                let mut combined_args = vec!["vcodec!*=av01".to_owned()];

                push_if_some(&mut video_args, Some(format!("height<={height}")));
                push_if_some(&mut combined_args, Some(format!("height<={height}")));
                push_if_some(
                    &mut audio_args,
                    audio_language.language.as_deref().map(|lang| format!("language^={lang}")),
                );

                for &template in templates {
                    let format = template
                        .replace("{video_args}", &render_args(&video_args))
                        .replace("{audio_args}", &render_args(&audio_args))
                        .replace("{combined_args}", &render_args(&combined_args));

                    formats.push(format);
                }
            }
        }
    }

    let max_height = MAX_DEFAULT_VIDEO_HEIGHT.to_string();
    formats.extend(fallbacks.iter().map(|fallback| fallback.replace("{max_height}", &max_height)));

    formats.join(",")
}

fn format_id_selector(format_id: &str) -> String {
    format_id
        .split('+')
        .map(|id| {
            let id = id.replace('\\', "\\\\").replace('"', "\\\"");
            format!("b*[format_id=\"{id}\"]")
        })
        .collect::<Vec<_>>()
        .join("+")
}

fn catalog_format_selector(audio_language: &Language) -> String {
    const VIDEO: &str = "all[vcodec!=none][vcodec!*=av01]";
    const AUDIO: &str = "all[vcodec=none][acodec!=?none]/all[vcodec!=?none][acodec!=?none]";
    let preferred_audio = audio_language
        .language
        .as_deref()
        .map_or_else(String::new, |lang| format!("{VIDEO}+ba[language^={lang}]/"));
    format!("{preferred_audio}{VIDEO}+ba/{VIDEO},{AUDIO}")
}

#[instrument(skip_all)]
#[allow(clippy::too_many_arguments)]
pub async fn get_media_info(
    search: &str,
    selection: FormatSelection<'_>,
    audio_language: &Language,
    yt_dlp_cfg: &YtDlpConfig,
    pot_provider_url: &str,
    playlist_range: &Range,
    allow_playlist: bool,
    timeout: u64,
    cookie_path: Option<&Path>,
    user_agent: Option<&str>,
) -> Result<Playlist, GetInfoErrorKind> {
    use tokio::time;

    let playlist_range = playlist_range.to_range_string();
    let extractor_arg = format!("youtubepot-bgutilhttp:base_url={pot_provider_url}");

    let heights = [MAX_DEFAULT_VIDEO_HEIGHT, 720, 480, 360, 240, 144];
    let formats = match &selection {
        FormatSelection::Default(strategy) => build_formats_string(strategy, &heights, audio_language),
        FormatSelection::List => catalog_format_selector(audio_language),
        FormatSelection::Exact(format_id) => format_id_selector(format_id),
    };
    // The catalog has no download payload. Omit the full formats and subtitles from each row.
    let template = if matches!(selection, FormatSelection::List) {
        FORMAT_CATALOG_TEMPLATE
    } else {
        "%()j"
    };

    let mut args = vec![
        "--js-runtimes",
        "deno:deno",
        "--print",
        template,
        "--socket-timeout",
        "5",
        "--no-write-comments",
        "--no-download",
        "--no-progress",
        "--no-config",
        "--no-color",
        "-I",
        &playlist_range,
        "--format-sort",
        VIDEO_FORMAT_SORT,
        "--compat-options",
        "manifest-filesize-approx",
        "-f",
        &formats,
    ];

    if allow_playlist {
        args.push("--yes-playlist");
    } else {
        args.push("--no-playlist");
    }

    args.push("--extractor-args");
    args.push(&extractor_arg);
    args.push("--extractor-args");
    args.push(&yt_dlp_cfg.extractor_args);

    let cookie_path = cookie_path.map(|val| val.to_string_lossy());
    if let Some(cookie_path) = cookie_path.as_deref() {
        trace!("Using cookies from: {cookie_path}");
        args.push("--cookies");
        args.push(cookie_path);
    } else {
        trace!("No cookies provided");
    }

    if let Some(user_agent) = user_agent {
        args.push("--user-agent");
        args.push(user_agent);
    }

    args.push("--");
    args.push(search);

    trace!(?args, "Ytdlp args");

    let child = create_ytdlp_command(yt_dlp_cfg)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .process_group(0)
        .spawn()?;
    let _process_group = ProcessGroup::new(&child);

    match time::timeout(Duration::from_secs(timeout), child.wait_with_output()).await {
        Ok(Ok(Output { status, stdout, stderr })) => {
            let stderr = String::from_utf8_lossy(&stderr);
            if status.success() {
                if !stderr.is_empty() {
                    warn!(%stderr);
                }
                match parse_ndjson(&stdout) {
                    Ok(val) => Ok(Playlist::new(val)),
                    Err(err) => Err(err.into()),
                }
            } else {
                error!("{stderr}");
                if !matches!(selection, FormatSelection::Default(_)) && stderr.contains("Requested format is not available") {
                    return Err(GetInfoErrorKind::FormatUnavailable);
                }
                if let Some(kind) = classify_retryable_error(&stderr) {
                    return Err(GetInfoErrorKind::Retryable(kind));
                }
                Err(process_exit_error("Ytdlp", status, &stderr).into())
            }
        }
        Ok(Err(err)) => Err(err.into()),
        Err(_) => Err(io::Error::new(io::ErrorKind::TimedOut, "Ytdlp timed out").into()),
    }
}

#[instrument(skip_all)]
#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
pub async fn download_media(
    strategy: FormatStrategy,
    format_id: &str,
    sections: Option<&Sections>,
    max_filesize: u64,
    output_dir_path: &Path,
    info_file_path: &Path,
    yt_dlp_cfg: &YtDlpConfig,
    pot_provider_url: &str,
    timeout: u64,
    cookie_path: Option<&Path>,
    user_agent: Option<&str>,
    progress_sender: Option<&mpsc::UnboundedSender<String>>,
) -> Result<(), DownloadErrorKind> {
    use tokio::io::BufReader;

    let max_filesize = max_filesize.to_string();
    let output_dir_path = output_dir_path.to_string_lossy();
    let info_file_path = info_file_path.to_string_lossy();
    let format_id = format_id_selector(format_id);
    let extractor_arg = format!("youtubepot-bgutilhttp:base_url={pot_provider_url}");
    let audio_ext = match &strategy {
        FormatStrategy::VideoAndAudio => None,
        FormatStrategy::AudioOnly { audio_ext } => Some(audio_ext.as_str()),
    };

    let mut args = vec![
        "--js-runtimes",
        "deno:deno",
        "--socket-timeout",
        "5",
        "-R",
        "3",
        "--file-access-retries",
        "2",
        "--fragment-retries",
        "3",
        "--concurrent-fragments",
        "4",
        "--newline",
        "--progress-template",
        "download-progress:%(progress._default_template)s",
        "--progress-delta",
        "3",
        "--max-filesize",
        &max_filesize,
        "--no-write-comments",
        "--no-playlist",
        "--no-config",
        "--no-color",
        "--paths",
        &output_dir_path,
        "--output",
        "media.%(ext)s",
        "--no-windows-filenames",
        "--load-info-json",
        &info_file_path,
        "--add-metadata",
        "-f",
        &format_id,
    ];

    if let Some(audio_ext) = audio_ext {
        args.push("--extract-audio");
        args.extend(["--audio-format", audio_ext]);
    }

    args.push("--extractor-args");
    args.push(&extractor_arg);
    args.push("--extractor-args");
    args.push(&yt_dlp_cfg.extractor_args);

    let cookie_path = cookie_path.map(|val| val.to_string_lossy());
    if let Some(cookie_path) = cookie_path.as_deref() {
        trace!("Using cookies from: {cookie_path}");
        args.push("--cookies");
        args.push(cookie_path);
    } else {
        trace!("No cookies provided");
    }

    if let Some(user_agent) = user_agent {
        args.push("--user-agent");
        args.push(user_agent);
    }

    let sections = sections.map(Sections::to_download_sections_string);
    debug!(
        has_sections = sections.is_some(),
        download_sections = sections.as_deref(),
        "Prepared yt-dlp section selection"
    );
    if let Some(sections) = sections.as_deref() {
        args.push("--download-sections");
        args.push(sections);
    }

    trace!(?args, "Ytdlp args");

    let mut child = create_ytdlp_command(yt_dlp_cfg)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .process_group(0)
        .spawn()?;
    let _process_group = ProcessGroup::new(&child);

    let stdout = child.stdout.take().unwrap();
    let mut reader = BufReader::new(stdout).lines();
    let mut position = None;

    let run = async {
        tokio::join!(
            async {
                while let Ok(Some(line)) = reader.next_line().await {
                    if !line.starts_with("download-progress") {
                        debug!("{line}");
                        continue;
                    }
                    let Some(progress) = advanced_progress(&line, &mut position) else {
                        continue;
                    };
                    if let Some(progress_sender) = progress_sender {
                        let _ = progress_sender.send(progress.to_owned());
                    }
                }
            },
            async {
                match child.wait_with_output().await {
                    Ok(Output { status, stderr, .. }) => {
                        let stderr = String::from_utf8_lossy(&stderr);
                        if status.success() {
                            if !stderr.is_empty() {
                                warn!("{stderr}");
                            }
                            Ok(())
                        } else {
                            error!("{stderr}");
                            if let Some(kind) = classify_retryable_error(&stderr) {
                                return Err(DownloadErrorKind::Retryable(kind));
                            }
                            Err(process_exit_error("Ytdlp", status, &stderr).into())
                        }
                    }
                    Err(err) => Err(err.into()),
                }
            }
        )
    };
    let ((), res) = time::timeout(Duration::from_secs(timeout), run)
        .await
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "Ytdlp exceeded the media execution limit"))?;
    res
}

#[instrument(skip_all)]
#[allow(clippy::too_many_arguments)]
pub async fn stream_media(
    format_id: &str,
    max_filesize: u64,
    info_file_path: &Path,
    yt_dlp_cfg: &YtDlpConfig,
    pot_provider_url: &str,
    timeout: u64,
    cookie_path: Option<&Path>,
    user_agent: Option<&str>,
    item_sender: mpsc::Sender<StreamItem>,
) -> Result<(), DownloadErrorKind> {
    use tokio::io::{AsyncReadExt as _, BufReader};

    let max_filesize = max_filesize.to_string();
    let info_file_path = info_file_path.to_string_lossy();
    let format_id = format_id_selector(format_id);
    let extractor_arg = format!("youtubepot-bgutilhttp:base_url={pot_provider_url}");

    let mut args = vec![
        "--js-runtimes",
        "deno:deno",
        "--socket-timeout",
        "5",
        "-R",
        "0",
        "--fragment-retries",
        "0",
        "--newline",
        "--progress-template",
        "download-progress:%(progress._default_template)s",
        "--progress-delta",
        "3",
        "--max-filesize",
        &max_filesize,
        "--no-write-comments",
        "--no-playlist",
        "--no-config",
        "--no-color",
        "--load-info-json",
        &info_file_path,
        "-f",
        &format_id,
        "-o",
        "-",
    ];

    args.push("--extractor-args");
    args.push(&extractor_arg);
    args.push("--extractor-args");
    args.push(&yt_dlp_cfg.extractor_args);

    let cookie_path = cookie_path.map(|val| val.to_string_lossy());
    if let Some(cookie_path) = cookie_path.as_deref() {
        trace!("Using cookies from: {cookie_path}");
        args.push("--cookies");
        args.push(cookie_path);
    } else {
        trace!("No cookies provided");
    }

    if let Some(user_agent) = user_agent {
        args.push("--user-agent");
        args.push(user_agent);
    }

    trace!(?args, "Ytdlp stream args");

    let mut child = create_ytdlp_command(yt_dlp_cfg)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .process_group(0)
        .spawn()?;
    let _process_group = ProcessGroup::new(&child);

    let mut stdout = child.stdout.take().unwrap();
    let stderr = child.stderr.take().unwrap();

    let stdout_sender = item_sender.clone();
    let stderr_sender = item_sender;

    let stdout_task = async move {
        let mut buffer = vec![0u8; STREAM_CHUNK_SIZE];
        loop {
            match stdout.read(&mut buffer).await {
                Ok(0) => break Ok::<(), io::Error>(()),
                Ok(read) => {
                    if stdout_sender.send(StreamItem::Data(buffer[..read].to_vec())).await.is_err() {
                        break Ok(());
                    }
                }
                Err(err) => break Err(err),
            }
        }
    };
    let stderr_task = async move {
        let mut lines = BufReader::new(stderr).lines();
        let mut collected = String::new();
        let mut position = None;
        while let Ok(Some(line)) = lines.next_line().await {
            if line.starts_with("download-progress") {
                if let Some(progress) = advanced_progress(&line, &mut position) {
                    let _ = stderr_sender.send(StreamItem::Progress(progress.to_owned())).await;
                }
            } else {
                collected.push_str(&line);
                collected.push('\n');
            }
        }
        collected
    };

    let run = async move {
        let (stdout_res, stderr_text) = tokio::join!(stdout_task, stderr_task);
        let status = child.wait().await?;
        Ok::<_, io::Error>((stdout_res, stderr_text, status))
    };

    match time::timeout(Duration::from_secs(timeout), run).await {
        Ok(Ok((stdout_res, stderr_text, status))) => finish_ytdlp(status, stdout_res, &stderr_text),
        Ok(Err(err)) => Err(err.into()),
        Err(_) => Err(io::Error::new(io::ErrorKind::TimedOut, "Ytdlp exceeded the media execution limit").into()),
    }
}

fn advanced_progress<'a>(line: &'a str, last_position: &mut Option<String>) -> Option<&'a str> {
    let text = line.strip_prefix("download-progress:")?;
    // The default template puts position before speed/ETA. Their changes alone
    // do not indicate that another byte or fragment was downloaded.
    let position = text.split_once(" at ").map_or(text, |(position, _)| position).trim();
    if last_position.as_deref() == Some(position) {
        return None;
    }
    *last_position = Some(position.to_owned());
    Some(text)
}

fn finish_ytdlp(status: std::process::ExitStatus, stdout_res: Result<(), io::Error>, stderr_text: &str) -> Result<(), DownloadErrorKind> {
    if status.success() {
        stdout_res?;
        if !stderr_text.trim().is_empty() {
            warn!("{stderr_text}");
        }
        Ok(())
    } else {
        error!("{stderr_text}");
        if let Some(kind) = classify_retryable_error(stderr_text) {
            return Err(DownloadErrorKind::Retryable(kind));
        }
        Err(process_exit_error("Ytdlp", status, stderr_text).into())
    }
}

fn create_ytdlp_command(yt_dlp_cfg: &YtDlpConfig) -> tokio::process::Command {
    let (program, base_args) = yt_dlp_cfg.command_parts();
    let mut command = tokio::process::Command::new(program);
    command.args(base_args);
    command
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::time::Instant;

    #[test]
    fn info_ndjson_drops_subtitle_fields() {
        let input = br#"{"id":"synthetic","automatic_captions":{"en":[]},"subtitles":{},"requested_subtitles":null,"automatic_captions_table":"","subtitles_table":""}
{"id":"synthetic-2"}"#;

        let parsed: Vec<(serde_json::Value, String)> = parse_ndjson(input).unwrap();

        let expected_first = serde_json::json!({"id": "synthetic"});
        let expected_second = serde_json::json!({"id": "synthetic-2"});
        assert_eq!(
            parsed,
            vec![
                (expected_first.clone(), expected_first.to_string()),
                (expected_second.clone(), expected_second.to_string()),
            ]
        );
    }

    // Without `float_roundtrip` this came back as `0.22668514563732176`.
    #[test]
    fn info_ndjson_keeps_every_float_digit() {
        let parsed: Vec<(serde_json::Value, String)> = parse_ndjson(br#"{"value":0.22668514563732178}"#).unwrap();

        assert_eq!(parsed[0].1, r#"{"value":0.22668514563732178}"#);
    }

    #[test]
    fn speed_or_eta_changes_are_not_reported_as_new_progress() {
        let mut last = None;
        assert!(advanced_progress("download-progress:10% of 1MiB at 1MiB/s ETA 00:10", &mut last).is_some());
        assert_eq!(
            advanced_progress("download-progress:10% of 1MiB at 2MiB/s ETA 00:20", &mut last),
            None
        );
        assert!(advanced_progress("download-progress:20% of 1MiB at 2MiB/s ETA 00:20", &mut last).is_some());
    }

    fn fake_config(script: &str) -> YtDlpConfig {
        YtDlpConfig {
            command: ["sh", "-c", script, "synthetic"].into_iter().map(Into::into).collect(),
            ..YtDlpConfig::default()
        }
    }

    #[tokio::test]
    async fn progressing_media_still_hits_the_hard_limit() {
        let config = fake_config("for i in 1 2 3 4 5 6 7 8; do printf x; sleep 0.2; done");
        let (sender, mut receiver) = mpsc::channel(4);
        let started = Instant::now();
        let run = stream_media("synthetic", 1024, Path::new("unused"), &config, "unused", 1, None, None, sender);
        let (result, bytes) = tokio::time::timeout(Duration::from_secs(5), async {
            tokio::join!(run, async {
                let mut bytes = Vec::new();
                while let Some(item) = receiver.recv().await {
                    if let StreamItem::Data(data) = item {
                        bytes.extend(data);
                    }
                }
                bytes
            })
        })
        .await
        .unwrap();
        assert!(matches!(result, Err(DownloadErrorKind::Io(ref err)) if err.kind() == io::ErrorKind::TimedOut));
        assert!(!bytes.is_empty());
        assert!(started.elapsed() < Duration::from_secs(3));
    }

    #[tokio::test]
    async fn hard_limit_terminates_the_process_leader_and_descendant() {
        let config = fake_config("sleep 60 & echo $$ $!; wait");
        let (sender, mut receiver) = mpsc::channel(4);
        let run = stream_media("synthetic", 1024, Path::new("unused"), &config, "unused", 1, None, None, sender);
        let (result, bytes) = tokio::time::timeout(Duration::from_secs(5), async {
            tokio::join!(run, async {
                let mut bytes = Vec::new();
                while let Some(item) = receiver.recv().await {
                    if let StreamItem::Data(data) = item {
                        bytes.extend(data);
                    }
                }
                bytes
            })
        })
        .await
        .unwrap();
        assert!(matches!(result, Err(DownloadErrorKind::Io(ref err)) if err.kind() == io::ErrorKind::TimedOut));
        let pids: Vec<u32> = std::str::from_utf8(&bytes)
            .unwrap()
            .split_whitespace()
            .map(|pid| pid.parse().unwrap())
            .collect();
        assert_eq!(pids.len(), 2);
        tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                if pids.iter().all(|pid| {
                    std::fs::read_to_string(format!("/proc/{pid}/stat")).map_or(true, |stat| stat.split_whitespace().nth(2) == Some("Z"))
                }) {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
    }

    #[test]
    fn video_and_audio_builds_formats_for_each_height() {
        let heights = [1080, 720];

        let result = build_formats_string(&FormatStrategy::VideoAndAudio, &heights, &Language::default());

        assert_eq!(
            result,
            "bv[vcodec!=none][vcodec!*=av01][height<=1080]+ba/b[vcodec!*=av01][height<=1080],\
            bv[vcodec!=none][vcodec!*=av01][height<=720]+ba/b[vcodec!*=av01][height<=720],\
            bv*[height<=?1080]+ba,b[height<=?1080],w[height<=?1080]"
        );
    }

    #[test]
    fn video_and_audio_audio_language_is_added_when_provided() {
        let heights = [1080];

        let result = build_formats_string(
            &FormatStrategy::VideoAndAudio,
            &heights,
            &Language {
                language: Some("ru".to_owned()),
            },
        );

        assert_eq!(
            result,
            "bv[vcodec!=none][vcodec!*=av01][height<=1080]+ba[language^=ru]/b[vcodec!*=av01][height<=1080],\
            bv*[height<=?1080]+ba,b[height<=?1080],w[height<=?1080]"
        );
    }

    #[test]
    fn video_and_audio_audio_language_is_not_added_when_none() {
        let heights = [1080];

        let result = build_formats_string(&FormatStrategy::VideoAndAudio, &heights, &Language::default());

        assert_eq!(
            result,
            "bv[vcodec!=none][vcodec!*=av01][height<=1080]+ba/b[vcodec!*=av01][height<=1080],\
            bv*[height<=?1080]+ba,b[height<=?1080],w[height<=?1080]"
        );
    }

    #[test]
    fn audio_only_builds_formats_correctly_without_heights() {
        let result = build_formats_string(
            &FormatStrategy::AudioOnly {
                audio_ext: "m4a".to_owned(),
            },
            &[],
            &Language::default(),
        );

        assert_eq!(result, "ba,ba,wa,b*[height<=1080]");
    }

    #[test]
    fn audio_only_includes_language_if_provided() {
        let result = build_formats_string(
            &FormatStrategy::AudioOnly {
                audio_ext: "m4a".to_owned(),
            },
            &[],
            &Language {
                language: Some("en".to_owned()),
            },
        );

        assert_eq!(result, "ba[language^=en],ba,wa,b*[height<=1080]");
    }

    #[test]
    fn audio_only_multiple_languages_are_handled_correctly() {
        let result = build_formats_string(
            &FormatStrategy::AudioOnly {
                audio_ext: "m4a".to_owned(),
            },
            &[],
            &Language {
                language: Some("ru".to_owned()),
            },
        );

        assert_eq!(result, "ba[language^=ru],ba,wa,b*[height<=1080]");
    }

    #[test]
    fn video_and_audio_multiple_heights_preserve_order() {
        let heights = [1080, 720, 480];

        let result = build_formats_string(&FormatStrategy::VideoAndAudio, &heights, &Language::default());

        assert_eq!(
            result,
            "bv[vcodec!=none][vcodec!*=av01][height<=1080]+ba/b[vcodec!*=av01][height<=1080],\
            bv[vcodec!=none][vcodec!*=av01][height<=720]+ba/b[vcodec!*=av01][height<=720],\
            bv[vcodec!=none][vcodec!*=av01][height<=480]+ba/b[vcodec!*=av01][height<=480],\
            bv*[height<=?1080]+ba,b[height<=?1080],w[height<=?1080]"
        );
    }

    #[test]
    fn detects_retryable_authentication_error() {
        assert_eq!(
            classify_retryable_error(
                "ERROR: [site] This video is only available for registered users. Use --cookies-from-browser or --cookies for the authentication"
            ),
            Some(RetryableYtdlpError::AuthenticationRequired)
        );
    }

    #[test]
    fn detects_retryable_geo_restricted_error() {
        assert_eq!(
            classify_retryable_error("ERROR: [site] This video is not available from your location due to geo restriction"),
            Some(RetryableYtdlpError::GeoRestricted)
        );
    }

    #[test]
    fn ignores_non_retryable_no_formats_error() {
        assert_eq!(classify_retryable_error("ERROR: [site] No video formats found!"), None);
    }
}
