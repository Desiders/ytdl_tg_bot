use std::{str::FromStr as _, sync::Arc};

use downloader_client::outcome::ExecutionOutcome;
use rust_i18n::t;
use telers::errors::HandlerError;
use tracing::{debug, error, instrument, warn};
use url::Url;

use crate::{
    config::{AudioFirstConfig, Config},
    entities::{language::Language, ChatConfig, MediaOptions, Params, Range, Sections},
    handlers_utils::progress,
    interactors::{auto, post, Interactor},
    services::{
        download::media,
        downloaded_media,
        get_media::{
            self,
            GetMediaByURLKind::{self, Empty, Playlist, SingleCached},
        },
        messenger::{EditTarget, MessengerPort, TextFormat, UploadTarget},
        send_media,
    },
    utils::ErrorFormatter,
    value_objects::{video_preferences::VideoPreferences, MediaType},
};

pub struct DownloadVideo<Messenger> {
    cfg: Arc<Config>,
    error_formatter: Arc<ErrorFormatter>,
    messenger: Arc<Messenger>,
    get_media: Arc<get_media::GetVideoByURL>,
    download_media: Arc<media::DownloadVideo>,
    upload_media: Arc<send_media::upload::SendVideo<Messenger>>,
    edit_media_by_id: Arc<send_media::id::EditVideo<Messenger>>,
    add_downloaded_media: Arc<downloaded_media::AddVideo>,
}

impl<Messenger> DownloadVideo<Messenger> {
    #[allow(clippy::too_many_arguments)]
    #[must_use]
    pub const fn new(
        cfg: Arc<Config>,
        error_formatter: Arc<ErrorFormatter>,
        messenger: Arc<Messenger>,
        get_media: Arc<get_media::GetVideoByURL>,
        download_media: Arc<media::DownloadVideo>,
        upload_media: Arc<send_media::upload::SendVideo<Messenger>>,
        edit_media_by_id: Arc<send_media::id::EditVideo<Messenger>>,
        add_downloaded_media: Arc<downloaded_media::AddVideo>,
    ) -> Self {
        Self {
            cfg,
            error_formatter,
            messenger,
            get_media,
            download_media,
            upload_media,
            edit_media_by_id,
            add_downloaded_media,
        }
    }
}

pub struct DownloadAudio<Messenger> {
    cfg: Arc<Config>,
    error_formatter: Arc<ErrorFormatter>,
    messenger: Arc<Messenger>,
    get_media: Arc<get_media::GetAudioByURL>,
    download_media: Arc<media::DownloadAudio>,
    upload_media: Arc<send_media::upload::SendAudio<Messenger>>,
    edit_media_by_id: Arc<send_media::id::EditAudio<Messenger>>,
    add_downloaded_media: Arc<downloaded_media::AddAudio>,
}

impl<Messenger> DownloadAudio<Messenger> {
    #[allow(clippy::too_many_arguments)]
    #[must_use]
    pub const fn new(
        cfg: Arc<Config>,
        error_formatter: Arc<ErrorFormatter>,
        messenger: Arc<Messenger>,
        get_media: Arc<get_media::GetAudioByURL>,
        download_media: Arc<media::DownloadAudio>,
        upload_media: Arc<send_media::upload::SendAudio<Messenger>>,
        edit_media_by_id: Arc<send_media::id::EditAudio<Messenger>>,
        add_downloaded_media: Arc<downloaded_media::AddAudio>,
    ) -> Self {
        Self {
            cfg,
            error_formatter,
            messenger,
            get_media,
            download_media,
            upload_media,
            edit_media_by_id,
            add_downloaded_media,
        }
    }
}

pub struct DownloadPhoto<Messenger> {
    cfg: Arc<Config>,
    error_formatter: Arc<ErrorFormatter>,
    messenger: Arc<Messenger>,
    get_media: Arc<get_media::GetPhotoByURL>,
    upload_media: Arc<send_media::upload::SendPhotoUrl<Messenger>>,
    edit_media_by_id: Arc<send_media::id::EditPhoto<Messenger>>,
    add_downloaded_media: Arc<downloaded_media::AddPhoto>,
}

impl<Messenger> DownloadPhoto<Messenger> {
    #[must_use]
    pub const fn new(
        cfg: Arc<Config>,
        error_formatter: Arc<ErrorFormatter>,
        messenger: Arc<Messenger>,
        get_media: Arc<get_media::GetPhotoByURL>,
        upload_media: Arc<send_media::upload::SendPhotoUrl<Messenger>>,
        edit_media_by_id: Arc<send_media::id::EditPhoto<Messenger>>,
        add_downloaded_media: Arc<downloaded_media::AddPhoto>,
    ) -> Self {
        Self {
            cfg,
            error_formatter,
            messenger,
            get_media,
            upload_media,
            edit_media_by_id,
            add_downloaded_media,
        }
    }
}

pub struct DownloadInput<'a> {
    pub params: &'a Params,
    pub url: Option<&'a Url>,
    pub chat_cfg: &'a ChatConfig,
    pub link_is_visible: bool,
    pub media_options: MediaOptions,
    pub outcome: &'a ExecutionOutcome,
    pub inline_message_id: &'a str,
    pub result_id: &'a str,
    pub prefetched: Option<GetMediaByURLKind>,
    pub skip_slideshow: bool,
    pub video_preferences: VideoPreferences,
}

impl<Messenger> Interactor<DownloadInput<'_>> for &DownloadVideo<Messenger>
where
    Messenger: MessengerPort,
{
    type Output = bool;
    type Err = HandlerError;

    #[instrument(skip_all, fields(inline_message_id = input.inline_message_id, ?input.params))]
    async fn execute(self, input: DownloadInput<'_>) -> Result<Self::Output, Self::Err> {
        execute_video(self, input).await
    }
}

impl<Messenger> Interactor<DownloadInput<'_>> for &DownloadAudio<Messenger>
where
    Messenger: MessengerPort,
{
    type Output = bool;
    type Err = HandlerError;

    #[instrument(skip_all, fields(inline_message_id = input.inline_message_id, ?input.params))]
    async fn execute(self, input: DownloadInput<'_>) -> Result<Self::Output, Self::Err> {
        execute_audio(self, input).await
    }
}

impl<Messenger> Interactor<DownloadInput<'_>> for &DownloadPhoto<Messenger>
where
    Messenger: MessengerPort,
{
    type Output = bool;
    type Err = HandlerError;

    #[instrument(skip_all, fields(inline_message_id = input.inline_message_id, ?input.params))]
    async fn execute(self, input: DownloadInput<'_>) -> Result<Self::Output, Self::Err> {
        execute_photo(self, input).await
    }
}

async fn execute_video<Messenger>(interactor: &DownloadVideo<Messenger>, input: DownloadInput<'_>) -> Result<bool, HandlerError>
where
    Messenger: MessengerPort,
{
    let url = resolve_url(input.url, input.result_id);
    debug!("Got url");
    let locale = input.chat_cfg.locale();
    let link = t!("download.link", locale = locale.as_str());
    let link_label = input.link_is_visible.then_some(link.as_ref());

    let playlist_range = Range::default();
    let sections = match input.params.0.get("crop") {
        Some(raw_value) => Some(match Sections::from_str(raw_value) {
            Ok(val) => val,
            Err(err) => {
                error!(%err, "Parse sections error");
                let text = t!("download.error_parse_sections", locale = locale.as_str());
                let _ = progress::is_error_in_chosen_inline(
                    interactor.messenger.as_ref(),
                    Some(input.outcome),
                    input.inline_message_id,
                    &text,
                    &url,
                    Some(TextFormat::Html),
                )
                .await;
                return Ok(false);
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
            interactor
                .get_media
                .execute(get_media::GetMediaByURLInput {
                    outcome: input.outcome,
                    allow_mixed_album: false,
                    url: &url,
                    playlist_range: &playlist_range,
                    cache_search: url.as_str(),
                    domain: url.domain(),
                    audio_language: &audio_language,
                    sections: sections.as_ref(),
                    overwrite_cache,
                    skip_slideshow: input.skip_slideshow,
                    selected_media: None,
                    video_preferences: input.video_preferences,
                })
                .await
        }
    };
    match result {
        Ok(SingleCached {
            file_id,
            title,
            description,
            ..
        }) => {
            if let Err(err) = interactor
                .edit_media_by_id
                .execute(send_media::id::EditMediaInput {
                    outcome: input.outcome,
                    media_options: input.media_options,
                    inline_message_id: input.inline_message_id,
                    id: &file_id,
                    webpage_url: Some(&url),
                    link_label,
                    media_title: title.as_deref(),
                    description: description.as_ref(),
                })
                .await
            {
                error!(err = %interactor.error_formatter.format(&err), "Edit error");
                let text = progress::send_error(&err, locale.as_str(), &interactor.error_formatter, false).render(Some(&url), None);
                let _ = progress::is_error_in_chosen_inline(
                    interactor.messenger.as_ref(),
                    Some(input.outcome),
                    input.inline_message_id,
                    &text,
                    &url,
                    Some(TextFormat::Html),
                )
                .await;
                return Ok(false);
            }
            return Ok(true);
        }
        Ok(Playlist { mut cached, .. }) if !cached.is_empty() => {
            let media = cached.remove(0);
            let file_id = media.file_id;

            if let Err(err) = interactor
                .edit_media_by_id
                .execute(send_media::id::EditMediaInput {
                    outcome: input.outcome,
                    media_options: input.media_options,
                    inline_message_id: input.inline_message_id,
                    id: &file_id,
                    webpage_url: media.webpage_url.as_ref(),
                    link_label,
                    media_title: media.title.as_deref(),
                    description: media.description.as_ref(),
                })
                .await
            {
                error!(err = %interactor.error_formatter.format(&err), "Edit error");
                let text = progress::send_error(&err, locale.as_str(), &interactor.error_formatter, false).render(Some(&url), None);
                let _ = progress::is_error_in_chosen_inline(
                    interactor.messenger.as_ref(),
                    Some(input.outcome),
                    input.inline_message_id,
                    &text,
                    &url,
                    Some(TextFormat::Html),
                )
                .await;
                return Ok(false);
            }
            return Ok(true);
        }
        Ok(Playlist { mut uncached, .. }) if !uncached.is_empty() => {
            let mut errs = vec![];
            let (media, formats) = uncached.remove(0);

            let (download_input, mut err_receiver, progress_receiver) =
                media::DownloadMediaInput::new_with_progress(input.outcome, &url, &media, sections.as_ref(), formats);

            let download_res = progress::with_download_progress(
                interactor.download_media.execute(download_input),
                progress_receiver,
                |progress_str| {
                    progress::is_downloading_with_progress_in_chosen_inline(
                        interactor.messenger.as_ref(),
                        input.outcome,
                        input.inline_message_id,
                        progress_str,
                        locale.as_str(),
                    )
                },
            )
            .await;
            while let Some(err) = err_receiver.recv().await {
                errs.push(err);
            }

            let (media_for_upload, format, duration) = match download_res {
                Ok(Some(val)) => val,
                result => {
                    let message = progress::download_error(
                        &errs,
                        result.err().as_ref(),
                        interactor.cfg.yt_dlp.max_file_size,
                        locale.as_str(),
                        &interactor.error_formatter,
                    );
                    let _ = progress::is_error_in_chosen_inline(
                        interactor.messenger.as_ref(),
                        Some(input.outcome),
                        input.inline_message_id,
                        &message.render(Some(&url), None),
                        &url,
                        Some(TextFormat::Html),
                    )
                    .await;
                    return Ok(false);
                }
            };

            let file_id = match progress::send_with_status(
                interactor.upload_media.execute(send_media::upload::SendVideoInput {
                    outcome: input.outcome,
                    media_options: input.media_options,
                    target: UploadTarget::Staging {
                        chat_id: interactor.cfg.chat.receiver_chat_id,
                    },
                    media_for_upload,
                    name: media.title.as_deref().unwrap_or(media.id.as_ref()),
                    width: format.width,
                    height: format.height,
                    duration,
                    media_title: None,
                    description: None,
                    webpage_url: &media.webpage_url,
                    link_label: Some(&link),
                }),
                interactor.messenger.as_ref(),
                input.outcome,
                Some(EditTarget::InlineMessage {
                    inline_message_id: input.inline_message_id,
                }),
                locale.as_str(),
                None,
            )
            .await
            {
                Ok(uploaded) => String::from(uploaded.remote_id),
                Err(err) => {
                    error!(err = %interactor.error_formatter.format(&err), "Send error");
                    let _ = progress::is_error_in_chosen_inline(
                        interactor.messenger.as_ref(),
                        Some(input.outcome),
                        input.inline_message_id,
                        &progress::send_error(&err, locale.as_str(), &interactor.error_formatter, true).render(Some(&url), None),
                        &url,
                        Some(TextFormat::Html),
                    )
                    .await;
                    return Ok(false);
                }
            };

            if let Err(err) = interactor
                .edit_media_by_id
                .execute(send_media::id::EditMediaInput {
                    outcome: input.outcome,
                    media_options: input.media_options,
                    inline_message_id: input.inline_message_id,
                    id: &file_id,
                    webpage_url: Some(&media.webpage_url),
                    link_label,
                    media_title: media.display_title(),
                    description: media.description.as_ref(),
                })
                .await
            {
                error!(err = %interactor.error_formatter.format(&err), "Edit error");
                let text = progress::send_error(&err, locale.as_str(), &interactor.error_formatter, false).render(Some(&url), None);
                let _ = progress::is_error_in_chosen_inline(
                    interactor.messenger.as_ref(),
                    Some(input.outcome),
                    input.inline_message_id,
                    &text,
                    &url,
                    Some(TextFormat::Html),
                )
                .await;
                return Ok(false);
            }

            if !input.video_preferences.is_empty() && format.id.is_none() {
                return Ok(true);
            }
            if let Err(err) = interactor
                .add_downloaded_media
                .execute(downloaded_media::AddMediaInput {
                    file_id,
                    id: media.cache_id(format.id).to_owned(),
                    display_id: media.display_id.clone(),
                    title: media.title.clone(),
                    title_is_generated: media.has_generated_title(),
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
            return Ok(true);
        }
        Ok(Empty) => {
            warn!("Empty playlist");
            let _ = progress::is_error_in_chosen_inline(
                interactor.messenger.as_ref(),
                Some(input.outcome),
                input.inline_message_id,
                t!("download.playlist_empty", locale = locale.as_str()).as_ref(),
                &url,
                Some(TextFormat::Html),
            )
            .await;
        }
        Err(err) => {
            error!(err = %interactor.error_formatter.format(&err), "Get error");
            let text = progress::info_error(
                &err,
                "download.error_get_info",
                interactor.cfg.yt_dlp.max_file_size,
                locale.as_str(),
                &interactor.error_formatter,
            )
            .render(Some(&url), None);
            let _ = progress::is_error_in_chosen_inline(
                interactor.messenger.as_ref(),
                Some(input.outcome),
                input.inline_message_id,
                &text,
                &url,
                Some(TextFormat::Html),
            )
            .await;
        }
        _ => unreachable!("Incorrect branch"),
    }

    Ok(false)
}

async fn execute_audio<Messenger>(interactor: &DownloadAudio<Messenger>, input: DownloadInput<'_>) -> Result<bool, HandlerError>
where
    Messenger: MessengerPort,
{
    let url = resolve_url(input.url, input.result_id);
    debug!("Got url");
    let locale = input.chat_cfg.locale();
    let link = t!("download.link", locale = locale.as_str());
    let link_label = input.link_is_visible.then_some(link.as_ref());

    let playlist_range = Range::default();
    let sections = match input.params.0.get("crop") {
        Some(raw_value) => Some(match Sections::from_str(raw_value) {
            Ok(val) => val,
            Err(err) => {
                error!(%err, "Parse sections error");
                let text = t!("download.error_parse_sections", locale = locale.as_str());
                let _ = progress::is_error_in_chosen_inline(
                    interactor.messenger.as_ref(),
                    Some(input.outcome),
                    input.inline_message_id,
                    &text,
                    &url,
                    Some(TextFormat::Html),
                )
                .await;
                return Ok(false);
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
            interactor
                .get_media
                .execute(get_media::GetMediaByURLInput {
                    outcome: input.outcome,
                    allow_mixed_album: false,
                    url: &url,
                    playlist_range: &playlist_range,
                    cache_search: url.as_str(),
                    domain: url.domain(),
                    audio_language: &audio_language,
                    sections: sections.as_ref(),
                    overwrite_cache,
                    skip_slideshow: false,
                    selected_media: None,
                    video_preferences: VideoPreferences::default(),
                })
                .await
        }
    };
    match result {
        Ok(SingleCached {
            file_id,
            title,
            description,
            ..
        }) => {
            if let Err(err) = interactor
                .edit_media_by_id
                .execute(send_media::id::EditMediaInput {
                    outcome: input.outcome,
                    media_options: input.media_options,
                    inline_message_id: input.inline_message_id,
                    id: &file_id,
                    webpage_url: Some(&url),
                    link_label,
                    media_title: title.as_deref(),
                    description: description.as_ref(),
                })
                .await
            {
                error!(err = %interactor.error_formatter.format(&err), "Edit error");
                let text = progress::send_error(&err, locale.as_str(), &interactor.error_formatter, false).render(Some(&url), None);
                let _ = progress::is_error_in_chosen_inline(
                    interactor.messenger.as_ref(),
                    Some(input.outcome),
                    input.inline_message_id,
                    &text,
                    &url,
                    Some(TextFormat::Html),
                )
                .await;
                return Ok(false);
            }
            return Ok(true);
        }
        Ok(Playlist { mut cached, .. }) if !cached.is_empty() => {
            let media = cached.remove(0);
            let file_id = media.file_id;

            if let Err(err) = interactor
                .edit_media_by_id
                .execute(send_media::id::EditMediaInput {
                    outcome: input.outcome,
                    media_options: input.media_options,
                    inline_message_id: input.inline_message_id,
                    id: &file_id,
                    webpage_url: media.webpage_url.as_ref(),
                    link_label,
                    media_title: media.title.as_deref(),
                    description: media.description.as_ref(),
                })
                .await
            {
                error!(err = %interactor.error_formatter.format(&err), "Edit error");
                let text = progress::send_error(&err, locale.as_str(), &interactor.error_formatter, false).render(Some(&url), None);
                let _ = progress::is_error_in_chosen_inline(
                    interactor.messenger.as_ref(),
                    Some(input.outcome),
                    input.inline_message_id,
                    &text,
                    &url,
                    Some(TextFormat::Html),
                )
                .await;
                return Ok(false);
            }
            return Ok(true);
        }
        Ok(Playlist { mut uncached, .. }) if !uncached.is_empty() => {
            let mut errs = vec![];
            let (media, formats) = uncached.remove(0);

            let (download_input, mut err_receiver, progress_receiver) =
                media::DownloadMediaInput::new_with_progress(input.outcome, &url, &media, sections.as_ref(), formats);

            let download_res = progress::with_download_progress(
                interactor.download_media.execute(download_input),
                progress_receiver,
                |progress_str| {
                    progress::is_downloading_with_progress_in_chosen_inline(
                        interactor.messenger.as_ref(),
                        input.outcome,
                        input.inline_message_id,
                        progress_str,
                        locale.as_str(),
                    )
                },
            )
            .await;
            while let Some(err) = err_receiver.recv().await {
                errs.push(err);
            }

            let (audio, _) = match download_res {
                Ok(Some(val)) => val,
                result => {
                    let message = progress::download_error(
                        &errs,
                        result.err().as_ref(),
                        interactor.cfg.yt_dlp.max_file_size,
                        locale.as_str(),
                        &interactor.error_formatter,
                    );
                    let _ = progress::is_error_in_chosen_inline(
                        interactor.messenger.as_ref(),
                        Some(input.outcome),
                        input.inline_message_id,
                        &message.render(Some(&url), None),
                        &url,
                        Some(TextFormat::Html),
                    )
                    .await;
                    return Ok(false);
                }
            };

            let file_id = match progress::send_with_status(
                interactor.upload_media.execute(send_media::upload::SendAudioInput {
                    media_options: input.media_options,
                    outcome: input.outcome,
                    target: UploadTarget::Staging {
                        chat_id: interactor.cfg.chat.receiver_chat_id,
                    },
                    audio,
                    media_id: &media.id,
                    caption: None,
                    media_title: None,
                    description: None,
                    webpage_url: &media.webpage_url,
                    link_label: Some(&link),
                }),
                interactor.messenger.as_ref(),
                input.outcome,
                Some(EditTarget::InlineMessage {
                    inline_message_id: input.inline_message_id,
                }),
                locale.as_str(),
                None,
            )
            .await
            {
                Ok(uploaded) => String::from(uploaded.remote_id),
                Err(err) => {
                    error!(err = %interactor.error_formatter.format(&err), "Send error");
                    let _ = progress::is_error_in_chosen_inline(
                        interactor.messenger.as_ref(),
                        Some(input.outcome),
                        input.inline_message_id,
                        &progress::send_error(&err, locale.as_str(), &interactor.error_formatter, true).render(Some(&url), None),
                        &url,
                        Some(TextFormat::Html),
                    )
                    .await;
                    return Ok(false);
                }
            };

            if let Err(err) = interactor
                .edit_media_by_id
                .execute(send_media::id::EditMediaInput {
                    outcome: input.outcome,
                    media_options: input.media_options,
                    inline_message_id: input.inline_message_id,
                    id: &file_id,
                    webpage_url: Some(&media.webpage_url),
                    link_label,
                    media_title: media.display_title(),
                    description: media.description.as_ref(),
                })
                .await
            {
                error!(err = %interactor.error_formatter.format(&err), "Edit error");
                let text = progress::send_error(&err, locale.as_str(), &interactor.error_formatter, false).render(Some(&url), None);
                let _ = progress::is_error_in_chosen_inline(
                    interactor.messenger.as_ref(),
                    Some(input.outcome),
                    input.inline_message_id,
                    &text,
                    &url,
                    Some(TextFormat::Html),
                )
                .await;
                return Ok(false);
            }

            if let Err(err) = interactor
                .add_downloaded_media
                .execute(downloaded_media::AddMediaInput {
                    file_id,
                    id: media.cache_id(None).to_owned(),
                    display_id: media.display_id.clone(),
                    title: media.title.clone(),
                    title_is_generated: media.has_generated_title(),
                    description: media.description.clone(),
                    media_format_id: None,
                    domain: media.webpage_url.host_str().map(ToOwned::to_owned),
                    audio_language: audio_language.clone(),
                    sections: sections.clone(),
                    overwrite_cache,
                })
                .await
            {
                error!(%err, "Add error");
            }
            return Ok(true);
        }
        Ok(Empty) => {
            warn!("Empty playlist");
            let _ = progress::is_error_in_chosen_inline(
                interactor.messenger.as_ref(),
                Some(input.outcome),
                input.inline_message_id,
                t!("download.playlist_empty", locale = locale.as_str()).as_ref(),
                &url,
                Some(TextFormat::Html),
            )
            .await;
        }
        Err(err) => {
            error!(err = %interactor.error_formatter.format(&err), "Get error");
            let text = progress::info_error(
                &err,
                "download.error_get_info",
                interactor.cfg.yt_dlp.max_file_size,
                locale.as_str(),
                &interactor.error_formatter,
            )
            .render(Some(&url), None);
            let _ = progress::is_error_in_chosen_inline(
                interactor.messenger.as_ref(),
                Some(input.outcome),
                input.inline_message_id,
                &text,
                &url,
                Some(TextFormat::Html),
            )
            .await;
        }
        _ => unreachable!("Incorrect branch"),
    }

    Ok(false)
}

async fn execute_photo<Messenger>(interactor: &DownloadPhoto<Messenger>, input: DownloadInput<'_>) -> Result<bool, HandlerError>
where
    Messenger: MessengerPort,
{
    let url = resolve_url(input.url, input.result_id);
    debug!("Got url");
    let locale = input.chat_cfg.locale();
    let link = t!("download.link", locale = locale.as_str());
    let link_label = input.link_is_visible.then_some(link.as_ref());

    let playlist_range = Range::default();
    let overwrite_cache = input.params.get_bool("overwrite");

    let result = match input.prefetched {
        Some(result) => Ok(result),
        None => {
            interactor
                .get_media
                .execute(get_media::GetMediaByURLInput {
                    outcome: input.outcome,
                    allow_mixed_album: false,
                    url: &url,
                    playlist_range: &playlist_range,
                    cache_search: url.as_str(),
                    domain: url.domain(),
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
    match result {
        Ok(SingleCached {
            file_id,
            title,
            description,
            ..
        }) => {
            if let Err(err) = interactor
                .edit_media_by_id
                .execute(send_media::id::EditMediaInput {
                    outcome: input.outcome,
                    media_options: input.media_options,
                    inline_message_id: input.inline_message_id,
                    id: &file_id,
                    webpage_url: Some(&url),
                    link_label,
                    media_title: title.as_deref(),
                    description: description.as_ref(),
                })
                .await
            {
                error!(err = %interactor.error_formatter.format(&err), "Edit error");
                let text = progress::send_error(&err, locale.as_str(), &interactor.error_formatter, false).render(Some(&url), None);
                let _ = progress::is_error_in_chosen_inline(
                    interactor.messenger.as_ref(),
                    Some(input.outcome),
                    input.inline_message_id,
                    &text,
                    &url,
                    Some(TextFormat::Html),
                )
                .await;
                return Ok(false);
            }
            return Ok(true);
        }
        Ok(Playlist { mut cached, .. }) if !cached.is_empty() => {
            let media = cached.remove(0);
            if let Err(err) = interactor
                .edit_media_by_id
                .execute(send_media::id::EditMediaInput {
                    outcome: input.outcome,
                    media_options: input.media_options,
                    inline_message_id: input.inline_message_id,
                    id: &media.file_id,
                    webpage_url: media.webpage_url.as_ref(),
                    link_label,
                    media_title: media.title.as_deref(),
                    description: media.description.as_ref(),
                })
                .await
            {
                error!(err = %interactor.error_formatter.format(&err), "Edit error");
                let text = progress::send_error(&err, locale.as_str(), &interactor.error_formatter, false).render(Some(&url), None);
                let _ = progress::is_error_in_chosen_inline(
                    interactor.messenger.as_ref(),
                    Some(input.outcome),
                    input.inline_message_id,
                    &text,
                    &url,
                    Some(TextFormat::Html),
                )
                .await;
                return Ok(false);
            }
            return Ok(true);
        }
        Ok(Playlist { mut uncached, .. }) if !uncached.is_empty() => {
            let (media, _formats) = uncached.remove(0);
            let Some(photo_url) = media.direct_url.as_ref() else {
                error!("Photo URL is missing in downloader response");
                let _ = progress::is_error_in_chosen_inline(
                    interactor.messenger.as_ref(),
                    Some(input.outcome),
                    input.inline_message_id,
                    &t!("download.photo_missing", locale = locale.as_str()),
                    &url,
                    Some(TextFormat::Html),
                )
                .await;
                return Ok(false);
            };

            let file_id = match interactor
                .upload_media
                .execute(send_media::upload::SendPhotoUrlInput {
                    outcome: input.outcome,
                    media_options: input.media_options,
                    target: UploadTarget::Staging {
                        chat_id: interactor.cfg.chat.receiver_chat_id,
                    },
                    photo_url,
                    media_title: None,
                    description: None,
                    webpage_url: &media.webpage_url,
                    link_label: Some(&link),
                })
                .await
            {
                Ok(uploaded) => String::from(uploaded.remote_id),
                Err(err) => {
                    error!(err = %interactor.error_formatter.format(&err), "Send error");
                    let _ = progress::is_error_in_chosen_inline(
                        interactor.messenger.as_ref(),
                        Some(input.outcome),
                        input.inline_message_id,
                        &progress::send_error(&err, locale.as_str(), &interactor.error_formatter, true).render(Some(&url), None),
                        &url,
                        Some(TextFormat::Html),
                    )
                    .await;
                    return Ok(false);
                }
            };

            if let Err(err) = interactor
                .edit_media_by_id
                .execute(send_media::id::EditMediaInput {
                    outcome: input.outcome,
                    media_options: input.media_options,
                    inline_message_id: input.inline_message_id,
                    id: &file_id,
                    webpage_url: Some(&media.webpage_url),
                    link_label,
                    media_title: media.display_title(),
                    description: media.description.as_ref(),
                })
                .await
            {
                error!(err = %interactor.error_formatter.format(&err), "Edit error");
                let text = progress::send_error(&err, locale.as_str(), &interactor.error_formatter, false).render(Some(&url), None);
                let _ = progress::is_error_in_chosen_inline(
                    interactor.messenger.as_ref(),
                    Some(input.outcome),
                    input.inline_message_id,
                    &text,
                    &url,
                    Some(TextFormat::Html),
                )
                .await;
                return Ok(false);
            }

            if let Err(err) = interactor
                .add_downloaded_media
                .execute(downloaded_media::AddMediaInput {
                    file_id,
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
            return Ok(true);
        }
        Ok(Empty) => {
            warn!("No media");
            let _ = progress::is_error_in_chosen_inline(
                interactor.messenger.as_ref(),
                Some(input.outcome),
                input.inline_message_id,
                t!("download.no_media_found", locale = locale.as_str()).as_ref(),
                &url,
                None,
            )
            .await;
        }
        Err(err) => {
            error!(err = %interactor.error_formatter.format(&err), "Get error");
            let text = progress::info_error(
                &err,
                "download.error_get_media",
                interactor.cfg.yt_dlp.max_file_size,
                locale.as_str(),
                &interactor.error_formatter,
            )
            .render(Some(&url), None);
            let _ = progress::is_error_in_chosen_inline(
                interactor.messenger.as_ref(),
                Some(input.outcome),
                input.inline_message_id,
                &text,
                &url,
                Some(TextFormat::Html),
            )
            .await;
        }
        _ => unreachable!("Incorrect branch"),
    }

    Ok(false)
}

pub(crate) fn resolve_url(url: Option<&Url>, result_id: &str) -> Url {
    if let Some(url) = url {
        return url.clone();
    }

    let (_, video_id) = result_id.split_once('_').expect("Incorrect inline message ID");
    Url::parse(&format!("https://www.youtube.com/watch?v={video_id}")).expect("Invalid inline YouTube URL")
}

// Inline auto: classify the link (video -> audio -> photo), then run that type's inline downloader.
pub struct DownloadAuto<Messenger> {
    post: Arc<post::Display<Messenger>>,
    audio_first: Arc<AudioFirstConfig>,
    get_video: Arc<get_media::GetVideoByURL>,
    get_audio: Arc<get_media::GetAudioByURL>,
    get_photo: Arc<get_media::GetPhotoByURL>,
    video: Arc<DownloadVideo<Messenger>>,
    audio: Arc<DownloadAudio<Messenger>>,
    photo: Arc<DownloadPhoto<Messenger>>,
}

impl<Messenger> DownloadAuto<Messenger> {
    #[allow(clippy::too_many_arguments)]
    #[must_use]
    pub const fn new(
        post: Arc<post::Display<Messenger>>,
        audio_first: Arc<AudioFirstConfig>,
        get_video: Arc<get_media::GetVideoByURL>,
        get_audio: Arc<get_media::GetAudioByURL>,
        get_photo: Arc<get_media::GetPhotoByURL>,
        video: Arc<DownloadVideo<Messenger>>,
        audio: Arc<DownloadAudio<Messenger>>,
        photo: Arc<DownloadPhoto<Messenger>>,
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

impl<Messenger> Interactor<DownloadInput<'_>> for &DownloadAuto<Messenger>
where
    Messenger: MessengerPort,
{
    type Output = auto::AutoResult;
    type Err = HandlerError;

    #[instrument(skip_all, fields(inline_message_id = input.inline_message_id, result_id = input.result_id))]
    async fn execute(self, input: DownloadInput<'_>) -> Result<Self::Output, Self::Err> {
        debug!("Got inline auto");

        let url = resolve_url(input.url, input.result_id);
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

        let (media_type, prefetched) = auto::classify(
            input.outcome,
            self.get_video.as_ref(),
            self.get_audio.as_ref(),
            self.get_photo.as_ref(),
            &url,
            &playlist_range,
            sections.as_ref(),
            &audio_language,
            overwrite_cache,
            input.video_preferences,
            auto::is_audio_first(&self.audio_first, &url),
            false,
        )
        .await;

        let Some(mut result) = prefetched else {
            return Ok(auto::AutoResult::NoMedia);
        };
        let link = input
            .link_is_visible
            .then(|| t!("download.link", locale = input.chat_cfg.locale().as_str()));
        let caption = if let Some(url) = input.url {
            self.post
                .prepare_media(
                    post::MetadataInput {
                        outcome: input.outcome,
                        url,
                        audio_language: input.params.0.get("lang").map(String::as_str),
                        link_label: link.as_deref(),
                    },
                    &mut result,
                    false,
                    input.media_options,
                )
                .await
        } else {
            None
        };
        let input = DownloadInput {
            prefetched: Some(result),
            ..input
        };
        let outcome = input.outcome;
        let inline_message_id = input.inline_message_id;
        let sent = match media_type {
            MediaType::Video => self.video.execute(input).await?,
            MediaType::Audio => self.audio.execute(input).await?,
            MediaType::Photo => self.photo.execute(input).await?,
        };
        if let Some(caption) = caption.filter(|_| sent) {
            self.post
                .edit_caption(outcome, EditTarget::InlineMessage { inline_message_id }, &caption)
                .await;
        }
        Ok(auto::AutoResult::Handled)
    }
}
