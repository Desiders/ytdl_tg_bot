use froodi::Inject;
use telers::{
    enums::ChatType,
    event::{telegram::HandlerResult, EventReturn},
    types::{CallbackQuery, MaybeInaccessibleMessage, Message},
    Extension,
};
use tracing::instrument;
use url::Url;

use super::menu::{callback_access_input, message_access_input};

use crate::{
    entities::{ChatConfig, OwnChatConfig, Params},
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
    Extension(chat_cfg): Extension<ChatConfig>,
    fsm: Fsm,
    Inject(interactor): Inject<format::Open<Messenger>>,
) -> HandlerResult
where
    Messenger: MessengerPort,
{
    interactor
        .execute(format::OpenInput {
            chat_id: message.chat().id(),
            message_id: message.message_id(),
            is_private: ChatType::from(message.chat()) == ChatType::Private,
            progress_message_id: None,
            force_refresh: false,
            url: url.as_ref().map(|url| &url.0),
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
    let Some(message) = query.message.as_deref() else {
        return Ok(EventReturn::Finish);
    };
    let Some(chat_cfg) = chat_cfg else {
        return Ok(EventReturn::Finish);
    };
    interactor
        .execute(format::SelectInput {
            chat_id: message.chat().id(),
            user_id: query.from.id,
            message_id: message.message_id(),
            callback_id: &query.id,
            data: &data,
            locale: chat_cfg.locale(),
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
    let rich_message_id = query
        .message
        .as_deref()
        .and_then(|message| message.rich_message().map(|_| message.message_id()));
    interactor
        .execute(preferences::SetInput {
            access,
            rich_message_id,
            action: data.action,
            chat_cfg: &chat_cfg,
        })
        .await?;
    Ok(EventReturn::Finish)
}
