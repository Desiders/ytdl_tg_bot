use std::{convert::Infallible, sync::Arc};

use proto::{
    downloader::{MediaInfoRequest, MediaInfoResponse},
    FORMAT_UNAVAILABLE,
};
use reqwest::Client;
use tonic::Code;
use tracing::{debug, info, instrument, warn};
use url::Url;

use crate::{
    config::YtToolkitConfig,
    database::TxManager,
    entities::{
        language::Language, yt_toolkit::BasicInfo, DownloadedMedia, Media, MediaFormat, MediaInPlaylist, Playlist, Range,
        RawMediaWithFormat, Sections,
    },
    errors::ErrorKind,
    interactors::Interactor,
    services::{
        node_router::{
            get_media_info, resolve_to_drm_free, GetMediaInfoErrorKind as ClientGetMediaInfoErrorKind, NodeRouter,
            ResolveSourceErrorKind as ClientResolveSourceErrorKind,
        },
        yt_toolkit::{get_video_info, search_video, GetVideoInfoErrorKind, SearchVideoErrorKind},
    },
    utils::UrlCleaner,
    value_objects::{MediaType, SelectedFormat},
};

#[derive(Debug, thiserror::Error)]
pub enum GetInfoErrorKind {
    #[error("Selected format is unavailable")]
    FormatUnavailable,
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
    #[error("All download nodes are busy. Try again later.")]
    NodeUnavailable,
    #[error(transparent)]
    Resolve(#[from] ClientResolveSourceErrorKind),
}

pub struct GetMediaByURLInput<'a> {
    pub url: &'a Url,
    pub playlist_range: &'a Range,
    pub cache_search: &'a str,
    pub domain: Option<&'a str>,
    pub audio_language: &'a Language,
    pub sections: Option<&'a Sections>,
    pub overwrite_cache: bool,
    pub selected_format: Option<&'a SelectedFormat>,
}

pub enum GetMediaByURLKind {
    SingleCached(String, Option<String>),
    Playlist {
        cached: Vec<MediaInPlaylist>,
        uncached: Vec<(Media, Vec<(MediaFormat, RawMediaWithFormat)>)>,
    },
    Empty,
}

impl GetMediaByURLKind {
    pub fn description(&self) -> Option<String> {
        let description = match self {
            Self::SingleCached(_, description) => description.as_deref(),
            Self::Playlist { cached, uncached } if cached.len() + uncached.len() == 1 => cached
                .first()
                .and_then(|media| media.description.as_deref())
                .or_else(|| uncached.first().and_then(|(media, _)| media.description.as_deref())),
            Self::Playlist { .. } | Self::Empty => None,
        };
        description.filter(|text| !text.trim().is_empty()).map(ToOwned::to_owned)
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
}

impl Interactor<GetMediaByURLInput<'_>> for &GetVideoByURL {
    type Output = GetMediaByURLKind;
    type Err = GetMediaByURLErrorKind;

    #[instrument(skip_all)]
    async fn execute(
        self,
        GetMediaByURLInput {
            url,
            playlist_range,
            cache_search,
            domain,
            audio_language,
            sections,
            overwrite_cache,
            selected_format,
        }: GetMediaByURLInput<'_>,
    ) -> Result<Self::Output, Self::Err> {
        get_media_by_url(
            self.node_router.as_ref(),
            self.url_cleaner.as_ref(),
            url,
            playlist_range,
            cache_search,
            domain,
            audio_language,
            sections,
            overwrite_cache,
            MediaType::Video,
            "video",
            &**self.tx_manager,
            selected_format,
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
    async fn execute(
        self,
        GetMediaByURLInput {
            url,
            playlist_range,
            cache_search,
            domain,
            audio_language,
            sections,
            overwrite_cache,
            selected_format,
        }: GetMediaByURLInput<'_>,
    ) -> Result<Self::Output, Self::Err> {
        get_media_by_url(
            self.node_router.as_ref(),
            self.url_cleaner.as_ref(),
            url,
            playlist_range,
            cache_search,
            domain,
            audio_language,
            sections,
            overwrite_cache,
            MediaType::Audio,
            "audio",
            &**self.tx_manager,
            selected_format,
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
    async fn execute(
        self,
        GetMediaByURLInput {
            url,
            playlist_range,
            cache_search,
            domain,
            audio_language,
            sections,
            overwrite_cache,
            selected_format,
        }: GetMediaByURLInput<'_>,
    ) -> Result<Self::Output, Self::Err> {
        get_media_by_url(
            self.node_router.as_ref(),
            self.url_cleaner.as_ref(),
            url,
            playlist_range,
            cache_search,
            domain,
            audio_language,
            sections,
            overwrite_cache,
            MediaType::Photo,
            "photo",
            &**self.tx_manager,
            selected_format,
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

#[allow(clippy::too_many_arguments)]
async fn get_media_by_url(
    router: &NodeRouter,
    url_cleaner: &UrlCleaner,
    url: &Url,
    playlist_range: &Range,
    cache_search: &str,
    domain: Option<&str>,
    audio_language: &Language,
    sections: Option<&Sections>,
    overwrite_cache: bool,
    media_type: MediaType,
    media_type_str: &str,
    tx_manager: &dyn TxManager,
    selected_format: Option<&SelectedFormat>,
) -> Result<GetMediaByURLKind, GetMediaByURLErrorKind> {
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
    let resolved_urls = if matches!(media_type, MediaType::Audio) && selected_format.is_none() {
        resolve_to_drm_free(router, url)
            .await?
            .map(|urls| select_by_range(urls, *playlist_range))
    } else {
        None
    };
    if let Some([]) = resolved_urls.as_deref() {
        warn!("Empty playlist");
        return Ok(GetMediaByURLKind::Empty);
    }
    let single_resolved = resolved_urls.as_ref().and_then(|urls| match urls.as_slice() {
        [url] => Some(url),
        _ => None,
    });
    let url = single_resolved.unwrap_or(url);
    let domain = single_resolved.map_or(domain, |url: &Url| url.domain());
    let cache_search = single_resolved.map_or(cache_search, Url::as_str);

    let format_key = selected_format.map_or_else(String::new, SelectedFormat::cache_key);
    let reader = tx_manager.downloaded_media_reader();
    let is_single_media = playlist_range.is_single_element();
    let (start, end) = if let Some(sections) = sections {
        (sections.start, sections.end)
    } else {
        let val = Sections::default();
        (val.start, val.end)
    };

    // A selected format is looked up only after the downloader confirms the media ID.
    if is_single_media && !overwrite_cache && selected_format.is_none() {
        if let Some(media) = reader
            .get(
                cache_search,
                domain,
                audio_language.language.as_deref(),
                media_type,
                start,
                end,
                &format_key,
            )
            .await?
        {
            info!("Got cached media");
            return Ok(GetMediaByURLKind::SingleCached(media.file_id, media.description));
        }
    }

    debug!("Getting media");

    let map_get_info_err = |err| match GetInfoErrorKind::from(err) {
        GetInfoErrorKind::Client(ClientGetMediaInfoErrorKind::NodeUnavailable) => GetMediaByURLErrorKind::NodeUnavailable,
        GetInfoErrorKind::Client(ClientGetMediaInfoErrorKind::Rpc(status))
            if status.code() == Code::NotFound && status.message() == FORMAT_UNAVAILABLE =>
        {
            GetMediaByURLErrorKind::GetInfo(GetInfoErrorKind::FormatUnavailable)
        }
        err => GetMediaByURLErrorKind::GetInfo(err),
    };
    let response = match resolved_urls.as_deref() {
        // Several resolved tracks: each URL is a single video, so fetch them one by one (the range
        // was already applied to the URL list) and merge into one playlist-shaped response.
        Some(urls @ [_, _, ..]) => {
            let mut entries = vec![];
            for (index, url) in urls.iter().enumerate() {
                let response = get_media_info(
                    router,
                    url.domain(),
                    MediaInfoRequest {
                        url: url.as_str().to_owned(),
                        audio_language: audio_language.language.clone().unwrap_or_default(),
                        playlist_range: Some(Range::default().into()),
                        media_type: media_type_str.to_owned(),
                        max_file_size: router.max_file_size(),
                        ..Default::default()
                    },
                )
                .await
                .map_err(map_get_info_err)?;
                entries.extend(response.entries.into_iter().map(|mut entry| {
                    entry.playlist_index = i32::try_from(index).unwrap_or_default() + 1;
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
            domain,
            MediaInfoRequest {
                url: url.as_str().to_owned(),
                audio_language: audio_language.language.clone().unwrap_or_default(),
                playlist_range: Some(request_range.into()),
                media_type: media_type_str.to_owned(),
                max_file_size: router.max_file_size(),
                format_id: selected_format.map(|format| format.format_id.clone()),
                ..Default::default()
            },
        )
        .await
        .map_err(map_get_info_err)?,
    };
    let playlist = playlist_from_response(response, media_type_str, selected_format)?;
    let playlist_len = playlist.inner.len();

    let mut cached = vec![];
    let mut uncached = vec![];
    for (mut media, formats) in playlist.inner {
        media.clean_webpage_url(url_cleaner);
        let domain = media.webpage_url.host_str();
        if !overwrite_cache {
            if let Some(DownloadedMedia { file_id, description, .. }) = reader
                .get(
                    &media.id,
                    domain,
                    audio_language.language.as_deref(),
                    media_type,
                    start,
                    end,
                    &format_key,
                )
                .await?
            {
                cached.push(MediaInPlaylist {
                    file_id,
                    description: description.or(media.description),
                    playlist_index: media.playlist_index,
                    webpage_url: Some(media.webpage_url.clone()),
                });
                continue;
            }
        }
        uncached.push((media, formats));
    }

    if playlist_len == 0 {
        warn!("Empty playlist");
        return Ok(GetMediaByURLKind::Empty);
    }

    info!(playlist_len, cached_len = cached.len(), unchached_len = uncached.len(), "Got media");
    Ok(GetMediaByURLKind::Playlist { cached, uncached })
}

/// Applies the `items` range (1-based `start:count:step`) to the resolved URL list, mirroring how
/// the node applies it to a regular playlist's entries.
fn select_by_range(urls: Vec<Url>, range: Range) -> Vec<Url> {
    urls.into_iter()
        .enumerate()
        .filter(|(index, _)| {
            let Ok(position) = i16::try_from(*index + 1) else {
                return false;
            };
            position >= range.start && position <= range.count && (position - range.start) % range.step == 0
        })
        .map(|(_, url)| url)
        .collect()
}

#[allow(clippy::result_large_err)]
fn playlist_from_response(
    response: MediaInfoResponse,
    media_type: &str,
    selected_format: Option<&SelectedFormat>,
) -> Result<Playlist, GetInfoErrorKind> {
    if selected_format.is_some() {
        if !response.format_selection_supported {
            return Err(GetInfoErrorKind::InvalidResponse("Format selection is unsupported".into()));
        }
        if !matches!(response.entries.as_slice(), [entry] if entry.formats.len() == 1) {
            return Err(GetInfoErrorKind::FormatUnavailable);
        }
    }

    let inner = response
        .entries
        .into_iter()
        .map(|entry| {
            let direct_url = entry.direct_url.as_deref().map(Url::parse).transpose()?;
            let media = Media {
                id: entry.id,
                display_id: entry.display_id,
                description: entry.description,
                webpage_url: Url::parse(&entry.webpage_url)?,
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
                .map(|mut format| {
                    // An older downloader sends the full info JSON per format and no shared keys.
                    let raw = if entry.raw_info_json.is_empty() {
                        std::mem::take(&mut format.raw_info_json)
                    } else {
                        merge_info_json(&entry.raw_info_json, &format.raw_format_json)
                            .map_err(|err| GetInfoErrorKind::InvalidResponse(format!("Invalid info JSON: {err}").into()))?
                    };

                    let same_type = format.media_type == media_type;
                    let media_format = format.into();
                    if selected_format.is_some_and(|selected| raw.is_empty() || !same_type || !selected.matches_source(&media_format)) {
                        return Err(GetInfoErrorKind::FormatUnavailable);
                    }
                    Ok((media_format, raw))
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

    use super::{playlist_from_response, GetInfoErrorKind};
    use crate::value_objects::{MediaType, SelectedFormat};

    fn format_response(format: MediaFormatEntry) -> MediaInfoResponse {
        MediaInfoResponse {
            entries: vec![MediaEntry {
                id: "synthetic".into(),
                webpage_url: "https://source.example.test/media".into(),
                playlist_index: 1,
                formats: vec![format],
                ..Default::default()
            }],
            format_selection_supported: true,
            ..Default::default()
        }
    }

    #[test]
    fn exact_video_rejects_unsupported_nodes_and_altered_formats() {
        let format = MediaFormatEntry {
            format_id: "video1+audio1".into(),
            ext: "mp4".into(),
            width: Some(1276),
            height: Some(718),
            fps: Some(59.94),
            vcodec: Some("avc1".into()),
            acodec: Some("aac".into()),
            media_type: "video".into(),
            raw_info_json: serde_json::json!({"format_id": "video1+audio1"}).to_string(),
            ..Default::default()
        };
        let selected = SelectedFormat::new(&format.clone().into(), MediaType::Video).unwrap();
        let response = format_response(format.clone());
        assert!(playlist_from_response(response.clone(), "video", Some(&selected)).is_ok());
        assert!(playlist_from_response(
            MediaInfoResponse {
                format_selection_supported: false,
                ..response
            },
            "video",
            Some(&selected),
        )
        .is_err());

        for changed in [
            MediaFormatEntry {
                width: Some(640),
                height: Some(360),
                ..format.clone()
            },
            MediaFormatEntry {
                fps: Some(30.0),
                ..format.clone()
            },
            MediaFormatEntry {
                format_id: "video2+audio2".into(),
                ..format.clone()
            },
            MediaFormatEntry {
                ext: "webm".into(),
                ..format.clone()
            },
            MediaFormatEntry {
                vcodec: Some("vp9".into()),
                ..format.clone()
            },
            MediaFormatEntry {
                acodec: Some("opus".into()),
                ..format.clone()
            },
        ] {
            assert!(matches!(
                playlist_from_response(format_response(changed), "video", Some(&selected)),
                Err(GetInfoErrorKind::FormatUnavailable),
            ));
        }
    }

    #[test]
    fn exact_audio_compares_bitrate_and_separates_cache_keys() {
        let format = MediaFormatEntry {
            format_id: "audio1".into(),
            ext: "webm".into(),
            acodec: Some("opus".into()),
            abr: Some(80.0),
            media_type: "audio".into(),
            raw_info_json: serde_json::json!({"format_id": "audio1"}).to_string(),
            ..Default::default()
        };
        let selected = SelectedFormat::new(&format.clone().into(), MediaType::Audio).unwrap();
        let response = format_response(format.clone());
        assert!(playlist_from_response(response.clone(), "audio", Some(&selected)).is_ok());
        assert!(matches!(
            playlist_from_response(response, "video", Some(&selected)),
            Err(GetInfoErrorKind::FormatUnavailable),
        ));

        let changed = MediaFormatEntry {
            abr: Some(160.0),
            ..format
        };
        let other = SelectedFormat::new(&changed.clone().into(), MediaType::Audio).unwrap();
        assert_ne!(selected.cache_key(), other.cache_key());
        assert!(matches!(
            playlist_from_response(format_response(changed), "audio", Some(&selected)),
            Err(GetInfoErrorKind::FormatUnavailable),
        ));
    }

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

        let playlist = playlist_from_response(response, "video", None).unwrap();

        assert_eq!(
            playlist.inner[0].1[0].1,
            r#"{"format_id":"1","id":"id","value":0.22668514563732178}"#
        );
    }

    #[test]
    fn keeps_full_info_json_from_older_downloader() {
        let format = MediaFormatEntry {
            format_id: "1".to_owned(),
            raw_info_json: r#"{"id":"id", "format_id":"1"}"#.to_owned(),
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

        let playlist = playlist_from_response(response, "video", None).unwrap();

        assert_eq!(playlist.inner[0].1[0].1, r#"{"id":"id", "format_id":"1"}"#);
    }
}
