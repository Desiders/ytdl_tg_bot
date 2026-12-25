use std::{fmt::Write as _, sync::Arc};

use rust_i18n::t;
use telers::{
    errors::HandlerError,
    utils::text::{html_code, html_expandable_blockquote, html_quote},
};
use tracing::error;

use crate::{
    entities::{chat_config::MediaVisibilitySetting, ChatConfig, ChatConfigExcludeDomain, ChatConfigExcludeDomains},
    handlers_utils::progress,
    interactors::Interactor,
    services::{
        chat,
        menu_access::{MenuAccess, MenuAccessInput},
        messenger::{DeleteMessageRequest, EphemeralMessage, MessengerError, MessengerPort, SendTextRequest, TextFormat},
    },
    utils::ErrorFormatter,
    value_objects::ChatType,
};

pub const MAX_EXCLUDE_DOMAINS: usize = 15;

pub struct ChangeMediaVisibility<Messenger> {
    error_formatter: Arc<ErrorFormatter>,
    messenger: Arc<Messenger>,
    update_chat_cfg: Arc<chat::UpdateChatConfig>,
}

impl<Messenger> ChangeMediaVisibility<Messenger> {
    #[must_use]
    pub const fn new(
        error_formatter: Arc<ErrorFormatter>,
        messenger: Arc<Messenger>,
        update_chat_cfg: Arc<chat::UpdateChatConfig>,
    ) -> Self {
        Self {
            error_formatter,
            messenger,
            update_chat_cfg,
        }
    }
}

pub struct ChangeMediaVisibilityInput<'a> {
    pub setting: MediaVisibilitySetting,
    pub access: MenuAccessInput<'a>,
    pub message_id: i64,
    pub message_thread_id: Option<i64>,
    pub reply_to_message_id: Option<i64>,
    pub chat_cfg: &'a ChatConfig,
}

impl<Messenger> Interactor<ChangeMediaVisibilityInput<'_>> for &ChangeMediaVisibility<Messenger>
where
    Messenger: MessengerPort,
{
    type Output = ();
    type Err = HandlerError;

    async fn execute(self, input: ChangeMediaVisibilityInput<'_>) -> Result<Self::Output, Self::Err> {
        if !input.access.is_owner(input.chat_cfg.tg_id) {
            return Ok(());
        }
        let locale = input.chat_cfg.locale().as_str();
        let (visible_key, hidden_key, error_key) = match input.setting {
            MediaVisibilitySetting::Link => (
                "link_visibility.changed_to_visible",
                "link_visibility.changed_to_hidden",
                "link_visibility.error",
            ),
            MediaVisibilitySetting::Titles => (
                "title_visibility.changed_to_visible",
                "title_visibility.changed_to_hidden",
                "menu.title_visibility_error",
            ),
            MediaVisibilitySetting::Captions => (
                "caption_visibility.changed_to_visible",
                "caption_visibility.changed_to_hidden",
                "menu.caption_visibility_error",
            ),
        };
        let text = match self
            .update_chat_cfg
            .toggle_media_visibility(input.chat_cfg.tg_id, input.setting)
            .await
        {
            Ok(chat_cfg) => {
                let visible = match input.setting {
                    MediaVisibilitySetting::Link => chat_cfg.link_is_visible,
                    MediaVisibilitySetting::Titles => !chat_cfg.hides_media_titles(),
                    MediaVisibilitySetting::Captions => !chat_cfg.hides_media_captions(),
                };
                let key = if visible { visible_key } else { hidden_key };
                t!(key, locale = locale).into_owned()
            }
            Err(err) => {
                let err = self.error_formatter.format(&err);
                error!(%err, "Update error");
                let message = t!(error_key, locale = locale);
                if input.access.chat_type == ChatType::Private {
                    format!("{message}\n{}", html_expandable_blockquote(html_quote(err.as_ref())))
                } else {
                    message.into_owned()
                }
            }
        };

        if let Err(err) = self.send_visibility_notice(&input, &text).await {
            error!(err = %self.error_formatter.format(&err), "Send error");
        }
        Ok(())
    }
}

impl<Messenger: MessengerPort> ChangeMediaVisibility<Messenger> {
    async fn send_visibility_notice(&self, input: &ChangeMediaVisibilityInput<'_>, text: &str) -> Result<(), MessengerError> {
        let chat_id = input.access.chat_id;
        let is_group = matches!(input.access.chat_type, ChatType::Group | ChatType::Supergroup);
        let ordinary_command_id = (input.access.ephemeral_message_id.is_none() && input.message_id > 0).then_some(input.message_id);
        let request = SendTextRequest {
            outcome: None,
            chat_id,
            message_thread_id: input.message_thread_id,
            text,
            reply_to_message_id: if is_group { ordinary_command_id } else { input.reply_to_message_id },
            ephemeral: None,
            format: Some(TextFormat::Html),
            disable_link_preview: true,
        };
        if is_group {
            let ephemeral = EphemeralMessage {
                receiver_user_id: input.chat_cfg.tg_id,
                reply_to_ephemeral_message_id: input.access.ephemeral_message_id,
            };
            match self
                .messenger
                .send_text(SendTextRequest {
                    ephemeral: Some(ephemeral),
                    reply_to_message_id: None,
                    ..request
                })
                .await
            {
                Ok(_) => {
                    if let Some(message_id) = ordinary_command_id {
                        if let Err(err) = self
                            .messenger
                            .delete_message(DeleteMessageRequest {
                                outcome: None,
                                chat_id,
                                message_id,
                            })
                            .await
                        {
                            error!(err = %self.error_formatter.format(&err), "Delete media visibility command error");
                        }
                    }
                    return Ok(());
                }
                Err(MessengerError::AdministratorRequired(_)) if ordinary_command_id.is_some() => {}
                Err(err) => return Err(err),
            }
        }
        self.messenger.send_text(request).await.map(|_| ())
    }
}

pub struct AddExcludeDomain<Messenger> {
    error_formatter: Arc<ErrorFormatter>,
    messenger: Arc<Messenger>,
    add_domain: Arc<chat::AddExcludeDomain>,
    access: Arc<MenuAccess<Messenger>>,
}

impl<Messenger> AddExcludeDomain<Messenger> {
    #[must_use]
    pub const fn new(
        error_formatter: Arc<ErrorFormatter>,
        messenger: Arc<Messenger>,
        add_domain: Arc<chat::AddExcludeDomain>,
        access: Arc<MenuAccess<Messenger>>,
    ) -> Self {
        Self {
            error_formatter,
            messenger,
            add_domain,
            access,
        }
    }
}

pub struct AddExcludeDomainInput<'a> {
    pub access: MenuAccessInput<'a>,
    pub chat_id: i64,
    pub reply_to_message_id: Option<i64>,
    pub host: &'a str,
    pub exclude_domains: &'a ChatConfigExcludeDomains,
    pub chat_cfg: &'a ChatConfig,
}

impl<Messenger> Interactor<AddExcludeDomainInput<'_>> for &AddExcludeDomain<Messenger>
where
    Messenger: MessengerPort,
{
    type Output = ();
    type Err = HandlerError;

    async fn execute(self, input: AddExcludeDomainInput<'_>) -> Result<Self::Output, Self::Err> {
        if !self.access.check(&input.access, input.chat_cfg, true, None).await {
            return Ok(());
        }

        let locale = input.chat_cfg.locale().as_str();
        if input.exclude_domains.0.contains(&input.host.to_owned()) {
            if let Err(err) = progress::new(
                self.messenger.as_ref(),
                None,
                &t!("exclude_domain.already_in_list", locale = locale),
                input.chat_id,
                input.reply_to_message_id,
                None,
            )
            .await
            {
                error!(err = %self.error_formatter.format(&err), "Send error");
            }
            return Ok(());
        }
        if input.exclude_domains.0.len() >= MAX_EXCLUDE_DOMAINS {
            if let Err(err) = progress::new(
                self.messenger.as_ref(),
                None,
                &t!("exclude_domain.limit_reached", locale = locale),
                input.chat_id,
                input.reply_to_message_id,
                None,
            )
            .await
            {
                error!(err = %self.error_formatter.format(&err), "Send error");
            }
            return Ok(());
        }

        let host = input.host.to_owned();
        let text = match self
            .add_domain
            .execute(chat::ExcludeDomainInput {
                dto: ChatConfigExcludeDomain::new(input.chat_id, host.clone()),
            })
            .await
        {
            Ok(()) => {
                let mut current_domains_text = String::new();
                let _ = writeln!(
                    current_domains_text,
                    "{}",
                    t!("exclude_domain.current_list_header", locale = locale)
                );
                for (index, domain) in input.exclude_domains.0.iter().chain(Some(&host)).enumerate() {
                    let _ = writeln!(current_domains_text, "{}. {}", index + 1, html_code(html_quote(domain)));
                }

                let header = t!(
                    "exclude_domain.added_template",
                    locale = locale,
                    domain = html_code(html_quote(&host))
                );
                format!("{header}\n\n{current_domains_text}")
            }
            Err(err) => {
                error!(err = %self.error_formatter.format(&err), "Add error");
                format!(
                    "{}\n{}",
                    t!("exclude_domain.add_error", locale = locale),
                    html_expandable_blockquote(html_quote(self.error_formatter.format(&err).as_ref()))
                )
            }
        };

        if let Err(err) = progress::new(
            self.messenger.as_ref(),
            None,
            &text,
            input.chat_id,
            input.reply_to_message_id,
            Some(TextFormat::Html),
        )
        .await
        {
            error!(err = %self.error_formatter.format(&err), "Send error");
        }
        Ok(())
    }
}

pub struct RemoveExcludeDomain<Messenger> {
    error_formatter: Arc<ErrorFormatter>,
    messenger: Arc<Messenger>,
    remove_domain: Arc<chat::RemoveExcludeDomain>,
    access: Arc<MenuAccess<Messenger>>,
}

impl<Messenger> RemoveExcludeDomain<Messenger> {
    #[must_use]
    pub const fn new(
        error_formatter: Arc<ErrorFormatter>,
        messenger: Arc<Messenger>,
        remove_domain: Arc<chat::RemoveExcludeDomain>,
        access: Arc<MenuAccess<Messenger>>,
    ) -> Self {
        Self {
            error_formatter,
            messenger,
            remove_domain,
            access,
        }
    }
}

pub struct RemoveExcludeDomainInput<'a> {
    pub access: MenuAccessInput<'a>,
    pub chat_id: i64,
    pub reply_to_message_id: Option<i64>,
    pub host: &'a str,
    pub exclude_domains: &'a ChatConfigExcludeDomains,
    pub chat_cfg: &'a ChatConfig,
}

impl<Messenger> Interactor<RemoveExcludeDomainInput<'_>> for &RemoveExcludeDomain<Messenger>
where
    Messenger: MessengerPort,
{
    type Output = ();
    type Err = HandlerError;

    async fn execute(self, input: RemoveExcludeDomainInput<'_>) -> Result<Self::Output, Self::Err> {
        if !self.access.check(&input.access, input.chat_cfg, true, None).await {
            return Ok(());
        }

        let locale = input.chat_cfg.locale().as_str();
        if !input.exclude_domains.0.contains(&input.host.to_owned()) {
            if let Err(err) = progress::new(
                self.messenger.as_ref(),
                None,
                &t!("exclude_domain.not_in_list", locale = locale),
                input.chat_id,
                input.reply_to_message_id,
                None,
            )
            .await
            {
                error!(err = %self.error_formatter.format(&err), "Send error");
            }
            return Ok(());
        }

        let host = input.host.to_owned();
        let text = match self
            .remove_domain
            .execute(chat::ExcludeDomainInput {
                dto: ChatConfigExcludeDomain::new(input.chat_id, host.clone()),
            })
            .await
        {
            Ok(()) => {
                let mut current_domains_text = String::new();
                let _ = writeln!(
                    current_domains_text,
                    "{}",
                    t!("exclude_domain.current_list_header", locale = locale)
                );
                for (index, domain) in input.exclude_domains.0.iter().filter(|&domain| *domain != host).enumerate() {
                    let _ = writeln!(current_domains_text, "{}. {}", index + 1, html_code(html_quote(domain)));
                }

                let header = t!(
                    "exclude_domain.removed_template",
                    locale = locale,
                    domain = html_code(html_quote(&host))
                );
                format!("{header}\n\n{current_domains_text}")
            }
            Err(err) => {
                error!(err = %self.error_formatter.format(&err), "Add error");
                format!(
                    "{}\n{}",
                    t!("exclude_domain.remove_error", locale = locale),
                    html_expandable_blockquote(html_quote(self.error_formatter.format(&err).as_ref()))
                )
            }
        };

        if let Err(err) = progress::new(
            self.messenger.as_ref(),
            None,
            &text,
            input.chat_id,
            input.reply_to_message_id,
            Some(TextFormat::Html),
        )
        .await
        {
            error!(err = %self.error_formatter.format(&err), "Send error");
        }
        Ok(())
    }
}
