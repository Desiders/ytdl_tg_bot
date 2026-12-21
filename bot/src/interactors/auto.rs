use std::{str::FromStr as _, sync::Arc};

use downloader_client::outcome::ExecutionOutcome;
use proto::SLIDESHOW_FORMAT_PREFIX;
use telers::errors::HandlerError;
use tokio::sync::watch;
use tracing::{debug, error, instrument, warn};
use url::Url;

use crate::{
    config::{AudioFirstConfig, Config},
    entities::{language::Language, ChatConfig, MediaInPlaylist, MediaOptions, Params, Range, Sections},
    interactors::{photo, post, Interactor},
    services::{
        download::media,
        downloaded_media,
        get_media::{
            self, GetInfoErrorKind, GetMediaByURLErrorKind,
            GetMediaByURLKind::{self, Empty, Playlist, SingleCached},
            UncachedMedia,
        },
        messenger::{EditTarget, MessengerPort, SentMessage, UploadTarget},
        node_router::GetMediaInfoErrorKind as ClientGetMediaInfoErrorKind,
        send_media,
    },
    utils::ErrorFormatter,
    value_objects::{video_preferences::VideoPreferences, MediaType},
};

pub enum AutoResult {
    Handled,
    NoMedia,
}

async fn apply_caption(
    display: &post::Display<impl MessengerPort>,
    outcome: &ExecutionOutcome,
    chat_id: i64,
    message: Option<SentMessage>,
    caption: Option<&str>,
) {
    if let Some((message, caption)) = message.zip(caption) {
        display
            .edit_caption(
                outcome,
                EditTarget::ChatMessage {
                    chat_id,
                    message_id: message.message_id,
                },
                caption,
            )
            .await;
    }
}

// Download context shared by the silent fulfillers, parsed once from the message params.
pub struct FulfillCtx<'a> {
    pub chat_id: i64,
    pub message_id: i64,
    pub url: &'a Url,
    pub link_is_visible: bool,
    pub media_options: MediaOptions,
    pub outcome: &'a ExecutionOutcome,
    pub link_label: &'a str,
    pub sections: Option<&'a Sections>,
    pub audio_language: &'a Language,
    pub overwrite_cache: bool,
    pub video_preferences: VideoPreferences,
}

// Silent audio download+send for an already-resolved result.
pub struct AudioFulfiller<Messenger> {
    cfg: Arc<Config>,
    error_formatter: Arc<ErrorFormatter>,
    media_downloader: Arc<media::DownloadAudio>,
    upload_media: Arc<send_media::upload::SendAudio<Messenger>>,
    send_media_by_id: Arc<send_media::id::SendAudio<Messenger>>,
    send_playlist: Arc<send_media::id::SendPlaylist<Messenger>>,
    add_downloaded_media: Arc<downloaded_media::AddAudio>,
}

impl<Messenger> AudioFulfiller<Messenger> {
    #[must_use]
    pub const fn new(
        cfg: Arc<Config>,
        error_formatter: Arc<ErrorFormatter>,
        media_downloader: Arc<media::DownloadAudio>,
        upload_media: Arc<send_media::upload::SendAudio<Messenger>>,
        send_media_by_id: Arc<send_media::id::SendAudio<Messenger>>,
        send_playlist: Arc<send_media::id::SendPlaylist<Messenger>>,
        add_downloaded_media: Arc<downloaded_media::AddAudio>,
    ) -> Self {
        Self {
            cfg,
            error_formatter,
            media_downloader,
            upload_media,
            send_media_by_id,
            send_playlist,
            add_downloaded_media,
        }
    }
}

impl<Messenger> AudioFulfiller<Messenger>
where
    Messenger: MessengerPort,
{
    pub async fn fulfill(&self, result: GetMediaByURLKind, ctx: &FulfillCtx<'_>) -> Option<SentMessage> {
        let mut sent_message = None;
        match result {
            SingleCached {
                file_id,
                description,
                webpage_url,
                ..
            } => {
                if let Err(err) = self
                    .send_media_by_id
                    .execute(send_media::id::SendMediaInput {
                        outcome: ctx.outcome,
                        media_options: ctx.media_options,
                        chat_id: ctx.chat_id,
                        reply_to_message_id: Some(ctx.message_id),
                        edit_message_id: None,
                        id: &file_id,
                        webpage_url: Some(&webpage_url),
                        link_label: ctx.link_is_visible.then_some(ctx.link_label),
                        caption: None,
                        description: description.as_deref(),
                    })
                    .await
                    .map(|message| sent_message = Some(message))
                {
                    error!(err = %self.error_formatter.format(&err), "Send error");
                }
            }
            Playlist { cached, uncached, .. } => {
                let single = UploadTarget::Reply {
                    chat_id: ctx.chat_id,
                    message_id: ctx.message_id,
                };
                let target = send_media::upload::target(single, cached.len() + uncached.len(), self.cfg.chat.receiver_chat_id);
                let mut downloaded_playlist = cached;
                for (media, formats) in uncached {
                    let (download_input, mut err_receiver, _) =
                        media::DownloadMediaInput::new_with_progress(ctx.outcome, ctx.url, &media, ctx.sections, formats);
                    let result = self.media_downloader.execute(download_input).await;
                    while let Some(err) = err_receiver.recv().await {
                        error!(%err, "Download candidate error");
                    }
                    let (audio, _) = match result {
                        Ok(Some(prepared)) => prepared,
                        Ok(None) => continue,
                        Err(err) => {
                            error!(%err, "Download error");
                            break;
                        }
                    };
                    let uploaded = match self
                        .upload_media
                        .execute(send_media::upload::SendAudioInput {
                            media_options: ctx.media_options,
                            outcome: ctx.outcome,
                            target,
                            audio,
                            media_id: &media.id,
                            caption: None,
                            description: media.description.as_deref(),
                            webpage_url: &media.webpage_url,
                            link_label: target.link_label(ctx.link_is_visible, ctx.link_label),
                        })
                        .await
                    {
                        Ok(val) => val,
                        Err(err) => {
                            error!(err = %self.error_formatter.format(&err), "Send error");
                            if ctx.outcome.is_uncertain() {
                                break;
                            }
                            continue;
                        }
                    };

                    if let Err(err) = self
                        .add_downloaded_media
                        .execute(downloaded_media::AddMediaInput {
                            file_id: uploaded.remote_id.to_string(),
                            id: media.cache_id().to_owned(),
                            display_id: media.display_id.clone(),
                            description: media.description.clone(),
                            media_format_id: None,
                            domain: media.webpage_url.host_str().map(ToOwned::to_owned),
                            audio_language: ctx.audio_language.clone(),
                            sections: ctx.sections.cloned(),
                            request: uploaded.message.is_some().then(|| media.request_source()).flatten(),
                            overwrite_cache: ctx.overwrite_cache,
                        })
                        .await
                    {
                        error!(%err, "Add error");
                    }

                    if let Some(message) = uploaded.message {
                        return Some(message);
                    }
                    downloaded_playlist.push(MediaInPlaylist {
                        source_id: None,
                        media_type: MediaType::Audio,
                        description: media.description,
                        file_id: uploaded.remote_id.into(),
                        playlist_index: media.playlist_index,
                        webpage_url: Some(media.webpage_url),
                    });
                }

                downloaded_playlist.sort_by_key(|val| val.playlist_index);
                if let Err(err) = self
                    .send_playlist
                    .execute(send_media::id::SendPlaylistInput {
                        outcome: ctx.outcome,
                        media_options: ctx.media_options,
                        shared_caption: false,
                        chat_id: ctx.chat_id,
                        reply_to_message_id: Some(ctx.message_id),
                        edit_message_id: None,
                        playlist: &downloaded_playlist,
                        link_label: ctx.link_is_visible.then_some(ctx.link_label),
                        caption: None,
                    })
                    .await
                    .map(|message| sent_message = message)
                {
                    error!(err = %self.error_formatter.format(&err), "Send error");
                }
            }
            Empty => warn!("Empty playlist"),
        }
        sent_message
    }
}

// Silent photo send for an already-resolved result.
pub struct PhotoFulfiller<Messenger> {
    cfg: Arc<Config>,
    error_formatter: Arc<ErrorFormatter>,
    upload_media: Arc<send_media::upload::SendPhotoUrl<Messenger>>,
    send_media_by_id: Arc<send_media::id::SendPhoto<Messenger>>,
    send_playlist: Arc<send_media::id::SendPlaylist<Messenger>>,
    add_downloaded_media: Arc<downloaded_media::AddPhoto>,
}

impl<Messenger> PhotoFulfiller<Messenger> {
    #[must_use]
    pub const fn new(
        cfg: Arc<Config>,
        error_formatter: Arc<ErrorFormatter>,
        upload_media: Arc<send_media::upload::SendPhotoUrl<Messenger>>,
        send_media_by_id: Arc<send_media::id::SendPhoto<Messenger>>,
        send_playlist: Arc<send_media::id::SendPlaylist<Messenger>>,
        add_downloaded_media: Arc<downloaded_media::AddPhoto>,
    ) -> Self {
        Self {
            cfg,
            error_formatter,
            upload_media,
            send_media_by_id,
            send_playlist,
            add_downloaded_media,
        }
    }
}

impl<Messenger> PhotoFulfiller<Messenger>
where
    Messenger: MessengerPort,
{
    pub async fn fulfill(&self, result: GetMediaByURLKind, ctx: &FulfillCtx<'_>) -> Option<SentMessage> {
        let mut sent_message = None;
        match result {
            SingleCached {
                file_id,
                description,
                webpage_url,
                ..
            } => {
                if let Err(err) = self
                    .send_media_by_id
                    .execute(send_media::id::SendMediaInput {
                        outcome: ctx.outcome,
                        media_options: ctx.media_options,
                        chat_id: ctx.chat_id,
                        reply_to_message_id: Some(ctx.message_id),
                        edit_message_id: None,
                        id: &file_id,
                        webpage_url: Some(&webpage_url),
                        link_label: ctx.link_is_visible.then_some(ctx.link_label),
                        caption: None,
                        description: description.as_deref(),
                    })
                    .await
                    .map(|message| sent_message = Some(message))
                {
                    error!(err = %self.error_formatter.format(&err), "Send error");
                }
            }
            Playlist { cached, uncached, .. } => {
                let single = UploadTarget::Reply {
                    chat_id: ctx.chat_id,
                    message_id: ctx.message_id,
                };
                let target = send_media::upload::target(single, cached.len() + uncached.len(), self.cfg.chat.receiver_chat_id);
                let mut downloaded_playlist = cached;

                for (media, _formats) in uncached {
                    let Some(photo_url) = media.direct_url.as_ref() else {
                        error!("Photo URL is missing in downloader response");
                        continue;
                    };
                    let uploaded = match photo::upload(
                        &self.upload_media,
                        &self.add_downloaded_media,
                        &media,
                        send_media::upload::SendPhotoUrlInput {
                            target,
                            photo_url,
                            link_label: target.link_label(ctx.link_is_visible, ctx.link_label),
                            description: media.description.as_deref(),
                            webpage_url: &media.webpage_url,
                            media_options: ctx.media_options,
                            outcome: ctx.outcome,
                        },
                        ctx.overwrite_cache,
                    )
                    .await
                    {
                        Ok(val) => val,
                        Err(err) => {
                            error!(err = %self.error_formatter.format(&err), "Send error");
                            continue;
                        }
                    };

                    if let Some(message) = uploaded.message {
                        return Some(message);
                    }
                    downloaded_playlist.push(MediaInPlaylist {
                        source_id: None,
                        media_type: MediaType::Photo,
                        description: media.description,
                        file_id: uploaded.remote_id.into(),
                        playlist_index: media.playlist_index,
                        webpage_url: Some(media.webpage_url),
                    });
                }

                downloaded_playlist.sort_by_key(|item| item.playlist_index);
                if let Err(err) = self
                    .send_playlist
                    .execute(send_media::id::SendPlaylistInput {
                        outcome: ctx.outcome,
                        media_options: ctx.media_options,
                        shared_caption: false,
                        chat_id: ctx.chat_id,
                        reply_to_message_id: Some(ctx.message_id),
                        edit_message_id: None,
                        playlist: &downloaded_playlist,
                        link_label: ctx.link_is_visible.then_some(ctx.link_label),
                        caption: None,
                    })
                    .await
                    .map(|message| sent_message = message)
                {
                    error!(err = %self.error_formatter.format(&err), "Send error");
                }
            }
            Empty => warn!("No media"),
        }
        sent_message
    }
}

// Silent variant of `Auto`: the same video -> audio -> photo classification, but sends with no
// progress message. Runs in the worker; used for group chats.
pub struct AutoQuiet<Messenger> {
    post: Arc<post::Display<Messenger>>,
    audio_first: Arc<AudioFirstConfig>,
    get_video: Arc<get_media::GetVideoByURL>,
    get_audio: Arc<get_media::GetAudioByURL>,
    get_photo: Arc<get_media::GetPhotoByURL>,
    video: Arc<super::video::DownloadQuiet<Messenger>>,
    audio: Arc<AudioFulfiller<Messenger>>,
    photo: Arc<PhotoFulfiller<Messenger>>,
}

impl<Messenger> AutoQuiet<Messenger> {
    #[allow(clippy::too_many_arguments)]
    #[must_use]
    pub const fn new(
        post: Arc<post::Display<Messenger>>,
        audio_first: Arc<AudioFirstConfig>,
        get_video: Arc<get_media::GetVideoByURL>,
        get_audio: Arc<get_media::GetAudioByURL>,
        get_photo: Arc<get_media::GetPhotoByURL>,
        video: Arc<super::video::DownloadQuiet<Messenger>>,
        audio: Arc<AudioFulfiller<Messenger>>,
        photo: Arc<PhotoFulfiller<Messenger>>,
    ) -> Self {
        Self {
            post,
            audio_first,
            get_video,
            get_audio,
            get_photo,
            video,
            audio,
            photo,
        }
    }
}

pub struct AutoQuietInput<'a> {
    pub message_id: i64,
    pub chat_id: i64,
    pub params: &'a Params,
    pub url: &'a Url,
    pub link_is_visible: bool,
    pub media_options: MediaOptions,
    pub outcome: &'a ExecutionOutcome,
    pub link_label: &'a str,
    pub video_preferences: VideoPreferences,
}

impl<Messenger> Interactor<AutoQuietInput<'_>> for &AutoQuiet<Messenger>
where
    Messenger: MessengerPort,
{
    type Output = AutoResult;
    type Err = HandlerError;

    #[instrument(skip_all, fields(message_id = input.message_id, url = input.url.as_str(), ?input.params))]
    async fn execute(self, input: AutoQuietInput<'_>) -> Result<Self::Output, Self::Err> {
        debug!("Got url");

        let playlist_range = match input.params.0.get("items") {
            Some(raw_value) => match Range::from_str(raw_value) {
                Ok(val) => val,
                Err(err) => {
                    error!(%err, "Parse range error");
                    return Ok(AutoResult::Handled);
                }
            },
            None => Range::default(),
        };
        let sections = match input.params.0.get("crop") {
            Some(raw_value) => Some(match Sections::from_str(raw_value) {
                Ok(val) => val,
                Err(err) => {
                    error!(%err, "Parse sections error");
                    return Ok(AutoResult::Handled);
                }
            }),
            None => None,
        };
        let audio_language = match input.params.0.get("lang") {
            Some(raw_value) => Language::from_str(raw_value).unwrap(),
            None => Language::default(),
        };
        let overwrite_cache = input.params.get_bool("overwrite");
        let allow_mixed_album = !input.params.0.contains_key("items") && !input.params.0.contains_key("crop");

        let ctx = FulfillCtx {
            chat_id: input.chat_id,
            message_id: input.message_id,
            url: input.url,
            link_is_visible: input.link_is_visible,
            media_options: input.media_options,
            outcome: input.outcome,
            link_label: input.link_label,
            sections: sections.as_ref(),
            audio_language: &audio_language,
            overwrite_cache,
            video_preferences: input.video_preferences,
        };

        // Same classification as the loud `Auto`, then send silently via the type's fulfiller.
        let (media_type, result) = classify(
            input.outcome,
            self.get_video.as_ref(),
            self.get_audio.as_ref(),
            self.get_photo.as_ref(),
            input.url,
            &playlist_range,
            sections.as_ref(),
            &audio_language,
            overwrite_cache,
            input.video_preferences,
            is_audio_first(&self.audio_first, input.url),
            allow_mixed_album,
        )
        .await;

        let Some(mut result) = result else {
            debug!("Auto found no downloadable media");
            return Ok(AutoResult::NoMedia);
        };
        let caption = self
            .post
            .prepare_media(
                post::MetadataInput {
                    outcome: input.outcome,
                    url: input.url,
                    audio_language: input.params.0.get("lang").map(String::as_str),
                    link_label: input.link_is_visible.then_some(input.link_label),
                },
                &mut result,
                media_type == MediaType::Video && allow_mixed_album && input.media_options.start_timestamp.is_none(),
                input.media_options.hide_caption,
            )
            .await;

        let message = match media_type {
            MediaType::Video => self.video.fulfill(result, &ctx).await,
            MediaType::Audio => self.audio.fulfill(result, &ctx).await,
            MediaType::Photo => self.photo.fulfill(result, &ctx).await,
        };
        apply_caption(&self.post, input.outcome, input.chat_id, message, caption.as_deref()).await;
        Ok(AutoResult::Handled)
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn classify(
    outcome: &ExecutionOutcome,
    get_video: &get_media::GetVideoByURL,
    get_audio: &get_media::GetAudioByURL,
    get_photo: &get_media::GetPhotoByURL,
    url: &Url,
    range: &Range,
    sections: Option<&Sections>,
    audio_language: &Language,
    overwrite_cache: bool,
    video_preferences: VideoPreferences,
    audio_first: bool,
    allow_mixed_album: bool,
) -> (MediaType, Option<GetMediaByURLKind>) {
    let input = get_media::GetMediaByURLInput {
        outcome,
        allow_mixed_album,
        url,
        playlist_range: range,
        domain: url.domain(),
        audio_language,
        sections,
        overwrite_cache,
        skip_slideshow: false,
        selected_media: None,
        video_preferences,
        cache_request: false,
    };
    let (mut request_key, cached) = get_video.auto_request(input, audio_first).await;
    if let Some((media_type, cached)) = cached {
        return (media_type, Some(cached));
    }
    let mut order = [MediaType::Video, MediaType::Audio, MediaType::Photo];
    if audio_first {
        order.swap(0, 1);
    }
    for media_type in order {
        let result = match media_type {
            MediaType::Video => probe_video(get_video, input)
                .await
                .map(|result| result.map(|media| (media_type, media))),
            MediaType::Audio => probe_audio(get_audio, input)
                .await
                .map(|result| result.map(|media| (media_type, media))),
            MediaType::Photo => probe_photo(get_photo, input).await,
        };
        match result {
            Ok(Some((media_type, media))) => {
                let media = get_video.prepare_auto_result(media, request_key).await;
                return (media_type, Some(media));
            }
            Ok(None) => {}
            Err(GetMediaByURLErrorKind::GetInfo(GetInfoErrorKind::Client(ClientGetMediaInfoErrorKind::Rpc(status))))
                if status.code() == tonic::Code::NotFound => {}
            // A temporary failure on an earlier probe must not pin the fallback for later requests.
            Err(_) => request_key = None,
        }
    }
    (MediaType::Video, None)
}

async fn probe_video(
    get_video: &get_media::GetVideoByURL,
    input: get_media::GetMediaByURLInput<'_>,
) -> Result<Option<GetMediaByURLKind>, GetMediaByURLErrorKind> {
    let result = get_video.execute(input).await?;
    Ok(match &result {
        SingleCached { .. } => Some(result),
        Playlist { cached, uncached, .. } if has_video_stream(cached, uncached) => Some(result),
        _ => None,
    })
}

async fn probe_audio(
    get_audio: &get_media::GetAudioByURL,
    input: get_media::GetMediaByURLInput<'_>,
) -> Result<Option<GetMediaByURLKind>, GetMediaByURLErrorKind> {
    let result = get_audio
        .execute(get_media::GetMediaByURLInput {
            allow_mixed_album: false,
            skip_slideshow: true,
            video_preferences: VideoPreferences::default(),
            ..input
        })
        .await?;
    Ok(match &result {
        Empty => None,
        Playlist { uncached, .. } if !has_audio_stream(uncached) => None,
        _ => Some(result),
    })
}

async fn probe_photo(
    get_photo: &get_media::GetPhotoByURL,
    input: get_media::GetMediaByURLInput<'_>,
) -> Result<Option<(MediaType, GetMediaByURLKind)>, GetMediaByURLErrorKind> {
    let result = get_photo
        .execute(get_media::GetMediaByURLInput {
            sections: None,
            skip_slideshow: true,
            ..input
        })
        .await?;
    Ok(match &result {
        Empty => None,
        Playlist { cached, uncached, .. } if input.allow_mixed_album && has_video_stream(cached, uncached) => {
            Some((MediaType::Video, result))
        }
        _ => Some((MediaType::Photo, result)),
    })
}

pub(crate) fn is_audio_first(cfg: &AudioFirstConfig, url: &Url) -> bool {
    url.domain()
        .is_some_and(|domain| cfg.domains.contains(&domain.trim_start_matches("www.").to_owned()))
}

// The slideshow fallback already extracted the post. Leave regular videos and albums eligible for thread context.
pub(super) fn is_slideshow(result: &GetMediaByURLKind) -> bool {
    let Playlist { uncached, .. } = result else { return false };
    let [(media, formats)] = uncached.as_slice() else { return false };
    media.direct_url.is_some()
        && formats
            .iter()
            .any(|(format, _)| format.format_id.starts_with(SLIDESHOW_FORMAT_PREFIX))
}

fn has_video_stream(cached: &[MediaInPlaylist], uncached: &[UncachedMedia]) -> bool {
    cached.iter().any(|item| item.media_type == MediaType::Video)
        || uncached.iter().any(|(media, formats)| {
            media.photo_url(formats).is_none()
                && formats.iter().any(|(format, _)| {
                    format.width.is_some() || is_video_ext(&format.ext) || (media.direct_url.is_some() && format.format_id == "direct")
                })
        })
}

// `yt-dlp` returns a non-HTML link served without an audio or video `Content-Type` as one direct
//  format with the link's ext, or `unknown_video` when that ext is missing or unknown, and the
//  `b*` audio fallback selects it, so a direct image link passed as audio and then failed in `ffprobe`.
//  https://github.com/yt-dlp/yt-dlp/blob/7fd74d10097833ebce0cb162e0ccf7825de9b768/yt_dlp/extractor/generic.py#L901-L914
fn has_audio_stream(uncached: &[UncachedMedia]) -> bool {
    uncached.is_empty()
        || uncached.iter().any(|(_, formats)| {
            formats
                .iter()
                .any(|(format, _)| format.ext != "unknown_video" && !is_image_ext(&format.ext))
        })
}

// Default bare-link download: classify the link (video -> audio -> photo), then run that type's
// downloader with its progress message. Runs in the worker; used for private chats.
pub struct Auto<Messenger> {
    post: Arc<post::Display<Messenger>>,
    audio_first: Arc<AudioFirstConfig>,
    get_video: Arc<get_media::GetVideoByURL>,
    get_audio: Arc<get_media::GetAudioByURL>,
    get_photo: Arc<get_media::GetPhotoByURL>,
    video: Arc<super::video::Download<Messenger>>,
    audio: Arc<super::audio::Download<Messenger>>,
    photo: Arc<super::photo::Download<Messenger>>,
}

impl<Messenger> Auto<Messenger> {
    #[allow(clippy::too_many_arguments)]
    #[must_use]
    pub const fn new(
        post: Arc<post::Display<Messenger>>,
        audio_first: Arc<AudioFirstConfig>,
        get_video: Arc<get_media::GetVideoByURL>,
        get_audio: Arc<get_media::GetAudioByURL>,
        get_photo: Arc<get_media::GetPhotoByURL>,
        video: Arc<super::video::Download<Messenger>>,
        audio: Arc<super::audio::Download<Messenger>>,
        photo: Arc<super::photo::Download<Messenger>>,
    ) -> Self {
        Self {
            post,
            audio_first,
            get_video,
            get_audio,
            get_photo,
            video,
            audio,
            photo,
        }
    }
}

pub struct AutoInput<'a> {
    pub current_message: &'a watch::Sender<Option<(i64, i64)>>,
    pub message_id: i64,
    pub chat_id: i64,
    pub url: &'a Url,
    pub params: &'a Params,
    pub chat_cfg: &'a ChatConfig,
    pub link_is_visible: bool,
    pub media_options: MediaOptions,
    pub outcome: &'a ExecutionOutcome,
    pub video_preferences: VideoPreferences,
}

impl<Messenger> Interactor<AutoInput<'_>> for &Auto<Messenger>
where
    Messenger: MessengerPort,
{
    type Output = AutoResult;
    type Err = HandlerError;

    #[instrument(skip_all, fields(message_id = input.message_id, url = input.url.as_str(), ?input.params))]
    async fn execute(self, input: AutoInput<'_>) -> Result<Self::Output, Self::Err> {
        debug!("Got url");

        let playlist_range = input
            .params
            .0
            .get("items")
            .and_then(|raw| Range::from_str(raw).ok())
            .unwrap_or_default();
        let sections = input.params.0.get("crop").and_then(|raw| Sections::from_str(raw).ok());
        let audio_language = input
            .params
            .0
            .get("lang")
            .and_then(|raw| Language::from_str(raw).ok())
            .unwrap_or_default();
        let overwrite_cache = input.params.get_bool("overwrite");
        let allow_mixed_album = !input.params.0.contains_key("items") && !input.params.0.contains_key("crop");

        let (media_type, prefetched) = classify(
            input.outcome,
            self.get_video.as_ref(),
            self.get_audio.as_ref(),
            self.get_photo.as_ref(),
            input.url,
            &playlist_range,
            sections.as_ref(),
            &audio_language,
            overwrite_cache,
            input.video_preferences,
            is_audio_first(&self.audio_first, input.url),
            allow_mixed_album,
        )
        .await;

        let Some(mut result) = prefetched else {
            return Ok(AutoResult::NoMedia);
        };
        let link = input
            .link_is_visible
            .then(|| rust_i18n::t!("download.link", locale = input.chat_cfg.locale().as_str()));
        let caption = self
            .post
            .prepare_media(
                post::MetadataInput {
                    outcome: input.outcome,
                    url: input.url,
                    audio_language: input.params.0.get("lang").map(String::as_str),
                    link_label: link.as_deref(),
                },
                &mut result,
                media_type == MediaType::Video && allow_mixed_album && input.media_options.start_timestamp.is_none(),
                input.media_options.hide_caption,
            )
            .await;
        let prefetched = Some(result);

        // Keep the large download futures off the worker stack in unoptimized builds.
        let message = match media_type {
            MediaType::Video => {
                Box::pin(self.video.execute(super::video::DownloadInput {
                    current_message: input.current_message,
                    message_id: input.message_id,
                    chat_id: input.chat_id,
                    params: input.params,
                    url: input.url,
                    chat_cfg: input.chat_cfg,
                    link_is_visible: input.link_is_visible,
                    media_options: input.media_options,
                    outcome: input.outcome,
                    prefetched,
                    skip_slideshow: false,
                    selected_media: None,
                    progress_message_id: None,
                    video_preferences: input.video_preferences,
                }))
                .await?
            }
            MediaType::Audio => {
                Box::pin(self.audio.execute(super::audio::DownloadInput {
                    current_message: input.current_message,
                    message_id: input.message_id,
                    chat_id: input.chat_id,
                    params: input.params,
                    url: input.url,
                    chat_cfg: input.chat_cfg,
                    link_is_visible: input.link_is_visible,
                    media_options: input.media_options,
                    outcome: input.outcome,
                    progress_message_id: None,
                    base_text: None,
                    prefetched,
                    selected_media: None,
                }))
                .await?
            }
            MediaType::Photo => {
                Box::pin(self.photo.execute(super::photo::DownloadInput {
                    current_message: input.current_message,
                    message_id: input.message_id,
                    chat_id: input.chat_id,
                    params: input.params,
                    url: input.url,
                    chat_cfg: input.chat_cfg,
                    link_is_visible: input.link_is_visible,
                    media_options: input.media_options,
                    outcome: input.outcome,
                    prefetched,
                }))
                .await?
            }
        };
        apply_caption(&self.post, input.outcome, input.chat_id, message, caption.as_deref()).await;
        Ok(AutoResult::Handled)
    }
}

// Container extensions that imply a video stream. `webm` is excluded: it is also a common
// audio-only container, and real video webm carries a width to classify on.
fn is_video_ext(ext: &str) -> bool {
    matches!(
        ext.to_ascii_lowercase().as_str(),
        "mp4" | "mkv" | "mov" | "m4v" | "avi" | "flv" | "ts" | "3gp" | "wmv"
    )
}

// Same list as `is_photo_extension` in `downloader/src/entities/gallery_dl.rs`.
fn is_image_ext(ext: &str) -> bool {
    matches!(
        ext.to_ascii_lowercase().as_str(),
        "jpg" | "jpeg" | "jfif" | "png" | "webp" | "gif" | "heic" | "heif" | "avif" | "bmp" | "tiff" | "tif" | "jxl" | "svg"
    )
}

#[cfg(test)]
mod tests {
    use url::Url;

    use super::{has_audio_stream, has_video_stream, UncachedMedia};
    use crate::entities::{Media, MediaFormat};

    fn entry(ext: &str) -> UncachedMedia {
        let media = Media {
            description: None,
            id: "0".into(),
            scoped_cache_id: None,
            request_key: None,
            display_id: None,
            webpage_url: Url::parse("https://example.test/0").unwrap(),
            direct_url: None,
            title: None,
            language: None,
            uploader: None,
            duration: None,
            playlist_index: 0,
            thumbnail: None,
            thumbnails: vec![],
        };
        let format = MediaFormat {
            id: None,
            format_id: "0".into(),
            format_note: None,
            ext: ext.into(),
            width: None,
            height: None,
            fps: None,
            vcodec: None,
            acodec: None,
            abr: None,
            aspect_ratio: None,
            filesize_approx: None,
        };
        (media, vec![(format, Some(serde_json::json!({}).to_string()))])
    }

    #[test]
    fn direct_video_without_dimensions_and_sized_photo_are_distinct() {
        let mut photo = entry("jpg");
        photo.0.direct_url = Some(photo.0.webpage_url.clone());
        photo.1[0].0.format_id = proto::PHOTO_FORMAT_ID.into();
        photo.1[0].0.width = Some(900);
        assert!(!has_video_stream(&[], &[photo]));
        let mut video = entry("webm");
        video.0.direct_url = Some(video.0.webpage_url.clone());
        video.1[0].0.format_id = "direct".into();
        assert!(has_video_stream(&[], &[video]));
    }

    #[test]
    fn direct_image_link_is_not_audio() {
        assert!(!has_audio_stream(&[entry("jpg")]));
        assert!(!has_audio_stream(&[entry("PNG")]));
        assert!(!has_audio_stream(&[entry("jfif")]));
        assert!(!has_audio_stream(&[entry("unknown_video")]));
    }

    #[test]
    fn audio_formats_are_audio() {
        assert!(has_audio_stream(&[entry("m4a")]));
        assert!(has_audio_stream(&[entry("jpg"), entry("mp3")]));
        assert!(has_audio_stream(&[]));
    }
}
