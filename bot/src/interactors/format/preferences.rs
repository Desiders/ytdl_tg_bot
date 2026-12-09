use std::sync::Arc;

use rust_i18n::t;
use telers::errors::HandlerError;
use tracing::error;

use crate::{
    entities::{ChatConfig, ChatConfigUpdate},
    handlers_utils::progress,
    interactors::Interactor,
    services::{
        chat::{UpdateChatConfig, UpdateChatConfigInput},
        menu_access::MenuAccessInput,
        messenger::{
            format::render_preferences, AnswerCallbackRequest, EditRichMenuRequest, MessengerPort, RichBlock, SendRichMenuRequest,
        },
    },
    utils::ErrorFormatter,
    value_objects::{format::VideoPreferenceAction, ChatType},
};

pub struct Open<Messenger> {
    messenger: Arc<Messenger>,
}

impl<Messenger> Open<Messenger> {
    #[must_use]
    pub const fn new(messenger: Arc<Messenger>) -> Self {
        Self { messenger }
    }
}

pub struct OpenInput<'a> {
    pub access: MenuAccessInput<'a>,
    pub reply_to_message_id: Option<i64>,
    pub chat_cfg: &'a ChatConfig,
}

impl<Messenger> Interactor<OpenInput<'_>> for &Open<Messenger>
where
    Messenger: MessengerPort,
{
    type Output = ();
    type Err = HandlerError;

    async fn execute(self, input: OpenInput<'_>) -> Result<Self::Output, Self::Err> {
        if !is_owner(&input.access, input.chat_cfg) {
            let notice = t!("format.private_only", locale = input.chat_cfg.locale().as_str());
            if let Some(callback_id) = input.access.callback_id {
                self.messenger
                    .answer_callback(AnswerCallbackRequest {
                        callback_id,
                        text: Some(&notice),
                    })
                    .await?;
            } else if matches!(input.access.chat_type, ChatType::Group | ChatType::Supergroup) {
                progress::new(
                    self.messenger.as_ref(),
                    &notice,
                    input.access.chat_id,
                    input.reply_to_message_id,
                    None,
                )
                .await?;
            }
            return Ok(());
        }
        if let Some(callback_id) = input.access.callback_id {
            let _ = self
                .messenger
                .answer_callback(AnswerCallbackRequest { callback_id, text: None })
                .await;
        }
        let blocks = render_preferences(input.chat_cfg.video_preferences, input.chat_cfg.locale());
        self.messenger
            .send_rich_menu(SendRichMenuRequest {
                chat_id: input.access.chat_id,
                reply_to_message_id: input.reply_to_message_id,
                blocks: &blocks,
            })
            .await?;
        Ok(())
    }
}

pub struct Set<Messenger> {
    messenger: Arc<Messenger>,
    update_chat_cfg: Arc<UpdateChatConfig>,
    error_formatter: Arc<ErrorFormatter>,
}

impl<Messenger> Set<Messenger> {
    #[must_use]
    pub const fn new(messenger: Arc<Messenger>, update_chat_cfg: Arc<UpdateChatConfig>, error_formatter: Arc<ErrorFormatter>) -> Self {
        Self {
            messenger,
            update_chat_cfg,
            error_formatter,
        }
    }
}

pub struct SetInput<'a> {
    pub access: MenuAccessInput<'a>,
    pub rich_message_id: Option<i64>,
    pub action: VideoPreferenceAction,
    pub chat_cfg: &'a ChatConfig,
}

impl<Messenger> Interactor<SetInput<'_>> for &Set<Messenger>
where
    Messenger: MessengerPort,
{
    type Output = ();
    type Err = HandlerError;

    async fn execute(self, input: SetInput<'_>) -> Result<Self::Output, Self::Err> {
        let Some(callback_id) = input.access.callback_id else {
            return Ok(());
        };
        let locale = input.chat_cfg.locale();
        let Some(message_id) = input
            .rich_message_id
            .filter(|&id| id > 0 && is_owner(&input.access, input.chat_cfg))
        else {
            self.messenger
                .answer_callback(AnswerCallbackRequest {
                    callback_id,
                    text: Some(&t!("menu.not_owner", locale = locale.as_str())),
                })
                .await?;
            return Ok(());
        };
        let _ = self
            .messenger
            .answer_callback(AnswerCallbackRequest { callback_id, text: None })
            .await;

        let dto = ChatConfigUpdate::new(input.chat_cfg.tg_id);
        let dto = match input.action {
            VideoPreferenceAction::MaxHeight(height) => dto.with_video_max_height(height),
            VideoPreferenceAction::Codec(codec) => dto.with_video_codec(codec),
            VideoPreferenceAction::Container(container) => dto.with_video_container(container),
            VideoPreferenceAction::Reset => dto.with_video_max_height(None).with_video_codec(None).with_video_container(None),
        };
        let blocks = match self.update_chat_cfg.execute(UpdateChatConfigInput { dto }).await {
            Ok(chat_cfg) => render_preferences(chat_cfg.video_preferences, chat_cfg.locale()),
            Err(err) => {
                error!(err = %self.error_formatter.format(&err), "Update video preferences error");
                let mut blocks = render_preferences(input.chat_cfg.video_preferences, locale);
                blocks.insert(
                    1,
                    RichBlock::Paragraph(t!("format.preferences.error", locale = locale.as_str()).into_owned()),
                );
                blocks
            }
        };
        self.messenger
            .edit_rich_menu(EditRichMenuRequest {
                chat_id: input.access.chat_id,
                message_id,
                blocks: &blocks,
            })
            .await?;
        Ok(())
    }
}

fn is_owner(access: &MenuAccessInput<'_>, chat_cfg: &ChatConfig) -> bool {
    access.chat_type == ChatType::Private
        && access.chat_id == chat_cfg.tg_id
        && access.user_id == Some(chat_cfg.tg_id)
        && !access.is_bot
        && access.sender_chat_id.is_none()
        && access.ephemeral_message_id.is_none()
}
