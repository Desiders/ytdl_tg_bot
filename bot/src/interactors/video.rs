use std::{str::FromStr as _, sync::Arc};

use downloader_client::outcome::ExecutionOutcome;
use rust_i18n::t;
use telers::errors::HandlerError;
use tokio::sync::watch;
use tracing::{debug, error, instrument, warn};
use url::Url;

use crate::{
    config::Config,
    entities::{language::Language, ChatConfig, Domains, MediaInPlaylist, MediaOptions, Params, Range, Sections},
    handlers_utils::progress,
    interactors::{auto::FulfillCtx, photo, ChatMediaDelivery, Interactor, SingleVideo},
    services::{
        download::media,
        downloaded_media,
        get_media::{
            self,
            GetMediaByURLKind::{self, Empty, Playlist, SingleCached},
        },
        messenger::{EditTarget, MessengerPort, SentMessage, TextFormat, UploadTarget},
        send_media,
    },
    utils::ErrorFormatter,
    value_objects::{video_preferences::VideoPreferences, MediaType, SelectedMedia},
};

pub struct Download<Messenger> {
    cfg: Arc<Config>,
    error_formatter: Arc<ErrorFormatter>,
    messenger: Arc<Messenger>,
    get_media: Arc<get_media::GetVideoByURL>,
    media_downloader: Arc<media::DownloadVideo>,
    upload_media: Arc<send_media::upload::SendVideo<Messenger>>,
    send_media_by_id: Arc<send_media::id::SendVideo<Messenger>>,
    send_playlist: Arc<send_media::id::SendPlaylist<Messenger>>,
    add_downloaded_media: Arc<downloaded_media::AddVideo>,
    upload_photo: Arc<send_media::upload::SendPhotoUrl<Messenger>>,
    add_photo: Arc<downloaded_media::AddPhoto>,
}

impl<Messenger> Download<Messenger> {
    #[allow(clippy::too_many_arguments)]
    #[must_use]
    pub const fn new(
        cfg: Arc<Config>,
        error_formatter: Arc<ErrorFormatter>,
        messenger: Arc<Messenger>,
        get_media: Arc<get_media::GetVideoByURL>,
        media_downloader: Arc<media::DownloadVideo>,
        upload_media: Arc<send_media::upload::SendVideo<Messenger>>,
        send_media_by_id: Arc<send_media::id::SendVideo<Messenger>>,
        send_playlist: Arc<send_media::id::SendPlaylist<Messenger>>,
        add_downloaded_media: Arc<downloaded_media::AddVideo>,
        upload_photo: Arc<send_media::upload::SendPhotoUrl<Messenger>>,
        add_photo: Arc<downloaded_media::AddPhoto>,
    ) -> Self {
        Self {
            cfg,
            error_formatter,
            messenger,
            get_media,
            media_downloader,
            upload_media,
            send_media_by_id,
            send_playlist,
            add_downloaded_media,
            upload_photo,
            add_photo,
        }
    }
}

pub struct DownloadInput<'a> {
    pub current_message: &'a watch::Sender<Option<(i64, i64)>>,
    pub message_id: i64,
    pub chat_id: i64,
    pub params: &'a Params,
    pub url: &'a Url,
    pub chat_cfg: &'a ChatConfig,
    pub link_is_visible: bool,
    pub media_options: MediaOptions,
    pub outcome: &'a ExecutionOutcome,
    pub prefetched: Option<GetMediaByURLKind>,
    pub skip_slideshow: bool,
    pub selected_media: Option<&'a SelectedMedia>,
    pub progress_message_id: Option<i64>,
    pub video_preferences: VideoPreferences,
}

impl ChatMediaDelivery {
    fn single(message: SentMessage, file_id: String, source_id: String, description: Option<String>) -> Self {
        Self {
            message,
            single_video: Some(SingleVideo {
                file_id,
                source_id,
                description,
            }),
        }
    }

    fn playlist(message: SentMessage, playlist: &[MediaInPlaylist], expected: usize) -> Self {
        let single_video = match playlist {
            [item] if expected == 1 && item.media_type == MediaType::Video => item.source_id.as_ref().map(|source_id| SingleVideo {
                file_id: item.file_id.clone(),
                source_id: source_id.clone(),
                description: item.description.clone(),
            }),
            _ => None,
        };
        Self { message, single_video }
    }
}

impl<Messenger> Interactor<DownloadInput<'_>> for &Download<Messenger>
where
    Messenger: MessengerPort,
{
    type Output = Option<ChatMediaDelivery>;
    type Err = HandlerError;

    #[instrument(skip_all, fields(message_id = input.message_id, url = input.url.as_str(), ?input.params))]
    async fn execute(self, input: DownloadInput<'_>) -> Result<Self::Output, Self::Err> {
        debug!("Got url");
        let locale = input.chat_cfg.locale();
        let max_file_size = self.cfg.yt_dlp.max_file_size;
        let link = t!("download.link", locale = locale.as_str());
        let link_label = input.link_is_visible.then_some(link.as_ref());

        let progress_message_id = if let Some(message_id) = input.progress_message_id {
            let _ = progress::is_preparing(
                self.messenger.as_ref(),
                input.outcome,
                input.chat_id,
                message_id,
                locale.as_str(),
                None,
            )
            .await;
            message_id
        } else {
            let progress_message = match progress::new(
                self.messenger.as_ref(),
                Some(input.outcome),
                t!("download.preparing", locale = locale.as_str()).as_ref(),
                input.chat_id,
                Some(input.message_id),
                None,
            )
            .await
            {
                Ok(progress_message) => progress_message,
                Err(err) => {
                    error!(err = %self.error_formatter.format(&err), "Send progress error");
                    return Ok(None);
                }
            };
            progress_message.message_id
        };
        input.current_message.send_replace(Some((input.chat_id, progress_message_id)));

        let playlist_range = match input.params.0.get("items") {
            Some(raw_value) => match Range::from_str(raw_value) {
                Ok(value) => value,
                Err(err) => {
                    error!(%err, "Parse range error");
                    let text = progress::range_error(&err, locale.as_str());
                    let _ = progress::is_error_in_progress(
                        self.messenger.as_ref(),
                        Some(input.outcome),
                        input.chat_id,
                        progress_message_id,
                        &text,
                        Some(input.url),
                        Some(TextFormat::Html),
                    )
                    .await;
                    return Ok(None);
                }
            },
            None => Range::default(),
        };

        let sections = match input.params.0.get("crop") {
            Some(raw_value) => Some(match Sections::from_str(raw_value) {
                Ok(val) => val,
                Err(err) => {
                    error!(%err, "Parse sections error");
                    let text = t!("download.error_parse_sections", locale = locale.as_str());
                    let _ = progress::is_error_in_progress(
                        self.messenger.as_ref(),
                        Some(input.outcome),
                        input.chat_id,
                        progress_message_id,
                        &text,
                        Some(input.url),
                        Some(TextFormat::Html),
                    )
                    .await;
                    return Ok(None);
                }
            }),
            None => None,
        };

        let audio_language = match input.params.0.get("lang") {
            Some(raw_value) => Language::from_str(raw_value).unwrap(),
            None => Language::default(),
        };
        let overwrite_cache = input.params.get_bool("overwrite");

        let result = match input.prefetched {
            Some(result) => Ok(result),
            None => {
                self.get_media
                    .execute(get_media::GetMediaByURLInput {
                        outcome: input.outcome,
                        allow_mixed_album: false,
                        url: input.url,
                        playlist_range: &playlist_range,
                        cache_search: input.url.as_str(),
                        domain: input.url.domain(),
                        audio_language: &audio_language,
                        sections: sections.as_ref(),
                        overwrite_cache,
                        skip_slideshow: input.skip_slideshow,
                        selected_media: input.selected_media,
                        video_preferences: input.video_preferences,
                    })
                    .await
            }
        };
        let mut sent_message = None;
        match result {
            Ok(SingleCached {
                file_id,
                description,
                source_id,
            }) => {
                if let Err(err) = self
                    .send_media_by_id
                    .execute(send_media::id::SendMediaInput {
                        outcome: input.outcome,
                        media_options: input.media_options,
                        chat_id: input.chat_id,
                        reply_to_message_id: Some(input.message_id),
                        edit_message_id: Some(progress_message_id),
                        id: &file_id,
                        webpage_url: Some(input.url),
                        link_label,
                        caption: None,
                        description: description.as_deref(),
                    })
                    .await
                    .map(|message| sent_message = Some(ChatMediaDelivery::single(message, file_id, source_id, description)))
                {
                    error!(err = %self.error_formatter.format(&err), "Send error");
                    let text = progress::send_error(&err, locale.as_str(), &self.error_formatter, false).render(Some(input.url), None);
                    let _ = progress::is_error_in_progress(
                        self.messenger.as_ref(),
                        Some(input.outcome),
                        input.chat_id,
                        progress_message_id,
                        &text,
                        Some(input.url),
                        Some(TextFormat::Html),
                    )
                    .await;
                }
            }
            Ok(Playlist { cached, uncached, skipped }) => {
                let mut failed_media = progress::skipped_media(skipped, max_file_size, locale.as_str(), &self.error_formatter);
                let playlist_len = cached.len() + uncached.len() + failed_media.len();
                let cached_len = cached.len();
                let single = UploadTarget::Edit {
                    chat_id: input.chat_id,
                    message_id: progress_message_id,
                };
                let target = send_media::upload::target(single, playlist_len, self.cfg.chat.receiver_chat_id);
                let shared_caption = cached.iter().any(|item| item.media_type == MediaType::Photo)
                    || uncached.iter().any(|(media, formats)| media.photo_url(formats).is_some());
                let mut downloaded_playlist = cached;
                let download_url = input.selected_media.map_or(input.url, |media| &media.source_url);
                for (position, (media, formats)) in uncached.into_iter().enumerate() {
                    if let Some(photo_url) = media.photo_url(&formats) {
                        match photo::upload(
                            &self.upload_photo,
                            &self.add_photo,
                            &media,
                            send_media::upload::SendPhotoUrlInput {
                                target,
                                photo_url,
                                link_label: target.link_label(input.link_is_visible, &link),
                                description: media.description.as_deref(),
                                webpage_url: &media.webpage_url,
                                media_options: input.media_options,
                                outcome: input.outcome,
                            },
                            overwrite_cache,
                        )
                        .await
                        {
                            Ok(uploaded) => {
                                if let Some(message) = uploaded.message {
                                    return Ok(Some(ChatMediaDelivery::from(message)));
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
                            Err(err) => {
                                error!(err = %self.error_formatter.format(&err), "Send error");
                                failed_media.push(progress::FailedMedia::new(
                                    media,
                                    progress::send_error(&err, locale.as_str(), &self.error_formatter, playlist_len == 1),
                                ));
                            }
                        }
                        continue;
                    }
                    let (download_input, mut err_receiver, progress_receiver) =
                        media::DownloadMediaInput::new_with_progress(input.outcome, download_url, &media, sections.as_ref(), formats);
                    let download_res = Box::pin(progress::with_download_progress(
                        self.media_downloader.execute(download_input),
                        progress_receiver,
                        |progress_str| {
                            progress::is_downloading_with_progress(
                                self.messenger.as_ref(),
                                input.outcome,
                                EditTarget::ChatMessage {
                                    chat_id: input.chat_id,
                                    message_id: progress_message_id,
                                },
                                progress_str,
                                progress::PlaylistItem {
                                    current_media_index: if shared_caption {
                                        usize::try_from(media.playlist_index).unwrap_or(position + 1)
                                    } else {
                                        cached_len + position + 1
                                    },
                                    playlist_len,
                                    webpage_url: &media.webpage_url,
                                },
                                locale.as_str(),
                                None,
                            )
                        },
                    ))
                    .await;
                    let mut candidate_errs = Vec::new();
                    while let Some(err) = err_receiver.recv().await {
                        candidate_errs.push(err);
                    }
                    let (media_for_upload, format, duration) = match download_res {
                        Ok(Some(prepared)) => prepared,
                        Err(err @ media::DownloadMediaErrorKind::FormatUnavailable) if input.selected_media.is_some() => {
                            return Err(HandlerError::new(err))
                        }
                        result => {
                            let err = result.err();
                            let message = progress::download_error(
                                &candidate_errs,
                                err.as_ref(),
                                max_file_size,
                                locale.as_str(),
                                &self.error_formatter,
                            );
                            failed_media.push(progress::FailedMedia::new(media, message));
                            if let Some(err) = err {
                                error!(%err, "Download error");
                                break;
                            }
                            continue;
                        }
                    };

                    if input
                        .selected_media
                        .is_some_and(|selected| !selected.format.matches_video_output(&format))
                    {
                        failed_media.push(progress::FailedMedia::new(
                            media,
                            progress::ErrorMessage {
                                reason: t!("format.selected_unavailable", locale = locale.as_str()).into_owned(),
                                details: String::new(),
                            },
                        ));
                        break;
                    }

                    let uploaded = match Box::pin(progress::send_with_status(
                        Box::pin(self.upload_media.execute(send_media::upload::SendVideoInput {
                            outcome: input.outcome,
                            media_options: input.media_options,
                            target,
                            media_for_upload,
                            name: media.title.as_deref().unwrap_or(media.id.as_ref()),
                            width: format.width,
                            height: format.height,
                            duration,
                            description: media.description.as_deref(),
                            webpage_url: &media.webpage_url,
                            link_label: target.link_label(input.link_is_visible, &link),
                        })),
                        self.messenger.as_ref(),
                        input.outcome,
                        matches!(target, UploadTarget::Staging { .. }).then_some(EditTarget::ChatMessage {
                            chat_id: input.chat_id,
                            message_id: progress_message_id,
                        }),
                        locale.as_str(),
                        None,
                    ))
                    .await
                    {
                        Ok(val) => val,
                        Err(err) => {
                            error!(err = %self.error_formatter.format(&err), "Send error");
                            failed_media.push(progress::FailedMedia::new(
                                media,
                                progress::send_error(&err, locale.as_str(), &self.error_formatter, playlist_len == 1),
                            ));
                            if input.outcome.is_uncertain() {
                                break;
                            }
                            continue;
                        }
                    };

                    if input.video_preferences.is_empty() || format.id.is_some() {
                        if let Err(err) = self
                            .add_downloaded_media
                            .execute(downloaded_media::AddMediaInput {
                                file_id: uploaded.remote_id.to_string(),
                                id: media.id.clone(),
                                display_id: media.display_id,
                                description: media.description.clone(),
                                media_format_id: format.id,
                                domain: media.webpage_url.host_str().map(ToOwned::to_owned),
                                audio_language: audio_language.clone(),
                                sections: sections.clone(),
                                overwrite_cache,
                            })
                            .await
                        {
                            error!(%err, "Add error");
                        }
                    }

                    if let Some(message) = uploaded.message {
                        return Ok(Some(ChatMediaDelivery::single(
                            message,
                            uploaded.remote_id.into(),
                            media.id,
                            media.description,
                        )));
                    }
                    downloaded_playlist.push(MediaInPlaylist {
                        source_id: None,
                        media_type: MediaType::Video,
                        description: media.description,
                        file_id: uploaded.remote_id.into(),
                        playlist_index: media.playlist_index,
                        webpage_url: Some(media.webpage_url),
                    });
                }

                downloaded_playlist.sort_by_key(|item| item.playlist_index);
                let result = self
                    .send_playlist
                    .execute(send_media::id::SendPlaylistInput {
                        outcome: input.outcome,
                        media_options: input.media_options,
                        shared_caption,
                        chat_id: input.chat_id,
                        reply_to_message_id: Some(input.message_id),
                        edit_message_id: (playlist_len == 1).then_some(progress_message_id),
                        playlist: &downloaded_playlist,
                        link_label,
                        caption: None,
                    })
                    .await;
                if let Err(err) = &result {
                    error!(err = %self.error_formatter.format(err), "Send playlist error");
                }
                if let Some(message) = progress::playlist_error(
                    failed_media,
                    playlist_len,
                    &downloaded_playlist,
                    result.as_ref().err(),
                    locale.as_str(),
                    &self.error_formatter,
                ) {
                    let text = message.render(Some(input.url), None);
                    if let Err(err) = progress::is_error_in_progress(
                        self.messenger.as_ref(),
                        Some(input.outcome),
                        input.chat_id,
                        progress_message_id,
                        &text,
                        Some(input.url),
                        Some(TextFormat::Html),
                    )
                    .await
                    {
                        error!(err = %self.error_formatter.format(&err), "Report playlist failure");
                    }
                } else if playlist_len > 1 {
                    let _ = progress::delete(self.messenger.as_ref(), input.outcome, input.chat_id, progress_message_id).await;
                }
                sent_message = result
                    .ok()
                    .flatten()
                    .map(|message| ChatMediaDelivery::playlist(message, &downloaded_playlist, playlist_len));
            }
            Ok(Empty) => {
                warn!("Empty playlist");
                let _ = progress::is_error_in_progress(
                    self.messenger.as_ref(),
                    Some(input.outcome),
                    input.chat_id,
                    progress_message_id,
                    &t!("download.playlist_empty", locale = locale.as_str()),
                    Some(input.url),
                    Some(TextFormat::Html),
                )
                .await;
            }
            Err(err) => {
                error!(err = %self.error_formatter.format(&err), "Get error");
                let text = progress::info_error(
                    &err,
                    "download.error_get_info",
                    max_file_size,
                    locale.as_str(),
                    &self.error_formatter,
                )
                .render(Some(input.url), None);
                let _ = progress::is_error_in_progress(
                    self.messenger.as_ref(),
                    Some(input.outcome),
                    input.chat_id,
                    progress_message_id,
                    &text,
                    Some(input.url),
                    Some(TextFormat::Html),
                )
                .await;
            }
        }

        Ok(sent_message)
    }
}

pub struct DownloadQuiet<Messenger> {
    cfg: Arc<Config>,
    error_formatter: Arc<ErrorFormatter>,
    get_media: Arc<get_media::GetVideoByURL>,
    media_downloader: Arc<media::DownloadVideo>,
    upload_media: Arc<send_media::upload::SendVideo<Messenger>>,
    send_media_by_id: Arc<send_media::id::SendVideo<Messenger>>,
    send_playlist: Arc<send_media::id::SendPlaylist<Messenger>>,
    add_downloaded_media: Arc<downloaded_media::AddVideo>,
    upload_photo: Arc<send_media::upload::SendPhotoUrl<Messenger>>,
    add_photo: Arc<downloaded_media::AddPhoto>,
}

impl<Messenger> DownloadQuiet<Messenger> {
    #[allow(clippy::too_many_arguments)]
    #[must_use]
    pub const fn new(
        cfg: Arc<Config>,
        error_formatter: Arc<ErrorFormatter>,
        get_media: Arc<get_media::GetVideoByURL>,
        media_downloader: Arc<media::DownloadVideo>,
        upload_media: Arc<send_media::upload::SendVideo<Messenger>>,
        send_media_by_id: Arc<send_media::id::SendVideo<Messenger>>,
        send_playlist: Arc<send_media::id::SendPlaylist<Messenger>>,
        add_downloaded_media: Arc<downloaded_media::AddVideo>,
        upload_photo: Arc<send_media::upload::SendPhotoUrl<Messenger>>,
        add_photo: Arc<downloaded_media::AddPhoto>,
    ) -> Self {
        Self {
            cfg,
            error_formatter,
            get_media,
            media_downloader,
            upload_media,
            send_media_by_id,
            send_playlist,
            add_downloaded_media,
            upload_photo,
            add_photo,
        }
    }
}

pub struct DownloadQuietInput<'a> {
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

impl<Messenger> Interactor<DownloadQuietInput<'_>> for &DownloadQuiet<Messenger>
where
    Messenger: MessengerPort,
{
    type Output = ();
    type Err = HandlerError;

    #[instrument(skip_all, fields(message_id = input.message_id, url = input.url.as_str(), ?input.params))]
    async fn execute(self, input: DownloadQuietInput<'_>) -> Result<Self::Output, Self::Err> {
        debug!("Got url");

        let playlist_range = match input.params.0.get("items") {
            Some(raw_value) => match Range::from_str(raw_value) {
                Ok(val) => val,
                Err(err) => {
                    error!(%err, "Parse range error");
                    return Ok(());
                }
            },
            None => Range::default(),
        };
        let sections = match input.params.0.get("crop") {
            Some(raw_value) => Some(match Sections::from_str(raw_value) {
                Ok(val) => val,
                Err(err) => {
                    error!(%err, "Parse sections error");
                    return Ok(());
                }
            }),
            None => None,
        };
        let audio_language = match input.params.0.get("lang") {
            Some(raw_value) => Language::from_str(raw_value).unwrap(),
            None => Language::default(),
        };
        let overwrite_cache = input.params.get_bool("overwrite");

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

        match self
            .get_media
            .execute(get_media::GetMediaByURLInput {
                outcome: input.outcome,
                allow_mixed_album: false,
                url: input.url,
                playlist_range: &playlist_range,
                cache_search: input.url.as_str(),
                domain: input.url.domain(),
                audio_language: &audio_language,
                sections: sections.as_ref(),
                overwrite_cache,
                skip_slideshow: false,
                selected_media: None,
                video_preferences: input.video_preferences,
            })
            .await
        {
            Ok(result) => {
                let _ = self.fulfill(result, &ctx).await;
            }
            Err(err) => {
                error!(err = %self.error_formatter.format(&err), "Get error");
            }
        }

        Ok(())
    }
}

impl<Messenger> DownloadQuiet<Messenger>
where
    Messenger: MessengerPort,
{
    // Silent video download+send for an already-resolved result (shared with the auto path).
    pub async fn fulfill(&self, result: GetMediaByURLKind, ctx: &FulfillCtx<'_>) -> Option<ChatMediaDelivery> {
        let mut sent_message = None;
        match result {
            SingleCached {
                file_id,
                description,
                source_id,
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
                        webpage_url: Some(ctx.url),
                        link_label: ctx.link_is_visible.then_some(ctx.link_label),
                        caption: None,
                        description: description.as_deref(),
                    })
                    .await
                    .map(|message| sent_message = Some(ChatMediaDelivery::single(message, file_id, source_id, description)))
                {
                    error!(err = %self.error_formatter.format(&err), "Send error");
                }
            }
            Playlist { cached, uncached, skipped } => {
                let single = UploadTarget::Reply {
                    chat_id: ctx.chat_id,
                    message_id: ctx.message_id,
                };
                let playlist_len = cached.len() + uncached.len();
                let expected = playlist_len + skipped.len();
                let target = send_media::upload::target(single, playlist_len, self.cfg.chat.receiver_chat_id);
                let shared_caption = cached.iter().any(|item| item.media_type == MediaType::Photo)
                    || uncached.iter().any(|(media, formats)| media.photo_url(formats).is_some());
                let mut downloaded_playlist = cached;
                for (media, formats) in uncached {
                    if let Some(photo_url) = media.photo_url(&formats) {
                        match photo::upload(
                            &self.upload_photo,
                            &self.add_photo,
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
                            Ok(uploaded) => {
                                if let Some(message) = uploaded.message {
                                    return Some(ChatMediaDelivery::from(message));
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
                            Err(err) => {
                                error!(err = %self.error_formatter.format(&err), "Send error");
                            }
                        }
                        continue;
                    }
                    let (download_input, mut err_receiver, _) =
                        media::DownloadMediaInput::new_with_progress(ctx.outcome, ctx.url, &media, ctx.sections, formats);
                    let result = self.media_downloader.execute(download_input).await;
                    while let Some(err) = err_receiver.recv().await {
                        error!(%err, "Download candidate error");
                    }
                    let (media_for_upload, format, duration) = match result {
                        Ok(Some(prepared)) => prepared,
                        Ok(None) => continue,
                        Err(err) => {
                            error!(%err, "Download error");
                            break;
                        }
                    };
                    let uploaded = match self
                        .upload_media
                        .execute(send_media::upload::SendVideoInput {
                            outcome: ctx.outcome,
                            media_options: ctx.media_options,
                            target,
                            media_for_upload,
                            name: media.title.as_deref().unwrap_or(media.id.as_ref()),
                            width: format.width,
                            height: format.height,
                            duration,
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

                    if ctx.video_preferences.is_empty() || format.id.is_some() {
                        if let Err(err) = self
                            .add_downloaded_media
                            .execute(downloaded_media::AddMediaInput {
                                file_id: uploaded.remote_id.to_string(),
                                id: media.id.clone(),
                                display_id: media.display_id,
                                description: media.description.clone(),
                                media_format_id: format.id,
                                domain: media.webpage_url.host_str().map(ToOwned::to_owned),
                                audio_language: ctx.audio_language.clone(),
                                sections: ctx.sections.cloned(),
                                overwrite_cache: ctx.overwrite_cache,
                            })
                            .await
                        {
                            error!(%err, "Add error");
                        }
                    }

                    if let Some(message) = uploaded.message {
                        return Some(if expected == 1 {
                            ChatMediaDelivery::single(message, uploaded.remote_id.into(), media.id, media.description)
                        } else {
                            ChatMediaDelivery::from(message)
                        });
                    }
                    downloaded_playlist.push(MediaInPlaylist {
                        source_id: None,
                        media_type: MediaType::Video,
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
                        shared_caption,
                        chat_id: ctx.chat_id,
                        reply_to_message_id: Some(ctx.message_id),
                        edit_message_id: None,
                        playlist: &downloaded_playlist,
                        link_label: ctx.link_is_visible.then_some(ctx.link_label),
                        caption: None,
                    })
                    .await
                    .map(|message| {
                        sent_message = message.map(|message| ChatMediaDelivery::playlist(message, &downloaded_playlist, expected))
                    })
                {
                    error!(err = %self.error_formatter.format(&err), "Send error");
                }
            }
            Empty => {
                warn!("Empty playlist");
            }
        }
        sent_message
    }
}

pub struct Random<Messenger> {
    error_formatter: Arc<ErrorFormatter>,
    get_media: Arc<downloaded_media::GetRandomVideo>,
    send_playlist: Arc<send_media::id::SendPlaylist<Messenger>>,
}

impl<Messenger> Random<Messenger> {
    #[must_use]
    pub const fn new(
        error_formatter: Arc<ErrorFormatter>,
        get_media: Arc<downloaded_media::GetRandomVideo>,
        send_playlist: Arc<send_media::id::SendPlaylist<Messenger>>,
    ) -> Self {
        Self {
            error_formatter,
            get_media,
            send_playlist,
        }
    }
}

pub struct RandomInput<'a> {
    pub message_id: i64,
    pub chat_id: i64,
    pub params: &'a Params,
}

impl<Messenger> Interactor<RandomInput<'_>> for &Random<Messenger>
where
    Messenger: MessengerPort,
{
    type Output = ();
    type Err = HandlerError;

    #[instrument(skip_all, fields(message_id = input.message_id))]
    async fn execute(self, input: RandomInput<'_>) -> Result<Self::Output, Self::Err> {
        let domains = input.params.0.get("domains").map(|val| Domains::from_str(val).unwrap());

        match self
            .get_media
            .execute(downloaded_media::GetRandomMediaInput {
                limit: 1,
                domains: domains.as_ref(),
            })
            .await
        {
            Ok(playlist) => {
                if let Err(err) = self
                    .send_playlist
                    .execute(send_media::id::SendPlaylistInput {
                        media_options: MediaOptions::default(),
                        outcome: &ExecutionOutcome::default(),
                        shared_caption: false,
                        chat_id: input.chat_id,
                        reply_to_message_id: Some(input.message_id),
                        edit_message_id: None,
                        playlist: &playlist
                            .into_iter()
                            .enumerate()
                            .map(|(index, media)| MediaInPlaylist {
                                source_id: None,
                                media_type: MediaType::Video,
                                description: media.description,
                                file_id: media.file_id,
                                playlist_index: index.try_into().unwrap(),
                                webpage_url: None,
                            })
                            .collect::<Vec<_>>(),
                        link_label: None,
                        caption: None,
                    })
                    .await
                {
                    error!(err = %self.error_formatter.format(&err), "Send error");
                }
            }
            Err(err) => {
                error!(err = %self.error_formatter.format(&err), "Get error");
            }
        }

        Ok(())
    }
}
