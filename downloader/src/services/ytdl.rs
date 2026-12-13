use crate::{
    config::YtDlpConfig,
    entities::{language::Language, Playlist, Range, Sections},
    utils::{process_exit_error, ProcessGroup},
};
use proto::{
    downloader::{VideoCodec, VideoContainer, VideoPreferences},
    AUTHENTICATION_REQUIRED, FILE_TOO_LARGE, FORMAT_UNAVAILABLE, GEO_RESTRICTED,
};

use serde::de::DeserializeOwned;
use serde_json::Value;
use std::{
    cmp::Reverse,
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

const MAX_PREFERRED_VIDEO_HEIGHT: i64 = 2160;
const STREAM_CHUNK_SIZE: usize = 256 * 1024;
const NO_MEDIA_ERRORS: [&str; 3] = ["Unsupported URL", "No video formats found", "There is no video in this post"];
const DEFAULT_VIDEO_HEIGHTS: [i64; 6] = [MAX_DEFAULT_VIDEO_HEIGHT, 720, 480, 360, 240, 144];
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
    PreferredVideo(&'a VideoPreferences),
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
                // Keep a full-size source available even when every rendition is above the preference.
                "w/wv+ba/wv",
            ],
            Self::AudioOnly { .. } => &["ba", "wa", "b*[height<={max_height}]/w"],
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
    #[error("IO error: {0}")]
    NoMedia(io::Error),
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
    #[error("{FILE_TOO_LARGE}")]
    FileTooLarge,
    #[error("IO error: {0}")]
    Io(#[from] io::Error),
}

#[derive(Debug, Clone, Copy, thiserror::Error, PartialEq, Eq)]
pub enum RetryableYtdlpError {
    #[error("{AUTHENTICATION_REQUIRED}")]
    AuthenticationRequired,
    #[error("{GEO_RESTRICTED}")]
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
            // Coub reports one video cycle. Using it as the track duration also clamps --download-sections.
            if fields.get("extractor_key").is_some_and(|key| key == "Coub") {
                let streams = fields.get("requested_formats").and_then(serde_json::Value::as_array);
                let loop_video =
                    matches!(streams.map(Vec::as_slice), Some([video, audio]) if video["acodec"] == "none" && audio["vcodec"] == "none");
                if loop_video {
                    fields.insert("loop_video".into(), true.into());
                }
                if loop_video || fields.get("vcodec").is_some_and(|codec| codec == "none") {
                    fields.remove("duration");
                }
            }
        }

        let item = T::deserialize(&raw)?;
        results.push((item, raw.to_string()));
    }
    Ok(results)
}

fn tag_text(value: &Value) -> Option<&str> {
    value.as_str().map(str::trim).filter(|text| !text.is_empty())
}

fn artist_names(value: &Value) -> Option<String> {
    let names = value.as_array()?.iter().filter_map(tag_text).collect::<Vec<_>>();
    (!names.is_empty()).then(|| names.join(", "))
}

fn audio_title(mut title: &str, artist: Option<&str>) -> String {
    while let Some(rest) = artist.and_then(|name| title.strip_prefix(name)) {
        let Some(track) = [" - ", " – ", " — "].into_iter().find_map(|separator| rest.strip_prefix(separator)) else {
            break;
        };
        title = track.trim_start();
    }
    title.to_owned()
}

fn release_year(info: &Value) -> Option<u64> {
    let year = &info["release_year"];
    year.as_u64()
        .or_else(|| tag_text(year)?.parse().ok())
        .filter(|year| (1000..=9999).contains(year))
        .or_else(|| {
            let date = tag_text(&info["release_date"])?;
            if date.len() != 8 || !date.bytes().all(|c| c.is_ascii_digit()) {
                return None;
            }
            date[..4].parse().ok().filter(|year| *year >= 1000)
        })
}

// yt-dlp's --add-metadata already writes album and track_number. Its meta_* keys
// override the output tags without changing the source title or uploader.
pub(crate) fn prepare_audio_metadata(info: &mut Value) -> (Option<String>, Option<String>) {
    let track = tag_text(&info["track"]);
    let artist = tag_text(&info["artist"])
        .map(str::to_owned)
        .or_else(|| artist_names(&info["artists"]));
    let has_music_tags = track.is_some() || artist.is_some() || tag_text(&info["album"]).is_some();
    // Only strip a credit supplied by the source. A channel can be part of the title.
    let title = track
        .or_else(|| tag_text(&info["title"]))
        .map(|title| audio_title(title, artist.as_deref()));
    let artist = artist
        .or_else(|| tag_text(&info["creator"]).map(str::to_owned))
        .or_else(|| artist_names(&info["creators"]))
        .or_else(|| tag_text(&info["uploader"]).map(str::to_owned));

    if let Some(title) = &title {
        info["meta_title"] = Value::String(title.clone());
    }
    if let Some(artist) = &artist {
        info["meta_artist"] = Value::String(artist.clone());
    }
    if let Some(year) = release_year(info) {
        info["meta_date"] = Value::String(year.to_string());
    } else if has_music_tags {
        // An upload date can be years after the recording was released.
        info["meta_date"] = Value::String(String::new());
    }
    (title, artist)
}

fn build_formats_string(
    strategy: &FormatStrategy,
    heights: &[i64],
    audio_language: &Language,
    preferences: Option<&VideoPreferences>,
) -> String {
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

    let preferred_container = preferences.map(VideoPreferences::container);
    let allow_av1 = preferences.is_some_and(|preferences| preferences.codec() == VideoCodec::Av1);
    let templates: &[&str] = if preferred_container.is_some() && audio_language.language.is_none() {
        &["bv{video_args}+ba{audio_args}", "b{combined_args}"]
    } else {
        strategy.templates()
    };
    let fallbacks = strategy.fallbacks();
    // Keep alternate track combinations when the codec and container choices differ.
    let container_templates: &[&str] = match preferred_container.unwrap_or_default() {
        VideoContainer::Unspecified => &[],
        VideoContainer::Mp4 => &["bv{video_args}[ext=webm]+ba{audio_args}[ext=webm]"],
        VideoContainer::Webm => &["bv{video_args}[ext=mp4]+ba{audio_args}[ext=m4a]"],
        VideoContainer::Mov => &[
            "b{combined_args}[ext=mov]",
            "bv{video_args}[ext=mp4]+ba{audio_args}[ext=m4a]",
            "bv{video_args}[ext=webm]+ba{audio_args}[ext=webm]",
        ],
        VideoContainer::Mkv => &[
            "b{combined_args}[ext=mkv]",
            "bv{video_args}[ext=mp4]+ba{audio_args}[ext=webm]",
            "bv{video_args}[ext=webm]+ba{audio_args}[ext=m4a]",
        ],
    };

    let mut formats = Vec::with_capacity(heights.len() * (templates.len() + container_templates.len()) + fallbacks.len());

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
                let mut video_args = vec!["vcodec!=none".to_owned()];
                let mut audio_args = vec![];
                let mut combined_args = vec![];
                if !allow_av1 {
                    video_args.push("vcodec!*=av01".to_owned());
                    combined_args.push("vcodec!*=av01".to_owned());
                }

                push_if_some(&mut video_args, Some(format!("height<={height}")));
                push_if_some(&mut combined_args, Some(format!("height<={height}")));
                push_if_some(
                    &mut audio_args,
                    audio_language.language.as_deref().map(|lang| format!("language^={lang}")),
                );

                for template in templates.iter().chain(container_templates) {
                    let format = template
                        .replace("{video_args}", &render_args(&video_args))
                        .replace("{audio_args}", &render_args(&audio_args))
                        .replace("{combined_args}", &render_args(&combined_args));

                    formats.push(format);
                }
            }
        }
    }

    let max_height = heights.iter().copied().max().unwrap_or(MAX_DEFAULT_VIDEO_HEIGHT).to_string();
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
    // Extractors can omit the codec name even for separate video tracks.
    const VIDEO: &str = "all[vcodec!=?none]";
    const AUDIO: &str = "all[vcodec=none][acodec!=?none]/all[vcodec!=?none][acodec!=?none]";
    let preferred_audio = audio_language
        .language
        .as_deref()
        .map_or_else(String::new, |lang| format!("{VIDEO}+ba[language^={lang}]/"));
    format!("{preferred_audio}{VIDEO}+ba/{VIDEO},{AUDIO}")
}

fn preferred_video_height(preferred_height: Option<u32>) -> i64 {
    preferred_height
        .map_or(MAX_DEFAULT_VIDEO_HEIGHT, i64::from)
        .min(MAX_PREFERRED_VIDEO_HEIGHT)
}

fn preferred_video_format_args(preferences: &VideoPreferences, audio_language: &Language) -> (String, String) {
    let preferred_height = preferred_video_height(preferences.max_height);
    let lower_heights = [1440]
        .into_iter()
        .chain(DEFAULT_VIDEO_HEIGHTS)
        .filter(|height| *height < preferred_height);
    let heights: Vec<_> = std::iter::once(preferred_height).chain(lower_heights).collect();
    let codec_sort = match preferences.codec() {
        VideoCodec::Unspecified => "",
        VideoCodec::H264 => "vcodec~h264,",
        // Place both profiles of VP9 ahead of other non-AV1 codecs.
        VideoCodec::Vp9 => "vcodec:vp9.2,",
        VideoCodec::Av1 => "vcodec~av1,",
        VideoCodec::Hevc => "vcodec~hevc,",
    };
    let container = preferences.container();
    let container_sort = match container {
        // yt-dlp gives MKV the same vext rank as any unrecognized extension.
        VideoContainer::Unspecified | VideoContainer::Mkv => "",
        VideoContainer::Mp4 => "vext~mp4,aext~m4a,",
        VideoContainer::Webm => "vext~webm,aext~webm,",
        VideoContainer::Mov => "vext~mov,aext~m4a,",
    };
    (
        build_formats_string(&FormatStrategy::VideoAndAudio, &heights, audio_language, Some(preferences)),
        format!("height,{codec_sort}{container_sort}{VIDEO_FORMAT_SORT}"),
    )
}

fn sort_preferred_video_formats(playlist: &mut Playlist, preferences: &VideoPreferences) {
    let codec = preferences.codec();
    let container = preferences.container();
    let preferred_height = preferred_video_height(preferences.max_height);
    for (_, formats) in &mut playlist.inner {
        formats.sort_by_key(|(format, _)| {
            let vcodec = format.vcodec.as_deref().unwrap_or_default();
            let matches_codec = match codec {
                VideoCodec::Unspecified => false,
                VideoCodec::H264 => ["avc", "h264", "x264"].iter().any(|prefix| vcodec.starts_with(prefix)),
                VideoCodec::Vp9 => vcodec.starts_with("vp9") || vcodec.starts_with("vp09"),
                VideoCodec::Av1 => vcodec.starts_with("av01") || vcodec.starts_with("av1"),
                VideoCodec::Hevc => ["hev", "hvc", "h265", "x265", "h.265"]
                    .iter()
                    .any(|prefix| vcodec.starts_with(prefix)),
            };
            let matches_container = match container {
                VideoContainer::Unspecified => false,
                VideoContainer::Mp4 => format.ext == "mp4",
                VideoContainer::Webm => format.ext == "webm",
                VideoContainer::Mov => format.ext == "mov",
                VideoContainer::Mkv => format.ext == "mkv",
            };
            let compatible_container = container != VideoContainer::Unspecified && matches!(format.ext.as_str(), "mp4" | "webm");
            Reverse((
                // First take the highest match at or below the preference, then the smallest larger source.
                format.height.filter(|height| *height <= preferred_height),
                format.height.map(Reverse),
                matches_codec,
                matches_container,
                compatible_container,
            ))
        });
    }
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

    let (formats, sort) = match &selection {
        FormatSelection::Default(strategy) => (
            build_formats_string(strategy, &DEFAULT_VIDEO_HEIGHTS, audio_language, None),
            VIDEO_FORMAT_SORT.to_owned(),
        ),
        FormatSelection::PreferredVideo(preferences) => preferred_video_format_args(preferences, audio_language),
        FormatSelection::List => (catalog_format_selector(audio_language), VIDEO_FORMAT_SORT.to_owned()),
        FormatSelection::Exact(format_id) => (format_id_selector(format_id), VIDEO_FORMAT_SORT.to_owned()),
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
        &sort,
        "--compat-options",
        "manifest-filesize-approx",
        "-f",
        &formats,
    ];

    if matches!(selection, FormatSelection::PreferredVideo(_)) {
        args.push("--format-sort-force");
    }

    if allow_playlist {
        args.push("--yes-playlist");
    } else {
        args.push("--no-playlist");
    }

    args.extend(["--extractor-args", &extractor_arg, "--extractor-args", &yt_dlp_cfg.extractor_args]);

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

    let Output { status, stdout, stderr } = time::timeout(Duration::from_secs(timeout), child.wait_with_output())
        .await
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "Ytdlp timed out"))??;
    let stderr = String::from_utf8_lossy(&stderr);
    if !status.success() {
        error!("{stderr}");
        let unavailable = stderr.contains("Requested format is not available");
        if unavailable && matches!(selection, FormatSelection::List | FormatSelection::Exact(_)) {
            return Err(GetInfoErrorKind::FormatUnavailable);
        }
        if let Some(kind) = classify_retryable_error(&stderr) {
            return Err(GetInfoErrorKind::Retryable(kind));
        }
        let error = process_exit_error("Ytdlp", status, &stderr);
        if unavailable || NO_MEDIA_ERRORS.iter().any(|message| stderr.contains(message)) {
            return Err(GetInfoErrorKind::NoMedia(error));
        }
        return Err(error.into());
    }
    if !stderr.is_empty() {
        warn!(%stderr);
    }
    let mut playlist = Playlist::new(parse_ndjson(&stdout)?);
    if let FormatSelection::PreferredVideo(preferences) = selection {
        sort_preferred_video_formats(&mut playlist, preferences);
    }
    Ok(playlist)
}

fn loop_merger_args(section: Option<&Sections>, max_filesize: u64) -> Vec<String> {
    let mut args = vec!["Merger+ffmpeg_i1:-stream_loop -1".to_owned()];
    // Reject a truncated loop at the final size check even if FFmpeg stops exactly at -fs.
    let mut output = format!(
        "Merger+ffmpeg_o:-shortest -abort_on empty_output_stream -fs {}",
        max_filesize.saturating_add(1)
    );
    let start = section.and_then(|section| section.start).unwrap_or_default();
    if start > 0 {
        // Seek the audio input so -shortest sees EOF even when the crop starts past the track.
        args.push(format!("Merger+ffmpeg_i2:-ss {start}"));
        // A loop may start between keyframes. Only re-encode the requested video segment.
        let _ = write!(
            output,
            " -vf trim=start={start},setpts=PTS-STARTPTS -c:v libx264 -preset veryfast -crf 18 -threads 4"
        );
    }
    if let Some(end) = section.and_then(|section| section.end) {
        let _ = write!(output, " -t {}", end.saturating_sub(start));
    }
    args.push(output);
    args
}

#[instrument(skip_all)]
#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
pub async fn download_media(
    strategy: FormatStrategy,
    format_id: &str,
    loop_video: bool,
    sections: Option<&Sections>,
    max_filesize: u64,
    output_dir_path: &Path,
    info_file_path: &Path,
    yt_dlp_cfg: &YtDlpConfig,
    pot_provider_url: &str,
    timeout: u64,
    cookie_path: Option<&Path>,
    user_agent: Option<&str>,
    structured_progress: bool,
    progress_sender: Option<&mpsc::UnboundedSender<String>>,
) -> Result<(), DownloadErrorKind> {
    use tokio::io::BufReader;

    let merger_args = loop_video.then(|| loop_merger_args(sections, max_filesize));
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
        progress_template(structured_progress),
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

    // FFmpeg drops creation_time on an implicit metadata copy. Keep the source
    // container's tag through each remux without guessing from the upload date.
    args.extend(["--postprocessor-args", "Metadata+ffmpeg_o:-map_metadata 0"]);
    if let Some(audio_ext) = audio_ext {
        args.extend(["--postprocessor-args", "ExtractAudio+ffmpeg_o:-map_metadata 0"]);
        args.push("--extract-audio");
        args.extend(["--audio-format", audio_ext]);
    } else if !loop_video {
        args.extend(["--postprocessor-args", "Merger+ffmpeg_o:-map_metadata 0"]);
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
    if let Some(merger_args) = &merger_args {
        // --download-sections bypasses the merger, so crop the loop during the merge.
        for arg in merger_args {
            args.extend(["--postprocessor-args", arg]);
        }
    } else if let Some(sections) = sections.as_deref() {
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
                let mut size_limit_reached = false;
                while let Ok(Some(line)) = reader.next_line().await {
                    if !line.starts_with("download-progress") {
                        size_limit_reached |= is_size_limit_skip(&line);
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
                size_limit_reached
            },
            child.wait_with_output()
        )
    };
    let (size_limit_reached, output) = time::timeout(Duration::from_secs(timeout), run)
        .await
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "Ytdlp exceeded the media execution limit"))?;
    let output = output?;
    finish_ytdlp(output.status, Ok(()), &String::from_utf8_lossy(&output.stderr))?;
    if size_limit_reached {
        return Err(DownloadErrorKind::FileTooLarge);
    }
    Ok(())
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
    structured_progress: bool,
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
        progress_template(structured_progress),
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

fn progress_template(structured: bool) -> &'static str {
    if structured {
        "download-progress:%(progress.downloaded_bytes)s/%(progress.fragment_index)s|%(progress.{downloaded_bytes,total_bytes,total_bytes_estimate,speed,eta})j"
    } else {
        "download-progress:%(progress._default_template)s"
    }
}

fn advanced_progress<'a>(line: &'a str, last_position: &mut Option<String>) -> Option<&'a str> {
    let text = line.strip_prefix("download-progress:")?;
    // Speed and ETA changes alone must not extend queue liveness.
    let (position, text) = text
        .split_once('|')
        .unwrap_or_else(|| (text.split_once(" at ").map_or(text, |(position, _)| position).trim(), text));
    if last_position.as_deref() == Some(position) {
        return None;
    }
    *last_position = Some(position.to_owned());
    Some(text)
}

fn finish_ytdlp(status: std::process::ExitStatus, stdout_res: Result<(), io::Error>, stderr_text: &str) -> Result<(), DownloadErrorKind> {
    if status.success() {
        stdout_res?;
        if stderr_text.lines().any(is_size_limit_skip) {
            return Err(DownloadErrorKind::FileTooLarge);
        }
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

// yt-dlp exits successfully after skipping a format that it finds too large.
fn is_size_limit_skip(line: &str) -> bool {
    line.trim_start().starts_with("[download] File is larger than max-filesize")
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
    fn audio_metadata_prefers_track_artist_and_release_year() {
        let mut info = serde_json::json!({
            "track": "  Song  ", "title": "Source title",
            "artist": " Performer ", "artists": ["Other"], "creator": "Creator", "uploader": "Uploader",
            "release_year": 1998, "release_date": "20010203", "upload_date": "20230304"
        });
        let (title, artist) = prepare_audio_metadata(&mut info);
        assert_eq!(title.as_deref(), Some("Song"));
        assert_eq!(artist.as_deref(), Some("Performer"));
        assert_eq!(info["meta_title"], "Song");
        assert_eq!(info["meta_artist"], "Performer");
        assert_eq!(info["meta_date"], "1998");
    }

    #[test]
    fn audio_title_removes_only_matching_artist_credits() {
        for (track, expected) in [
            ("Performer - Song", "Song"),
            ("Performer — Performer – Song - Live", "Song - Live"),
            ("Performer Duo - Song", "Performer Duo - Song"),
            ("Other - Song", "Other - Song"),
            ("Performer-Song", "Performer-Song"),
            ("Performer - ", "Performer -"),
            ("Performer", "Performer"),
        ] {
            let mut info = serde_json::json!({"artist": "Performer", "track": track, "title": "Source title"});
            let (title, artist) = prepare_audio_metadata(&mut info);
            assert_eq!(title.as_deref(), Some(expected), "{track}");
            assert_eq!(info["meta_title"], expected);
            assert_eq!(artist.as_deref(), Some("Performer"));
            assert_eq!(info["track"], track);
        }

        let mut info = serde_json::json!({"uploader": "Channel", "title": "Channel - Episode"});
        assert_eq!(prepare_audio_metadata(&mut info).0.as_deref(), Some("Channel - Episode"));
    }

    #[test]
    fn audio_metadata_skips_empty_and_non_text_credit_fields() {
        let mut info = serde_json::json!({
            "track": " ", "title": "Source title", "artist": "",
            "artists": [" First ", null, 2, "  ", "Second"], "creator": "Creator",
            "creators": ["Other"], "uploader": "Uploader"
        });
        for (field, expected) in [
            ("artists", "First, Second"),
            ("creator", "Creator"),
            ("creators", "Other"),
            ("uploader", "Uploader"),
        ] {
            let (title, artist) = prepare_audio_metadata(&mut info);
            assert_eq!(title.as_deref(), Some("Source title"));
            assert_eq!(artist.as_deref(), Some(expected));
            assert_eq!(info["meta_artist"], expected);
            info[field] = Value::Null;
        }
        let mut empty = serde_json::json!({"artists": [null, "  "], "creator": 2});
        assert_eq!(prepare_audio_metadata(&mut empty), (None, None));
    }

    #[test]
    fn music_without_a_valid_release_date_does_not_use_the_upload_date() {
        let mut info = serde_json::json!({
            "track": "Song", "release_year": 0, "release_date": "unknown", "upload_date": "20230304"
        });
        prepare_audio_metadata(&mut info);
        assert_eq!(info["meta_date"], "");
        assert_eq!(info["upload_date"], "20230304");
        let mut video = serde_json::json!({"title": "Video", "upload_date": "20230304"});
        prepare_audio_metadata(&mut video);
        assert!(video.get("meta_date").is_none());
    }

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

    #[test]
    fn only_coub_video_with_a_separate_soundtrack_loops() {
        use crate::entities::MediaWithFormat;
        use serde_json::json;

        let mut info = json!({
            "id": "clip",
            "webpage_url": "https://source.example.test/clip",
            "format_id": "video+audio",
            "ext": "mp4",
            "duration": 3.5,
            "extractor_key": "Generic",
            "requested_formats": [{"acodec": "none"}, {"vcodec": "none"}]
        });
        let parse = |info: &serde_json::Value| {
            let input = serde_json::to_vec(info).unwrap();
            parse_ndjson::<MediaWithFormat>(&input).unwrap().remove(0).0
        };

        let ordinary = parse(&info);
        assert!(!ordinary.loop_video);
        assert_eq!(ordinary.duration, Some(3.5));

        info["extractor_key"] = json!("Coub");
        let video = parse(&info);
        assert!(video.loop_video);
        assert_eq!(video.duration, None);

        info["requested_formats"] = json!(null);
        info["format_id"] = json!("audio");
        info["vcodec"] = json!("none");
        let audio = parse(&info);
        assert!(!audio.loop_video);
        assert_eq!(audio.duration, None);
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

        let data = serde_json::json!({"downloaded_bytes": 100, "eta": 10}).to_string();
        assert_eq!(
            advanced_progress(&format!("download-progress:100/1|{data}"), &mut last),
            Some(data.as_str())
        );
        let update = serde_json::json!({"downloaded_bytes": 100, "eta": 5});
        assert_eq!(advanced_progress(&format!("download-progress:100/1|{update}"), &mut last), None);
        assert!(advanced_progress(&format!("download-progress:100/2|{update}"), &mut last).is_some());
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
        let run = stream_media(
            "synthetic",
            1024,
            Path::new("unused"),
            &config,
            "unused",
            1,
            None,
            None,
            false,
            sender,
        );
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
        let run = stream_media(
            "synthetic",
            1024,
            Path::new("unused"),
            &config,
            "unused",
            1,
            None,
            None,
            false,
            sender,
        );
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

        let result = build_formats_string(&FormatStrategy::VideoAndAudio, &heights, &Language::default(), None);

        assert_eq!(
            result,
            "bv[vcodec!=none][vcodec!*=av01][height<=1080]+ba/b[vcodec!*=av01][height<=1080],\
            bv[vcodec!=none][vcodec!*=av01][height<=720]+ba/b[vcodec!*=av01][height<=720],\
            bv*[height<=?1080]+ba,b[height<=?1080],w/wv+ba/wv"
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
            None,
        );

        assert_eq!(
            result,
            "bv[vcodec!=none][vcodec!*=av01][height<=1080]+ba[language^=ru]/b[vcodec!*=av01][height<=1080],\
            bv*[height<=?1080]+ba,b[height<=?1080],w/wv+ba/wv"
        );
    }

    #[test]
    fn video_and_audio_audio_language_is_not_added_when_none() {
        let heights = [1080];

        let result = build_formats_string(&FormatStrategy::VideoAndAudio, &heights, &Language::default(), None);

        assert_eq!(
            result,
            "bv[vcodec!=none][vcodec!*=av01][height<=1080]+ba/b[vcodec!*=av01][height<=1080],\
            bv*[height<=?1080]+ba,b[height<=?1080],w/wv+ba/wv"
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
            None,
        );

        assert_eq!(result, "ba,ba,wa,b*[height<=1080]/w");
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
            None,
        );

        assert_eq!(result, "ba[language^=en],ba,wa,b*[height<=1080]/w");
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
            None,
        );

        assert_eq!(result, "ba[language^=ru],ba,wa,b*[height<=1080]/w");
    }

    #[test]
    fn video_and_audio_multiple_heights_preserve_order() {
        let heights = [1080, 720, 480];

        let result = build_formats_string(&FormatStrategy::VideoAndAudio, &heights, &Language::default(), None);

        assert_eq!(
            result,
            "bv[vcodec!=none][vcodec!*=av01][height<=1080]+ba/b[vcodec!*=av01][height<=1080],\
            bv[vcodec!=none][vcodec!*=av01][height<=720]+ba/b[vcodec!*=av01][height<=720],\
            bv[vcodec!=none][vcodec!*=av01][height<=480]+ba/b[vcodec!*=av01][height<=480],\
            bv*[height<=?1080]+ba,b[height<=?1080],w/wv+ba/wv"
        );
    }

    #[test]
    fn preferred_video_selectors_keep_an_unrestricted_fallback() {
        for (preferred_height, target) in [
            (None, 1080),
            (Some(360), 360),
            (Some(720), 720),
            (Some(1440), 1440),
            (Some(2160), 2160),
            (Some(4320), 2160),
        ] {
            let (selector, _) = preferred_video_format_args(
                &VideoPreferences {
                    max_height: preferred_height,
                    codec: Some(VideoCodec::H264.into()),
                    ..Default::default()
                },
                &Language::default(),
            );
            assert!(selector.contains(&format!("bv*[height<=?{target}]+ba")));
            assert!(selector.ends_with(",w/wv+ba/wv"));
            assert!(selector.contains("[vcodec!*=av01]"));
            if let Some(height) = preferred_height {
                assert!(selector.contains(&format!("[height<={}]", height.min(2160))));
            }
            assert_eq!(selector.contains("[height<=1440]"), target >= 1440);
            assert_eq!(selector.contains("[height<=2160]"), target >= 2160);
            assert!(!selector.contains("[height<=4320]"));
            assert_eq!(
                selector.contains("[height<=1080]"),
                preferred_height.is_none_or(|height| height >= 1080)
            );
        }

        let (selector, sort) = preferred_video_format_args(
            &VideoPreferences {
                codec: Some(VideoCodec::Av1.into()),
                ..Default::default()
            },
            &Language::default(),
        );
        assert!(selector.contains("bv[vcodec!=none][height<=1080]+ba"));
        assert!(!selector.contains("[vcodec!*=av01]"));
        assert!(sort.starts_with("height,vcodec~av1,"));

        let (selector, sort) = preferred_video_format_args(
            &VideoPreferences {
                codec: Some(VideoCodec::Hevc.into()),
                container: Some(VideoContainer::Mov.into()),
                ..Default::default()
            },
            &Language {
                language: Some("ru".into()),
            },
        );
        assert!(selector.contains(",b[vcodec!*=av01][height<=1080][ext=mov],"));
        assert!(selector.contains("[height<=1080][ext=mp4]+ba[language^=ru][ext=m4a]"));
        assert!(selector.contains("[height<=1080][ext=webm]+ba[language^=ru][ext=webm]"));
        assert!(sort.starts_with("height,vcodec~hevc,vext~mov,aext~m4a,"));

        let (selector, sort) = preferred_video_format_args(
            &VideoPreferences {
                container: Some(VideoContainer::Mkv.into()),
                ..Default::default()
            },
            &Language::default(),
        );
        assert!(selector.contains(",b[vcodec!*=av01][height<=1080][ext=mkv],"));
        assert!(selector.contains("[height<=1080][ext=mp4]+ba[ext=webm]"));
        assert!(selector.contains("[height<=1080][ext=webm]+ba[ext=m4a]"));
        assert!(sort.starts_with("height,quality,"));
    }

    #[test]
    fn preferred_video_ranks_height_before_codec_and_output_container() {
        let rows = [
            ("lower", 480, "vp09.02", "webm"),
            ("high", 2160, "vp09.02", "webm"),
            ("above-preference", 1080, "vp09.02", "webm"),
            ("higher", 1440, "vp09.02", "webm"),
            ("other-codec", 720, "vp8", "webm"),
            ("mixed-container", 720, "vp9", "mkv"),
            ("other-container", 720, "vp9", "mp4"),
            ("preferred", 720, "vp09.02", "webm"),
            ("av1", 720, "av01.0.08M.08", "mp4"),
            ("hevc-mp4", 720, "hvc1.1.6.L93", "mp4"),
            ("other-mov", 720, "avc1.64001f", "mov"),
            ("hevc-mov", 720, "hev1.1.6.L93", "mov"),
        ]
        .map(|(format_id, height, vcodec, ext)| {
            serde_json::json!({
                "id": "test",
                "webpage_url": "https://source.example.test/video",
                "format_id": format_id,
                "height": height,
                "vcodec": vcodec,
                "ext": ext,
            })
            .to_string()
        });
        let mut playlist = Playlist::new(parse_ndjson(rows.join("\n").as_bytes()).unwrap());

        sort_preferred_video_formats(
            &mut playlist,
            &VideoPreferences {
                max_height: Some(720),
                codec: Some(VideoCodec::Vp9.into()),
                container: Some(VideoContainer::Webm.into()),
            },
        );

        let ranked = playlist.inner[0]
            .1
            .iter()
            .map(|(format, _)| format.format_id.as_str())
            .collect::<Vec<_>>();
        assert_eq!(
            ranked,
            [
                "preferred",
                "other-container",
                "mixed-container",
                "other-codec",
                "av1",
                "hevc-mp4",
                "other-mov",
                "hevc-mov",
                "lower",
                "above-preference",
                "higher",
                "high"
            ]
        );

        sort_preferred_video_formats(
            &mut playlist,
            &VideoPreferences {
                max_height: Some(720),
                codec: Some(VideoCodec::Av1.into()),
                container: Some(VideoContainer::Webm.into()),
            },
        );
        assert_eq!(playlist.inner[0].1[0].0.format_id, "av1");

        sort_preferred_video_formats(
            &mut playlist,
            &VideoPreferences {
                max_height: Some(720),
                codec: Some(VideoCodec::Hevc.into()),
                container: Some(VideoContainer::Mov.into()),
            },
        );
        let ranked = playlist.inner[0]
            .1
            .iter()
            .take(3)
            .map(|(format, _)| format.format_id.as_str())
            .collect::<Vec<_>>();
        assert_eq!(ranked, ["hevc-mov", "hevc-mp4", "other-mov"]);

        sort_preferred_video_formats(
            &mut playlist,
            &VideoPreferences {
                max_height: Some(720),
                codec: Some(VideoCodec::Vp9.into()),
                container: Some(VideoContainer::Mkv.into()),
            },
        );
        assert_eq!(playlist.inner[0].1[0].0.format_id, "mixed-container");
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
