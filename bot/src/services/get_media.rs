use std::{
    collections::{HashMap, HashSet},
    convert::Infallible,
    sync::Arc,
};

use downloader_client::outcome::ExecutionOutcome;
use proto::downloader::{self, MediaInfoRequest, MediaInfoResponse};
use reqwest::Client;
use serde::{Deserialize, Serialize};
use tracing::{debug, info, instrument, warn};
use url::Url;
use uuid::Uuid;

use crate::{
    config::YtToolkitConfig,
    database::TxManager,
    entities::{
        download_request_cache::{CachedDownload, DownloadRequestKey, DownloadRequestSource},
        language::Language,
        yt_toolkit::BasicInfo,
        CachedMedia, CachedMediaFormat, DownloadedMedia, Media, MediaFormat, MediaInPlaylist, Playlist, Range, RawMediaWithFormat,
        Sections,
    },
    errors::ErrorKind,
    interactors::Interactor,
    services::{
        downloaded_media,
        node_router::{
            get_media_info, resolve_to_drm_free, GetMediaInfoErrorKind as ClientGetMediaInfoErrorKind, NodeRouter,
            ResolveSourceErrorKind as ClientResolveSourceErrorKind,
        },
        yt_toolkit::{get_video_info, search_video, GetVideoInfoErrorKind, SearchVideoErrorKind},
    },
    utils::UrlCleaner,
    value_objects::{
        video_preferences::{VideoCodec, VideoContainer, VideoPreferences},
        MediaType, SelectedMedia,
    },
};

#[derive(Debug, thiserror::Error)]
pub enum GetInfoErrorKind {
    #[error(transparent)]
    Client(#[from] ClientGetMediaInfoErrorKind),
    #[error(transparent)]
    Url(#[from] url::ParseError),
    #[error("Invalid node response: {0}")]
    InvalidResponse(Box<str>),
}

#[derive(Debug, thiserror::Error)]
pub enum GetMediaByURLErrorKind {
    #[error(transparent)]
    GetInfo(#[from] GetInfoErrorKind),
    #[error(transparent)]
    Database(#[from] ErrorKind<Infallible>),
    #[error("No format fits the size limit of {0} bytes")]
    TooLarge(u64),
    #[error("All download nodes are busy. Try again later.")]
    NodeUnavailable,
    #[error(transparent)]
    Resolve(#[from] ClientResolveSourceErrorKind),
}

#[derive(Clone, Copy)]
pub struct GetMediaByURLInput<'a> {
    pub outcome: &'a ExecutionOutcome,
    pub url: &'a Url,
    pub playlist_range: &'a Range,
    pub domain: Option<&'a str>,
    pub audio_language: &'a Language,
    pub sections: Option<&'a Sections>,
    pub overwrite_cache: bool,
    pub skip_slideshow: bool,
    pub allow_mixed_album: bool,
    pub selected_media: Option<&'a SelectedMedia>,
    pub video_preferences: VideoPreferences,
    pub cache_request: bool,
}

#[derive(Serialize)]
enum RequestMode {
    Media(MediaType),
    Auto { audio_first: bool },
}

impl GetMediaByURLInput<'_> {
    fn request_key(&self, max_file_size: u64, mode: RequestMode) -> Option<DownloadRequestKey> {
        let range = self.playlist_range;
        range.is_single_element().then(|| DownloadRequestKey {
            url: self.url.clone(),
            options: serde_json::json!({
                "mode": mode,
                "range": (range.start, range.count, range.step),
                "crop": self.sections.map(|sections| (sections.start, sections.end)),
                "language": self.audio_language.language,
                "format": self.selected_media.map(|selected| (
                    selected.media_format_id, &selected.source_id, &selected.source_url, &selected.format,
                )),
                "video_preferences": self.video_preferences,
                "max_file_size": max_file_size,
                "skip_slideshow": self.skip_slideshow,
                "allow_mixed_album": self.allow_mixed_album,
            })
            .to_string(),
        })
    }
}

pub type UncachedMedia = (Media, Vec<(MediaFormat, Option<RawMediaWithFormat>)>);

pub struct SkippedMedia {
    pub playlist_index: i16,
    pub webpage_url: Url,
    pub error: GetMediaByURLErrorKind,
}

pub enum GetMediaByURLKind {
    SingleCached {
        file_id: String,
        description: Option<String>,
        source_id: String,
        webpage_url: Url,
    },
    Playlist {
        cached: Vec<MediaInPlaylist>,
        uncached: Vec<UncachedMedia>,
        skipped: Vec<SkippedMedia>,
    },
    Empty,
}

impl GetMediaByURLKind {
    async fn with_request_key(mut self, tx_manager: &dyn TxManager, key: Option<DownloadRequestKey>) -> Self {
        let Some(key) = key else { return self };
        if let Self::Playlist { cached, uncached, skipped } = &mut self {
            if skipped.is_empty() {
                match (cached.as_mut_slice(), uncached.as_mut_slice()) {
                    ([item], []) => {
                        if let Some((source_id, source_url)) = item.source_id.as_deref().zip(item.webpage_url.as_ref()) {
                            downloaded_media::remember_request(
                                tx_manager,
                                CachedDownload {
                                    source: DownloadRequestSource {
                                        key: &key,
                                        source_id,
                                        source_url,
                                    },
                                    file_id: &item.file_id,
                                    media_type: item.media_type,
                                    description: item.description.as_deref(),
                                },
                            )
                            .await;
                        }
                    }
                    ([], [(media, _)]) => media.request_key = Some(key),
                    _ => {}
                }
            }
        }
        self
    }
}

pub struct GetVideoByURL {
    node_router: Arc<NodeRouter>,
    url_cleaner: Arc<UrlCleaner>,
    tx_manager: Arc<Box<dyn TxManager>>,
}

impl GetVideoByURL {
    #[must_use]
    pub const fn new(node_router: Arc<NodeRouter>, url_cleaner: Arc<UrlCleaner>, tx_manager: Arc<Box<dyn TxManager>>) -> Self {
        Self {
            node_router,
            url_cleaner,
            tx_manager,
        }
    }

    pub(crate) async fn auto_request(
        &self,
        input: GetMediaByURLInput<'_>,
        audio_first: bool,
    ) -> (Option<DownloadRequestKey>, Option<(MediaType, GetMediaByURLKind)>) {
        let key = input.request_key(self.node_router.max_file_size(), RequestMode::Auto { audio_first });
        let cached = cached_request(&**self.tx_manager, key.as_ref(), input.overwrite_cache).await;
        (key, cached)
    }

    pub(crate) async fn prepare_auto_result(&self, media: GetMediaByURLKind, key: Option<DownloadRequestKey>) -> GetMediaByURLKind {
        media.with_request_key(&**self.tx_manager, key).await
    }
}

impl Interactor<GetMediaByURLInput<'_>> for &GetVideoByURL {
    type Output = GetMediaByURLKind;
    type Err = GetMediaByURLErrorKind;

    #[instrument(skip_all)]
    async fn execute(self, input: GetMediaByURLInput<'_>) -> Result<Self::Output, Self::Err> {
        get_media_by_url(
            self.node_router.as_ref(),
            self.url_cleaner.as_ref(),
            MediaType::Video,
            &**self.tx_manager,
            input,
        )
        .await
    }
}

pub struct GetAudioByURL {
    node_router: Arc<NodeRouter>,
    url_cleaner: Arc<UrlCleaner>,
    tx_manager: Arc<Box<dyn TxManager>>,
}

impl GetAudioByURL {
    #[must_use]
    pub const fn new(node_router: Arc<NodeRouter>, url_cleaner: Arc<UrlCleaner>, tx_manager: Arc<Box<dyn TxManager>>) -> Self {
        Self {
            node_router,
            url_cleaner,
            tx_manager,
        }
    }
}

impl Interactor<GetMediaByURLInput<'_>> for &GetAudioByURL {
    type Output = GetMediaByURLKind;
    type Err = GetMediaByURLErrorKind;

    #[instrument(skip_all)]
    async fn execute(self, input: GetMediaByURLInput<'_>) -> Result<Self::Output, Self::Err> {
        get_media_by_url(
            self.node_router.as_ref(),
            self.url_cleaner.as_ref(),
            MediaType::Audio,
            &**self.tx_manager,
            input,
        )
        .await
    }
}

pub struct GetPhotoByURL {
    node_router: Arc<NodeRouter>,
    url_cleaner: Arc<UrlCleaner>,
    tx_manager: Arc<Box<dyn TxManager>>,
}

impl GetPhotoByURL {
    #[must_use]
    pub const fn new(node_router: Arc<NodeRouter>, url_cleaner: Arc<UrlCleaner>, tx_manager: Arc<Box<dyn TxManager>>) -> Self {
        Self {
            node_router,
            url_cleaner,
            tx_manager,
        }
    }
}

impl Interactor<GetMediaByURLInput<'_>> for &GetPhotoByURL {
    type Output = GetMediaByURLKind;
    type Err = GetMediaByURLErrorKind;

    #[instrument(skip_all)]
    async fn execute(self, input: GetMediaByURLInput<'_>) -> Result<Self::Output, Self::Err> {
        get_media_by_url(
            self.node_router.as_ref(),
            self.url_cleaner.as_ref(),
            MediaType::Photo,
            &**self.tx_manager,
            input,
        )
        .await
    }
}

pub struct GetShortMediaByURL {
    client: Arc<Client>,
    cfg: Arc<YtToolkitConfig>,
}

impl GetShortMediaByURL {
    #[must_use]
    pub const fn new(client: Arc<Client>, cfg: Arc<YtToolkitConfig>) -> Self {
        Self { client, cfg }
    }
}

pub struct GetShortMediaByURLInput<'a> {
    pub url: &'a Url,
}

impl Interactor<GetShortMediaByURLInput<'_>> for &GetShortMediaByURL {
    type Output = Vec<BasicInfo>;
    type Err = GetVideoInfoErrorKind;

    #[instrument(skip_all)]
    async fn execute(self, GetShortMediaByURLInput { url }: GetShortMediaByURLInput<'_>) -> Result<Self::Output, Self::Err> {
        debug!("Getting media");
        let res = get_video_info(&self.client, &self.cfg.url, url.as_str()).await?;
        info!("Got media");
        Ok(res)
    }
}

pub struct SearchMediaInfo {
    client: Arc<Client>,
    cfg: Arc<YtToolkitConfig>,
}

impl SearchMediaInfo {
    #[must_use]
    pub const fn new(client: Arc<Client>, cfg: Arc<YtToolkitConfig>) -> Self {
        Self { client, cfg }
    }
}

pub struct SearchMediaInfoInput<'a> {
    pub text: &'a str,
}

impl Interactor<SearchMediaInfoInput<'_>> for &SearchMediaInfo {
    type Output = Vec<BasicInfo>;
    type Err = SearchVideoErrorKind;

    #[instrument(skip_all)]
    async fn execute(self, SearchMediaInfoInput { text }: SearchMediaInfoInput<'_>) -> Result<Self::Output, Self::Err> {
        debug!("Searching media");
        let res = search_video(&self.client, &self.cfg.url, text).await?;
        info!("Got media");
        Ok(res)
    }
}

async fn get_media_by_url(
    router: &NodeRouter,
    url_cleaner: &UrlCleaner,
    media_type: MediaType,
    tx_manager: &dyn TxManager,
    input: GetMediaByURLInput<'_>,
) -> Result<GetMediaByURLKind, GetMediaByURLErrorKind> {
    let max_file_size = router.max_file_size();
    let request_key = if input.cache_request {
        input.request_key(max_file_size, RequestMode::Media(media_type))
    } else {
        None
    };
    if let Some((_, cached)) = cached_request(tx_manager, request_key.as_ref(), input.overwrite_cache).await {
        return Ok(cached);
    }

    let GetMediaByURLInput {
        outcome,
        url,
        playlist_range,
        domain,
        audio_language,
        sections,
        overwrite_cache,
        skip_slideshow,
        allow_mixed_album,
        selected_media,
        video_preferences,
        ..
    } = input;
    let reader = tx_manager.downloaded_media_reader();
    let (start, end) = sections.map_or((None, None), |sections| (sections.start, sections.end));
    if let Some(selected) = selected_media {
        let mut media = Media {
            id: selected.source_id.clone(),
            scoped_cache_id: None,
            request_key: None,
            display_id: None,
            description: selected.description.clone(),
            webpage_url: selected.source_url.clone(),
            direct_url: None,
            title: selected.title.clone(),
            language: audio_language.language.clone(),
            uploader: selected.uploader.clone(),
            duration: None,
            playlist_index: 1,
            thumbnail: None,
            thumbnails: vec![],
        };
        media.clean_webpage_url(url_cleaner);
        media.scope_cache_id(url, max_file_size);
        if !overwrite_cache {
            if let Some(DownloadedMedia { file_id, description, .. }) = reader
                .get(
                    media.cache_id(),
                    media.webpage_url.host_str(),
                    audio_language.language.as_deref(),
                    media_type,
                    start,
                    end,
                    Some(selected.media_format_id),
                )
                .await?
            {
                return Ok(GetMediaByURLKind::Playlist {
                    skipped: vec![],
                    cached: vec![MediaInPlaylist {
                        source_id: Some(media.id),
                        media_type,
                        file_id,
                        description: description.or(media.description),
                        playlist_index: media.playlist_index,
                        webpage_url: Some(media.webpage_url),
                    }],
                    uncached: vec![],
                }
                .with_request_key(tx_manager, request_key)
                .await);
            }
        }
        let mut format = MediaFormat::from(&selected.format);
        format.id = Some(selected.media_format_id);
        return Ok(GetMediaByURLKind::Playlist {
            skipped: vec![],
            cached: vec![],
            uncached: vec![(media, vec![(format, None)])],
        }
        .with_request_key(tx_manager, request_key)
        .await);
    }

    let media_type_str = media_type.as_str();
    let prefer_video = !video_preferences.is_empty();
    let video_preferences = (media_type == MediaType::Video && prefer_video).then(|| downloader::VideoPreferences {
        max_height: video_preferences.max_height,
        codec: video_preferences.codec.map(|codec| match codec {
            VideoCodec::H264 => downloader::VideoCodec::H264.into(),
            VideoCodec::Vp9 => downloader::VideoCodec::Vp9.into(),
            VideoCodec::Av1 => downloader::VideoCodec::Av1.into(),
            VideoCodec::Hevc => downloader::VideoCodec::Hevc.into(),
        }),
        container: video_preferences.container.map(|container| match container {
            VideoContainer::Mp4 => downloader::VideoContainer::Mp4.into(),
            VideoContainer::Webm => downloader::VideoContainer::Webm.into(),
            VideoContainer::Mov => downloader::VideoContainer::Mov.into(),
            VideoContainer::Mkv => downloader::VideoContainer::Mkv.into(),
        }),
    });
    // A photo post is an album by default: with no explicit `items=`, request every image up to the
    // playlist cap (the single-element default would otherwise return only the first photo).
    let request_range = if matches!(media_type, MediaType::Photo) && playlist_range.is_default() {
        Range::all()
    } else {
        *playlist_range
    };

    // DRM music links (Spotify, Apple Music, ...) aren't downloadable; resolve them to DRM-free
    // sources first, then run the normal pipeline against those URLs. Non-DRM links are unchanged.
    // An album/playlist resolves to several URLs; the `items` range selects among them, like it
    // selects entries of a regular playlist on the node.
    let resolved_urls = if matches!(media_type, MediaType::Audio) {
        resolve_to_drm_free(router, outcome, url)
            .await?
            .map(|urls| select_by_range(urls, *playlist_range))
    } else {
        None
    };
    if let Some([]) = resolved_urls.as_deref() {
        warn!("Empty playlist");
        return Ok(GetMediaByURLKind::Empty);
    }
    let request_url = url;
    let single_resolved = resolved_urls.as_ref().and_then(|urls| match urls.as_slice() {
        [(_, url)] => Some(url),
        _ => None,
    });
    let url = single_resolved.unwrap_or(url);
    let domain = single_resolved.map_or(domain, |url: &Url| url.domain());
    let is_single_media = playlist_range.is_single_element();

    debug!("Getting media");

    let map_get_info_err = |err| match GetInfoErrorKind::from(err) {
        GetInfoErrorKind::Client(ClientGetMediaInfoErrorKind::NodeUnavailable) => GetMediaByURLErrorKind::NodeUnavailable,
        err => GetMediaByURLErrorKind::GetInfo(err),
    };
    let mut skipped = vec![];
    let mut response = match resolved_urls.as_deref() {
        // Several resolved tracks: each URL is a single video, so fetch them one by one (the range
        // was already applied to the URL list) and merge into one playlist-shaped response.
        Some(urls @ [_, _, ..]) => {
            let mut entries = vec![];
            for (position, url) in urls {
                let response = get_media_info(
                    router,
                    outcome,
                    url.domain(),
                    MediaInfoRequest {
                        url: url.as_str().to_owned(),
                        audio_language: audio_language.language.clone().unwrap_or_default(),
                        playlist_range: Some(Range::default().into()),
                        media_type: media_type_str.to_owned(),
                        max_file_size: router.max_file_size(),
                        video_preferences: None,
                        skip_slideshow: true,
                        allow_mixed_album: false,
                        post_video_id: None,
                    },
                )
                .await;
                let response = match response {
                    Ok(response) if !response.entries.is_empty() => response,
                    result => {
                        let error = match result {
                            Err(err) => map_get_info_err(err),
                            Ok(_) => GetInfoErrorKind::InvalidResponse("Empty track".into()).into(),
                        };
                        skipped.push(SkippedMedia {
                            playlist_index: *position,
                            webpage_url: url.clone(),
                            error,
                        });
                        continue;
                    }
                };
                entries.extend(response.entries.into_iter().map(|mut entry| {
                    entry.playlist_index = i32::from(*position);
                    entry
                }));
            }
            MediaInfoResponse {
                entries,
                ..Default::default()
            }
        }
        _ => get_media_info(
            router,
            outcome,
            domain,
            MediaInfoRequest {
                url: url.as_str().to_owned(),
                audio_language: audio_language.language.clone().unwrap_or_default(),
                playlist_range: Some(request_range.into()),
                media_type: media_type_str.to_owned(),
                max_file_size: router.max_file_size(),
                video_preferences,
                skip_slideshow: skip_slideshow || single_resolved.is_some(),
                allow_mixed_album: allow_mixed_album && media_type != MediaType::Audio,
                post_video_id: None,
            },
        )
        .await
        .map_err(map_get_info_err)?,
    };
    for item in response.oversized.drain(..) {
        skipped.push(SkippedMedia {
            playlist_index: i16::try_from(item.playlist_index)
                .map_err(|_| GetInfoErrorKind::InvalidResponse("Invalid playlist_index".into()))?,
            webpage_url: Url::parse(&item.webpage_url).map_err(GetInfoErrorKind::from)?,
            error: GetMediaByURLErrorKind::TooLarge(item.max_file_size),
        });
    }
    let playlist = playlist_from_response(response)?;
    let playlist_len = playlist.inner.len();

    let mut cached = vec![];
    let mut uncached = vec![];
    for (mut media, mut formats) in playlist.inner {
        let actual_media_type = if allow_mixed_album {
            if media.photo_url(&formats).is_some() {
                MediaType::Photo
            } else {
                MediaType::Video
            }
        } else {
            media_type
        };
        let use_preferences = actual_media_type == MediaType::Video && prefer_video;
        if use_preferences {
            let catalog_url = if is_single_media {
                url.clone()
            } else {
                url_cleaner.clean(&media.webpage_url).unwrap_or_else(|| media.webpage_url.clone())
            };
            register_video_formats(
                tx_manager,
                &media,
                &catalog_url,
                audio_language,
                router.max_file_size(),
                &mut formats,
            )
            .await?;
        }
        media.clean_webpage_url(url_cleaner);
        media.scope_cache_id(request_url, max_file_size);
        let domain = media.webpage_url.host_str();
        let media_format_id = formats.first().and_then(|(format, _)| format.id);
        if !overwrite_cache && (!use_preferences || media_format_id.is_some()) {
            if let Some(DownloadedMedia { file_id, description, .. }) = reader
                .get(
                    media.cache_id(),
                    domain,
                    if actual_media_type == MediaType::Photo {
                        None
                    } else {
                        audio_language.language.as_deref()
                    },
                    actual_media_type,
                    start,
                    end,
                    media_format_id,
                )
                .await?
            {
                cached.push(MediaInPlaylist {
                    source_id: Some(media.id),
                    media_type: actual_media_type,
                    file_id,
                    description: description.or(media.description),
                    playlist_index: media.playlist_index,
                    webpage_url: Some(media.webpage_url.clone()),
                });
                continue;
            }
        }
        uncached.push((media, formats.into_iter().map(|(format, raw)| (format, Some(raw))).collect()));
    }

    if playlist_len == 0 && skipped.is_empty() {
        warn!("Empty playlist");
        return Ok(GetMediaByURLKind::Empty);
    }

    info!(playlist_len, cached_len = cached.len(), unchached_len = uncached.len(), "Got media");
    Ok(GetMediaByURLKind::Playlist { cached, uncached, skipped }
        .with_request_key(tx_manager, request_key)
        .await)
}

async fn cached_request(
    tx_manager: &dyn TxManager,
    key: Option<&DownloadRequestKey>,
    overwrite: bool,
) -> Option<(MediaType, GetMediaByURLKind)> {
    let key = key?;
    if overwrite {
        downloaded_media::forget_request(tx_manager, key).await;
        return None;
    }
    let cached = match tx_manager.downloaded_media_reader().get_request(key).await {
        Ok(cached) => cached?,
        Err(err) => {
            warn!(%err, "Check download request cache error");
            return None;
        }
    };
    info!("Got cached request");
    Some((
        cached.media_type,
        GetMediaByURLKind::SingleCached {
            file_id: cached.file_id,
            description: cached.description,
            source_id: cached.source_id,
            webpage_url: Url::parse(&cached.source_url).ok()?,
        },
    ))
}

#[derive(Deserialize)]
struct VideoFormatMetadata {
    fps: Option<f64>,
    vcodec: Option<String>,
    acodec: Option<String>,
    abr: Option<f64>,
}

async fn register_video_formats(
    tx_manager: &dyn TxManager,
    media: &Media,
    catalog_url: &Url,
    audio_language: &Language,
    max_file_size: u64,
    formats: &mut [(MediaFormat, RawMediaWithFormat)],
) -> Result<(), GetMediaByURLErrorKind> {
    let mut ids = HashSet::new();
    let candidates: Vec<_> = formats
        .iter_mut()
        .filter_map(|(format, raw)| {
            if format.format_id.is_empty()
                || format.ext.is_empty()
                || !matches!((format.width, format.height), (Some(width), Some(height)) if width > 0 && height > 0)
                || !ids.insert(format.format_id.clone())
            {
                return None;
            }
            let metadata: VideoFormatMetadata = serde_json::from_str(raw).ok()?;
            if metadata.vcodec.as_deref().is_none_or(|codec| codec == "none") {
                return None;
            }
            format.fps = metadata.fps.filter(|fps| fps.is_finite() && *fps > 0.0);
            format.vcodec = metadata.vcodec;
            format.acodec = metadata.acodec;
            format.abr = metadata.abr.filter(|abr| abr.is_finite() && *abr > 0.0);
            Some(CachedMediaFormat {
                id: 0,
                media_type: MediaType::Video,
                format: format.clone(),
            })
        })
        .collect();
    if candidates.is_empty() {
        return Ok(());
    }

    let tx = tx_manager.begin().await.map_err(ErrorKind::from)?;
    let registered = tx
        .media_repo()
        .upsert_formats(CachedMedia {
            id: Uuid::now_v7(),
            url: catalog_url.to_string(),
            source_id: media.id.clone(),
            source_url: media.webpage_url.to_string(),
            audio_language: audio_language.language.clone().unwrap_or_default(),
            max_file_size: i64::try_from(max_file_size).unwrap_or(i64::MAX),
            title: media.title.clone(),
            description: media.description.clone(),
            uploader: media.uploader.clone(),
            formats: candidates,
        })
        .await;
    let registered = match registered {
        Ok(media) => media,
        Err(err) => {
            let _ = tx.rollback().await;
            return Err(err.into());
        }
    };
    tx.commit().await.map_err(ErrorKind::from)?;

    let ids: HashMap<_, _> = registered.formats.into_iter().map(|entry| (entry.format, entry.id)).collect();
    for (format, _) in formats {
        format.id = ids.get(format).copied();
    }
    Ok(())
}

/// Applies the `items` range (1-based `start:count:step`) to the resolved URL list, mirroring how
/// the node applies it to a regular playlist's entries.
fn select_by_range(urls: Vec<Url>, range: Range) -> Vec<(i16, Url)> {
    urls.into_iter()
        .enumerate()
        .filter_map(|(index, url)| {
            let position = i16::try_from(index + 1).ok()?;
            (position >= range.start && position <= range.count && (position - range.start) % range.step == 0).then_some((position, url))
        })
        .collect()
}

#[allow(clippy::result_large_err)]
fn playlist_from_response(response: MediaInfoResponse) -> Result<Playlist, GetInfoErrorKind> {
    let inner = response
        .entries
        .into_iter()
        .map(|entry| {
            let direct_url = entry.direct_url.as_deref().map(Url::parse).transpose()?;
            let webpage_url = Url::parse(&entry.webpage_url)?;
            let media = Media {
                id: entry.id,
                scoped_cache_id: None,
                request_key: None,
                display_id: entry.display_id,
                description: entry.description,
                webpage_url,
                direct_url,
                title: entry.title,
                language: entry.audio_language,
                uploader: entry.uploader,
                duration: entry.duration,
                playlist_index: i16::try_from(entry.playlist_index)
                    .map_err(|_| GetInfoErrorKind::InvalidResponse("Invalid playlist_index".into()))?,
                thumbnail: None,
                thumbnails: vec![],
            };
            let formats = entry
                .formats
                .into_iter()
                .map(|format| {
                    let raw = merge_info_json(&entry.raw_info_json, &format.raw_format_json)
                        .map_err(|err| GetInfoErrorKind::InvalidResponse(format!("Invalid info JSON: {err}").into()))?;
                    Ok((format.into(), raw))
                })
                .collect::<Result<_, GetInfoErrorKind>>()?;
            Ok::<_, GetInfoErrorKind>((media, formats))
        })
        .collect::<Result<_, _>>()?;

    Ok(Playlist { inner })
}

// `GetMediaInfo` sends the keys every format shares once per entry; `DownloadMedia` needs the full info JSON.
fn merge_info_json(shared: &str, format: &str) -> Result<String, serde_json::Error> {
    let mut merged: serde_json::Map<String, serde_json::Value> = serde_json::from_str(shared)?;
    merged.extend(serde_json::from_str::<serde_json::Map<String, serde_json::Value>>(format)?);

    Ok(serde_json::Value::Object(merged).to_string())
}

#[cfg(test)]
mod tests {
    use proto::downloader::{MediaEntry, MediaFormatEntry, MediaInfoResponse};

    use super::playlist_from_response;

    #[test]
    fn merges_shared_info_json_into_each_format() {
        let format = MediaFormatEntry {
            format_id: "1".to_owned(),
            raw_format_json: r#"{"format_id":"1"}"#.to_owned(),
            ..Default::default()
        };
        let response = MediaInfoResponse {
            entries: vec![MediaEntry {
                id: "id".to_owned(),
                webpage_url: "https://media.example.test/test".to_owned(),
                playlist_index: 1,
                formats: vec![format],
                raw_info_json: r#"{"id":"id","value":0.22668514563732178}"#.to_owned(),
                ..Default::default()
            }],
            ..Default::default()
        };

        let playlist = playlist_from_response(response).unwrap();

        assert_eq!(
            playlist.inner[0].1[0].1,
            r#"{"format_id":"1","id":"id","value":0.22668514563732178}"#
        );
    }

    #[test]
    fn rejects_missing_shared_info_json() {
        let format = MediaFormatEntry {
            format_id: "1".to_owned(),
            raw_format_json: serde_json::json!({"format_id": "1"}).to_string(),
            ..Default::default()
        };
        let response = MediaInfoResponse {
            entries: vec![MediaEntry {
                id: "id".to_owned(),
                webpage_url: "https://media.example.test/test".to_owned(),
                playlist_index: 1,
                formats: vec![format],
                ..Default::default()
            }],
            ..Default::default()
        };

        assert!(matches!(
            playlist_from_response(response),
            Err(super::GetInfoErrorKind::InvalidResponse(_))
        ));
    }
}
