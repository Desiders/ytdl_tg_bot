use std::sync::Arc;

use rust_i18n::t;
use telers::{
    errors::HandlerError,
    utils::text::{html_quote, html_text_link},
};

use crate::{
    config::Config,
    entities::ChatConfig,
    interactors::Interactor,
    locale::Locale,
    services::messenger::{MessengerPort, SendTextRequest, TextFormat},
    utils::ErrorFormatter,
};
use tracing::error;

pub struct Start<Messenger> {
    cfg: Arc<Config>,
    error_formatter: Arc<ErrorFormatter>,
    messenger: Arc<Messenger>,
}

impl<Messenger> Start<Messenger> {
    #[must_use]
    pub const fn new(cfg: Arc<Config>, error_formatter: Arc<ErrorFormatter>, messenger: Arc<Messenger>) -> Self {
        Self {
            cfg,
            error_formatter,
            messenger,
        }
    }
}

pub struct StartInput<'a> {
    pub chat_id: i64,
    pub reply_to_message_id: Option<i64>,
    pub chat_cfg: Option<&'a ChatConfig>,
}

impl<Messenger> Interactor<StartInput<'_>> for &Start<Messenger>
where
    Messenger: MessengerPort,
{
    type Output = ();
    type Err = HandlerError;

    async fn execute(self, input: StartInput<'_>) -> Result<Self::Output, Self::Err> {
        let username = match self.messenger.username().await {
            Ok(username) => username,
            Err(err) => {
                error!(err = %self.error_formatter.format(&err), "Get messenger username error");
                return Ok(());
            }
        };

        let locale = input.chat_cfg.map_or(Locale::En, ChatConfig::locale).as_str();
        let max_file_size_in_mb = self.cfg.yt_dlp.max_file_size / 1000 / 1000;
        let source_label = t!("start.source_code_label", locale = locale);
        let source_code = html_text_link(source_label.as_ref(), html_quote(&self.cfg.bot.src_url));

        // Groups have no menu, so `/start` there shows every help page at once.
        let text = [
            t!("help.commands", locale = locale),
            t!("help.inline", locale = locale, username = username),
            t!("help.guest", locale = locale, username = username),
            t!(
                "help.arguments",
                locale = locale,
                max_file_size_in_mb = max_file_size_in_mb,
                source_code = source_code,
            ),
        ]
        .join("\n\n");

        if let Err(err) = self
            .messenger
            .send_text(SendTextRequest {
                outcome: None,
                chat_id: input.chat_id,
                message_thread_id: None,
                text: &text,
                reply_to_message_id: input.reply_to_message_id,
                ephemeral: None,
                format: Some(TextFormat::Html),
                disable_link_preview: true,
            })
            .await
        {
            error!(err = %self.error_formatter.format(&err), "Send error");
        }

        Ok(())
    }
}
