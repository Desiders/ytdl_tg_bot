use crate::{
    entities::{ChatConfigExcludeDomains, OwnChatConfig},
    filters::get_host_from_text,
    interactors::{menu, Interactor as _},
    services::{
        menu_access::MenuAccessInput,
        messenger::{EphemeralMessage, MenuMessage, MessengerPort},
    },
    value_objects::{
        menu::{DeleteDomain, MediaVisibility, OpenScreen, Screen, SetLanguage},
        ChatType,
    },
};

use froodi::Inject;
use telers::{
    enums,
    event::{telegram::HandlerResult, EventReturn},
    types::{CallbackQuery, Chat, Message},
    Extension,
};
use tracing::instrument;

#[instrument(skip_all)]
pub async fn open_main<Messenger>(
    message: Message,
    Extension(OwnChatConfig(own_chat_cfg)): Extension<OwnChatConfig>,
    Extension(exclude_domains): Extension<ChatConfigExcludeDomains>,
    fsm: menu::Fsm,
    Inject(interactor): Inject<menu::OpenMenu<Messenger>>,
) -> HandlerResult
where
    Messenger: MessengerPort,
{
    let Some(chat_cfg) = own_chat_cfg.as_ref() else {
        return Ok(EventReturn::Finish);
    };

    interactor
        .execute(menu::OpenMenuInput {
            access: message_access_input(&message),
            target: send_target(&message),
            screen: Screen::Main,
            notice: None,
            chat_cfg,
            exclude_domains: &exclude_domains,
            fsm: &fsm,
        })
        .await?;
    Ok(EventReturn::Finish)
}

#[instrument(skip_all)]
pub async fn open_help<Messenger>(
    message: Message,
    Extension(OwnChatConfig(own_chat_cfg)): Extension<OwnChatConfig>,
    Extension(exclude_domains): Extension<ChatConfigExcludeDomains>,
    fsm: menu::Fsm,
    Inject(interactor): Inject<menu::OpenMenu<Messenger>>,
) -> HandlerResult
where
    Messenger: MessengerPort,
{
    let Some(chat_cfg) = own_chat_cfg.as_ref() else {
        return Ok(EventReturn::Finish);
    };

    interactor
        .execute(menu::OpenMenuInput {
            access: message_access_input(&message),
            target: send_target(&message),
            screen: Screen::Help,
            notice: None,
            chat_cfg,
            exclude_domains: &exclude_domains,
            fsm: &fsm,
        })
        .await?;
    Ok(EventReturn::Finish)
}

#[instrument(skip_all)]
pub async fn open_stats<Messenger>(
    message: Message,
    Extension(OwnChatConfig(own_chat_cfg)): Extension<OwnChatConfig>,
    Extension(exclude_domains): Extension<ChatConfigExcludeDomains>,
    fsm: menu::Fsm,
    Inject(interactor): Inject<menu::OpenMenu<Messenger>>,
) -> HandlerResult
where
    Messenger: MessengerPort,
{
    let Some(chat_cfg) = own_chat_cfg.as_ref() else {
        return Ok(EventReturn::Finish);
    };

    interactor
        .execute(menu::OpenMenuInput {
            access: message_access_input(&message),
            target: send_target(&message),
            screen: Screen::Stats,
            notice: None,
            chat_cfg,
            exclude_domains: &exclude_domains,
            fsm: &fsm,
        })
        .await?;
    Ok(EventReturn::Finish)
}

#[instrument(skip_all)]
pub async fn open_language<Messenger>(
    message: Message,
    Extension(OwnChatConfig(own_chat_cfg)): Extension<OwnChatConfig>,
    Extension(exclude_domains): Extension<ChatConfigExcludeDomains>,
    fsm: menu::Fsm,
    Inject(interactor): Inject<menu::OpenMenu<Messenger>>,
) -> HandlerResult
where
    Messenger: MessengerPort,
{
    let Some(chat_cfg) = own_chat_cfg.as_ref() else {
        return Ok(EventReturn::Finish);
    };

    interactor
        .execute(menu::OpenMenuInput {
            access: message_access_input(&message),
            target: send_target(&message),
            screen: Screen::Language,
            notice: None,
            chat_cfg,
            exclude_domains: &exclude_domains,
            fsm: &fsm,
        })
        .await?;
    Ok(EventReturn::Finish)
}

#[instrument(skip_all)]
pub async fn add_domain<Messenger>(
    message: Message,
    Extension(OwnChatConfig(own_chat_cfg)): Extension<OwnChatConfig>,
    Extension(exclude_domains): Extension<ChatConfigExcludeDomains>,
    fsm: menu::Fsm,
    Inject(interactor): Inject<menu::AddMenuDomain<Messenger>>,
) -> HandlerResult
where
    Messenger: MessengerPort,
{
    let Some(chat_cfg) = own_chat_cfg.as_ref() else {
        return Ok(EventReturn::Finish);
    };

    let host = message.text().and_then(get_host_from_text).map(|host| host.to_string());
    interactor
        .execute(menu::AddMenuDomainInput {
            access: message_access_input(&message),
            target: send_target(&message),
            host: host.as_deref(),
            chat_cfg,
            exclude_domains: &exclude_domains,
            fsm: &fsm,
        })
        .await?;
    Ok(EventReturn::Finish)
}

#[instrument(skip_all)]
pub async fn open_screen<Messenger>(
    query: CallbackQuery,
    data: OpenScreen,
    Extension(OwnChatConfig(own_chat_cfg)): Extension<OwnChatConfig>,
    Extension(exclude_domains): Extension<ChatConfigExcludeDomains>,
    fsm: menu::Fsm,
    Inject(interactor): Inject<menu::OpenMenu<Messenger>>,
) -> HandlerResult
where
    Messenger: MessengerPort,
{
    let Some(chat_cfg) = own_chat_cfg.as_ref() else {
        return Ok(EventReturn::Finish);
    };

    let Some(access) = callback_access_input(&query) else {
        return Ok(EventReturn::Finish);
    };
    let Some(target) = edit_target(&query) else {
        return Ok(EventReturn::Finish);
    };
    interactor
        .execute(menu::OpenMenuInput {
            access,
            target,
            screen: data.screen,
            notice: None,
            chat_cfg,
            exclude_domains: &exclude_domains,
            fsm: &fsm,
        })
        .await?;
    Ok(EventReturn::Finish)
}

#[instrument(skip_all)]
pub async fn set_language<Messenger>(
    query: CallbackQuery,
    data: SetLanguage,
    Extension(OwnChatConfig(own_chat_cfg)): Extension<OwnChatConfig>,
    Extension(exclude_domains): Extension<ChatConfigExcludeDomains>,
    fsm: menu::Fsm,
    Inject(interactor): Inject<menu::SetMenuLanguage<Messenger>>,
) -> HandlerResult
where
    Messenger: MessengerPort,
{
    let Some(chat_cfg) = own_chat_cfg.as_ref() else {
        return Ok(EventReturn::Finish);
    };

    let Some(access) = callback_access_input(&query) else {
        return Ok(EventReturn::Finish);
    };
    let Some(target) = edit_target(&query) else {
        return Ok(EventReturn::Finish);
    };
    interactor
        .execute(menu::SetMenuLanguageInput {
            access,
            target,
            locale: data.locale,
            button_text: callback_button_text(&query),
            chat_cfg,
            exclude_domains: &exclude_domains,
            fsm: &fsm,
        })
        .await?;
    Ok(EventReturn::Finish)
}

#[instrument(skip_all)]
pub async fn set_media_visibility<Messenger, Data>(
    query: CallbackQuery,
    data: Data,
    Extension(OwnChatConfig(own_chat_cfg)): Extension<OwnChatConfig>,
    Extension(exclude_domains): Extension<ChatConfigExcludeDomains>,
    fsm: menu::Fsm,
    Inject(interactor): Inject<menu::SetMenuMediaVisibility<Messenger>>,
) -> HandlerResult
where
    Messenger: MessengerPort,
    Data: Into<MediaVisibility> + Send,
{
    let Some(chat_cfg) = own_chat_cfg.as_ref() else {
        return Ok(EventReturn::Finish);
    };

    let Some(access) = callback_access_input(&query) else {
        return Ok(EventReturn::Finish);
    };
    let Some(target) = edit_target(&query) else {
        return Ok(EventReturn::Finish);
    };
    interactor
        .execute(menu::SetMenuMediaVisibilityInput {
            access,
            target,
            setting: data.into(),
            chat_cfg,
            exclude_domains: &exclude_domains,
            fsm: &fsm,
        })
        .await?;
    Ok(EventReturn::Finish)
}

#[instrument(skip_all)]
pub async fn remove_domain<Messenger>(
    query: CallbackQuery,
    data: DeleteDomain,
    Extension(OwnChatConfig(own_chat_cfg)): Extension<OwnChatConfig>,
    Extension(exclude_domains): Extension<ChatConfigExcludeDomains>,
    fsm: menu::Fsm,
    Inject(interactor): Inject<menu::RemoveMenuDomain<Messenger>>,
) -> HandlerResult
where
    Messenger: MessengerPort,
{
    let Some(chat_cfg) = own_chat_cfg.as_ref() else {
        return Ok(EventReturn::Finish);
    };

    let Some(access) = callback_access_input(&query) else {
        return Ok(EventReturn::Finish);
    };
    let Some(target) = edit_target(&query) else {
        return Ok(EventReturn::Finish);
    };
    interactor
        .execute(menu::RemoveMenuDomainInput {
            access,
            target,
            domain: data.domain,
            chat_cfg,
            exclude_domains: &exclude_domains,
            fsm: &fsm,
        })
        .await?;
    Ok(EventReturn::Finish)
}

fn send_target(message: &Message) -> menu::MenuTarget<'static> {
    let is_group = matches!(message.chat(), Chat::Group(_) | Chat::Supergroup(_));
    let ephemeral = if is_group {
        message.from().map(|user| EphemeralMessage {
            receiver_user_id: user.id,
            reply_to_ephemeral_message_id: message.ephemeral_message_id(),
        })
    } else {
        None
    };
    menu::MenuTarget::Send {
        chat_id: message.chat().id(),
        ephemeral,
        command_message_id: (is_group && message.message_id() > 0).then_some(message.message_id()),
    }
}

fn edit_target(query: &CallbackQuery) -> Option<menu::MenuTarget<'_>> {
    let message = query.message.as_deref()?;
    let target = match (message.ephemeral_message_id(), message.receiver_user()) {
        (Some(ephemeral_message_id), Some(receiver)) => MenuMessage::EphemeralMessage {
            chat_id: message.chat().id(),
            receiver_user_id: receiver.id,
            ephemeral_message_id,
        },
        _ => MenuMessage::ChatMessage {
            chat_id: message.chat().id(),
            message_id: message.message_id(),
        },
    };
    Some(menu::MenuTarget::Edit {
        message: target,
        callback_id: Some(&query.id),
    })
}

fn callback_button_text(query: &CallbackQuery) -> Option<&str> {
    let data = query.data.as_deref()?;
    query
        .message
        .as_deref()?
        .inline_keyboard()?
        .iter()
        .flat_map(|row| row.iter())
        .find(|button| button.callback_data.as_deref() == Some(data))
        .map(|button| button.text.as_ref())
}

pub(super) fn message_access_input(message: &Message) -> MenuAccessInput<'static> {
    MenuAccessInput {
        chat_id: message.chat().id(),
        chat_type: ChatType::try_from(enums::ChatType::from(message.chat())).unwrap(),
        user_id: message.from().map(|user| user.id),
        is_bot: message.from().is_some_and(|user| user.is_bot),
        sender_chat_id: message.sender_chat().map(Chat::id),
        menu_owner_id: None,
        callback_id: None,
        ephemeral_message_id: message.ephemeral_message_id(),
    }
}

pub(super) fn callback_access_input(query: &CallbackQuery) -> Option<MenuAccessInput<'_>> {
    let message = query.message.as_deref()?;
    Some(MenuAccessInput {
        chat_id: message.chat().id(),
        chat_type: ChatType::try_from(enums::ChatType::from(message.chat())).unwrap(),
        user_id: Some(query.from.id),
        is_bot: query.from.is_bot,
        sender_chat_id: None,
        menu_owner_id: message.receiver_user().map(|user| user.id),
        callback_id: Some(&query.id),
        ephemeral_message_id: message.ephemeral_message_id(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use telers::types::{ChatGroup, ChatPrivate, InlineKeyboardButton, InlineKeyboardMarkup, MessageText, User};

    #[test]
    fn group_menus_use_ephemeral_ids_and_only_delete_visible_commands() {
        let user = User::new(2, false, "Owner");
        let command = Message::Text(MessageText::new(7, 1, ChatGroup::new(-1), "/start").from(user.clone()));
        assert!(matches!(
            send_target(&command),
            menu::MenuTarget::Send {
                chat_id: -1,
                command_message_id: Some(7),
                ephemeral: Some(EphemeralMessage {
                    receiver_user_id: 2,
                    reply_to_ephemeral_message_id: None,
                }),
            }
        ));

        let ephemeral = MessageText::new(0, 1, ChatGroup::new(-1), "/start")
            .from(user.clone())
            .receiver_user(user.clone())
            .ephemeral_message_id(9)
            .reply_markup(InlineKeyboardMarkup::new([[
                InlineKeyboardButton::new("English [✅]").callback_data("set_language:en")
            ]]));
        assert!(matches!(
            send_target(&Message::Text(ephemeral.clone())),
            menu::MenuTarget::Send {
                command_message_id: None,
                ephemeral: Some(EphemeralMessage {
                    reply_to_ephemeral_message_id: Some(9),
                    ..
                }),
                ..
            }
        ));
        let query = CallbackQuery::new("synthetic", user.clone(), "synthetic")
            .message(Message::Text(ephemeral))
            .data("set_language:en");
        assert_eq!(callback_button_text(&query), Some("English [✅]"));
        assert!(matches!(
            edit_target(&query),
            Some(menu::MenuTarget::Edit {
                message: MenuMessage::EphemeralMessage {
                    chat_id: -1,
                    receiver_user_id: 2,
                    ephemeral_message_id: 9,
                },
                callback_id: Some("synthetic"),
            })
        ));
        let foreign = query.from(User::new(3, false, "Other"));
        let access = callback_access_input(&foreign).unwrap();
        assert_eq!(access.menu_owner_id, Some(2));
        assert_eq!(access.user_id, Some(3));

        let private = Message::Text(MessageText::new(7, 1, ChatPrivate::new(2), "/start").from(user));
        assert!(matches!(
            send_target(&private),
            menu::MenuTarget::Send {
                ephemeral: None,
                command_message_id: None,
                ..
            }
        ));
    }
}
