use crate::{
    entities::{ChatConfig, MediaOptions, OwnChatConfig, Params},
    interactors::{enqueue_download, video, Interactor as _},
    services::messenger::MessengerPort,
    value_objects::{video_preferences::VideoPreferences, MediaType},
};

use froodi::Inject;
use telers::{
    event::{telegram::HandlerResult, EventReturn},
    types::Message,
    Extension,
};
use tracing::instrument;
use url::Url;

#[instrument(skip_all, fields(%message_id = message.message_id(), %url = url.as_str(), ?params))]
pub async fn download<Messenger>(
    message: Message,
    params: Params,
    Extension(url): Extension<Url>,
    Extension(media_options): Extension<MediaOptions>,
    Extension(chat_cfg): Extension<ChatConfig>,
    Extension(OwnChatConfig(own_chat_cfg)): Extension<OwnChatConfig>,
    Inject(interactor): Inject<enqueue_download::EnqueueCommandDownload<Messenger>>,
) -> HandlerResult
where
    Messenger: MessengerPort,
{
    interactor
        .execute(enqueue_download::EnqueueCommandInput {
            media_type: MediaType::Video,
            chat_id: message.chat().id(),
            message_id: message.message_id(),
            media_options: media_options.with_caption_preferences(own_chat_cfg.as_ref()),
            url: &url,
            params: &params,
            chat_cfg: &chat_cfg,
            link_is_visible: own_chat_cfg.as_ref().is_some_and(|chat_cfg| chat_cfg.link_is_visible),
            video_preferences: own_chat_cfg
                .as_ref()
                .map_or(VideoPreferences::default(), |chat_cfg| chat_cfg.video_preferences),
            progress_message_id: None,
            base_text: None,
            auto: false,
            quiet: false,
        })
        .await?;
    Ok(EventReturn::Finish)
}

#[instrument(skip_all, fields(%message_id = message.message_id(), %url = url.as_str(), ?params))]
pub async fn download_auto<Messenger>(
    message: Message,
    params: Params,
    Extension(url): Extension<Url>,
    Extension(media_options): Extension<MediaOptions>,
    Extension(chat_cfg): Extension<ChatConfig>,
    Extension(OwnChatConfig(own_chat_cfg)): Extension<OwnChatConfig>,
    Inject(interactor): Inject<enqueue_download::EnqueueCommandDownload<Messenger>>,
) -> HandlerResult
where
    Messenger: MessengerPort,
{
    interactor
        .execute(enqueue_download::EnqueueCommandInput {
            media_type: MediaType::Video,
            chat_id: message.chat().id(),
            message_id: message.message_id(),
            media_options: media_options.with_caption_preferences(own_chat_cfg.as_ref()),
            url: &url,
            params: &params,
            chat_cfg: &chat_cfg,
            link_is_visible: own_chat_cfg.as_ref().is_some_and(|chat_cfg| chat_cfg.link_is_visible),
            video_preferences: own_chat_cfg
                .as_ref()
                .map_or(VideoPreferences::default(), |chat_cfg| chat_cfg.video_preferences),
            progress_message_id: None,
            base_text: None,
            auto: true,
            quiet: false,
        })
        .await?;
    Ok(EventReturn::Finish)
}

#[instrument(skip_all, fields(%message_id = message.message_id(), %url = url.as_str(), ?params))]
pub async fn download_auto_quiet<Messenger>(
    message: Message,
    params: Params,
    Extension(url): Extension<Url>,
    Extension(media_options): Extension<MediaOptions>,
    Extension(chat_cfg): Extension<ChatConfig>,
    Extension(OwnChatConfig(own_chat_cfg)): Extension<OwnChatConfig>,
    Inject(interactor): Inject<enqueue_download::EnqueueCommandDownload<Messenger>>,
) -> HandlerResult
where
    Messenger: MessengerPort,
{
    interactor
        .execute(enqueue_download::EnqueueCommandInput {
            media_type: MediaType::Video,
            chat_id: message.chat().id(),
            message_id: message.message_id(),
            media_options: media_options.with_caption_preferences(own_chat_cfg.as_ref()),
            url: &url,
            params: &params,
            chat_cfg: &chat_cfg,
            link_is_visible: own_chat_cfg.as_ref().is_some_and(|chat_cfg| chat_cfg.link_is_visible),
            video_preferences: own_chat_cfg
                .as_ref()
                .map_or(VideoPreferences::default(), |chat_cfg| chat_cfg.video_preferences),
            progress_message_id: None,
            base_text: None,
            auto: true,
            quiet: true,
        })
        .await?;
    Ok(EventReturn::Finish)
}

#[instrument(skip_all, fields(%message_id = message.message_id()))]
pub async fn random<Messenger>(
    message: Message,
    params: Params,
    Extension(OwnChatConfig(own_chat_cfg)): Extension<OwnChatConfig>,
    Inject(interactor): Inject<video::Random<Messenger>>,
) -> HandlerResult
where
    Messenger: MessengerPort,
{
    interactor
        .execute(video::RandomInput {
            media_options: MediaOptions::default().with_caption_preferences(own_chat_cfg.as_ref()),
            message_id: message.message_id(),
            chat_id: message.chat().id(),
            params: &params,
        })
        .await?;
    Ok(EventReturn::Finish)
}
