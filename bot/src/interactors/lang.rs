use std::sync::Arc;

use rust_i18n::t;
use telers::{
    errors::HandlerError,
    utils::text::{html_code, html_quote},
};
use tracing::error;

use crate::{
    entities::{ChatConfig, ChatConfigUpdate},
    interactors::Interactor,
    locale::Locale,
    services::{
        chat,
        menu_access::{MenuAccess, MenuAccessInput},
        messenger::{EphemeralMessage, MessengerPort, SendTextRequest, TextFormat},
    },
    utils::ErrorFormatter,
};

pub struct Lang<Messenger> {
    error_formatter: Arc<ErrorFormatter>,
    messenger: Arc<Messenger>,
    update_chat_cfg: Arc<chat::UpdateChatConfig>,
    access: Arc<MenuAccess<Messenger>>,
}

impl<Messenger> Lang<Messenger> {
    #[must_use]
    pub const fn new(
        error_formatter: Arc<ErrorFormatter>,
        messenger: Arc<Messenger>,
        update_chat_cfg: Arc<chat::UpdateChatConfig>,
        access: Arc<MenuAccess<Messenger>>,
    ) -> Self {
        Self {
            error_formatter,
            messenger,
            update_chat_cfg,
            access,
        }
    }
}

pub struct LangInput<'a> {
    pub access: MenuAccessInput<'a>,
    pub chat_id: i64,
    pub reply_to_message_id: Option<i64>,
    pub ephemeral: Option<EphemeralMessage>,
    pub chat_cfg: &'a ChatConfig,
    pub argument: Option<&'a str>,
}

impl<Messenger> Interactor<LangInput<'_>> for &Lang<Messenger>
where
    Messenger: MessengerPort,
{
    type Output = ();
    type Err = HandlerError;

    async fn execute(self, input: LangInput<'_>) -> Result<Self::Output, Self::Err> {
        if !self.access.check(&input.access, input.chat_cfg, false, None).await {
            return Ok(());
        }

        let current = input.chat_cfg.locale();
        let arg = input.argument.map(str::trim).filter(|s| !s.is_empty());

        let target = match arg {
            None => current.toggle(),
            Some(val) => {
                if let Some(locale) = Locale::parse(val) {
                    locale
                } else {
                    let languages = Locale::ALL
                        .into_iter()
                        .map(|locale| html_code(locale.as_str()))
                        .collect::<Vec<_>>()
                        .join(", ");
                    let text = t!(
                        "lang.unknown",
                        locale = current.as_str(),
                        lang = html_quote(val),
                        languages = languages
                    );
                    self.send_text(input, &text).await;
                    return Ok(());
                }
            }
        };

        let text = match self
            .update_chat_cfg
            .execute(chat::UpdateChatConfigInput {
                dto: ChatConfigUpdate::new(input.chat_cfg.tg_id).with_language(target.as_str().to_owned()),
            })
            .await
        {
            Ok(_) => {
                let display_name = t!("lang.name", locale = target.as_str());
                t!("lang.changed", locale = target.as_str(), lang = display_name).into_owned()
            }
            Err(err) => {
                error!(err = %self.error_formatter.format(&err), "Update error");
                t!("lang.error", locale = current.as_str()).into_owned()
            }
        };

        self.send_text(input, &text).await;

        Ok(())
    }
}

impl<Messenger> Lang<Messenger>
where
    Messenger: MessengerPort,
{
    async fn send_text(&self, input: LangInput<'_>, text: &str) {
        if let Err(err) = self
            .messenger
            .send_text(SendTextRequest {
                outcome: None,
                chat_id: input.chat_id,
                message_thread_id: None,
                text,
                reply_to_message_id: input.reply_to_message_id,
                ephemeral: input.ephemeral,
                format: Some(TextFormat::Html),
                disable_link_preview: true,
            })
            .await
        {
            error!(err = %self.error_formatter.format(&err), "Send error");
        }
    }
}
