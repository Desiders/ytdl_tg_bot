use super::menu::message_access_input;

use crate::entities::{chat_config::MediaVisibilitySetting, ChatConfigExcludeDomains, OwnChatConfig};
use crate::interactors::{config, Interactor as _};
use crate::services::messenger::MessengerPort;

use froodi::Inject;
use telers::{
    event::{telegram::HandlerResult, EventReturn},
    filters::CommandObject,
    types::Message,
    Extension,
};
use tracing::instrument;
use url::Host;

const CHANGE_LINK_VISIBILITY: &str = "change_link_visibility";
const CHANGE_TITLE_VISIBILITY: &str = "change_title_visibility";
const CHANGE_CAPTION_VISIBILITY: &str = "change_caption_visibility";

pub const MEDIA_VISIBILITY_COMMANDS: [&str; 3] = [CHANGE_LINK_VISIBILITY, CHANGE_TITLE_VISIBILITY, CHANGE_CAPTION_VISIBILITY];

pub async fn change_media_visibility<Messenger>(
    message: Message,
    command: CommandObject,
    Extension(OwnChatConfig(chat_cfg)): Extension<OwnChatConfig>,
    Inject(interactor): Inject<config::ChangeMediaVisibility<Messenger>>,
) -> HandlerResult
where
    Messenger: MessengerPort,
{
    let setting = match command.command.as_ref() {
        CHANGE_LINK_VISIBILITY => MediaVisibilitySetting::Link,
        CHANGE_TITLE_VISIBILITY => MediaVisibilitySetting::Titles,
        CHANGE_CAPTION_VISIBILITY => MediaVisibilitySetting::Captions,
        _ => return Ok(EventReturn::Skip),
    };
    let Some(chat_cfg) = chat_cfg.as_ref() else {
        return Ok(EventReturn::Finish);
    };
    interactor
        .execute(config::ChangeMediaVisibilityInput {
            setting,
            access: message_access_input(&message),
            message_id: message.message_id(),
            message_thread_id: message.message_thread_id(),
            reply_to_message_id: message.reply_to_message().map(Message::message_id),
            chat_cfg,
        })
        .await?;
    Ok(EventReturn::Finish)
}

#[instrument(skip_all, fields(%message_id = message.message_id(), %host))]
pub async fn add_exclude_domain<Messenger>(
    message: Message,
    Extension(OwnChatConfig(own_chat_cfg)): Extension<OwnChatConfig>,
    Extension(chat_cfg_domains): Extension<ChatConfigExcludeDomains>,
    Extension(host): Extension<Host>,
    Inject(interactor): Inject<config::AddExcludeDomain<Messenger>>,
) -> HandlerResult
where
    Messenger: MessengerPort,
{
    let Some(chat_cfg) = own_chat_cfg.as_ref() else {
        return Ok(EventReturn::Finish);
    };

    let host = host.to_string();
    interactor
        .execute(config::AddExcludeDomainInput {
            access: message_access_input(&message),
            chat_id: message.chat().id(),
            reply_to_message_id: message.reply_to_message().as_ref().map(|message| message.message_id()),
            host: &host,
            exclude_domains: &chat_cfg_domains,
            chat_cfg,
        })
        .await?;
    Ok(EventReturn::Finish)
}

#[instrument(skip_all, fields(%message_id = message.message_id(), %host))]
pub async fn remove_exclude_domain<Messenger>(
    message: Message,
    Extension(OwnChatConfig(own_chat_cfg)): Extension<OwnChatConfig>,
    Extension(chat_cfg_domains): Extension<ChatConfigExcludeDomains>,
    Extension(host): Extension<Host>,
    Inject(interactor): Inject<config::RemoveExcludeDomain<Messenger>>,
) -> HandlerResult
where
    Messenger: MessengerPort,
{
    let Some(chat_cfg) = own_chat_cfg.as_ref() else {
        return Ok(EventReturn::Finish);
    };

    let host = host.to_string();
    interactor
        .execute(config::RemoveExcludeDomainInput {
            access: message_access_input(&message),
            chat_id: message.chat().id(),
            reply_to_message_id: message.reply_to_message().as_ref().map(|message| message.message_id()),
            host: &host,
            exclude_domains: &chat_cfg_domains,
            chat_cfg,
        })
        .await?;
    Ok(EventReturn::Finish)
}
