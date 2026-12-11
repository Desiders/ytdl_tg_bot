use std::{str::FromStr as _, sync::Arc};

use downloader_client::outcome::current_execution_outcome;
use rust_i18n::t;
use telers::{
    errors::HandlerError,
    utils::text::{html_expandable_blockquote, html_quote},
};
use tokio::sync::watch;
use tracing::{debug, error, instrument, warn};
use url::Url;

use crate::{
    config::Config,
    entities::{language::Language, ChatConfig, Domains, MediaInPlaylist, Params, Range, Sections},
    handlers_utils::progress,
    interactors::{auto::FulfillCtx, Interactor},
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
    value_objects::{video_preferences::VideoPreferences, SelectedMedia},
};

pub struct Download<Messenger> {
    cfg: Arc<Config>,
    error_formatter: Arc<ErrorFormatter>,
    messenger: Arc<Messenger>,
    get_media: Arc<get_media::GetVideoByURL>,
    media_downloader: Arc<media::DownloadVideo>,
    upload_media: Arc<send_media::upload::SendVideo<Messenger>>,
    send_media_by_id: Arc<send_media::id::SendVideo<Messenger>>,
    send_playlist: Arc<send_media::id::SendVideoPlaylist<Messenger>>,
    add_downloaded_media: Arc<downloaded_media::AddVideo>,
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
        send_playlist: Arc<send_media::id::SendVideoPlaylist<Messenger>>,
        add_downloaded_media: Arc<downloaded_media::AddVideo>,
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
    pub prefetched: Option<GetMediaByURLKind>,
    pub selected_media: Option<&'a SelectedMedia>,
    pub progress_message_id: Option<i64>,
    pub video_preferences: VideoPreferences,
}

impl<Messenger> Interactor<DownloadInput<'_>> for &Download<Messenger>
where
    Messenger: MessengerPort,
{
    type Output = Option<SentMessage>;
    type Err = HandlerError;

    #[instrument(skip_all, fields(message_id = input.message_id, url = input.url.as_str(), ?input.params))]
    async fn execute(self, input: DownloadInput<'_>) -> Result<Self::Output, Self::Err> {
        debug!("Got url");
        let locale = input.chat_cfg.locale();

        let progress_message_id = if let Some(message_id) = input.progress_message_id {
            let _ = progress::is_preparing(self.messenger.as_ref(), input.chat_id, message_id, locale.as_str(), None).await;
            message_id
        } else {
            let progress_message = match progress::new(
                self.messenger.as_ref(),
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
                    let text = format!(
                        "{}\n{}",
                        t!("download.error_parse_range", locale = locale.as_str()),
                        html_expandable_blockquote(html_quote(self.error_formatter.format(&err).as_ref()))
                    );
                    let _ = progress::is_error_in_progress(
                        self.messenger.as_ref(),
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
                    let text = format!(
                        "{}\n{}",
                        t!("download.error_parse_sections", locale = locale.as_str()),
                        html_expandable_blockquote(html_quote(self.error_formatter.format(&err).as_ref()))
                    );
                    let _ = progress::is_error_in_progress(
                        self.messenger.as_ref(),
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
                        url: input.url,
                        playlist_range: &playlist_range,
                        cache_search: input.url.as_str(),
                        domain: input.url.domain(),
                        audio_language: &audio_language,
                        sections: sections.as_ref(),
                        overwrite_cache,
                        selected_media: input.selected_media,
                        video_preferences: input.video_preferences,
                    })
                    .await
            }
        };
        let mut sent_message = None;
        match result {
            Ok(SingleCached(file_id, description)) => {
                if let Err(err) = self
                    .send_media_by_id
                    .execute(send_media::id::SendMediaInput {
                        chat_id: input.chat_id,
                        reply_to_message_id: Some(input.message_id),
                        edit_message_id: Some(progress_message_id),
                        id: &file_id,
                        webpage_url: Some(input.url),
                        link_is_visible: input.link_is_visible,
                        caption: None,
                        description: description.as_deref(),
                    })
                    .await
                    .map(|message| sent_message = Some(message))
                {
                    let err = self.error_formatter.format(&err);
                    error!(%err, "Send error");
                    let text = format!(
                        "{}\n{}",
                        t!("download.error_send_media", locale = locale.as_str()),
                        html_expandable_blockquote(html_quote(err.as_ref()))
                    );
                    let _ = progress::is_error_in_progress(
                        self.messenger.as_ref(),
                        input.chat_id,
                        progress_message_id,
                        &text,
                        Some(input.url),
                        Some(TextFormat::Html),
                    )
                    .await;
                }
            }
            Ok(Playlist { cached, uncached }) => {
                let mut failed_media = vec![];
                let (cached_len, uncached_len) = (cached.len(), uncached.len());
                let target = if cached_len + uncached_len == 1 {
                    UploadTarget::Edit {
                        chat_id: input.chat_id,
                        message_id: progress_message_id,
                    }
                } else {
                    UploadTarget::Staging {
                        chat_id: self.cfg.chat.receiver_chat_id,
                    }
                };
                let mut downloaded_playlist = Vec::with_capacity(cached_len + uncached_len);
                downloaded_playlist.extend(cached);
                let download_url = input.selected_media.map_or(input.url, |media| &media.source_url);
                for (position, (media, formats)) in uncached.into_iter().enumerate() {
                    let (mut download_input, mut err_receiver, mut progress_receiver) =
                        media::DownloadMediaInput::new_with_progress(download_url, &media, sections.as_ref(), formats);
                    download_input.max_video_height = input.video_preferences.max_height;
                    let download_res = progress::with_optional_updates(self.media_downloader.execute(download_input), async {
                        while let Some(progress_str) = progress_receiver.recv().await {
                            if progress::is_downloading_with_progress(
                                self.messenger.as_ref(),
                                input.chat_id,
                                progress_message_id,
                                progress_str,
                                progress::PlaylistItem {
                                    current_media_index: cached_len + position + 1,
                                    playlist_len: cached_len + uncached_len,
                                    webpage_url: &media.webpage_url,
                                },
                                input.chat_cfg.locale().as_str(),
                                None,
                            )
                            .await
                            .is_err()
                            {
                                break;
                            }
                        }
                    })
                    .await;
                    let mut candidate_errs = Vec::new();
                    while let Some(err) = err_receiver.recv().await {
                        candidate_errs.push(html_quote(self.error_formatter.format(&err).as_ref()));
                    }
                    let (media_for_upload, format, duration) = match download_res {
                        Ok(Some(prepared)) => prepared,
                        Ok(None) => {
                            failed_media.push(progress::FailedMedia {
                                webpage_url: media.webpage_url.clone(),
                                errs: candidate_errs,
                            });
                            continue;
                        }
                        Err(err @ media::DownloadMediaErrorKind::FormatUnavailable) => return Err(HandlerError::new(err)),
                        Err(err) => {
                            error!(%err, "Download error");
                            candidate_errs.push(html_quote(self.error_formatter.format(&err).as_ref()));
                            failed_media.push(progress::FailedMedia {
                                webpage_url: media.webpage_url.clone(),
                                errs: candidate_errs,
                            });
                            break;
                        }
                    };

                    if input
                        .selected_media
                        .is_some_and(|selected| !selected.format.matches_video_output(&format))
                    {
                        failed_media.push(progress::FailedMedia {
                            webpage_url: media.webpage_url.clone(),
                            errs: vec![t!("format.selected_unavailable", locale = locale.as_str()).into_owned()],
                        });
                        break;
                    }

                    let uploaded = match progress::while_sending(
                        self.upload_media.execute(send_media::upload::SendVideoInput {
                            target,
                            media_for_upload,
                            name: media.title.as_deref().unwrap_or(media.id.as_ref()),
                            width: format.width,
                            height: format.height,
                            duration,
                            description: media.description.as_deref(),
                            webpage_url: &media.webpage_url,
                            link_is_visible: input.link_is_visible,
                        }),
                        self.messenger.as_ref(),
                        EditTarget::ChatMessage {
                            chat_id: input.chat_id,
                            message_id: progress_message_id,
                        },
                        input.chat_cfg.locale().as_str(),
                        None,
                    )
                    .await
                    {
                        Ok(val) => val,
                        Err(err) => {
                            let err = self.error_formatter.format(&err);
                            error!(%err, "Send error");
                            failed_media.push(progress::FailedMedia {
                                webpage_url: media.webpage_url.clone(),
                                errs: vec![progress::upload_error(err.as_ref(), input.chat_cfg.locale().as_str())],
                            });
                            if current_execution_outcome().is_some_and(|outcome| outcome.is_uncertain()) {
                                break;
                            }
                            continue;
                        }
                    };

                    if input.video_preferences.is_empty() || format.id.is_some() {
                        if let Err(err) = self
                            .add_downloaded_media
                            .execute(downloaded_media::AddMediaInput {
                                file_id: uploaded.file_id.clone(),
                                id: media.id,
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
                        return Ok(Some(message));
                    }
                    downloaded_playlist.push(MediaInPlaylist {
                        description: media.description,
                        file_id: uploaded.file_id,
                        playlist_index: media.playlist_index,
                        webpage_url: Some(media.webpage_url),
                    });
                }

                let media_to_send_count = downloaded_playlist.len();
                let _ = progress::is_errors_if_exist(
                    self.messenger.as_ref(),
                    input.chat_id,
                    progress_message_id,
                    &failed_media,
                    Some(input.url),
                    media_to_send_count,
                    input.chat_cfg.locale().as_str(),
                    None,
                )
                .await;

                downloaded_playlist.sort_by_key(|val| val.playlist_index);
                if let Err(err) = self
                    .send_playlist
                    .execute(send_media::id::SendPlaylistInput {
                        chat_id: input.chat_id,
                        reply_to_message_id: Some(input.message_id),
                        edit_message_id: failed_media.is_empty().then_some(progress_message_id),
                        playlist: downloaded_playlist,
                        link_is_visible: input.link_is_visible,
                        caption: None,
                    })
                    .await
                    .map(|message| sent_message = message)
                {
                    let err = self.error_formatter.format(&err);
                    error!(%err, "Send error");
                    let text = format!(
                        "{}\n{}",
                        t!("download.error_send_playlist", locale = locale.as_str()),
                        html_expandable_blockquote(html_quote(err.as_ref()))
                    );
                    let _ = progress::is_error_in_progress(
                        self.messenger.as_ref(),
                        input.chat_id,
                        progress_message_id,
                        &text,
                        Some(input.url),
                        Some(TextFormat::Html),
                    )
                    .await;
                } else if media_to_send_count != 1 && failed_media.is_empty() {
                    let _ = progress::delete(self.messenger.as_ref(), input.chat_id, progress_message_id).await;
                }
            }
            Ok(Empty) => {
                warn!("Empty playlist");
                let _ = progress::is_error_in_progress(
                    self.messenger.as_ref(),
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
                let text = format!(
                    "{}\n{}",
                    t!("download.error_get_info", locale = locale.as_str()),
                    html_expandable_blockquote(html_quote(self.error_formatter.format(&err).as_ref()))
                );
                let _ = progress::is_error_in_progress(
                    self.messenger.as_ref(),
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
    send_playlist: Arc<send_media::id::SendVideoPlaylist<Messenger>>,
    add_downloaded_media: Arc<downloaded_media::AddVideo>,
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
        send_playlist: Arc<send_media::id::SendVideoPlaylist<Messenger>>,
        add_downloaded_media: Arc<downloaded_media::AddVideo>,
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
        }
    }
}

pub struct DownloadQuietInput<'a> {
    pub message_id: i64,
    pub chat_id: i64,
    pub params: &'a Params,
    pub url: &'a Url,
    pub link_is_visible: bool,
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
            sections: sections.as_ref(),
            audio_language: &audio_language,
            overwrite_cache,
            video_preferences: input.video_preferences,
        };

        match self
            .get_media
            .execute(get_media::GetMediaByURLInput {
                url: input.url,
                playlist_range: &playlist_range,
                cache_search: input.url.as_str(),
                domain: input.url.domain(),
                audio_language: &audio_language,
                sections: sections.as_ref(),
                overwrite_cache,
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
    pub async fn fulfill(&self, result: GetMediaByURLKind, ctx: &FulfillCtx<'_>) -> Option<SentMessage> {
        let mut sent_message = None;
        match result {
            SingleCached(file_id, description) => {
                if let Err(err) = self
                    .send_media_by_id
                    .execute(send_media::id::SendMediaInput {
                        chat_id: ctx.chat_id,
                        reply_to_message_id: Some(ctx.message_id),
                        edit_message_id: None,
                        id: &file_id,
                        webpage_url: Some(ctx.url),
                        link_is_visible: ctx.link_is_visible,
                        caption: None,
                        description: description.as_deref(),
                    })
                    .await
                    .map(|message| sent_message = Some(message))
                {
                    error!(err = %self.error_formatter.format(&err), "Send error");
                }
            }
            Playlist { cached, uncached } => {
                let target = ctx.upload_target(cached.len() + uncached.len(), self.cfg.chat.receiver_chat_id);
                let mut downloaded_playlist = Vec::with_capacity(cached.len() + uncached.len());
                downloaded_playlist.extend(cached);
                for (media, formats) in uncached {
                    let (mut download_input, mut err_receiver, _) =
                        media::DownloadMediaInput::new_with_progress(ctx.url, &media, ctx.sections, formats);
                    download_input.max_video_height = ctx.video_preferences.max_height;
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
                            target,
                            media_for_upload,
                            name: media.title.as_deref().unwrap_or(media.id.as_ref()),
                            width: format.width,
                            height: format.height,
                            duration,
                            description: media.description.as_deref(),
                            webpage_url: &media.webpage_url,
                            link_is_visible: ctx.link_is_visible,
                        })
                        .await
                    {
                        Ok(val) => val,
                        Err(err) => {
                            error!(err = %self.error_formatter.format(&err), "Send error");
                            if current_execution_outcome().is_some_and(|outcome| outcome.is_uncertain()) {
                                break;
                            }
                            continue;
                        }
                    };

                    if ctx.video_preferences.is_empty() || format.id.is_some() {
                        if let Err(err) = self
                            .add_downloaded_media
                            .execute(downloaded_media::AddMediaInput {
                                file_id: uploaded.file_id.clone(),
                                id: media.id,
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
                        return Some(message);
                    }
                    downloaded_playlist.push(MediaInPlaylist {
                        description: media.description,
                        file_id: uploaded.file_id,
                        playlist_index: media.playlist_index,
                        webpage_url: Some(media.webpage_url),
                    });
                }

                downloaded_playlist.sort_by_key(|val| val.playlist_index);
                if let Err(err) = self
                    .send_playlist
                    .execute(send_media::id::SendPlaylistInput {
                        chat_id: ctx.chat_id,
                        reply_to_message_id: Some(ctx.message_id),
                        edit_message_id: None,
                        playlist: downloaded_playlist,
                        link_is_visible: ctx.link_is_visible,
                        caption: None,
                    })
                    .await
                    .map(|message| sent_message = message)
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
    send_playlist: Arc<send_media::id::SendVideoPlaylist<Messenger>>,
}

impl<Messenger> Random<Messenger> {
    #[must_use]
    pub const fn new(
        error_formatter: Arc<ErrorFormatter>,
        get_media: Arc<downloaded_media::GetRandomVideo>,
        send_playlist: Arc<send_media::id::SendVideoPlaylist<Messenger>>,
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
                        chat_id: input.chat_id,
                        reply_to_message_id: Some(input.message_id),
                        edit_message_id: None,
                        playlist: playlist
                            .into_iter()
                            .enumerate()
                            .map(|(index, media)| MediaInPlaylist {
                                description: media.description,
                                file_id: media.file_id,
                                playlist_index: index.try_into().unwrap(),
                                webpage_url: None,
                            })
                            .collect(),
                        link_is_visible: false,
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
