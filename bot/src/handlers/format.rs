use froodi::Inject;
use telers::{
    event::{telegram::HandlerResult, EventReturn},
    types::{CallbackQuery, MaybeInaccessibleMessage, Message},
    Extension,
};
use tracing::instrument;
use url::Url;

use super::menu::{callback_access_input, message_access_input};

use crate::{
    entities::{MediaOptions, OwnChatConfig, Params},
    interactors::{
        format::{self, preferences},
        menu::Fsm,
        Interactor as _,
    },
    services::messenger::MessengerPort,
    value_objects::format::{SelectFormat, SetVideoPreference},
};

#[instrument(skip_all)]
pub async fn open<Messenger>(
    message: Message,
    params: Params,
    url: Option<Extension<Url>>,
    media_options: Option<Extension<MediaOptions>>,
    Extension(OwnChatConfig(chat_cfg)): Extension<OwnChatConfig>,
    fsm: Fsm,
    Inject(interactor): Inject<format::Open<Messenger>>,
) -> HandlerResult
where
    Messenger: MessengerPort,
{
    let Some(chat_cfg) = chat_cfg else {
        return Ok(EventReturn::Finish);
    };
    interactor
        .execute(format::OpenInput {
            access: message_access_input(&message),
            message_id: message.message_id(),
            url: url.as_ref().map(|url| &url.0),
            media_options: media_options.map(|options| options.0).unwrap_or_default(),
            params: &params,
            chat_cfg: &chat_cfg,
            fsm: &fsm,
        })
        .await?;
    Ok(EventReturn::Finish)
}

#[instrument(skip_all)]
pub async fn select<Messenger>(
    query: CallbackQuery,
    data: SelectFormat,
    Extension(OwnChatConfig(chat_cfg)): Extension<OwnChatConfig>,
    fsm: Fsm,
    Inject(interactor): Inject<format::Select<Messenger>>,
) -> HandlerResult
where
    Messenger: MessengerPort,
{
    let (Some(chat_cfg), Some(access)) = (chat_cfg, callback_access_input(&query)) else {
        return Ok(EventReturn::Finish);
    };
    interactor
        .execute(format::SelectInput {
            access,
            rich_message_id: rich_message_id(&query),
            data: &data,
            chat_cfg: &chat_cfg,
            fsm: &fsm,
        })
        .await?;
    Ok(EventReturn::Finish)
}

#[instrument(skip_all)]
pub async fn open_preferences<Messenger>(
    message: Message,
    Extension(OwnChatConfig(chat_cfg)): Extension<OwnChatConfig>,
    Inject(interactor): Inject<preferences::Open<Messenger>>,
) -> HandlerResult
where
    Messenger: MessengerPort,
{
    let Some(chat_cfg) = chat_cfg else {
        return Ok(EventReturn::Finish);
    };
    interactor
        .execute(preferences::OpenInput {
            access: message_access_input(&message),
            reply_to_message_id: Some(message.message_id()).filter(|&id| id > 0),
            chat_cfg: &chat_cfg,
        })
        .await?;
    Ok(EventReturn::Finish)
}

#[instrument(skip_all)]
pub async fn open_preferences_from_menu<Messenger>(
    query: CallbackQuery,
    Extension(OwnChatConfig(chat_cfg)): Extension<OwnChatConfig>,
    Inject(interactor): Inject<preferences::Open<Messenger>>,
) -> HandlerResult
where
    Messenger: MessengerPort,
{
    let (Some(chat_cfg), Some(access)) = (chat_cfg, callback_access_input(&query)) else {
        return Ok(EventReturn::Finish);
    };
    interactor
        .execute(preferences::OpenInput {
            access,
            reply_to_message_id: query
                .message
                .as_deref()
                .map(MaybeInaccessibleMessage::message_id)
                .filter(|&id| id > 0),
            chat_cfg: &chat_cfg,
        })
        .await?;
    Ok(EventReturn::Finish)
}

#[instrument(skip_all)]
pub async fn set_preference<Messenger>(
    query: CallbackQuery,
    data: SetVideoPreference,
    Extension(OwnChatConfig(chat_cfg)): Extension<OwnChatConfig>,
    Inject(interactor): Inject<preferences::Set<Messenger>>,
) -> HandlerResult
where
    Messenger: MessengerPort,
{
    let (Some(chat_cfg), Some(access)) = (chat_cfg, callback_access_input(&query)) else {
        return Ok(EventReturn::Finish);
    };
    interactor
        .execute(preferences::SetInput {
            access,
            rich_message_id: rich_message_id(&query),
            action: data.action,
            chat_cfg: &chat_cfg,
        })
        .await?;
    Ok(EventReturn::Finish)
}

fn rich_message_id(query: &CallbackQuery) -> Option<i64> {
    let message = query.message.as_deref()?;
    message.rich_message().map(|_| message.message_id())
}
