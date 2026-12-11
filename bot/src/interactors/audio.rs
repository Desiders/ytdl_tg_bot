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
    interactors::Interactor,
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
    utils::{prefixed, ErrorFormatter},
    value_objects::{video_preferences::VideoPreferences, SelectedMedia},
};

pub struct Download<Messenger> {
    cfg: Arc<Config>,
    error_formatter: Arc<ErrorFormatter>,
    messenger: Arc<Messenger>,
    get_media: Arc<get_media::GetAudioByURL>,
    media_downloader: Arc<media::DownloadAudio>,
    upload_media: Arc<send_media::upload::SendAudio<Messenger>>,
    send_media_by_id: Arc<send_media::id::SendAudio<Messenger>>,
    send_playlist: Arc<send_media::id::SendAudioPlaylist<Messenger>>,
    add_downloaded_media: Arc<downloaded_media::AddAudio>,
}

impl<Messenger> Download<Messenger> {
    #[allow(clippy::too_many_arguments)]
    #[must_use]
    pub const fn new(
        cfg: Arc<Config>,
        error_formatter: Arc<ErrorFormatter>,
        messenger: Arc<Messenger>,
        get_media: Arc<get_media::GetAudioByURL>,
        media_downloader: Arc<media::DownloadAudio>,
        upload_media: Arc<send_media::upload::SendAudio<Messenger>>,
        send_media_by_id: Arc<send_media::id::SendAudio<Messenger>>,
        send_playlist: Arc<send_media::id::SendAudioPlaylist<Messenger>>,
        add_downloaded_media: Arc<downloaded_media::AddAudio>,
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
    pub progress_message_id: Option<i64>,
    pub base_text: Option<&'a str>,
    pub prefetched: Option<GetMediaByURLKind>,
    pub selected_media: Option<&'a SelectedMedia>,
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
        // The `/shazam` base text already ends with the source link, so errors prefixed with it skip a second copy.
        let link_unless_in_base = input.base_text.is_none().then_some(input.url);

        // When a progress message is supplied, reuse it and keep the base text above
        let progress_message_id = match input.progress_message_id {
            Some(id) => {
                let _ = progress::is_preparing(self.messenger.as_ref(), input.chat_id, id, locale.as_str(), input.base_text).await;
                id
            }
            None => match progress::new(
                self.messenger.as_ref(),
                t!("download.preparing", locale = locale.as_str()).as_ref(),
                input.chat_id,
                Some(input.message_id),
                None,
            )
            .await
            {
                Ok(progress_message) => progress_message.message_id,
                Err(err) => {
                    error!(err = %self.error_formatter.format(&err), "Send progress error");
                    return Ok(None);
                }
            },
        };

        input.current_message.send_replace(Some((input.chat_id, progress_message_id)));

        let playlist_range = match input.params.0.get("items") {
            Some(raw_value) => match Range::from_str(raw_value) {
                Ok(val) => val,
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
                        video_preferences: VideoPreferences::default(),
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
                        caption: input.base_text,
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
                        &prefixed(input.base_text, &text),
                        link_unless_in_base,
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
                    let (download_input, mut err_receiver, mut progress_receiver) =
                        media::DownloadMediaInput::new_with_progress(download_url, &media, sections.as_ref(), formats);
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
                                input.base_text,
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

                    if input.selected_media.is_some() && format.ext != media::AUDIO_EXT {
                        failed_media.push(progress::FailedMedia {
                            webpage_url: media.webpage_url.clone(),
                            errs: vec![t!("format.selected_unavailable", locale = locale.as_str()).into_owned()],
                        });
                        break;
                    }

                    let uploaded = match progress::while_sending(
                        self.upload_media.execute(send_media::upload::SendAudioInput {
                            target,
                            media_for_upload,
                            name: media.title.as_deref().unwrap_or(media.id.as_ref()),
                            title: media.title.as_deref(),
                            performer: media.uploader.as_deref(),
                            caption: input.base_text,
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
                        input.base_text,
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

                    if let Err(err) = self
                        .add_downloaded_media
                        .execute(downloaded_media::AddMediaInput {
                            file_id: uploaded.file_id.clone(),
                            id: media.id,
                            display_id: media.display_id,
                            description: media.description.clone(),
                            media_format_id: input.selected_media.map(|selected| selected.media_format_id),
                            domain: media.webpage_url.host_str().map(ToOwned::to_owned),
                            audio_language: audio_language.clone(),
                            sections: sections.clone(),
                            overwrite_cache,
                        })
                        .await
                    {
                        error!(%err, "Add error");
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
                    link_unless_in_base,
                    media_to_send_count,
                    input.chat_cfg.locale().as_str(),
                    input.base_text,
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
                        caption: input.base_text.map(ToOwned::to_owned),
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
                        &prefixed(input.base_text, &text),
                        link_unless_in_base,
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
                    &prefixed(input.base_text, t!("download.playlist_empty", locale = locale.as_str()).as_ref()),
                    link_unless_in_base,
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

pub struct Random<Messenger> {
    error_formatter: Arc<ErrorFormatter>,
    get_media: Arc<downloaded_media::GetRandomAudio>,
    send_playlist: Arc<send_media::id::SendAudioPlaylist<Messenger>>,
}

impl<Messenger> Random<Messenger> {
    #[must_use]
    pub const fn new(
        error_formatter: Arc<ErrorFormatter>,
        get_media: Arc<downloaded_media::GetRandomAudio>,
        send_playlist: Arc<send_media::id::SendAudioPlaylist<Messenger>>,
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
