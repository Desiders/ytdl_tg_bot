use std::{
    collections::HashSet,
    ffi::OsStr,
    fs,
    future::Future,
    path::Path,
    pin::Pin,
    sync::Arc,
    time::{Duration, Instant},
};

use futures_util::{stream, StreamExt as _};
use proto::{
    downloader::{
        download_chunk::Payload, downloader_server::Downloader, CatalogFormatEntry, DownloadChunk, DownloadMeta, DownloadRequest,
        ExactFormat, ListMediaFormatsRequest, MediaEntry, MediaFormatCatalog, MediaFormatEntry, MediaInfoRequest, MediaInfoResponse,
        OversizedMedia, PostEntry, Section, VideoCodec, VideoContainer,
    },
    AUDIO_NOT_FOUND, DOWNLOAD_TIMEOUT, FILE_SIZE_LIMIT_HEADER, FILE_TOO_LARGE, FORMAT_UNAVAILABLE, LIVESTREAM_UNSUPPORTED, NO_FORMATS_FIT,
    VIDEO_NOT_FOUND,
};
use serde::Deserialize as _;
use tempfile::TempDir;
use tokio::{
    fs::File,
    io::AsyncReadExt as _,
    sync::{
        mpsc::{self, Sender},
        oneshot, OwnedSemaphorePermit, Semaphore,
    },
    time,
};
use tokio_stream::{wrappers::ReceiverStream, Stream};
use tonic::{metadata::MetadataValue, Code, Request, Response, Status};
use tracing::{debug, error, info, warn};
use url::Url;

use crate::{
    config::{GalleryDlConfig, YtDlpConfig, YtPotProviderConfig},
    entities::{
        is_audio_extension, is_photo_extension, Cookies, Language, Media, MediaFormat, MediaWithFormat, Playlist, Range, RawPhotoInfo,
        Sections,
    },
    grpc::active_downloads,
    services::{
        domain_replacer::{DomainReplacer, MediaKind},
        download_and_convert, embed_thumbnail, extract_audio,
        gallery_dl::{self, GetInfoErrorKind},
        photo, probe_video, remux_copy, render_slideshow,
        snapsave::{ResolvedMedia, SnapsaveOutcome, SnapsaveResolver},
        user_agent::UserAgentResolver,
        ytdl::{self, FormatSelection, FormatStrategy},
    },
    utils::AspectKind,
};

const GET_INFO_TIMEOUT_SECS: u64 = 180;
const DOWNLOAD_TIMEOUT_SECS: u64 = proto::MEDIA_EXECUTION_LIMIT_SECS;
const DOWNLOAD_TASK_TIMEOUT_SECS: u64 = proto::MEDIA_EXECUTION_LIMIT_SECS;
const AUDIO_EXT: &str = "m4a";
const THUMBNAIL_TIMEOUT_SECS: u64 = 5;
const FFMPEG_PATH: &str = "/usr/bin/ffmpeg";
const FFPROBE_PATH: &str = "/usr/bin/ffprobe";
const STREAM_CHUNK_SIZE: usize = 256 * 1024;
const STREAM_BUFFER_CHUNKS: usize = 4;

type DownloadStream = Pin<Box<dyn Stream<Item = Result<DownloadChunk, Status>> + Send + 'static>>;

pub(crate) struct DownloadGuard {
    _permit: OwnedSemaphorePermit,
}

pub struct DownloaderService {
    pub yt_dlp_cfg: Arc<YtDlpConfig>,
    pub gallery_dl_cfg: Arc<GalleryDlConfig>,
    pub yt_pot_provider_cfg: Arc<YtPotProviderConfig>,
    pub domain_replacer: Arc<DomainReplacer>,
    pub user_agents: Arc<UserAgentResolver>,
    pub snapsave: Arc<SnapsaveResolver>,
    pub cookies: Arc<Cookies>,
    pub max_concurrent: u32,
    pub semaphore: Arc<Semaphore>,
}

#[tonic::async_trait]
impl Downloader for DownloaderService {
    type DownloadMediaStream = DownloadStream;

    async fn get_media_info(&self, request: Request<MediaInfoRequest>) -> Result<Response<MediaInfoResponse>, Status> {
        self.get_media_info_inner(request).await
    }

    async fn list_media_formats(&self, request: Request<ListMediaFormatsRequest>) -> Result<Response<MediaFormatCatalog>, Status> {
        let started_at = Instant::now();
        let request = request.into_inner();
        let url = parse_url(&request.url)?;
        let host = url.host();
        let cookie = self.cookies.get_path_by_optional_host(host.as_ref());
        let replacement = cookie
            .is_none()
            .then(|| self.domain_replacer.replace_url(&url, MediaKind::Video))
            .flatten();
        let source_url = replacement.as_ref().unwrap_or(&url);
        let audio_language = parse_language(&request.audio_language);
        let max_file_size = resolve_max_file_size(request.max_file_size, self.yt_dlp_cfg.max_file_size);
        let mut result = self
            .list_native_formats(source_url, &audio_language, cookie.as_deref(), GET_INFO_TIMEOUT_SECS)
            .await;
        if source_url != &url
            && result
                .as_ref()
                .is_err_and(|err| !matches!(err, ytdl::GetInfoErrorKind::Retryable(_)))
        {
            let remaining_secs = Duration::from_secs(GET_INFO_TIMEOUT_SECS)
                .saturating_sub(started_at.elapsed())
                .as_secs();
            if remaining_secs > 0 {
                debug!(%url, %source_url, "Retrying format lookup on the original URL");
                result = self
                    .list_native_formats(&url, &audio_language, cookie.as_deref(), remaining_secs)
                    .await;
            }
        }
        let playlist = result?;
        reject_active_livestreams(&playlist)?;
        let [(media, mut formats)] = playlist
            .inner
            .try_into()
            .map_err(|_| Status::not_found("Expected formats for a single media item"))?;
        if formats.is_empty() {
            return Err(Status::not_found(FORMAT_UNAVAILABLE));
        }
        formats.retain(|(format, _)| format.filesize_approx.is_none_or(|size| size <= max_file_size));
        if formats.is_empty() {
            return Err(size_error(NO_FORMATS_FIT, max_file_size));
        }
        Ok(Response::new(map_format_catalog(media, formats)?))
    }

    async fn download_media(&self, request: Request<DownloadRequest>) -> Result<Response<Self::DownloadMediaStream>, Status> {
        self.download_media_inner(request)
    }
}

impl DownloaderService {
    async fn list_native_formats(
        &self,
        url: &Url,
        audio_language: &Language,
        cookie: Option<&Path>,
        timeout_secs: u64,
    ) -> Result<Playlist, ytdl::GetInfoErrorKind> {
        ytdl::get_media_info(
            url.as_str(),
            FormatSelection::List,
            audio_language,
            &self.yt_dlp_cfg,
            &self.yt_pot_provider_cfg.url,
            &Range::default(),
            false,
            timeout_secs,
            cookie,
            self.user_agents.resolve(url),
        )
        .await
    }

    async fn get_media_info_inner(&self, request: Request<MediaInfoRequest>) -> Result<Response<MediaInfoResponse>, Status> {
        let started_at = Instant::now();
        let request = request.into_inner();
        let url = parse_url(&request.url)?;
        let host = url.host();
        let cookie = self.cookies.get_path_by_optional_host(host.as_ref());
        let has_cookie = cookie.is_some();

        if request.media_type == "post" {
            if !matches!(url.scheme(), "http" | "https") {
                return Err(Status::invalid_argument("Post URL must use HTTP or HTTPS"));
            }
            let response = time::timeout(
                Duration::from_secs(proto::POST_INFO_TIMEOUT_SECS),
                self.get_post_info(&url, cookie.as_deref(), request.post_video_id.as_deref()),
            )
            .await
            .map_err(|_| Status::deadline_exceeded("Post info timed out"))??;
            return Ok(Response::new(response));
        }

        let playlist_range = parse_range(request.playlist_range)?;
        let audio_language = parse_language(&request.audio_language);
        let allow_playlist = !playlist_range.is_single_element();
        let effective_max_file_size = resolve_max_file_size(request.max_file_size, self.yt_dlp_cfg.max_file_size);
        let kind = match request.media_type.as_str() {
            "audio" => MediaKind::Audio,
            "photo" => MediaKind::Photo,
            _ => MediaKind::Video,
        };
        // Cookie-free Instagram/Facebook prefer snapsave CDN URLs. Resolver failures use the
        // original URL with native extraction; domain replacements apply when snapsave is not
        // applicable.
        let snapsave_applicable = !has_cookie && self.snapsave.is_supported(&url);
        let snapsave_outcome = if snapsave_applicable {
            self.snapsave.resolve(&url, kind, request.allow_mixed_album).await
        } else {
            SnapsaveOutcome::Unavailable
        };
        let source_url = match snapsave_outcome {
            SnapsaveOutcome::Resolved(items) => {
                let playlist = snapsave_playlist(items, &url, kind, &playlist_range, request.allow_mixed_album)?;
                return Ok(Response::new(map_playlist_response(playlist, effective_max_file_size)?));
            }
            SnapsaveOutcome::WrongKind => {
                // A photo post can still have music that snapsave doesn't expose.
                if let Some(fallback) = self.try_gallery_fallback(&url, &request, None, started_at).await {
                    return Ok(Response::new(map_playlist_response(fallback, effective_max_file_size)?));
                }
                return Err(missing_stream_error(kind));
            }
            SnapsaveOutcome::Unavailable => {
                if has_cookie || snapsave_applicable {
                    url.clone()
                } else {
                    self.domain_replacer.replace_url(&url, kind).unwrap_or_else(|| url.clone())
                }
            }
        };
        let source_cookie = if source_url == url { cookie.as_deref() } else { None };
        let playlist = if request.media_type == "photo" {
            gallery_dl::get_media_info(
                source_url.as_str(),
                self.gallery_dl_cfg.as_ref(),
                &playlist_range,
                GET_INFO_TIMEOUT_SECS,
                source_cookie,
                request.allow_mixed_album,
            )
            .await
            .map_err(|err| match err {
                GetInfoErrorKind::EmptyEntries => Status::not_found(err.to_string()),
                err => Status::internal(err.to_string()),
            })?
        } else {
            let selection = match request.video_preferences.as_ref() {
                Some(preferences)
                    if request.media_type == "video"
                        && (preferences.max_height.is_some()
                            || preferences.codec() != VideoCodec::Unspecified
                            || preferences.container() != VideoContainer::Unspecified) =>
                {
                    if preferences.max_height == Some(0) {
                        return Err(Status::invalid_argument("Preferred video resolution must be positive"));
                    }
                    FormatSelection::PreferredVideo(preferences)
                }
                _ => FormatSelection::Default(parse_format_strategy(&request.media_type, &request.audio_language)?),
            };
            let part = ytdl::get_media_info(
                source_url.as_str(),
                selection,
                &audio_language,
                self.yt_dlp_cfg.as_ref(),
                &self.yt_pot_provider_cfg.url,
                &playlist_range,
                allow_playlist,
                GET_INFO_TIMEOUT_SECS,
                source_cookie,
                self.user_agents.resolve(&source_url),
            )
            .await;
            if let Ok(playlist) = &part {
                reject_active_livestreams(playlist)?;
            }
            if missing_stream(kind, &part) {
                if let Some(fallback) = self.try_gallery_fallback(&url, &request, cookie.as_deref(), started_at).await {
                    return Ok(Response::new(map_playlist_response(fallback, effective_max_file_size)?));
                }
                // The container alone (e.g. audio-only MP4) cannot tell the bot which streams are present.
                if part.as_ref().is_ok_and(|playlist| !playlist.inner.is_empty()) {
                    return Err(missing_stream_error(kind));
                }
            }
            part?
        };
        let entries_count = playlist.inner.len();
        info!(
            url = %url,
            media_type = %request.media_type,
            entries_count,
            elapsed_ms = started_at.elapsed().as_millis(),
            "Fetched media info"
        );

        Ok(Response::new(map_playlist_response(playlist, effective_max_file_size)?))
    }

    async fn try_gallery_fallback(
        &self,
        url: &Url,
        request: &MediaInfoRequest,
        cookie_path: Option<&Path>,
        started_at: Instant,
    ) -> Option<Playlist> {
        if request.skip_slideshow
            || !matches!(request.media_type.as_str(), "video" | "audio")
            || request.playlist_range.is_some_and(|range| range.start != 1)
            || !matches!(url.scheme(), "http" | "https")
        {
            return None;
        }
        let remaining = Duration::from_secs(GET_INFO_TIMEOUT_SECS).saturating_sub(started_at.elapsed());
        if remaining.as_secs() == 0 {
            return None;
        }
        let height = (request.media_type != "audio").then(|| {
            let preferred = request.video_preferences.as_ref().and_then(|prefs| prefs.max_height);
            let height = preferred
                .map_or(ytdl::MAX_DEFAULT_VIDEO_HEIGHT, i64::from)
                .clamp(2, ytdl::MAX_DEFAULT_VIDEO_HEIGHT);
            height - height % 2
        });
        let (mut items, description_is_post_text) = match gallery_dl::get_fallback(
            url,
            &self.gallery_dl_cfg,
            remaining.as_secs(),
            cookie_path,
            height,
            request.allow_mixed_album && height.is_some(),
        )
        .await
        {
            Ok(media) => media?,
            Err(err) => {
                debug!(%err, "Gallery fallback is unavailable");
                return None;
            }
        };
        if let [media] = items.as_mut_slice() {
            if height.is_some() && media.duration.is_none() {
                let audio = media.direct_url.as_ref()?;
                let remaining = Duration::from_secs(GET_INFO_TIMEOUT_SECS)
                    .saturating_sub(started_at.elapsed())
                    .as_secs();
                let probed = probe_video(Path::new(audio.as_str()), FFPROBE_PATH, remaining.min(THUMBNAIL_TIMEOUT_SECS)).await;
                media.duration = Some(probed.duration.filter(|duration| duration.is_finite() && *duration > 0.0)?);
            }
        }
        gallery_dl::playlist_from_post(items, description_is_post_text).ok()
    }

    async fn get_post_info(&self, url: &Url, cookie_path: Option<&Path>, video_id: Option<&str>) -> Result<MediaInfoResponse, Status> {
        if cookie_path.is_none() && self.snapsave.is_supported(url) {
            let data = self
                .snapsave
                .resolve_post(url)
                .await
                .ok_or_else(|| Status::not_found("Instagram/Facebook resolver is unavailable"))?;
            return map_snapsave_post(data, url);
        }

        let gallery_dl::PostMetadata {
            posts: native_posts,
            album: post_album,
        } = gallery_dl::get_posts(
            url.as_str(),
            self.gallery_dl_cfg.as_ref(),
            proto::POST_INFO_TIMEOUT_SECS,
            cookie_path,
            video_id,
        )
        .await
        .map_err(|err| Status::not_found(err.to_string()))?;
        let mut posts = vec![];
        for (post_index, post) in native_posts.into_iter().enumerate() {
            // Keep the requested post's author even when only its native context has text.
            if post_index == 0 || !post.text.trim().is_empty() {
                posts.push(PostEntry {
                    text: post.text,
                    text_is_caption: post.text_is_caption,
                    author: post.author,
                    author_handle: post.author_handle,
                    webpage_url: post.webpage_url.to_string(),
                });
            }
        }
        if post_album.is_none() && posts.iter().all(|post| post.text.trim().is_empty()) {
            return Err(Status::not_found("No post content was found"));
        }
        Ok(MediaInfoResponse {
            posts,
            post_album,
            ..Default::default()
        })
    }

    #[allow(clippy::too_many_lines)]
    fn download_media_inner(&self, request: Request<DownloadRequest>) -> Result<Response<DownloadStream>, Status> {
        let request = request.into_inner();
        let request_url = request.url.clone();
        let request_format_id = request.format_id.clone();
        let request_media_type = request.media_type.clone();
        let permit = self.semaphore.clone().try_acquire_owned().map_err(|_| {
            warn!(
                url = %request_url,
                format_id = %request_format_id,
                media_type = %request_media_type,
                "Rejected download request because node is at capacity"
            );
            Status::resource_exhausted(proto::NODE_CAPACITY_REJECTION_MESSAGE)
        })?;
        let active_downloads = active_downloads(&self.semaphore, self.max_concurrent);
        info!(
            url = %request_url,
            format_id = %request_format_id,
            media_type = %request_media_type,
            active_downloads,
            "Accepted download request"
        );

        let guard = Arc::new(DownloadGuard { _permit: permit });
        let yt_dlp_cfg = self.yt_dlp_cfg.clone();
        let yt_pot_provider_cfg = self.yt_pot_provider_cfg.clone();
        let user_agents = self.user_agents.clone();
        let cookies = self.cookies.clone();

        let (tx, rx) = mpsc::channel(STREAM_BUFFER_CHUNKS);
        let (terminal_tx, terminal_rx) = oneshot::channel();
        let error_tx = tx.clone();
        tokio::spawn(async move {
            let started_at = Instant::now();
            let deadline = started_at + Duration::from_secs(DOWNLOAD_TASK_TIMEOUT_SECS);
            let stream = async {
                let result = stream_download(
                    request,
                    yt_dlp_cfg.as_ref(),
                    yt_pot_provider_cfg.as_ref(),
                    user_agents.as_ref(),
                    cookies.as_ref(),
                    tx,
                    guard.clone(),
                )
                .await;
                drop(guard);
                result
            };
            // Watch cancellation around ALL stages, including thumbnail fetch, postprocessing,
            // photo/direct downloads, and file streaming, not just yt-dlp progress reads.
            let result = run_download(stream, &error_tx, deadline).await;
            drop(error_tx);
            let terminal = match result {
                Err(status) if status.code() == Code::Cancelled => {
                    info!(
                        url = %request_url,
                        format_id = %request_format_id,
                        media_type = %request_media_type,
                        elapsed_ms = started_at.elapsed().as_millis(),
                        "Download stream cancelled by client"
                    );
                    Err(status)
                }
                Err(status) => {
                    error!(
                        url = %request_url,
                        format_id = %request_format_id,
                        media_type = %request_media_type,
                        elapsed_ms = started_at.elapsed().as_millis(),
                        %status,
                        "Download stream failed"
                    );
                    Err(terminal_status(status))
                }
                Ok(()) => {
                    info!(
                        url = %request_url,
                        format_id = %request_format_id,
                        media_type = %request_media_type,
                        elapsed_ms = started_at.elapsed().as_millis(),
                        "Download stream finished"
                    );
                    Ok(DownloadChunk {
                        payload: Some(Payload::Complete(true)),
                    })
                }
            };
            let _ = terminal_tx.send(terminal);
        });

        Ok(Response::new(terminal_stream(rx, terminal_rx)))
    }
}

// A full media buffer must not block the task from publishing its final result.
fn terminal_stream(
    rx: mpsc::Receiver<Result<DownloadChunk, Status>>,
    terminal_rx: oneshot::Receiver<Result<DownloadChunk, Status>>,
) -> DownloadStream {
    Box::pin(ReceiverStream::new(rx).chain(stream::once(async move {
        terminal_rx
            .await
            .unwrap_or_else(|_| Err(Status::internal("Download task ended without a final result")))
    })))
}

async fn run_download(
    run: impl Future<Output = Result<(), Status>>,
    tx: &Sender<Result<DownloadChunk, Status>>,
    deadline: Instant,
) -> Result<(), Status> {
    tokio::select! {
        biased;
        () = tx.closed() => Err(Status::cancelled("Client disconnected")),
        result = time::timeout_at(deadline.into(), run) => {
            result.unwrap_or_else(|_| Err(Status::internal(DOWNLOAD_TIMEOUT)))
        }
    }
}

async fn stream_download(
    request: DownloadRequest,
    yt_dlp_cfg: &YtDlpConfig,
    yt_pot_provider_cfg: &YtPotProviderConfig,
    user_agents: &UserAgentResolver,
    cookies: &Cookies,
    tx: Sender<Result<DownloadChunk, Status>>,
    guard: Arc<DownloadGuard>,
) -> Result<(), Status> {
    let url = parse_url(&request.url)?;
    let effective_max_file_size = resolve_max_file_size(request.max_file_size, yt_dlp_cfg.max_file_size);
    if request.media_type == "photo" {
        return stream_direct_photo(&url, &request.raw_info_json, effective_max_file_size, tx).await;
    }

    let section = parse_section(request.section);
    let host = url.host();
    let cookie = cookies.get_path_by_optional_host(host.as_ref());

    let user_agent = user_agents.resolve(&url);
    let mut raw_info_json = if let Some(exact_format) = request.exact_format.as_ref() {
        if request.format_id.trim().is_empty()
            || exact_format.media_id.trim().is_empty()
            || exact_format.ext.trim().is_empty()
            || !matches!(request.media_type.as_str(), "audio" | "video")
        {
            return Err(Status::invalid_argument("Invalid format selection"));
        }
        resolve_exact_format(
            &url,
            &request.format_id,
            exact_format,
            effective_max_file_size,
            yt_dlp_cfg,
            yt_pot_provider_cfg,
            cookie.as_deref(),
            user_agent,
        )
        .await?
    } else {
        request.raw_info_json
    };
    let invalid_info = |err| Status::invalid_argument(format!("Invalid info file error: {err}"));
    let (media_with_format, audio_title, audio_artist) = if request.media_type == "audio" {
        let mut info = serde_json::from_str(&raw_info_json).map_err(invalid_info)?;
        let media = MediaWithFormat::deserialize(&info).map_err(invalid_info)?;
        let (title, artist) = ytdl::prepare_audio_metadata(&mut info);
        raw_info_json = info.to_string();
        (media, title, artist)
    } else {
        (serde_json::from_str(&raw_info_json).map_err(invalid_info)?, None, None)
    };
    if request.exact_format.is_some() {
        let expected_host = url.host_str().map(|host| host.trim_start_matches("www."));
        let actual_host = media_with_format.webpage_url.host_str().map(|host| host.trim_start_matches("www."));
        if expected_host != actual_host {
            return Err(Status::not_found(FORMAT_UNAVAILABLE));
        }
    }
    let media = Media::from(media_with_format.clone());
    if media_with_format.direct_fetch {
        let direct_url = media_with_format
            .direct_url
            .as_ref()
            .ok_or_else(|| Status::invalid_argument("Direct-fetch media is missing its URL"))?;
        if request.media_type == "audio" {
            return stream_direct_audio(&media, direct_url, section.as_ref(), effective_max_file_size, tx, guard).await;
        }
        return stream_direct_video(
            &media,
            &media_with_format,
            direct_url,
            section.as_ref(),
            effective_max_file_size,
            tx,
            guard,
        )
        .await;
    }
    let strategy = parse_format_strategy(&request.media_type, &request.audio_ext)?;
    let loop_video = media_with_format.loop_video && matches!(strategy, FormatStrategy::VideoAndAudio);
    let mut duration = resolve_download_duration(media.duration, section.as_ref()).filter(|duration| !loop_video && *duration > 0);
    let probe_dimensions = request.media_type == "video"
        && (media_with_format.height.is_none() || request.exact_format.is_some() && media_with_format.width.is_none());
    // Only a single pre-muxed HTTP(S) format is streamable: it's already a faststart MP4, so it
    // plays and seeks on the client. HLS/DASH and merges can't be piped as a seekable file, so they
    // take the download path (which produces a seekable faststart MP4). Missing metadata also
    // requires a finished file so it can be probed before upload.
    let can_stream = matches!(strategy, FormatStrategy::VideoAndAudio)
        && !probe_dimensions
        && section.is_none()
        && duration.is_some()
        && media_with_format.is_progressive_streamable()
        && media_with_format
            .filesize_approx
            .is_some_and(|size| size <= effective_max_file_size);
    let format = MediaFormat::from(media_with_format);
    let ext = strategy.output_ext(format.ext.as_str()).to_owned();

    info!(
        url = %url,
        format_id = %request.format_id,
        media_type = ?strategy,
        has_cookie = cookie.is_some(),
        has_section = section.is_some(),
        section_start = section.as_ref().and_then(|section| section.start),
        section_end = section.as_ref().and_then(|section| section.end),
        max_file_size = effective_max_file_size,
        can_stream,
        "Starting media download"
    );

    if can_stream {
        return stream_piped_download(
            &url,
            &request.format_id,
            &raw_info_json,
            &media,
            &format,
            ext,
            effective_max_file_size,
            yt_dlp_cfg,
            yt_pot_provider_cfg,
            cookie.as_deref(),
            user_agent,
            tx,
        )
        .await;
    }

    let temp_dir = TempDir::with_prefix("ytdl-tg-bot-").map_err(|err| Status::internal(format!("Temp dir error: {err}")))?;
    let output_dir_path = temp_dir.path();
    let info_file_path = output_dir_path.join("media.info.json");
    fs::write(&info_file_path, &raw_info_json).map_err(|err| Status::internal(format!("Info file error: {err}")))?;

    let media_file_path = output_dir_path.join(format!("media.{ext}"));
    let thumb_file_path = output_dir_path.join("media.jpg");
    let thumb_urls = match strategy {
        FormatStrategy::AudioOnly { .. } => media.get_audio_thumb_urls(format.aspect_ratio_kind()),
        FormatStrategy::VideoAndAudio => media.get_thumb_urls(format.aspect_ratio_kind()),
    };

    debug!(
        url = %url,
        thumbnail_candidate_count = thumb_urls.len(),
        path = %thumb_file_path.display(),
        "Starting thumbnail download"
    );
    let thumbnail_downloaded = download_thumbnail(&thumb_urls, &thumb_file_path).await;
    debug!(
        url = %url,
        thumbnail_downloaded,
        path = %thumb_file_path.display(),
        "Thumbnail download step finished"
    );

    let (progress_tx, mut progress_rx) = mpsc::unbounded_channel::<String>();
    let mut download_future = Box::pin(ytdl::download_media(
        strategy,
        &request.format_id,
        loop_video,
        section.as_ref(),
        effective_max_file_size,
        output_dir_path,
        &info_file_path,
        yt_dlp_cfg,
        &yt_pot_provider_cfg.url,
        DOWNLOAD_TIMEOUT_SECS,
        cookie.as_deref(),
        user_agent,
        &progress_tx,
    ));

    // Stream progress in real time while the download runs, but hold back `Meta` until the
    // download has succeeded and the output file is validated. The bot starts its Telegram
    // upload the moment it sees `Meta`, so emitting it early (e.g. on the first progress line)
    // would turn a later download failure into a corrupt, half-streamed upload instead of a
    // clean error the bot can retry with another format. Racing `tx.closed()` lets a client
    // disconnect kill yt-dlp via `kill_on_drop` rather than wasting CPU/disk/bandwidth.
    loop {
        tokio::select! {
            Some(progress) = progress_rx.recv() => {
                send_chunk(&tx, DownloadChunk { payload: Some(Payload::Progress(progress)) }).await?;
            }
            res = &mut download_future => {
                res.map_err(|err| download_error_status(err, effective_max_file_size))?;
                break;
            }
            () = tx.closed() => {
                return Err(Status::cancelled("Client disconnected"));
            }
        }
    }
    drop(download_future);
    drop(progress_tx);

    let media_file_path = resolve_media_file_path(output_dir_path, &media_file_path).await?;
    if thumbnail_downloaded {
        try_embed_thumbnail(&url, &media_file_path, &thumb_file_path, guard.clone()).await;
    }
    let file_size = validate_download_file(&url, &media_file_path, effective_max_file_size).await?;
    let mut width = format.width;
    let mut height = format.height;
    if duration.is_none() || probe_dimensions {
        let probed = probe_video(&media_file_path, FFPROBE_PATH, THUMBNAIL_TIMEOUT_SECS).await;
        let measured = if loop_video {
            probed.duration.map(f32::round)
        } else {
            probed.duration
        };
        duration = duration.or_else(|| resolve_download_duration(measured, None));
        if probe_dimensions {
            width = probed.width.or(width);
            height = probed.height.or(height);
        }
    }

    send_chunk(
        &tx,
        DownloadChunk {
            payload: Some(Payload::Meta(DownloadMeta {
                ext,
                width,
                height,
                duration,
                has_thumbnail: thumbnail_downloaded,
                audio_title,
                audio_artist,
            })),
        },
    )
    .await?;

    if thumbnail_downloaded {
        debug!(url = %url, path = %thumb_file_path.display(), "Starting thumbnail stream to client");
        stream_thumbnail_file(&thumb_file_path, &tx).await?;
        debug!(url = %url, path = %thumb_file_path.display(), "Finished thumbnail stream to client");
    }

    stream_media_to_client(&url, &media_file_path, file_size, &tx).await?;
    drop(temp_dir);
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn resolve_exact_format(
    url: &Url,
    format_id: &str,
    expected: &ExactFormat,
    max_file_size: u64,
    yt_dlp_cfg: &YtDlpConfig,
    yt_pot_provider_cfg: &YtPotProviderConfig,
    cookie: Option<&Path>,
    user_agent: Option<&str>,
) -> Result<String, Status> {
    let playlist = ytdl::get_media_info(
        url.as_str(),
        FormatSelection::Exact(format_id),
        &Language::default(),
        yt_dlp_cfg,
        &yt_pot_provider_cfg.url,
        &Range::default(),
        false,
        GET_INFO_TIMEOUT_SECS,
        cookie,
        user_agent,
    )
    .await?;
    reject_active_livestreams(&playlist)?;

    let unavailable = || Status::not_found(FORMAT_UNAVAILABLE);
    let [(media, formats)] = <[_; 1]>::try_from(playlist.inner).map_err(|_| unavailable())?;
    let [(format, raw_info_json)] = <[_; 1]>::try_from(formats).map_err(|_| unavailable())?;
    let actual = ExactFormat {
        media_id: media.id,
        ext: format.ext,
        width: format.width,
        height: format.height,
        fps: format.fps.filter(|fps| fps.is_finite() && *fps > 0.0),
        vcodec: format.vcodec,
        acodec: format.acodec,
        abr: format.abr.filter(|abr| abr.is_finite() && *abr > 0.0),
    };
    if expected != &actual || format.format_id != format_id || format.filesize_approx.is_some_and(|size| size > max_file_size) {
        return Err(unavailable());
    }

    Ok(raw_info_json)
}

// Stream a single progressive format with no intermediate file: yt-dlp writes the media to stdout
// and we forward each chunk to the client as it arrives. `Meta` is held back until the first byte
// of media is read, so a failure during format resolution / connection still surfaces as a clean
// error the bot can fail over to another format. A failure after the first byte aborts the
// already-started upload — the price of not downloading first.
#[allow(clippy::too_many_arguments)]
async fn stream_piped_download(
    url: &Url,
    format_id: &str,
    raw_info_json: &str,
    media: &Media,
    format: &MediaFormat,
    ext: String,
    effective_max_file_size: u64,
    yt_dlp_cfg: &YtDlpConfig,
    yt_pot_provider_cfg: &YtPotProviderConfig,
    cookie: Option<&std::path::Path>,
    user_agent: Option<&str>,
    tx: Sender<Result<DownloadChunk, Status>>,
) -> Result<(), Status> {
    let temp_dir = TempDir::with_prefix("ytdl-tg-bot-").map_err(|err| Status::internal(format!("Temp dir error: {err}")))?;
    let output_dir_path = temp_dir.path();
    let info_file_path = output_dir_path.join("media.info.json");
    fs::write(&info_file_path, raw_info_json).map_err(|err| Status::internal(format!("Info file error: {err}")))?;

    let thumb_file_path = output_dir_path.join("media.jpg");
    let thumb_urls = media.get_thumb_urls(format.aspect_ratio_kind());
    debug!(
        url = %url,
        thumbnail_candidate_count = thumb_urls.len(),
        "Starting thumbnail download for streamed media"
    );
    // Fetch the thumbnail concurrently with yt-dlp's connection/first-byte latency rather than
    // serializing it ahead of the download; it only has to be ready by the time the first media
    // chunk arrives (when `Meta` and the thumbnail stream are emitted).
    let mut thumb_task = Some(tokio_util::task::AbortOnDropHandle::new(tokio::spawn({
        let thumb_file_path = thumb_file_path.clone();
        async move { download_thumbnail(&thumb_urls, &thumb_file_path).await }
    })));
    let duration = resolve_download_duration(media.duration, None);

    let (item_tx, mut item_rx) = mpsc::channel::<ytdl::StreamItem>(STREAM_BUFFER_CHUNKS);
    let mut download_future = Box::pin(ytdl::stream_media(
        format_id,
        effective_max_file_size,
        &info_file_path,
        yt_dlp_cfg,
        &yt_pot_provider_cfg.url,
        DOWNLOAD_TIMEOUT_SECS,
        cookie,
        user_agent,
        item_tx,
    ));

    let mut meta_sent = false;
    let mut download_done = false;
    let mut items_drained = false;
    let mut total_bytes = 0_u64;

    loop {
        tokio::select! {
            biased;
            () = tx.closed() => return Err(Status::cancelled("Client disconnected")),
            res = &mut download_future, if !download_done => {
                res.map_err(|err| download_error_status(err, effective_max_file_size))?;
                download_done = true;
                if items_drained {
                    break;
                }
            }
            item = item_rx.recv(), if !items_drained => {
                match item {
                    Some(ytdl::StreamItem::Progress(progress)) => {
                        send_chunk(&tx, DownloadChunk { payload: Some(Payload::Progress(progress)) }).await?;
                    }
                    Some(ytdl::StreamItem::Data(data)) => {
                        total_bytes += data.len() as u64;
                        if total_bytes > effective_max_file_size {
                            warn!(
                                url = %url,
                                total_bytes,
                                max_file_size = effective_max_file_size,
                                "Streamed media exceeds max file size"
                            );
                            return Err(size_error(FILE_TOO_LARGE, effective_max_file_size));
                        }
                        if !meta_sent {
                            let thumbnail_downloaded = match thumb_task.take() {
                                Some(handle) => handle.await.unwrap_or(false),
                                None => false,
                            };
                            send_chunk(
                                &tx,
                                DownloadChunk {
                                    payload: Some(Payload::Meta(DownloadMeta {
                                        ext: ext.clone(),
                                        width: format.width,
                                        height: format.height,
                                        duration,
                                        has_thumbnail: thumbnail_downloaded,
                                        ..Default::default()
                                    })),
                                },
                            )
                            .await?;
                            if thumbnail_downloaded {
                                stream_thumbnail_file(&thumb_file_path, &tx).await?;
                            }
                            meta_sent = true;
                        }
                        send_chunk(&tx, DownloadChunk { payload: Some(Payload::Data(data)) }).await?;
                    }
                    None => {
                        items_drained = true;
                        if download_done {
                            break;
                        }
                    }
                }
            }
        }
    }

    if !meta_sent {
        if let Some(handle) = thumb_task.take() {
            handle.abort();
        }
        warn!(url = %url, "Streamed media produced no data");
        return Err(Status::internal("Downloaded file is empty"));
    }

    info!(url = %url, bytes_streamed = total_bytes, "Finished streaming downloaded media");
    drop(temp_dir);
    Ok(())
}

async fn stream_direct_photo(
    webpage_url: &Url,
    raw_info_json: &str,
    max_file_size: u64,
    tx: Sender<Result<DownloadChunk, Status>>,
) -> Result<(), Status> {
    #[derive(serde::Deserialize)]
    struct DirectPhoto {
        direct_url: Url,
    }

    let photo: DirectPhoto =
        serde_json::from_str(raw_info_json).map_err(|err| Status::invalid_argument(format!("Invalid photo info: {err}")))?;
    let temp_dir = TempDir::with_prefix("ytdl-tg-bot-").map_err(|err| Status::internal(format!("Temp dir error: {err}")))?;
    let photo_path = temp_dir.path().join("photo");
    let download = async {
        photo::download(&photo.direct_url, &photo_path, max_file_size)
            .await
            .map_err(|err| match err {
                photo::DownloadErrorKind::TooLarge => size_error(FILE_TOO_LARGE, max_file_size),
                photo::DownloadErrorKind::InvalidUrl | photo::DownloadErrorKind::UnsupportedContentType => {
                    Status::invalid_argument(err.to_string())
                }
                photo::DownloadErrorKind::Io(_) | photo::DownloadErrorKind::Http(_) => Status::internal(err.to_string()),
            })
    };
    let ext = run_file_download(download, &photo_path, &tx).await?;
    let file_size = validate_download_file(webpage_url, &photo_path, max_file_size).await?;
    send_chunk(
        &tx,
        DownloadChunk {
            payload: Some(Payload::Meta(DownloadMeta { ext, ..Default::default() })),
        },
    )
    .await?;
    stream_media_to_client(webpage_url, &photo_path, file_size, &tx).await
}

async fn stream_direct_audio(
    media: &Media,
    direct_url: &Url,
    section: Option<&Sections>,
    effective_max_file_size: u64,
    tx: Sender<Result<DownloadChunk, Status>>,
    guard: Arc<DownloadGuard>,
) -> Result<(), Status> {
    let url = &media.webpage_url;
    info!(url = %url, media_type = "audio", "Starting direct media download");

    let temp_dir = TempDir::with_prefix("ytdl-tg-bot-").map_err(|err| Status::internal(format!("Temp dir error: {err}")))?;
    let output_dir_path = temp_dir.path();
    let media_file_path = output_dir_path.join(format!("media.{AUDIO_EXT}"));
    let thumb_file_path = output_dir_path.join("media.jpg");
    let thumb_urls = media.get_thumb_urls(None);

    let thumbnail_downloaded = download_thumbnail(&thumb_urls, &thumb_file_path).await;

    // Racing `tx.closed()` lets a client disconnect kill ffmpeg via `kill_on_drop`.
    let extract_future = async {
        extract_audio(direct_url.as_str(), section, &media_file_path, FFMPEG_PATH, DOWNLOAD_TIMEOUT_SECS)
            .await
            .map_err(|err| Status::internal(err.to_string()))
    };
    run_file_download(extract_future, &media_file_path, &tx).await?;

    let media_file_path = resolve_media_file_path(output_dir_path, &media_file_path).await?;
    if thumbnail_downloaded {
        try_embed_thumbnail(url, &media_file_path, &thumb_file_path, guard).await;
    }
    let file_size = validate_download_file(url, &media_file_path, effective_max_file_size).await?;

    let probed = probe_video(&media_file_path, FFPROBE_PATH, THUMBNAIL_TIMEOUT_SECS).await;
    send_chunk(
        &tx,
        DownloadChunk {
            payload: Some(Payload::Meta(DownloadMeta {
                ext: AUDIO_EXT.to_owned(),
                width: None,
                height: None,
                duration: resolve_download_duration(probed.duration.or(media.duration), None),
                has_thumbnail: thumbnail_downloaded,
                ..Default::default()
            })),
        },
    )
    .await?;

    if thumbnail_downloaded {
        stream_thumbnail_file(&thumb_file_path, &tx).await?;
    }
    stream_media_to_client(url, &media_file_path, file_size, &tx).await?;
    drop(temp_dir);
    Ok(())
}

async fn stream_direct_video(
    media: &Media,
    format: &MediaWithFormat,
    direct_url: &Url,
    section: Option<&Sections>,
    effective_max_file_size: u64,
    tx: Sender<Result<DownloadChunk, Status>>,
    guard: Arc<DownloadGuard>,
) -> Result<(), Status> {
    let url = &media.webpage_url;
    info!(url = %url, media_type = "video", slides = format.slideshow_images.len(), "Starting direct media download");

    let temp_dir = TempDir::with_prefix("ytdl-tg-bot-").map_err(|err| Status::internal(format!("Temp dir error: {err}")))?;
    let output_dir_path = temp_dir.path();
    let media_file_path = output_dir_path.join("media.mp4");
    let thumb_file_path = output_dir_path.join("media.jpg");
    let thumb_urls = media.get_thumb_urls(format.aspect_ratio.map(AspectKind::new));

    let thumbnail_downloaded = download_thumbnail(&thumb_urls, &thumb_file_path).await;

    // Racing `tx.closed()` lets a client disconnect kill ffmpeg via `kill_on_drop`.
    let download = async {
        if format.slideshow_images.is_empty() {
            remux_copy(direct_url.as_str(), &media_file_path, FFMPEG_PATH, DOWNLOAD_TIMEOUT_SECS).await
        } else {
            render_slideshow(format, direct_url, section, &media_file_path, FFMPEG_PATH, DOWNLOAD_TIMEOUT_SECS).await
        }
        .map_err(|err| Status::internal(err.to_string()))
    };
    run_file_download(download, &media_file_path, &tx).await?;

    let media_file_path = resolve_media_file_path(output_dir_path, &media_file_path).await?;
    if thumbnail_downloaded {
        try_embed_thumbnail(url, &media_file_path, &thumb_file_path, guard).await;
    }
    let file_size = validate_download_file(url, &media_file_path, effective_max_file_size).await?;

    let probed = probe_video(&media_file_path, FFPROBE_PATH, THUMBNAIL_TIMEOUT_SECS).await;
    send_chunk(
        &tx,
        DownloadChunk {
            payload: Some(Payload::Meta(DownloadMeta {
                ext: "mp4".to_owned(),
                width: probed.width.or(format.width),
                height: probed.height.or(format.height),
                duration: resolve_download_duration(probed.duration.or(media.duration), None),
                has_thumbnail: thumbnail_downloaded,
                ..Default::default()
            })),
        },
    )
    .await?;

    if thumbnail_downloaded {
        stream_thumbnail_file(&thumb_file_path, &tx).await?;
    }
    stream_media_to_client(url, &media_file_path, file_size, &tx).await?;
    drop(temp_dir);
    Ok(())
}

async fn run_file_download<T>(
    download: impl Future<Output = Result<T, Status>>,
    path: &std::path::Path,
    tx: &Sender<Result<DownloadChunk, Status>>,
) -> Result<T, Status> {
    tokio::pin!(download);
    let mut samples = time::interval(Duration::from_secs(5));
    let mut last_size = 0;
    loop {
        tokio::select! {
            biased;
            result = &mut download => return result,
            () = tx.closed() => return Err(Status::cancelled("Client disconnected")),
            _ = samples.tick() => {
                let size = file_size(path).await.unwrap_or(0);
                if size != last_size && size != 0 {
                    let progress = serde_json::json!({"downloaded_bytes": size}).to_string();
                    send_chunk(tx, DownloadChunk { payload: Some(Payload::Progress(progress)) }).await?;
                }
                last_size = size;
            }
        }
    }
}

/// Embed `thumb_file_path` into `media_file_path`. Best-effort — failures are
/// logged but not surfaced to the caller (the media file is still usable).
async fn try_embed_thumbnail(url: &Url, media_file_path: &std::path::Path, thumb_file_path: &std::path::Path, guard: Arc<DownloadGuard>) {
    let embed_started_at = Instant::now();
    let media_size_before_embed = file_size(media_file_path).await;
    let thumbnail_size = file_size(thumb_file_path).await;
    debug!(
        url = %url,
        media_path = %media_file_path.display(),
        thumbnail_path = %thumb_file_path.display(),
        ?media_size_before_embed,
        ?thumbnail_size,
        "Starting thumbnail embed"
    );
    match embed_thumbnail(media_file_path, thumb_file_path, guard).await {
        Ok(()) => {
            let media_size_after_embed = file_size(media_file_path).await;
            debug!(
                url = %url,
                media_path = %media_file_path.display(),
                ?media_size_after_embed,
                elapsed_ms = embed_started_at.elapsed().as_millis(),
                "Thumbnail embed finished"
            );
        }
        Err(err) => {
            error!(
                url = %url,
                media_path = %media_file_path.display(),
                thumbnail_path = %thumb_file_path.display(),
                elapsed_ms = embed_started_at.elapsed().as_millis(),
                %err,
                "Thumbnail embed failed"
            );
        }
    }
}

/// Validate the downloaded file before its `Meta` is sent: it must be non-empty
/// (yt-dlp/gallery-dl can exit 0 yet leave an empty file) and fit the size budget.
/// Returns the validated size on success.
async fn validate_download_file(url: &Url, media_file_path: &std::path::Path, effective_max_file_size: u64) -> Result<u64, Status> {
    let metadata = tokio::fs::metadata(media_file_path)
        .await
        .map_err(|err| Status::internal(format!("Metadata error: {err}")))?;
    let file_size = metadata.len();
    if file_size == 0 {
        warn!(url = %url, path = %media_file_path.display(), "Downloaded file is empty");
        return Err(Status::internal("Downloaded file is empty"));
    }
    if file_size > effective_max_file_size {
        warn!(
            url = %url,
            file_size,
            max_file_size = effective_max_file_size,
            "Downloaded file exceeds max file size"
        );
        return Err(size_error(FILE_TOO_LARGE, effective_max_file_size));
    }
    Ok(file_size)
}

/// Stream a validated media file to the gRPC client as `Data` chunks.
async fn stream_media_to_client(
    url: &Url,
    media_file_path: &std::path::Path,
    file_size: u64,
    tx: &Sender<Result<DownloadChunk, Status>>,
) -> Result<(), Status> {
    debug!(url = %url, path = %media_file_path.display(), file_size, "Starting media stream to client");
    let stream_started_at = Instant::now();
    let total_streamed = stream_media_file(media_file_path, tx).await?;

    info!(
        url = %url,
        bytes_streamed = total_streamed,
        elapsed_ms = stream_started_at.elapsed().as_millis(),
        "Finished streaming downloaded media"
    );
    Ok(())
}

fn map_playlist_response(playlist: Playlist, max_file_size: u64) -> Result<MediaInfoResponse, Status> {
    let mut entries = Vec::with_capacity(playlist.inner.len());
    let mut oversized = vec![];

    for (media, mut formats) in playlist.inner {
        let had_formats = !formats.is_empty();
        formats.retain(|(format, _)| match format.filesize_approx {
            Some(size) => size <= max_file_size,
            None => true,
        });

        if formats.is_empty() {
            warn!(
                media_id = %media.id,
                url = %media.webpage_url,
                max_file_size,
                "No media formats remained after filtering download candidates"
            );
            if !had_formats {
                return Err(Status::not_found(FORMAT_UNAVAILABLE));
            }
            oversized.push(OversizedMedia {
                playlist_index: i32::from(media.playlist_index),
                webpage_url: media.webpage_url.to_string(),
                max_file_size,
            });
            continue;
        }

        let (formats, raws): (Vec<_>, Vec<_>) = formats.into_iter().unzip();
        let (shared_info_json, format_info_jsons) =
            split_info_json(&raws).map_err(|err| Status::internal(format!("Info JSON error: {err}")))?;

        entries.push(MediaEntry {
            id: media.id,
            display_id: media.display_id,
            description: media.description,
            description_is_post_text: media.description_is_post_text,
            webpage_url: media.webpage_url.to_string(),
            direct_url: media.direct_url.map(|url| url.to_string()),
            title: media.title,
            uploader: media.uploader,
            duration: media.duration,
            playlist_index: i32::from(media.playlist_index),
            domain: media.webpage_url.domain().map(ToOwned::to_owned),
            audio_language: media.language,
            formats: formats
                .into_iter()
                .zip(format_info_jsons)
                .map(|(format, raw_format_json)| MediaFormatEntry {
                    format_id: format.format_id,
                    ext: format.ext,
                    width: format.width,
                    height: format.height,
                    aspect_ratio: format.aspect_ratio,
                    filesize_approx: format.filesize_approx,
                    raw_format_json,
                })
                .collect(),
            raw_info_json: shared_info_json,
        });
    }

    if entries.is_empty() && !oversized.is_empty() {
        return Err(size_error(NO_FORMATS_FIT, max_file_size));
    }
    Ok(MediaInfoResponse {
        entries,
        oversized,
        ..Default::default()
    })
}

#[allow(clippy::result_large_err)]
fn map_format_catalog(media: Media, formats: Vec<(MediaFormat, String)>) -> Result<MediaFormatCatalog, Status> {
    let mut video = Vec::new();
    let mut audio = Vec::new();
    let mut muxed_audio = Vec::new();
    for (format, raw) in formats {
        if is_photo_extension(&format.ext) || format.ext == "mhtml" {
            continue;
        }
        let mut format = CatalogFormatEntry {
            format_id: format.format_id,
            ext: format.ext,
            width: format.width,
            height: format.height,
            filesize_approx: format.filesize_approx,
            fps: format.fps,
            vcodec: format.vcodec,
            acodec: format.acodec,
            abr: format.abr,
        };
        let is_audio_only = format.vcodec.as_deref() == Some("none") || format.vcodec.is_none() && is_audio_extension(&format.ext);
        let is_merged = format.format_id.contains('+');
        if is_merged && format.filesize_approx.is_some() {
            let raw: serde_json::Value = serde_json::from_str(&raw).map_err(|err| Status::internal(format!("Info JSON error: {err}")))?;
            // yt-dlp sums known track sizes even when another track has no known size.
            if raw
                .get("requested_formats")
                .and_then(serde_json::Value::as_array)
                .is_some_and(|tracks| {
                    tracks.iter().any(|track| {
                        track
                            .get("filesize")
                            .and_then(serde_json::Value::as_u64)
                            .or_else(|| track.get("filesize_approx").and_then(serde_json::Value::as_u64))
                            .is_none_or(|size| size == 0)
                    })
                })
            {
                format.filesize_approx = None;
            }
        }

        if !is_audio_only && format.width.is_none_or(|width| width > 0) && format.height.is_none_or(|height| height > 0) {
            video.push(format.clone());
        }
        if !is_merged && format.acodec.as_deref() != Some("none") {
            if is_audio_only {
                audio.push(format);
            } else {
                muxed_audio.push(format);
            }
        }
    }
    let mut audio = if audio.is_empty() { muxed_audio } else { audio };
    for formats in [&mut video, &mut audio] {
        let mut seen = HashSet::new();
        formats.retain(|format| seen.insert(format.format_id.clone()));
    }
    Ok(MediaFormatCatalog {
        id: media.id,
        webpage_url: media.webpage_url.to_string(),
        title: media.title,
        uploader: media.uploader,
        description: media.description,
        video_formats: video,
        audio_formats: audio,
    })
}

#[allow(clippy::result_large_err)]
fn reject_active_livestreams(playlist: &Playlist) -> Result<(), Status> {
    if playlist.inner.iter().any(|(media, _)| media.is_active_livestream()) {
        return Err(Status::invalid_argument(LIVESTREAM_UNSUPPORTED));
    }
    Ok(())
}

fn map_snapsave_post(data: snapsave_parser::SnapSaveDownloaderData, webpage_url: &Url) -> Result<MediaInfoResponse, Status> {
    let text = data.description.unwrap_or_default();
    if text.trim().is_empty() {
        return Err(Status::not_found("No post content was found"));
    }
    Ok(MediaInfoResponse {
        posts: vec![PostEntry {
            text,
            text_is_caption: false,
            author: None,
            author_handle: None,
            webpage_url: webpage_url.to_string(),
        }],
        ..Default::default()
    })
}

fn missing_stream_error(kind: MediaKind) -> Status {
    Status::not_found(match kind {
        MediaKind::Video => VIDEO_NOT_FOUND,
        MediaKind::Audio => AUDIO_NOT_FOUND,
        MediaKind::Photo => "No media of the requested type",
    })
}

fn missing_stream(kind: MediaKind, result: &Result<Playlist, ytdl::GetInfoErrorKind>) -> bool {
    match result {
        Ok(playlist) => playlist.inner.iter().all(|(_, formats)| {
            formats.iter().all(|(format, _)| {
                is_photo_extension(&format.ext)
                    || match kind {
                        MediaKind::Video => format.vcodec.as_deref() == Some("none"),
                        MediaKind::Audio => format.acodec.as_deref() == Some("none"),
                        MediaKind::Photo => false,
                    }
            })
        }),
        Err(ytdl::GetInfoErrorKind::NoMedia(_)) => true,
        Err(_) => false,
    }
}

fn snapsave_playlist(
    items: Vec<ResolvedMedia>,
    url: &Url,
    kind: MediaKind,
    range: &Range,
    allow_mixed_album: bool,
) -> Result<Playlist, Status> {
    let mixed = allow_mixed_album && !matches!(kind, MediaKind::Audio) && items.first().is_some_and(|item| item.album_index.is_some());
    let items = if mixed { items } else { select_by_range(items, range) };
    if items.is_empty() {
        return Err(Status::not_found("Requested items are out of range"));
    }
    let base = snapsave_name(url);
    let multiple = items.len() > 1;
    let mut entries = Vec::with_capacity(items.len());
    for (offset, item) in items.into_iter().enumerate() {
        let offset = i16::try_from(offset).map_err(|_| Status::invalid_argument("Too many items"))?;
        let index = if mixed {
            offset + 1
        } else {
            range.start.saturating_add(offset.saturating_mul(range.step))
        };
        let id = match item.album_index {
            Some(position) => format!("{base}_album_{position}"),
            None if multiple => format!("{base}_{}", offset + 1),
            None => base.clone(),
        };
        let media = if item.photo {
            RawPhotoInfo {
                id,
                display_id: None,
                webpage_url: url.clone(),
                ext: photo_ext(&item.url),
                direct_url: item.url,
                title: None,
                description: None,
                uploader: None,
                width: None,
                height: None,
                filesize_approx: None,
                playlist_index: index,
            }
            .into()
        } else {
            let ext = if matches!(kind, MediaKind::Audio) { AUDIO_EXT } else { "mp4" };
            let mut media = MediaWithFormat::direct(id, url, item.url, ext);
            media.thumbnail = item.thumbnail;
            media.playlist_index = Some(index);
            media
        };
        entries.push(media);
    }
    Playlist::try_from(entries).map_err(|err| Status::internal(format!("Media info error: {err}")))
}

// Image extension from a URL's last path segment, defaulting to `jpg`.
fn photo_ext(url: &Url) -> String {
    url.path_segments()
        .and_then(|mut segments| segments.rfind(|segment| !segment.is_empty()))
        .and_then(|name| name.rsplit_once('.').map(|(_, ext)| ext.to_ascii_lowercase()))
        .filter(|ext| matches!(ext.as_str(), "jpg" | "jpeg" | "png" | "webp" | "heic"))
        .unwrap_or_else(|| "jpg".to_owned())
}

// A media name from a post URL: its last non-empty path segment (the reel/post shortcode).
fn snapsave_name(url: &Url) -> String {
    url.path_segments()
        .and_then(|mut segments| segments.rfind(|segment| !segment.is_empty()))
        .map_or_else(|| "media".to_owned(), ToOwned::to_owned)
}

// yt-dlp prints a full info JSON copy per format, so the keys every copy shares are sent once per entry.
fn split_info_json(raws: &[String]) -> Result<(String, Vec<String>), serde_json::Error> {
    let mut objects = raws
        .iter()
        .map(|raw| serde_json::from_str::<serde_json::Map<String, serde_json::Value>>(raw))
        .collect::<Result<Vec<_>, _>>()?;

    let mut shared = objects.first().cloned().unwrap_or_default();
    shared.retain(|key, value| objects.iter().all(|object| object.get(key) == Some(value)));

    for object in &mut objects {
        object.retain(|key, _| !shared.contains_key(key));
    }

    Ok((
        serde_json::Value::Object(shared).to_string(),
        objects
            .into_iter()
            .map(|object| serde_json::Value::Object(object).to_string())
            .collect(),
    ))
}

// Selects snapsave carousel URLs by the `items` range (1-based start:count:step), mirroring playlist
// range selection on the node.
fn select_by_range<T>(items: Vec<T>, range: &Range) -> Vec<T> {
    items
        .into_iter()
        .enumerate()
        .filter(|(index, _)| {
            i16::try_from(*index + 1)
                .is_ok_and(|position| position >= range.start && position <= range.count && (position - range.start) % range.step == 0)
        })
        .map(|(_, item)| item)
        .collect()
}

#[allow(clippy::result_large_err)]
fn parse_range(range: Option<proto::downloader::Range>) -> Result<Range, Status> {
    let Some(range) = range else {
        return Ok(Range::default());
    };
    let start = positive_i16(range.start, "playlist_range.start")?;
    let count = positive_i16(range.count, "playlist_range.count")?;
    let step = positive_i16(range.step, "playlist_range.step")?;
    if start > count {
        return Err(Status::invalid_argument("playlist_range.start must be <= playlist_range.count"));
    }

    let mut range = Range { start, count, step };
    range.normalize();
    Ok(range)
}

#[allow(clippy::result_large_err)]
fn positive_i16(value: i32, field: &str) -> Result<i16, Status> {
    let value = i16::try_from(value).map_err(|_| Status::invalid_argument(format!("Invalid {field}")))?;
    if value <= 0 {
        return Err(Status::invalid_argument(format!("{field} must be positive")));
    }
    Ok(value)
}

fn parse_section(section: Option<Section>) -> Option<Sections> {
    section.map(|section| Sections {
        start: section.start,
        end: section.end,
    })
}

fn download_error_status(err: ytdl::DownloadErrorKind, max_file_size: u64) -> Status {
    match err {
        ytdl::DownloadErrorKind::Retryable(kind) => Status::aborted(kind.to_string()),
        ytdl::DownloadErrorKind::FileTooLarge => size_error(FILE_TOO_LARGE, max_file_size),
        err => Status::internal(err.to_string()),
    }
}

fn parse_language(audio_language: &str) -> Language {
    if audio_language.trim().is_empty() {
        Language::default()
    } else {
        Language {
            language: Some(audio_language.to_owned()),
        }
    }
}

#[allow(clippy::result_large_err)]
fn parse_format_strategy(media_type: &str, audio_ext: &str) -> Result<FormatStrategy, Status> {
    match media_type {
        "video" => Ok(FormatStrategy::VideoAndAudio),
        "audio" => Ok(FormatStrategy::AudioOnly {
            audio_ext: if audio_ext.is_empty() { AUDIO_EXT } else { audio_ext }.to_owned(),
        }),
        _ => Err(Status::invalid_argument("Invalid media_type")),
    }
}

#[allow(clippy::result_large_err)]
fn parse_url(raw: &str) -> Result<Url, Status> {
    Url::parse(raw).map_err(|err| Status::invalid_argument(format!("Invalid url: {err}")))
}

fn size_error(message: &'static str, limit: u64) -> Status {
    let mut status = Status::invalid_argument(message);
    status.metadata_mut().insert(FILE_SIZE_LIMIT_HEADER, MetadataValue::from(limit));
    status
}

fn resolve_max_file_size(request_max_file_size: u64, node_max_file_size: u64) -> u64 {
    match request_max_file_size {
        0 => node_max_file_size,
        value => value.min(node_max_file_size),
    }
}

async fn download_thumbnail(thumb_urls: &[Url], thumb_file_path: &std::path::Path) -> bool {
    for thumb_url in thumb_urls {
        match download_and_convert(thumb_url.as_str(), thumb_file_path, FFMPEG_PATH, THUMBNAIL_TIMEOUT_SECS).await {
            Ok(()) => {
                info!(thumbnail_url = %thumb_url, "Thumbnail downloaded");
                return true;
            }
            Err(err) => {
                warn!(%err, thumbnail_url = %thumb_url, "Thumbnail download failed");
            }
        }
    }
    false
}

async fn stream_thumbnail_file(thumb_file_path: &std::path::Path, tx: &Sender<Result<DownloadChunk, Status>>) -> Result<(), Status> {
    match File::open(thumb_file_path).await {
        Ok(mut file) => {
            let mut buffer = vec![0u8; STREAM_CHUNK_SIZE];
            loop {
                let read = match file.read(&mut buffer).await {
                    Ok(read) => read,
                    Err(err) => {
                        warn!(%err, path = %thumb_file_path.display(), "Thumbnail read failed");
                        break;
                    }
                };
                if read == 0 {
                    break;
                }
                send_chunk(
                    tx,
                    DownloadChunk {
                        payload: Some(Payload::ThumbnailData(buffer[..read].to_vec())),
                    },
                )
                .await?;
            }
        }
        Err(err) => {
            warn!(%err, path = %thumb_file_path.display(), "Thumbnail open failed");
        }
    }
    Ok(())
}

async fn stream_media_file(media_file_path: &std::path::Path, tx: &Sender<Result<DownloadChunk, Status>>) -> Result<u64, Status> {
    let mut file = File::open(media_file_path)
        .await
        .map_err(|err| Status::internal(format!("Open file error: {err}")))?;
    let mut buffer = vec![0u8; STREAM_CHUNK_SIZE];
    let mut total_streamed = 0_u64;
    loop {
        let read = file
            .read(&mut buffer)
            .await
            .map_err(|err| Status::internal(format!("Read file error: {err}")))?;
        if read == 0 {
            break;
        }
        total_streamed += read as u64;
        send_chunk(
            tx,
            DownloadChunk {
                payload: Some(Payload::Data(buffer[..read].to_vec())),
            },
        )
        .await?;
    }
    Ok(total_streamed)
}

async fn file_size(path: &std::path::Path) -> Option<u64> {
    tokio::fs::metadata(path).await.ok().map(|metadata| metadata.len())
}

async fn resolve_media_file_path(
    output_dir_path: &std::path::Path,
    expected_media_file_path: &std::path::Path,
) -> Result<std::path::PathBuf, Status> {
    if tokio::fs::try_exists(expected_media_file_path)
        .await
        .map_err(|err| Status::internal(format!("Exists check error: {err}")))?
    {
        return Ok(expected_media_file_path.to_path_buf());
    }

    let mut dir = tokio::fs::read_dir(output_dir_path)
        .await
        .map_err(|err| Status::internal(format!("Read dir error: {err}")))?;
    let mut fallback_path = None;
    let mut fallback_size = 0_u64;

    while let Some(entry) = dir
        .next_entry()
        .await
        .map_err(|err| Status::internal(format!("Read dir entry error: {err}")))?
    {
        let path = entry.path();
        let Some(file_name) = path.file_name().and_then(OsStr::to_str) else {
            continue;
        };
        if !file_name.starts_with("media.") || matches!(file_name, "media.info.json" | "media.jpg") {
            continue;
        }

        let metadata = entry
            .metadata()
            .await
            .map_err(|err| Status::internal(format!("Entry metadata error: {err}")))?;
        if !metadata.is_file() {
            continue;
        }

        let size = metadata.len();
        if fallback_path.is_none() || size > fallback_size {
            fallback_size = size;
            fallback_path = Some(path);
        }
    }

    let Some(actual_media_file_path) = fallback_path else {
        return Err(Status::internal("Metadata error: downloaded media file not found"));
    };

    warn!(
        expected_path = %expected_media_file_path.display(),
        actual_path = %actual_media_file_path.display(),
        file_size = fallback_size,
        "Using fallback downloaded media path"
    );

    Ok(actual_media_file_path)
}

#[allow(clippy::result_large_err)]
async fn send_chunk(tx: &Sender<Result<DownloadChunk, Status>>, chunk: DownloadChunk) -> Result<(), Status> {
    tx.send(Ok(chunk)).await.map_err(|_| Status::cancelled("Client disconnected"))
}

#[allow(clippy::result_large_err)]
fn terminal_status(mut status: Status) -> Status {
    status
        .metadata_mut()
        .insert(proto::TERMINAL_DOWNLOAD_STATUS_HEADER, MetadataValue::from_static("true"));
    status
}

#[allow(clippy::cast_possible_truncation)]
fn resolve_download_duration(media_duration: Option<f32>, section: Option<&Sections>) -> Option<i64> {
    let media_duration_secs = || media_duration.map(|duration| duration as i64);
    match section {
        None | Some(Sections { start: None, end: None }) => media_duration_secs(),
        Some(Sections {
            start: Some(start),
            end: Some(end),
        }) => Some(i64::from((end - start).max(0))),
        Some(Sections {
            start: Some(start),
            end: None,
        }) => media_duration_secs().map(|duration| (duration - i64::from(*start)).max(0)),
        Some(Sections {
            start: None,
            end: Some(end),
        }) => Some(i64::from((*end).max(0))),
    }
}

#[cfg(test)]
mod tests {
    use super::{
        map_playlist_response, parse_range, reject_active_livestreams, resolve_download_duration, stream_media_file, DownloadChunk,
        Payload, STREAM_BUFFER_CHUNKS, STREAM_CHUNK_SIZE,
    };
    use crate::{
        entities::{Media, MediaFormat, Playlist, Range, Sections},
        services::ytdl::{self, StreamItem},
    };
    use std::{
        future::pending,
        time::{Duration, Instant},
    };
    use tokio::sync::{mpsc, oneshot};
    use tonic::Code;
    use url::Url;

    #[tokio::test]
    async fn direct_file_growth_does_not_gate_completion() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("media.bin");
        let (sender, _receiver) = mpsc::channel(16);
        let started = Instant::now();
        let download = async {
            for size in 1..=8 {
                tokio::time::sleep(Duration::from_millis(200)).await;
                tokio::fs::write(&path, vec![1; size]).await.unwrap();
            }
            Ok(())
        };
        super::run_file_download(download, &path, &sender).await.unwrap();
        assert!(started.elapsed() > Duration::from_secs(1));
    }

    #[tokio::test]
    async fn direct_download_without_file_growth_waits_for_the_outer_execution_limit() {
        let directory = tempfile::tempdir().unwrap();
        let (sender, _receiver) = mpsc::channel(1);
        assert!(tokio::time::timeout(
            Duration::from_millis(100),
            super::run_file_download::<()>(pending(), &directory.path().join("missing-media.bin"), &sender),
        )
        .await
        .is_err());
    }

    #[tokio::test]
    async fn timeout_status_is_preserved_when_the_media_channel_is_full() {
        use tokio_stream::StreamExt as _;

        let (tx, rx) = mpsc::channel(1);
        tx.send(Ok(DownloadChunk::default())).await.unwrap();
        let (terminal_tx, terminal_rx) = oneshot::channel();
        let mut stream = super::terminal_stream(rx, terminal_rx);
        let timeout = super::run_download(pending(), &tx, Instant::now() + Duration::from_millis(100))
            .await
            .unwrap_err();
        terminal_tx.send(Err(super::terminal_status(timeout))).unwrap();
        drop(tx);

        assert!(stream.next().await.unwrap().is_ok());
        let terminal = stream.next().await.unwrap().unwrap_err();
        assert_eq!(terminal.code(), Code::Internal);
        assert!(terminal.message().contains("emergency execution limit"));
        assert_eq!(terminal.metadata().get(proto::TERMINAL_DOWNLOAD_STATUS_HEADER).unwrap(), "true");
        assert!(stream.next().await.is_none());
    }

    #[tokio::test]
    async fn completion_does_not_wait_for_a_full_media_channel() {
        use tokio_stream::StreamExt as _;

        let (tx, rx) = mpsc::channel(1);
        tx.send(Ok(DownloadChunk::default())).await.unwrap();
        let (terminal_tx, terminal_rx) = oneshot::channel();
        let mut stream = super::terminal_stream(rx, terminal_rx);

        let result = tokio::time::timeout(
            Duration::from_millis(100),
            super::run_download(async { Ok(()) }, &tx, Instant::now() + Duration::from_secs(1)),
        )
        .await
        .unwrap();
        result.unwrap();
        terminal_tx
            .send(Ok(DownloadChunk {
                payload: Some(Payload::Complete(true)),
            }))
            .unwrap();
        drop(tx);

        assert!(stream.next().await.unwrap().is_ok());
        assert!(matches!(
            stream.next().await.unwrap().unwrap().payload,
            Some(Payload::Complete(true))
        ));
        assert!(stream.next().await.is_none());
    }

    #[tokio::test]
    async fn emergency_execution_limit_kills_process_tree_and_releases_capacity() {
        let service = test_service("sleep 60 & echo $$ $!; wait", 1);
        let permit = service.semaphore.clone().try_acquire_owned().unwrap();
        let config = service.yt_dlp_cfg.clone();
        let (media_tx, mut media_rx) = tokio::sync::mpsc::channel(4);
        let (tx, _rx) = tokio::sync::mpsc::channel(1);
        let task = tokio::spawn(async move {
            let run = async {
                ytdl::stream_media(
                    "synthetic",
                    1024,
                    std::path::Path::new("unused"),
                    &config,
                    "unused",
                    180,
                    None,
                    None,
                    media_tx,
                )
                .await
                .map_err(|err| tonic::Status::internal(err.to_string()))
            };
            let result = super::run_download(run, &tx, Instant::now() + Duration::from_secs(1)).await;
            drop(permit);
            result
        });
        let item = tokio::time::timeout(std::time::Duration::from_secs(3), media_rx.recv())
            .await
            .unwrap()
            .unwrap();
        let StreamItem::Data(data) = item else {
            panic!("Expected synthetic process ids");
        };
        let pids: Vec<u32> = std::str::from_utf8(&data)
            .unwrap()
            .split_whitespace()
            .map(|pid| pid.parse().unwrap())
            .collect();
        assert_eq!(pids.len(), 2);
        let error = task.await.unwrap().unwrap_err();
        assert_eq!(error.code(), Code::Internal);
        assert_eq!(service.semaphore.available_permits(), 1);
        tokio::time::timeout(std::time::Duration::from_secs(3), async {
            loop {
                if pids.iter().all(|pid| {
                    std::fs::read_to_string(format!("/proc/{pid}/stat")).map_or(true, |stat| stat.split_whitespace().nth(2) == Some("Z"))
                }) {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
    }

    fn stalled_download_script() -> String {
        format!(
            "echo 'download-progress:1/1|{}'; sleep 60",
            serde_json::json!({"downloaded_bytes": 1})
        )
    }

    fn test_service(command: &str, capacity: usize) -> super::DownloaderService {
        use crate::{config::*, entities::Cookies, services::*};
        use std::sync::Arc;
        super::DownloaderService {
            yt_dlp_cfg: Arc::new(YtDlpConfig {
                command: vec!["sh".into(), "-c".into(), command.into(), "synthetic-tool".into()],
                max_file_size: 1024 * 1024,
                ..YtDlpConfig::default()
            }),
            gallery_dl_cfg: Arc::new(GalleryDlConfig::default()),
            yt_pot_provider_cfg: Arc::new(YtPotProviderConfig {
                url: "http://127.0.0.1:1".into(),
            }),
            domain_replacer: Arc::new(DomainReplacer::new(&ReplaceDomainsConfig::default())),
            user_agents: Arc::new(UserAgentResolver::new(&[])),
            snapsave: Arc::new(SnapsaveResolver::new(&SnapsaveConfig::default())),
            cookies: Arc::new(Cookies::new("/tmp/synthetic-unused-cookies")),
            max_concurrent: u32::try_from(capacity).unwrap(),
            semaphore: Arc::new(tokio::sync::Semaphore::new(capacity)),
        }
    }

    fn exact_audio_request() -> tonic::Request<proto::downloader::DownloadRequest> {
        tonic::Request::new(proto::downloader::DownloadRequest {
            url: "https://source.example.test/audio".into(),
            format_id: "audio1".into(),
            media_type: "audio".into(),
            exact_format: Some(proto::downloader::ExactFormat {
                media_id: "synthetic".into(),
                ext: "webm".into(),
                vcodec: Some("none".into()),
                acodec: Some("opus".into()),
                abr: Some(128.0),
                ..Default::default()
            }),
            ..Default::default()
        })
    }

    #[tokio::test]
    async fn exact_audio_download_validates_and_uses_fresh_source_info() {
        use crate::config::YtDlpConfig;
        use std::sync::Arc;
        use tokio_stream::StreamExt as _;

        let source = serde_json::json!({
            "id": "synthetic", "webpage_url": "https://www.source.example.test/audio",
            "format_id": "audio1", "ext": "webm", "vcodec": "none", "acodec": "opus",
            "abr": 128, "filesize": 20, "duration": 12,
            "title": "Source title", "uploader": "Source uploader",
            "track": "First, Second - Song", "artists": ["First", "Second"], "album": "Record",
            "track_number": 2, "release_date": "20150307", "upload_date": "20201005"
        });
        let mut service = test_service("exit 1", 1);
        service.yt_dlp_cfg = Arc::new(YtDlpConfig {
            command: vec![
                "python3".into(),
                "-c".into(),
                r#"
import json
import sys
from pathlib import Path

source, *args = sys.argv[1:]
assert args[args.index("-f") + 1] == 'b*[format_id="audio1"]'
if "--no-download" in args:
    print(source)
else:
    info_path = Path(args[args.index("--load-info-json") + 1])
    assert "--add-metadata" in args
    expected = json.loads(source)
    expected.update(meta_title="Song", meta_artist="First, Second", meta_date="2015")
    assert json.loads(info_path.read_text()) == expected
    assert args[args.index("--audio-format") + 1] == "m4a"
    (Path(args[args.index("--paths") + 1]) / "media.m4a").write_bytes(b"synthetic audio")
"#
                .into(),
                source.to_string().into(),
            ],
            max_file_size: 1024,
            ..Default::default()
        });
        for (media_id, abr, max_file_size) in [("changed", 128.0, 0), ("synthetic", 129.0, 0), ("synthetic", 128.0, 10)] {
            let mut request = exact_audio_request();
            let exact = request.get_mut().exact_format.as_mut().unwrap();
            exact.media_id = media_id.into();
            exact.abr = Some(abr);
            request.get_mut().max_file_size = max_file_size;

            let mut stream = service.download_media_inner(request).unwrap().into_inner();
            let error = stream.next().await.unwrap().unwrap_err();
            assert_eq!(error.code(), Code::NotFound);
            assert_eq!(error.message(), proto::FORMAT_UNAVAILABLE);
            assert_eq!(error.metadata().get(proto::TERMINAL_DOWNLOAD_STATUS_HEADER).unwrap(), "true");
        }

        let mut request = exact_audio_request();
        request.get_mut().url = "https://other.example.test/audio".into();
        let mut stream = service.download_media_inner(request).unwrap().into_inner();
        let error = stream.next().await.unwrap().unwrap_err();
        assert_eq!(error.code(), Code::NotFound);
        assert_eq!(error.message(), proto::FORMAT_UNAVAILABLE);

        let mut request = exact_audio_request();
        request.get_mut().raw_info_json = "stale payload".into();
        let mut stream = service.download_media_inner(request).unwrap().into_inner();
        let Some(Payload::Meta(meta)) = stream.next().await.unwrap().unwrap().payload else {
            panic!("Expected exact audio metadata");
        };
        assert_eq!(meta.ext, "m4a");
        assert_eq!(meta.duration, Some(12));
        assert_eq!(meta.audio_title.as_deref(), Some("Song"));
        assert_eq!(meta.audio_artist.as_deref(), Some("First, Second"));
        let Some(Payload::Data(data)) = stream.next().await.unwrap().unwrap().payload else {
            panic!("Expected exact audio bytes");
        };
        assert_eq!(data, b"synthetic audio");
        assert_eq!(stream.next().await.unwrap().unwrap().payload, Some(Payload::Complete(true)));
    }

    #[tokio::test]
    async fn photo_posts_use_gallery_only_when_the_requested_stream_is_missing() {
        use crate::config::GalleryDlConfig;
        use proto::downloader::MediaInfoRequest;
        use serde_json::{json, Value};
        use std::{fs, sync::Arc};
        use tonic::Request;

        let dir = tempfile::tempdir().unwrap();
        let calls = dir.path().join("calls");
        let url = "https://example.test/entry";
        let video = json!({"id":"clip", "webpage_url":url, "format_id":"hd", "ext":"mp4", "vcodec":"h264"});
        let audio = json!({"id":"track", "webpage_url":url, "format_id":"audio", "ext":"mp4", "vcodec":"none"});
        let post = json!([
            [2, {"category":"tiktok", "post_type":"image", "id":"post", "desc":"Caption"}],
            [3, "https://cdn.example.test/b.jpg", {"type":"image"}],
            [3, "https://cdn.example.test/a.jpg", {"type":"image"}],
            [3, "https://cdn.example.test/track.mp3", {"type":"audio", "duration":9}]
        ]);
        let request = |kind: &str| {
            Request::new(MediaInfoRequest {
                url: url.into(),
                media_type: kind.into(),
                ..Default::default()
            })
        };
        let service = |command: &str, data: &Value| {
            let mut service = test_service(command, 1);
            service.gallery_dl_cfg = Arc::new(GalleryDlConfig {
                command: vec![
                    "sh".into(),
                    "-c".into(),
                    r#"echo gallery >> "$0"; echo "$1""#.into(),
                    calls.to_string_lossy().into_owned().into(),
                    data.to_string().into(),
                ],
            });
            service
        };

        let mut automatic = request("video");
        automatic.get_mut().allow_mixed_album = true;
        let normal = service(&format!("echo '{video}'"), &post)
            .get_media_info_inner(automatic)
            .await
            .unwrap();
        assert_eq!(normal.get_ref().entries[0].id, "clip");
        let restricted = service("echo 'Login required' >&2; exit 1", &post)
            .get_media_info_inner(request("video"))
            .await
            .unwrap_err();
        assert_eq!(restricted.code(), Code::Aborted);
        let failure = service("echo 'Connection failed' >&2; exit 1", &post)
            .get_media_info_inner(request("video"))
            .await
            .unwrap_err();
        assert!(failure.message().contains("Connection failed"));
        let unsupported = "echo 'Unsupported URL' >&2; exit 1";
        let audio_only = format!("echo '{audio}'");
        let primary = service(&audio_only, &post).get_media_info_inner(request("audio")).await.unwrap();
        assert_eq!(primary.get_ref().entries[0].id, "track");
        let mut retry = request("audio");
        retry.get_mut().skip_slideshow = true;
        let error = service(unsupported, &post).get_media_info_inner(retry).await.unwrap_err();
        assert!(error.message().contains("Unsupported URL"));
        let mut retry = request("video");
        retry.get_mut().skip_slideshow = true;
        let error = service(&audio_only, &post).get_media_info_inner(retry).await.unwrap_err();
        assert_eq!(error.code(), Code::NotFound);
        assert_eq!(error.message(), proto::VIDEO_NOT_FOUND);
        assert!(!calls.exists());

        let generic = json!([
            [2, {"category":"synthetic", "post_id":"post", "content":"Caption"}],
            [3, post[1][1], {"id":"first"}],
            [3, post[2][1], {"id":"second"}],
            [3, post[3][1], {"id":"music", "duration":9}]
        ]);
        for (command, data, is_post_text) in [(audio_only.as_str(), &post, false), (unsupported, &generic, true)] {
            let result = service(command, data)
                .get_media_info_inner(request("video"))
                .await
                .unwrap()
                .into_inner();
            let [entry] = result.entries.as_slice() else {
                panic!("Expected a single slideshow")
            };
            assert_eq!(entry.id, "post");
            assert_eq!(entry.duration, Some(9.0));
            assert_eq!(entry.description.as_deref(), Some("Caption"));
            assert_eq!(entry.description_is_post_text, is_post_text);
            assert_eq!(entry.formats[0].ext, "mp4");
            let raw: Value = serde_json::from_str(&entry.raw_info_json).unwrap();
            assert_eq!(raw["slideshow_images"], json!([post[1][1], post[2][1]]));
            assert_eq!(raw["direct_url"], post[3][1]);
        }
        let soundtrack = service(unsupported, &generic).get_media_info_inner(request("audio")).await.unwrap();
        let entry = &soundtrack.get_ref().entries[0];
        assert_eq!(entry.formats[0].ext, "m4a");
        assert_eq!(entry.direct_url.as_deref(), post[3][1].as_str());
        assert!(entry.description_is_post_text);

        let failed = json!([[-1, {"error":"AbortExtraction","message":"Secondary failure"}]]);
        let error = service(unsupported, &failed)
            .get_media_info_inner(request("video"))
            .await
            .unwrap_err();
        assert_eq!(error.code(), Code::Internal);
        assert!(error.message().contains("Unsupported URL"));
        assert_eq!(fs::read_to_string(calls).unwrap(), "gallery\n".repeat(4));
    }

    #[tokio::test]
    async fn mixed_album_uses_existing_video_fallback_and_photo_probe_only_when_enabled() {
        use crate::config::GalleryDlConfig;
        use proto::downloader::MediaInfoRequest;
        use serde_json::json;
        use std::{fs, sync::Arc};
        use tonic::Request;

        let dir = tempfile::tempdir().unwrap();
        let calls = dir.path().join("calls");
        let post = json!([
            [2, {"tweet_id":12,"count":2,"content":"Synthetic post body"}],
            [3, "https://cdn.example.test/photo.jpg", {"num":1}],
            [3, "https://cdn.example.test/video.mp4", {"num":2}]
        ]);
        let mut service = test_service("echo 'Unsupported URL' >&2; exit 1", 1);
        service.gallery_dl_cfg = Arc::new(GalleryDlConfig {
            command: vec![
                "sh".into(),
                "-c".into(),
                r#"echo "$@" >> "$0"; echo "$1""#.into(),
                calls.to_string_lossy().into_owned().into(),
                post.to_string().into(),
            ],
        });
        for (kind, enabled, expected) in [("video", true, 2), ("photo", true, 2), ("photo", false, 1), ("audio", true, 0)] {
            let result = service
                .get_media_info_inner(Request::new(MediaInfoRequest {
                    url: "https://example.test/entry".into(),
                    media_type: kind.into(),
                    allow_mixed_album: enabled,
                    ..Default::default()
                }))
                .await;
            if expected == 0 {
                assert!(result.unwrap_err().message().contains("Unsupported URL"));
            } else {
                let entries = result.unwrap().into_inner().entries;
                assert_eq!(entries.len(), expected);
                assert_eq!(entries[0].formats[0].format_id, proto::PHOTO_FORMAT_ID);
                if enabled {
                    assert!(entries
                        .iter()
                        .all(|entry| entry.description_is_post_text && entry.description.as_deref() == Some("Synthetic post body")));
                    assert_eq!(entries[1].id, "12_album_2");
                    assert_eq!(entries[1].formats[0].format_id, "direct");
                }
            }
        }
        let args = fs::read_to_string(calls).unwrap();
        assert_eq!(args.lines().count(), 4);
        assert_eq!(args.matches("extractor.instagram.videos=merged").count(), 2);
    }

    #[tokio::test]
    async fn unavailable_snapsave_uses_native_extraction_without_replacing_the_domain() {
        use crate::{
            config::{ReplaceDomainsConfig, ReplaceRule, SnapsaveConfig, YtDlpConfig},
            entities::Cookies,
            services::{DomainReplacer, SnapsaveResolver},
        };
        use proto::downloader::MediaInfoRequest;
        use std::{fs, sync::Arc};
        use tonic::Request;

        let original = "https://instagram.com/reel/synthetic/";
        let replaced = "https://proxy.example.test/reel/synthetic/";
        for media_type in ["video", "audio"] {
            for (enabled, has_cookie, expected_url) in [(true, false, original), (false, false, replaced), (true, true, original)] {
                let directory = tempfile::tempdir().unwrap();
                let arguments_path = directory.path().join("arguments.json");
                let mut service = test_service("exit 1", 1);
                service.yt_dlp_cfg = Arc::new(YtDlpConfig {
                    command: vec![
                        "python3".into(),
                        "-c".into(),
                        r#"import json, sys
from pathlib import Path
Path(sys.argv[1]).write_text(json.dumps(sys.argv[2:]))
print(json.dumps({"id":"synthetic", "webpage_url":sys.argv[-1], "ext":"mp4", "format_id":"synthetic"}))"#
                            .into(),
                        arguments_path.to_string_lossy().into_owned().into(),
                    ],
                    max_file_size: 1024 * 1024,
                    ..YtDlpConfig::default()
                });
                service.snapsave = Arc::new(SnapsaveResolver::new(&SnapsaveConfig {
                    enabled,
                    // Fail parser construction immediately without contacting snapsave.
                    proxy: Some("://".into()),
                }));
                let rule = ReplaceRule {
                    from: r"^instagram\.com$".into(),
                    to: "proxy.example.test".into(),
                };
                service.domain_replacer = Arc::new(DomainReplacer::new(&ReplaceDomainsConfig {
                    video: vec![rule.clone()],
                    audio: vec![rule],
                    ..ReplaceDomainsConfig::default()
                }));
                service.cookies = Arc::new(Cookies::new(directory.path().join("cookies")));
                if has_cookie {
                    service
                        .cookies
                        .upsert_cookie("synthetic-cookie", "instagram.com", "# Netscape HTTP Cookie File\n")
                        .unwrap();
                }

                let response = service
                    .get_media_info_inner(Request::new(MediaInfoRequest {
                        url: original.into(),
                        media_type: media_type.into(),
                        ..MediaInfoRequest::default()
                    }))
                    .await
                    .unwrap()
                    .into_inner();
                assert_eq!(response.entries.len(), 1);
                assert_eq!(response.entries[0].webpage_url, expected_url);
                let arguments: Vec<String> = serde_json::from_slice(&fs::read(&arguments_path).unwrap()).unwrap();
                assert_eq!(arguments.last().unwrap(), expected_url);
                assert_eq!(arguments.iter().any(|argument| argument == "--cookies"), has_cookie);
            }
        }
    }

    #[tokio::test]
    async fn post_info_preserves_native_text_and_context_without_resolving_media() {
        use proto::downloader::{downloader_server::Downloader as _, MediaInfoRequest};
        let input = serde_json::json!([
            [2, {"id": "synthetic-native-post", "content": "", "author": "Synthetic Author"}],
            [3, "https://cdn.example.invalid/video.mp4", {"type": "video"}],
            [3, "https://cdn.example.invalid/photo.jpg", {}],
            [2, {"id": "synthetic-native-quote", "content": "Synthetic text-only quote"}]
        ]);
        let context = serde_json::json!([
            [2, {"id": "synthetic-native-parent", "content": "Synthetic reply context"}],
            input[0], input[1], input[2], input[3],
            [2, {"id": "synthetic-native-following", "content": "Excluded subsequent reply"}]
        ]);
        // Any yt-dlp call would fail the request: enrichment only needs native metadata.
        let mut service = test_service("exit 1", 1);
        service.gallery_dl_cfg = std::sync::Arc::new(crate::config::GalleryDlConfig {
            command: vec![
                "python3".into(),
                "-c".into(),
                "import sys; print(sys.argv[2] if 'conversations=true' in sys.argv[3:] else sys.argv[1])".into(),
                input.to_string().into(),
                context.to_string().into(),
            ],
        });
        let mut request = MediaInfoRequest {
            url: "https://source.example.invalid/post/synthetic".into(),
            media_type: "post".into(),
            ..MediaInfoRequest::default()
        };
        let response = service
            .get_media_info(tonic::Request::new(request.clone()))
            .await
            .unwrap()
            .into_inner();
        assert!(response.entries.is_empty());
        assert_eq!(response.posts.len(), 3);
        assert_eq!(response.posts[0].author.as_deref(), Some("Synthetic Author"));
        assert!(response.posts[0].text.is_empty());
        assert_eq!(response.posts[0].webpage_url, request.url);
        assert_eq!(response.posts[1].text, "Synthetic text-only quote");
        assert_eq!(response.posts[2].text, "Synthetic reply context");
        request.playlist_range = Some(proto::downloader::Range {
            start: 3,
            count: 3,
            step: 1,
        });
        let filtered = service
            .get_media_info(tonic::Request::new(request.clone()))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(filtered, response);

        let captionless = serde_json::json!([input[0], input[1], input[2]]);
        service.gallery_dl_cfg = std::sync::Arc::new(crate::config::GalleryDlConfig {
            command: vec![
                "python3".into(),
                "-c".into(),
                "import sys; print(sys.argv[1])".into(),
                captionless.to_string().into(),
            ],
        });
        let error = service.get_media_info(tonic::Request::new(request)).await.unwrap_err();
        assert_eq!(error.code(), Code::NotFound);
    }

    #[test]
    fn snapsave_album_preserves_card_identity_for_typed_requests() {
        use super::{snapsave_playlist, MediaKind, Range, SnapsaveOutcome};
        use crate::services::snapsave::resolve_items;
        use snapsave_parser::{SnapSaveDownloaderData, SnapSaveDownloaderMedia};
        use url::Url;

        let url = Url::parse("https://example.test/post").unwrap();
        let mut data = SnapSaveDownloaderData::default();
        for index in 1..=11 {
            data.media.push(SnapSaveDownloaderMedia {
                r#type: Some(if index == 2 { "video" } else { "image" }.into()),
                url: Some(format!("https://cdn.example.test/{index}")),
                ..Default::default()
            });
        }
        let extract = |data, kind, allow| {
            let SnapsaveOutcome::Resolved(items) = resolve_items(data, kind, allow) else {
                panic!("Expected media")
            };
            snapsave_playlist(items, &url, kind, &Range::default(), allow).unwrap().inner
        };
        assert_eq!(extract(data.clone(), MediaKind::Video, true).len(), 1);
        data.media.pop();
        let album = extract(data.clone(), MediaKind::Video, true);
        assert_eq!(album.len(), 10);
        assert_eq!(album[1].0.id, "post_album_2");
        assert!(album.iter().all(|(media, _)| media.title.is_none()));
        assert_eq!(album[1].0.id, extract(data.clone(), MediaKind::Video, false)[0].0.id);
        assert_eq!(album[0].0.id, extract(data.clone(), MediaKind::Photo, false)[0].0.id);
        assert_eq!(extract(data.clone(), MediaKind::Audio, true).len(), 1);
        data.media[1].resolution = Some("720p".into());
        assert_eq!(extract(data, MediaKind::Video, true).len(), 1);
    }

    #[test]
    fn snapsave_posts_preserve_native_description_without_media() {
        use snapsave_parser::SnapSave;
        let html = r#"
            <span class="video-des">Synthetic caption &amp; description</span>
            <article class="media"><figure><img src="https://cdn.example.invalid/preview.jpg"></figure></article>
            <div class="card"><div class="card-body"><a href="https://cdn.example.invalid/video.mp4">Download Video</a></div></div>
            <div class="card"><div class="card-body"><a href="https://cdn.example.invalid/photo.jpg">Download Photo</a></div></div>
        "#;
        let mut data = SnapSave::new().unwrap().parse_html(html).unwrap();
        assert_eq!(data.media.len(), 2);
        let url = Url::parse("https://source.example.invalid/post/synthetic").unwrap();
        let response = super::map_snapsave_post(data.clone(), &url).unwrap();
        assert!(response.entries.is_empty());
        assert_eq!(response.posts.len(), 1);
        let post = &response.posts[0];
        assert_eq!(post.text, "Synthetic caption & description");
        assert_eq!(post.webpage_url, url.as_str());
        assert!(post.author.is_none());
        assert!(post.author_handle.is_none());
        data.description = None;
        let captionless = super::map_snapsave_post(data, &url).unwrap_err();
        assert_eq!(captionless.code(), Code::NotFound);
    }

    fn download_request() -> tonic::Request<proto::downloader::DownloadRequest> {
        tonic::Request::new(proto::downloader::DownloadRequest {
            url: "https://media.example.test/test".into(),
            format_id: "synthetic".into(),
            media_type: "video".into(),
            max_file_size: 1024 * 1024,
            raw_info_json: serde_json::json!({
                "id": "synthetic", "webpage_url": "https://media.example.test/test",
                "ext": "mp4", "format_id": "synthetic", "playlist_index": 1, "height": 720,
                "thumbnails": []
            })
            .to_string(),
            ..Default::default()
        })
    }

    #[test]
    fn catalog_keeps_video_without_dimensions_or_a_codec_name() {
        let (media, mut formats) = playlist_with_two_formats().inner.pop().unwrap();
        formats[0].0.format_id = "video+audio".into();
        formats[0].0.acodec = Some("aac".into());
        formats[1].0.vcodec = Some("none".into());
        for ext in ["mp3", "jpg", "mhtml"] {
            let mut format = formats[0].0.clone();
            format.format_id = ext.into();
            format.ext = ext.into();
            formats.push((format, String::new()));
        }
        let catalog = super::map_format_catalog(media, formats).unwrap();
        let [video] = catalog.video_formats.as_slice() else {
            panic!("Expected only the merged video");
        };
        assert_eq!(video.format_id, "video+audio");
        assert_eq!(catalog.audio_formats.len(), 2);
    }

    #[tokio::test]
    async fn direct_album_video_keeps_its_original_dimensions() {
        use crate::entities::MediaWithFormat;
        use tempfile::tempdir;
        use tokio::process::Command;
        use tokio_stream::StreamExt as _;

        let dir = tempdir().unwrap();
        let path = dir.path().join("portrait.mp4");
        let status = Command::new(super::FFMPEG_PATH)
            .args([
                "-v",
                "error",
                "-f",
                "lavfi",
                "-i",
                "color=size=1440x2560:rate=1",
                "-t",
                "1",
                "-c:v",
                "mpeg4",
            ])
            .arg(&path)
            .status()
            .await
            .unwrap();
        assert!(status.success());

        let service = test_service("exit 1", 1);
        let mut request = download_request();
        let item = MediaWithFormat::direct(
            "synthetic_album_1".into(),
            &Url::parse(&request.get_ref().url).unwrap(),
            Url::from_file_path(path).unwrap(),
            "mp4",
        );
        request.get_mut().format_id.clone_from(&item.format_id);
        request.get_mut().raw_info_json = serde_json::to_string(&item).unwrap();
        let mut stream = service.download_media_inner(request).unwrap().into_inner();
        let mut dimensions = None;
        let mut complete = false;
        while let Some(chunk) = stream.next().await {
            match chunk.unwrap().payload {
                Some(Payload::Meta(meta)) => dimensions = Some((meta.width, meta.height)),
                Some(Payload::Complete(true)) => complete = true,
                _ => {}
            }
        }
        assert_eq!(dimensions, Some((Some(1440), Some(2560))));
        assert!(complete);
    }

    #[tokio::test]
    async fn format_catalog_retries_the_original_url_after_a_replacement_fails() {
        use crate::{
            config::{ReplaceDomainsConfig, ReplaceRule, YtDlpConfig},
            services::DomainReplacer,
        };
        use proto::downloader::{downloader_server::Downloader as _, ListMediaFormatsRequest};
        use std::{fs, sync::Arc};
        use tonic::Request;

        let directory = tempfile::tempdir().unwrap();
        let attempts_path = directory.path().join("attempts");
        let source = serde_json::json!({
            "id": "synthetic", "ext": "mp4", "format_id": "3", "width": 720, "height": 1280,
            "vcodec": "h264", "acodec": "aac", "filesize": 100
        });
        let mut service = test_service("exit 1", 1);
        service.yt_dlp_cfg = Arc::new(YtDlpConfig {
            command: vec![
                "python3".into(),
                "-c".into(),
                r#"
import json
import sys
from pathlib import Path

url = sys.argv[-1]
with Path(sys.argv[1]).open("a") as attempts:
    print(url, file=attempts)
if url == "https://mirror.example.test/reel/unavailable":
    sys.exit("ERROR: [generic] Unable to download webpage: HTTP Error 404: Not Found")
format_info = json.loads(sys.argv[2])
format_info["webpage_url"] = url
print(json.dumps(format_info))
"#
                .into(),
                attempts_path.to_string_lossy().into_owned().into(),
                source.to_string().into(),
            ],
            ..(*service.yt_dlp_cfg).clone()
        });
        service.domain_replacer = Arc::new(DomainReplacer::new(&ReplaceDomainsConfig {
            video: vec![ReplaceRule {
                from: r"^source\.example\.test$".into(),
                to: "mirror.example.test".into(),
            }],
            ..Default::default()
        }));

        for expected_url in [
            "https://mirror.example.test/reel/available",
            "https://source.example.test/reel/unavailable",
        ] {
            let request = ListMediaFormatsRequest {
                url: expected_url.replace("mirror.example.test", "source.example.test"),
                ..Default::default()
            };
            let catalog = service.list_media_formats(Request::new(request)).await.unwrap().into_inner();
            assert_eq!(catalog.webpage_url, expected_url);
            assert_eq!(catalog.video_formats[0].format_id, "3");
        }
        assert_eq!(
            fs::read_to_string(attempts_path).unwrap().lines().collect::<Vec<_>>(),
            [
                "https://mirror.example.test/reel/available",
                "https://mirror.example.test/reel/unavailable",
                "https://source.example.test/reel/unavailable",
            ],
        );
    }

    #[tokio::test]
    async fn high_resolution_formats_work_as_fallbacks_and_exact_selections() {
        use proto::downloader::{downloader_server::Downloader as _, ListMediaFormatsRequest};
        use tokio_stream::StreamExt as _;
        use tonic::Request;

        let source = serde_json::json!({
            "id": "synthetic", "webpage_url": "https://media.example.test/test",
            "ext": "mp4", "format_id": "video+audio", "width": 3840, "height": 2160, "duration": 2,
            "vcodec": "av01.0.12M.08", "acodec": "aac", "filesize_approx": 100,
            "requested_formats": [{"filesize": 100}, {}]
        });
        let audio = serde_json::json!({
            "id": "synthetic", "webpage_url": "https://media.example.test/test",
            "ext": "m4a", "format_id": "audio", "vcodec": "none", "acodec": "aac", "filesize": 20
        });
        let mut oversized = source.clone();
        oversized["format_id"] = "oversized".into();
        oversized["filesize_approx"] = (2 * 1024 * 1024).into();
        let service = test_service(
            &format!(
                r#"
                while [ "$#" -gt 0 ]; do
                    case "$1" in
                        --print)
                            shift
                            if [ "$1" != "%()j" ]; then
                                printf '%s\n' '{source}' '{audio}' '{oversized}'
                                exit 0
                            fi
                            ;;
                        --no-download) printf '%s\n' '{source}'; exit 0 ;;
                        --paths) shift; printf '%s' synthetic > "$1/media.mp4"; exit 0 ;;
                        -o) printf '%s' synthetic; exit 0 ;;
                    esac
                    shift
                done
                exit 1
                "#
            ),
            1,
        );
        let automatic = download_request();
        let catalog = service
            .list_media_formats(Request::new(ListMediaFormatsRequest {
                url: automatic.get_ref().url.clone(),
                ..Default::default()
            }))
            .await
            .unwrap()
            .into_inner();
        let ([video], [audio]) = (catalog.video_formats.as_slice(), catalog.audio_formats.as_slice()) else {
            panic!("Expected a video and an audio choice within the file size limit");
        };
        assert_eq!((video.height, video.filesize_approx), (Some(2160), None));
        assert_eq!(video.vcodec.as_deref(), Some("av01.0.12M.08"));
        assert_eq!(audio.acodec.as_deref(), Some("aac"));

        for (format_id, protocol) in [("video+audio", None), ("progressive", Some("https"))] {
            let mut source = source.clone();
            source["format_id"] = format_id.into();
            source["protocol"] = serde_json::json!(protocol);
            let mut request = download_request();
            request.get_mut().format_id = format_id.into();
            request.get_mut().raw_info_json = source.to_string();
            let mut stream = service.download_media_inner(request).unwrap().into_inner();
            assert!(matches!(
                stream.next().await.unwrap().unwrap().payload,
                Some(Payload::Meta(meta)) if meta.height == Some(2160)
            ));
            assert!(matches!(stream.next().await.unwrap().unwrap().payload, Some(Payload::Data(_))));
            assert_eq!(stream.next().await.unwrap().unwrap().payload, Some(Payload::Complete(true)));
        }

        let mut exact = download_request();
        exact.get_mut().format_id.clone_from(&video.format_id);
        exact.get_mut().raw_info_json.clear();
        exact.get_mut().exact_format = Some(proto::downloader::ExactFormat {
            media_id: "synthetic".into(),
            ext: video.ext.clone(),
            width: video.width,
            height: video.height,
            vcodec: video.vcodec.clone(),
            acodec: video.acodec.clone(),
            ..Default::default()
        });
        let mut stream = service.download_media_inner(exact).unwrap().into_inner();
        assert!(matches!(
            stream.next().await.unwrap().unwrap().payload,
            Some(Payload::Meta(meta)) if meta.height == Some(2160)
        ));
    }

    #[tokio::test]
    async fn missing_or_zero_duration_is_probed_before_streaming() {
        use proto::downloader::downloader_server::Downloader as _;
        use tokio_stream::StreamExt as _;

        let service = test_service(
            r#"
            output=-
            while [ "$#" -gt 0 ]; do
                if [ "$1" = --paths ]; then shift; output="$1/media.mp4"; fi
                shift
            done
            exec /usr/bin/ffmpeg -v error -f lavfi -i color=size=16x16:rate=1 \
                -t 2 -c:v mpeg4 -movflags +frag_keyframe+empty_moov -f mp4 "$output"
            "#,
            1,
        );
        for (duration, expected_duration) in [(None, 2), (Some(0.0), 2), (Some(7.0), 7)] {
            let mut request = download_request();
            let mut info: serde_json::Value = serde_json::from_str(&request.get_ref().raw_info_json).unwrap();
            info["protocol"] = "https".into();
            info["vcodec"] = "mpeg4".into();
            info["acodec"] = "aac".into();
            info["filesize_approx"] = 1024.into();
            info["duration"] = duration.into();
            info["height"] = serde_json::Value::Null;
            request.get_mut().raw_info_json = info.to_string();

            let mut stream = service.download_media(request).await.unwrap().into_inner();
            let mut received_meta = false;
            let mut received_data = false;
            let mut completed = false;
            while let Some(chunk) = stream.next().await {
                match chunk.unwrap().payload {
                    Some(Payload::Meta(meta)) => {
                        assert!(!received_data);
                        assert_eq!(meta.duration, Some(expected_duration));
                        assert_eq!(meta.height, Some(16));
                        received_meta = true;
                    }
                    Some(Payload::Data(_)) => {
                        assert!(received_meta);
                        received_data = true;
                    }
                    Some(Payload::Complete(true)) => completed = true,
                    _ => {}
                }
            }
            assert!(received_meta && received_data && completed);
            wait_for_idle(&service, 1).await;
        }
    }

    async fn wait_for_idle(service: &super::DownloaderService, capacity: usize) {
        tokio::time::timeout(std::time::Duration::from_secs(3), async {
            while service.semaphore.available_permits() != capacity {
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        assert_eq!(service.semaphore.available_permits(), capacity);
    }

    #[tokio::test]
    async fn media_file_stream_backpressures_after_the_bounded_chunk_buffer_fills() {
        let temp_dir = tempfile::tempdir().unwrap();
        let media_path = temp_dir.path().join("media.bin");
        let chunk_count = STREAM_BUFFER_CHUNKS + 1;
        tokio::fs::write(&media_path, vec![0; STREAM_CHUNK_SIZE * chunk_count])
            .await
            .unwrap();
        let (sender, mut receiver) = tokio::sync::mpsc::channel(STREAM_BUFFER_CHUNKS);
        let stream = stream_media_file(&media_path, &sender);
        tokio::pin!(stream);

        assert!(tokio::time::timeout(std::time::Duration::from_millis(20), &mut stream)
            .await
            .is_err());
        assert!(matches!(
            receiver.recv().await.unwrap(),
            Ok(DownloadChunk {
                payload: Some(Payload::Data(_))
            })
        ));
        assert_eq!(
            tokio::time::timeout(std::time::Duration::from_secs(1), &mut stream)
                .await
                .unwrap()
                .unwrap(),
            u64::try_from(STREAM_CHUNK_SIZE * chunk_count).unwrap()
        );
    }

    #[tokio::test]
    async fn disconnect_cancels_running_rpc_and_frees_capacity() {
        use proto::downloader::downloader_server::Downloader as _;
        use tokio_stream::StreamExt as _;
        let service = test_service(&stalled_download_script(), 1);
        let mut stream = service.download_media(download_request()).await.unwrap().into_inner();
        assert!(stream.next().await.unwrap().is_ok());
        assert_eq!(service.semaphore.available_permits(), 0);
        assert!(matches!(service.download_media(download_request()).await, Err(status) if status.code() == Code::ResourceExhausted));
        drop(stream);
        wait_for_idle(&service, 1).await;
    }

    #[tokio::test]
    async fn ytdlp_size_limit_skip_returns_a_size_error_and_releases_capacity() {
        use proto::downloader::downloader_server::Downloader as _;
        use tokio_stream::StreamExt as _;

        let service = test_service(
            r#"
            for arg in "$@"; do
                if [ "$arg" = "-o" ]; then
                    exec 1>&2
                    break
                fi
            done
            printf '\r[download] File is larger than max-filesize (2097152 bytes > 1048576 bytes). Aborting.\n'
            "#,
            1,
        );
        for piped in [false, true] {
            let mut request = download_request();
            if piped {
                let mut info: serde_json::Value = serde_json::from_str(&request.get_ref().raw_info_json).unwrap();
                info["protocol"] = "https".into();
                info["vcodec"] = "avc1".into();
                info["acodec"] = "aac".into();
                info["duration"] = 2.into();
                info["filesize_approx"] = 1024.into();
                request.get_mut().raw_info_json = info.to_string();
            }
            let mut stream = service.download_media(request).await.unwrap().into_inner();
            let error = stream.next().await.unwrap().unwrap_err();
            assert_eq!(error.code(), Code::InvalidArgument);
            assert_eq!(error.message(), "File exceeds max file size");
            wait_for_idle(&service, 1).await;
        }
    }

    #[tokio::test]
    async fn failed_attempt_releases_slot_before_retry_and_success() {
        use proto::downloader::downloader_server::Downloader as _;
        use tokio_stream::StreamExt as _;
        let mut service = test_service("exit 1", 1);
        let mut stream = service.download_media(download_request()).await.unwrap().into_inner();
        assert!(stream.next().await.unwrap().is_err());
        wait_for_idle(&service, 1).await;
        service.yt_dlp_cfg = test_service(
            "while [ $# -gt 0 ]; do if [ \"$1\" = --paths ]; then shift; printf synthetic > \"$1/media.mp4\"; break; fi; shift; done",
            1,
        )
        .yt_dlp_cfg;
        let mut stream = service.download_media(download_request()).await.unwrap().into_inner();
        let mut received = Vec::new();
        let mut completed = false;
        while let Some(chunk) = stream.next().await {
            match chunk.unwrap().payload {
                Some(Payload::Data(data)) => {
                    assert!(!completed);
                    received.extend(data);
                }
                Some(Payload::Complete(true)) => completed = true,
                _ => {}
            }
        }
        assert_eq!(received, b"synthetic");
        assert!(completed);
        wait_for_idle(&service, 1).await;
    }

    #[tokio::test]
    async fn concurrent_node_downloads_respect_capacity_and_release_on_drop() {
        use proto::downloader::downloader_server::Downloader as _;
        use tokio_stream::StreamExt as _;
        let service = test_service(&stalled_download_script(), 2);
        let mut first = service.download_media(download_request()).await.unwrap().into_inner();
        let mut second = service.download_media(download_request()).await.unwrap().into_inner();
        assert!(first.next().await.unwrap().is_ok());
        assert!(second.next().await.unwrap().is_ok());
        assert!(matches!(service.download_media(download_request()).await, Err(status) if status.code() == Code::ResourceExhausted));
        drop(first);
        drop(second);
        wait_for_idle(&service, 2).await;
    }

    #[tokio::test]
    async fn download_request_larger_than_four_mib_reaches_admission() {
        use crate::MAX_DOWNLOAD_REQUEST_SIZE;
        use proto::downloader::{downloader_client::DownloaderClient, downloader_server::DownloaderServer};

        let service = test_service("exit 1", 0);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let _server = tokio_util::task::AbortOnDropHandle::new(tokio::spawn(async move {
            tonic::transport::Server::builder()
                .add_service(DownloaderServer::new(service).max_decoding_message_size(MAX_DOWNLOAD_REQUEST_SIZE))
                .serve_with_incoming(tokio_stream::wrappers::TcpListenerStream::new(listener))
                .await
                .unwrap();
        }));
        let channel = tonic::transport::Endpoint::from_shared(format!("http://{address}"))
            .unwrap()
            .connect()
            .await
            .unwrap();
        let mut client = DownloaderClient::new(channel);
        let mut request = download_request();
        request.get_mut().raw_info_json = " ".repeat(5 * 1024 * 1024);
        let error = client.download_media(request).await.unwrap_err();
        assert_eq!(error.code(), Code::ResourceExhausted);
        assert_eq!(error.message(), "Node is at capacity");
    }

    #[tokio::test]
    async fn dropping_tonic_client_stream_cancels_the_remote_task() {
        use proto::downloader::{downloader_client::DownloaderClient, downloader_server::DownloaderServer};
        let service = test_service(&stalled_download_script(), 1);
        let semaphore = service.semaphore.clone();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let _server = tokio_util::task::AbortOnDropHandle::new(tokio::spawn(async move {
            tonic::transport::Server::builder()
                .add_service(DownloaderServer::new(service))
                .serve_with_incoming(tokio_stream::wrappers::TcpListenerStream::new(listener))
                .await
                .unwrap();
        }));
        let channel = tonic::transport::Endpoint::from_shared(format!("http://{address}"))
            .unwrap()
            .connect()
            .await
            .unwrap();
        let mut client = DownloaderClient::new(channel);
        let mut stream = client.download_media(download_request()).await.unwrap().into_inner();
        let Some(Payload::Progress(progress)) = stream.message().await.unwrap().unwrap().payload else {
            panic!("Expected download progress before the first media chunk");
        };
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&progress).unwrap(),
            serde_json::json!({"downloaded_bytes": 1})
        );
        drop(stream);
        tokio::time::timeout(std::time::Duration::from_secs(3), async {
            while semaphore.available_permits() != 1 {
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        assert_eq!(semaphore.available_permits(), 1);
    }

    #[test]
    fn parse_range_rejects_non_positive_values() {
        for (start, count, step) in [(0, 5, 1), (-1, 5, 1), (1, 0, 1), (1, -5, 1), (1, 5, 0), (1, 5, -1)] {
            let err = parse_range(Some(proto::downloader::Range { start, count, step })).unwrap_err();
            assert_eq!(
                err.code(),
                Code::InvalidArgument,
                "expected InvalidArgument for ({start}, {count}, {step})"
            );
        }
    }

    #[test]
    fn parse_range_rejects_inverted_start_count() {
        let err = parse_range(Some(proto::downloader::Range {
            start: 5,
            count: 1,
            step: 1,
        }))
        .unwrap_err();
        assert_eq!(err.code(), Code::InvalidArgument);
    }

    #[test]
    fn parse_range_accepts_valid_input() {
        let range = parse_range(Some(proto::downloader::Range {
            start: 1,
            count: 5,
            step: 2,
        }))
        .unwrap();
        assert_eq!(range.start, 1);
        assert_eq!(range.count, 5);
        assert_eq!(range.step, 2);
    }

    #[test]
    fn parse_range_defaults_when_absent() {
        let range = parse_range(None).unwrap();
        assert_eq!(range, Range::default());
    }

    #[test]
    fn uses_original_duration_without_crop() {
        assert_eq!(resolve_download_duration(Some(125.9), None), Some(125));
    }

    #[test]
    fn uses_explicit_crop_range_duration() {
        assert_eq!(
            resolve_download_duration(
                Some(300.0),
                Some(&Sections {
                    start: Some(60),
                    end: Some(150),
                }),
            ),
            Some(90)
        );
    }

    #[test]
    fn uses_media_duration_for_open_ended_crop() {
        assert_eq!(
            resolve_download_duration(
                Some(300.0),
                Some(&Sections {
                    start: Some(180),
                    end: None,
                }),
            ),
            Some(120)
        );
    }

    #[test]
    fn uses_end_as_duration_for_leading_crop() {
        assert_eq!(
            resolve_download_duration(
                Some(300.0),
                Some(&Sections {
                    start: None,
                    end: Some(75),
                }),
            ),
            Some(75)
        );
    }

    #[test]
    fn rejects_active_livestream_playlist() {
        let playlist = Playlist {
            inner: vec![(
                Media {
                    description: None,
                    description_is_post_text: false,
                    id: "id".into(),
                    display_id: None,
                    webpage_url: Url::parse("https://www.youtube.com/watch?v=test").unwrap(),
                    direct_url: None,
                    title: Some("title".into()),
                    language: None,
                    uploader: None,
                    duration: None,
                    playlist_index: 1,
                    thumbnail: None,
                    thumbnails: vec![],
                    live_status: Some("is_live".into()),
                    is_live: true,
                },
                vec![],
            )],
        };

        let err = reject_active_livestreams(&playlist).unwrap_err();

        assert_eq!(err.code(), Code::InvalidArgument);
        assert_eq!(err.message(), "Livestream downloads are not supported");
    }

    #[test]
    fn allows_non_live_playlist() {
        let playlist = Playlist {
            inner: vec![(
                Media {
                    description: None,
                    description_is_post_text: false,
                    id: "id".into(),
                    display_id: None,
                    webpage_url: Url::parse("https://www.youtube.com/watch?v=test").unwrap(),
                    direct_url: None,
                    title: Some("title".into()),
                    language: None,
                    uploader: None,
                    duration: Some(120.0),
                    playlist_index: 1,
                    thumbnail: None,
                    thumbnails: vec![],
                    live_status: Some("was_live".into()),
                    is_live: false,
                },
                vec![],
            )],
        };

        assert!(reject_active_livestreams(&playlist).is_ok());
    }

    fn playlist_with_two_formats() -> Playlist {
        let format = MediaFormat {
            format_id: "1".into(),
            format_note: None,
            ext: "mp4".into(),
            width: None,
            height: None,
            fps: None,
            vcodec: None,
            acodec: None,
            abr: None,
            aspect_ratio: None,
            filesize_approx: None,
        };
        Playlist {
            inner: vec![(
                Media {
                    description: None,
                    description_is_post_text: false,
                    id: "id".into(),
                    display_id: None,
                    webpage_url: Url::parse("https://media.example.test/test").unwrap(),
                    direct_url: None,
                    title: None,
                    language: None,
                    uploader: None,
                    duration: None,
                    playlist_index: 1,
                    thumbnail: None,
                    thumbnails: vec![],
                    live_status: None,
                    is_live: false,
                },
                vec![
                    (
                        format.clone(),
                        r#"{"id":"id","value":0.22668514563732178,"format_id":"1"}"#.to_owned(),
                    ),
                    (
                        MediaFormat {
                            format_id: "2".into(),
                            ..format
                        },
                        r#"{"id":"id","value":0.22668514563732178,"format_id":"2"}"#.to_owned(),
                    ),
                ],
            )],
        }
    }

    #[test]
    fn oversized_item_keeps_its_index_without_discarding_the_rest_of_the_album() {
        let mut playlist = playlist_with_two_formats();
        let mut large = playlist.inner[0].clone();
        large.0.playlist_index = 7;
        for (format, _) in &mut large.1 {
            format.filesize_approx = Some(1025);
        }
        playlist.inner.push(large);
        let response = map_playlist_response(playlist, 1024).unwrap();
        assert_eq!(response.entries.len(), 1);
        assert_eq!(response.oversized[0].playlist_index, 7);
        assert_eq!(response.oversized[0].max_file_size, 1024);
    }

    #[test]
    fn sends_shared_info_json_once_per_entry() {
        let response = map_playlist_response(playlist_with_two_formats(), 1024).unwrap();

        let entry = &response.entries[0];
        assert_eq!(entry.raw_info_json, r#"{"id":"id","value":0.22668514563732178}"#);
        assert_eq!(entry.formats[0].raw_format_json, r#"{"format_id":"1"}"#);
        assert_eq!(entry.formats[1].raw_format_json, r#"{"format_id":"2"}"#);
    }
}
