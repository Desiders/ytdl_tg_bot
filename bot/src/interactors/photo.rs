use downloader_client::outcome::ExecutionOutcome;
use rust_i18n::t;
use std::sync::Arc;
use telers::errors::HandlerError;
use tokio::sync::watch;
use tracing::{debug, error, instrument, warn};
use url::Url;

use crate::{
    config::Config,
    entities::{language::Language, ChatConfig, Media, MediaInPlaylist, MediaOptions, Params, Range},
    handlers_utils::progress,
    interactors::Interactor,
    services::{
        downloaded_media,
        get_media::{
            self,
            GetMediaByURLKind::{self, Empty, Playlist, SingleCached},
        },
        messenger::{EditTarget, MessengerError, MessengerPort, SentMessage, TextFormat, UploadTarget, UploadedMedia},
        send_media,
    },
    utils::ErrorFormatter,
    value_objects::{video_preferences::VideoPreferences, MediaType},
};

pub struct Download<Messenger> {
    cfg: Arc<Config>,
    error_formatter: Arc<ErrorFormatter>,
    messenger: Arc<Messenger>,
    get_media: Arc<get_media::GetPhotoByURL>,
    upload_media: Arc<send_media::upload::SendPhotoUrl<Messenger>>,
    send_media_by_id: Arc<send_media::id::SendPhoto<Messenger>>,
    send_playlist: Arc<send_media::id::SendPlaylist<Messenger>>,
    add_downloaded_media: Arc<downloaded_media::AddPhoto>,
}

impl<Messenger> Download<Messenger> {
    #[allow(clippy::too_many_arguments)]
    #[must_use]
    pub const fn new(
        cfg: Arc<Config>,
        error_formatter: Arc<ErrorFormatter>,
        messenger: Arc<Messenger>,
        get_media: Arc<get_media::GetPhotoByURL>,
        upload_media: Arc<send_media::upload::SendPhotoUrl<Messenger>>,
        send_media_by_id: Arc<send_media::id::SendPhoto<Messenger>>,
        send_playlist: Arc<send_media::id::SendPlaylist<Messenger>>,
        add_downloaded_media: Arc<downloaded_media::AddPhoto>,
    ) -> Self {
        Self {
            cfg,
            error_formatter,
            messenger,
            get_media,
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
    pub media_options: MediaOptions,
    pub outcome: &'a ExecutionOutcome,
    pub prefetched: Option<GetMediaByURLKind>,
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
        let max_file_size = self.cfg.yt_dlp.max_file_size;
        let link = t!("download.link", locale = locale.as_str());
        let link_label = input.link_is_visible.then_some(link.as_ref());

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
        let progress_message_id = progress_message.message_id;
        input.current_message.send_replace(Some((input.chat_id, progress_message_id)));

        let playlist_range = match input.params.0.get("items") {
            Some(raw_value) => match raw_value.parse::<Range>() {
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
                        audio_language: &Language::default(),
                        sections: None,
                        overwrite_cache,
                        skip_slideshow: true,
                        selected_media: None,
                        video_preferences: VideoPreferences::default(),
                    })
                    .await
            }
        };
        let mut sent_message = None;
        match result {
            Ok(SingleCached {
                file_id,
                title,
                description,
                ..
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
                        media_title: title.as_deref(),
                        description: description.as_ref(),
                    })
                    .await
                    .map(|message| sent_message = Some(message))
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
                let single = UploadTarget::Edit {
                    chat_id: input.chat_id,
                    message_id: progress_message_id,
                };
                let target = send_media::upload::target(single, playlist_len, self.cfg.chat.receiver_chat_id);
                let mut downloaded_playlist = cached;

                let _ = progress::is_sending(
                    self.messenger.as_ref(),
                    input.outcome,
                    EditTarget::ChatMessage {
                        chat_id: input.chat_id,
                        message_id: progress_message_id,
                    },
                    locale.as_str(),
                    None,
                )
                .await;
                for (media, _formats) in uncached {
                    let Some(photo_url) = media.direct_url.as_ref() else {
                        failed_media.push(progress::FailedMedia::new(
                            media,
                            progress::ErrorMessage {
                                reason: t!("download.photo_missing", locale = locale.as_str()).into_owned(),
                                details: String::new(),
                            },
                        ));
                        continue;
                    };
                    let uploaded = match upload(
                        &self.upload_media,
                        &self.add_downloaded_media,
                        &media,
                        send_media::upload::SendPhotoUrlInput {
                            target,
                            photo_url,
                            link_label: target.link_label(input.link_is_visible, &link),
                            media_title: media.display_title(),
                            description: media.description.as_ref(),
                            webpage_url: &media.webpage_url,
                            media_options: input.media_options,
                            outcome: input.outcome,
                        },
                        overwrite_cache,
                    )
                    .await
                    {
                        Ok(val) => val,
                        Err(err) => {
                            error!(err = %self.error_formatter.format(&err), "Send error");
                            failed_media.push(progress::FailedMedia::new(
                                media,
                                progress::send_error(&err, locale.as_str(), &self.error_formatter, playlist_len == 1),
                            ));
                            continue;
                        }
                    };

                    if let Some(message) = uploaded.message {
                        return Ok(Some(message));
                    }
                    downloaded_playlist.push(MediaInPlaylist {
                        source_id: None,
                        media_type: MediaType::Photo,
                        title: media.display_title().map(ToOwned::to_owned),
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
                        shared_caption: false,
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
                sent_message = result.ok().flatten();
            }
            Ok(Empty) => {
                warn!("No media");
                let _ = progress::is_error_in_progress(
                    self.messenger.as_ref(),
                    Some(input.outcome),
                    input.chat_id,
                    progress_message_id,
                    &t!("download.no_media_found", locale = locale.as_str()),
                    Some(input.url),
                    None,
                )
                .await;
            }
            Err(err) => {
                error!(err = %self.error_formatter.format(&err), "Get media error");
                let text = progress::info_error(
                    &err,
                    "download.error_get_media",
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

pub(super) async fn upload<Messenger: MessengerPort>(
    sender: &send_media::upload::SendPhotoUrl<Messenger>,
    cache: &downloaded_media::AddPhoto,
    media: &Media,
    input: send_media::upload::SendPhotoUrlInput<'_>,
    overwrite_cache: bool,
) -> Result<UploadedMedia, MessengerError> {
    let uploaded = sender.execute(input).await?;
    if let Err(err) = cache
        .execute(downloaded_media::AddMediaInput {
            file_id: uploaded.remote_id.to_string(),
            id: media.cache_id(None).to_owned(),
            display_id: media.display_id.clone(),
            title: media.title.clone(),
            title_is_generated: media.has_generated_title(),
            description: media.description.clone(),
            media_format_id: None,
            domain: media.webpage_url.host_str().map(ToOwned::to_owned),
            audio_language: Language::default(),
            sections: None,
            overwrite_cache,
        })
        .await
    {
        error!(%err, "Add error");
    }
    Ok(uploaded)
}
