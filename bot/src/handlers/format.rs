use froodi::Inject;
use telers::{
    callback_data::CallbackData as _,
    event::{telegram::HandlerResult, EventReturn},
    types::{CallbackQuery, MaybeInaccessibleMessage, Message, RichBlock},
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
    value_objects::{
        format::{SelectFormat, SetVideoPreference},
        menu::{OpenScreen, Screen},
    },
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
            message_id: Some(message.message_id()),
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
            message_id: query.message.as_deref().map(MaybeInaccessibleMessage::message_id),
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
            back_to: preferences_back_screen(&query),
            chat_cfg: &chat_cfg,
        })
        .await?;
    Ok(EventReturn::Finish)
}

fn rich_message_id(query: &CallbackQuery) -> Option<i64> {
    let message = query.message.as_deref()?;
    message.rich_message().map(|_| message.message_id())
}

fn preferences_back_screen(query: &CallbackQuery) -> Screen {
    let Some(RichBlock::Buttons(footer)) = query
        .message
        .as_deref()
        .and_then(MaybeInaccessibleMessage::rich_message)
        .and_then(|message| message.blocks.last())
    else {
        return Screen::Main;
    };
    footer
        .buttons
        .iter()
        .filter_map(|button| button.callback_data.as_deref())
        .filter_map(|data| OpenScreen::unpack(data).ok())
        .map(|callback| callback.screen)
        .find(|screen| matches!(screen, Screen::Main | Screen::Settings))
        .unwrap_or(Screen::Main)
}

#[cfg(test)]
mod tests {
    use super::*;
    use telers::types::{ChatPrivate, MessageRichMessage, RichBlockButtons, RichMessage, RichMessageButton, User};

    #[test]
    fn preference_callbacks_keep_the_previous_screen() {
        let query = CallbackQuery::new("synthetic", User::new(1, false, "Synthetic user"), "synthetic");
        for (callback_data, expected) in [
            (None, Screen::Main),
            (Some("open:main"), Screen::Main),
            (Some("open:settings"), Screen::Settings),
        ] {
            let blocks =
                callback_data.map(|data| RichBlock::Buttons(RichBlockButtons::new([RichMessageButton::new("Back").callback_data(data)])));
            let message = Message::RichMessage(MessageRichMessage::new(2, 1, ChatPrivate::new(1), RichMessage::new(blocks)));
            assert_eq!(preferences_back_screen(&query.clone().message(message)), expected);
        }
    }
}
