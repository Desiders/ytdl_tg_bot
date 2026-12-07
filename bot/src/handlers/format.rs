use froodi::Inject;
use telers::{
    callback_data::CallbackData as _,
    enums::ChatType,
    event::{telegram::HandlerResult, EventReturn},
    types::{CallbackQuery, Message},
    Extension,
};
use tracing::instrument;
use url::Url;

use crate::{
    entities::{ChatConfig, OwnChatConfig, Params},
    interactors::{format, Interactor as _},
    services::messenger::{telegram::selected_menu_button, MessengerPort},
    value_objects::format::{Action, SelectFormat},
};

#[instrument(skip_all)]
pub async fn open<Messenger>(
    message: Message,
    params: Params,
    url: Option<Extension<Url>>,
    Extension(chat_cfg): Extension<ChatConfig>,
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
        })
        .await?;
    Ok(EventReturn::Finish)
}

#[instrument(skip_all)]
pub async fn select<Messenger>(
    query: CallbackQuery,
    data: SelectFormat,
    Extension(OwnChatConfig(chat_cfg)): Extension<OwnChatConfig>,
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
    let current_choice = selected_menu_button(message)
        .and_then(|value| SelectFormat::unpack(value).ok())
        .filter(|selected| selected.session == data.session)
        .and_then(|selected| match selected.action {
            Action::Choose(choice) => Some(choice),
            _ => None,
        });
    interactor
        .execute(format::SelectInput {
            chat_id: message.chat().id(),
            user_id: query.from.id,
            message_id: message.message_id(),
            callback_id: &query.id,
            data: &data,
            current_choice,
            locale: chat_cfg.locale(),
        })
        .await?;
    Ok(EventReturn::Finish)
}
