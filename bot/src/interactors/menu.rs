use std::{sync::Arc, time::Duration};

use rust_i18n::t;
use telers::{
    callback_data::CallbackData,
    errors::HandlerError,
    fsm::{storage::Error as FsmError, Context, MemoryStorage},
    utils::text::{html_code, html_expandable_blockquote, html_quote, html_text_link},
};
use tracing::{error, warn};

use crate::{
    config::Config,
    entities::{
        chat_config::DEFAULT_MEDIA_TITLES_VISIBLE, ChatConfig, ChatConfigExcludeDomain, ChatConfigExcludeDomains, ChatConfigUpdate,
    },
    interactors::{config::MAX_EXCLUDE_DOMAINS, stats, Interactor},
    locale::Locale,
    services::{
        chat,
        downloaded_media::GetSourceCount,
        menu_access::{MenuAccess, MenuAccessInput},
        menu_message_cache::MenuMessageCache,
        messenger::{
            AnswerCallbackRequest, Button, ButtonAction, DeleteMessageRequest, EditMenuRequest, EphemeralMessage, Keyboard, MenuMessage,
            MessengerError, MessengerPort, SendMenuRequest, SendTextRequest, TextFormat,
        },
    },
    utils::ErrorFormatter,
    value_objects::{
        format::OPEN_VIDEO_PREFERENCES,
        menu::{
            DeleteDomain, DomainKey, MediaVisibility, MenuState, OpenScreen, Screen, SetCaptionVisibility, SetLanguage, SetLinkVisibility,
            SetTitleVisibility,
        },
    },
};

mod trends;

pub type Fsm = Context<MemoryStorage>;
const SOURCE_COUNT_TIMEOUT: Duration = Duration::from_secs(2);

pub enum MenuTarget<'a> {
    Send {
        chat_id: i64,
        ephemeral: Option<EphemeralMessage>,
        command_message_id: Option<i64>,
    },
    Edit {
        message: MenuMessage,
        callback_id: Option<&'a str>,
    },
}

impl MenuTarget<'_> {
    #[must_use]
    pub const fn chat_id(&self) -> i64 {
        match self {
            Self::Send { chat_id, .. } => *chat_id,
            Self::Edit { message, .. } => message.chat_id(),
        }
    }

    const fn message(&self) -> Option<MenuMessage> {
        match self {
            Self::Edit { message, .. } => Some(*message),
            Self::Send { .. } => None,
        }
    }
}

pub struct OpenMenu<Messenger> {
    cfg: Arc<Config>,
    error_formatter: Arc<ErrorFormatter>,
    messenger: Arc<Messenger>,
    stats: Arc<stats::Stats<Messenger>>,
    get_source_count: Arc<GetSourceCount>,
    access: Arc<MenuAccess<Messenger>>,
    message_cache: Arc<MenuMessageCache>,
}

impl<Messenger> OpenMenu<Messenger> {
    #[must_use]
    pub const fn new(
        cfg: Arc<Config>,
        error_formatter: Arc<ErrorFormatter>,
        messenger: Arc<Messenger>,
        stats: Arc<stats::Stats<Messenger>>,
        get_source_count: Arc<GetSourceCount>,
        access: Arc<MenuAccess<Messenger>>,
        message_cache: Arc<MenuMessageCache>,
    ) -> Self {
        Self {
            cfg,
            error_formatter,
            messenger,
            stats,
            get_source_count,
            access,
            message_cache,
        }
    }
}

pub struct Notice {
    pub text: String,
    pub details: Option<String>,
}

impl Notice {
    #[must_use]
    pub const fn new(text: String) -> Self {
        Self { text, details: None }
    }
}

pub struct OpenMenuInput<'a> {
    pub target: MenuTarget<'a>,
    pub screen: Screen,
    pub notice: Option<Notice>,
    pub chat_cfg: &'a ChatConfig,
    pub exclude_domains: &'a ChatConfigExcludeDomains,
    pub fsm: &'a Fsm,
    pub access: MenuAccessInput<'a>,
}

impl<Messenger> Interactor<OpenMenuInput<'_>> for &OpenMenu<Messenger>
where
    Messenger: MessengerPort,
{
    type Output = ();
    type Err = HandlerError;

    async fn execute(self, input: OpenMenuInput<'_>) -> Result<Self::Output, Self::Err> {
        let require_admin = matches!(
            input.screen,
            Screen::Domains | Screen::DomainAdd | Screen::Domain { .. } | Screen::DomainDelete { .. }
        );
        if !self
            .access
            .check(&input.access, input.chat_cfg, require_admin, input.target.message())
            .await
        {
            return Ok(());
        }
        self.show(input).await
    }
}

impl<Messenger> OpenMenu<Messenger>
where
    Messenger: MessengerPort,
{
    async fn show(&self, input: OpenMenuInput<'_>) -> Result<(), HandlerError> {
        self.show_with_edit(input, true).await
    }

    async fn show_with_edit(&self, input: OpenMenuInput<'_>, edit_message: bool) -> Result<(), HandlerError> {
        if let MenuTarget::Edit {
            callback_id: Some(callback_id),
            ..
        } = &input.target
        {
            self.answer(callback_id, input.notice.as_ref()).await;
        }
        let domains = &input.exclude_domains.0;
        let mut screen = existing_screen(input.screen, domains);
        if let Err(err) = track_input(screen, input.fsm).await {
            error!(%err, "Menu state error");
        }

        if input.target.chat_id() != input.chat_cfg.tg_id {
            let result = match &input.target {
                MenuTarget::Edit {
                    message:
                        MenuMessage::EphemeralMessage {
                            chat_id,
                            receiver_user_id,
                            ephemeral_message_id,
                        },
                    ..
                } if screen == Screen::DomainAdd => self.message_cache.set(*chat_id, *receiver_user_id, *ephemeral_message_id).await,
                _ => self.message_cache.remove(input.access.chat_id, input.chat_cfg.tg_id).await,
            };
            if let Err(err) = result {
                error!(%err, "Cache menu message error");
            }
        }

        if !edit_message && matches!(&input.target, MenuTarget::Edit { callback_id: Some(_), .. }) {
            return Ok(());
        }

        let locale = input.chat_cfg.locale();
        if matches!(screen, Screen::Stats | Screen::TrendPeriod { .. }) {
            match self.show_stats(screen, &input.target, locale).await {
                Ok(()) => return Ok(()),
                Err(MessengerError::RichMessageRejected(err)) => {
                    warn!(%err, "Show statistics chart rejected");
                    screen = Screen::Stats;
                }
                Err(err) => {
                    error!(err = %self.error_formatter.format(&err), "Show statistics menu failed");
                    return Ok(());
                }
            }
        }
        let page = Page {
            locale,
            is_group: input.target.chat_id() != input.chat_cfg.tg_id,
            link_is_visible: input.chat_cfg.link_is_visible,
            media_captions_visible: !input.chat_cfg.hides_media_captions(),
            media_titles_visible: input.chat_cfg.media_titles_visible.unwrap_or(DEFAULT_MEDIA_TITLES_VISIBLE),
            domains,
            max_file_size_in_mb: self.cfg.yt_dlp.max_file_size / 1000 / 1000,
            src_url: &self.cfg.bot.src_url,
            news_url: self.cfg.bot.news_url.as_deref(),
            username: self.username(screen).await,
            stats: self.stats_text(screen, locale).await,
            source_count: self.source_count(screen).await,
        };
        let mut view = render(screen, &page);

        match input.target {
            MenuTarget::Send {
                chat_id,
                ephemeral,
                command_message_id,
            } => {
                self.send(
                    chat_id,
                    ephemeral,
                    command_message_id.filter(|_| screen == Screen::Main),
                    view,
                    input.notice,
                    &page,
                )
                .await;
            }
            MenuTarget::Edit { message, callback_id } => {
                if callback_id.is_none() {
                    view.text = with_notice(input.notice, view.text);
                }
                self.edit(message, view).await;
            }
        }

        Ok(())
    }

    async fn send(
        &self,
        chat_id: i64,
        ephemeral: Option<EphemeralMessage>,
        command_message_id: Option<i64>,
        view: View,
        notice: Option<Notice>,
        page: &Page<'_>,
    ) {
        // A new message has no callback answer to carry the notice, so the notice heads the text.
        let text = with_notice(notice, view.text);
        if let Err(err) = self
            .messenger
            .send_menu(SendMenuRequest {
                chat_id,
                ephemeral,
                text: &text,
                keyboard: &view.keyboard,
            })
            .await
        {
            match err {
                MessengerError::AdministratorRequired(_) if ephemeral.is_some() => {
                    let locale = page.locale.as_str();
                    let admin_notice = t!("menu.bot_admin_required", locale = locale);
                    let text = if command_message_id.is_some() {
                        let intro = start_intro(locale, page.source_count);
                        format!("{intro}\n\n{admin_notice}")
                    } else {
                        admin_notice.into_owned()
                    };
                    self.send_notice(chat_id, command_message_id, Notice::new(text)).await;
                }
                err => error!(err = %self.error_formatter.format(&err), "Send menu error"),
            }
            return;
        }
        if let Some(message_id) = command_message_id {
            if let Err(err) = self
                .messenger
                .delete_message(DeleteMessageRequest {
                    outcome: None,
                    chat_id,
                    message_id,
                })
                .await
            {
                error!(err = %self.error_formatter.format(&err), "Delete menu command error");
            }
        }
    }

    async fn send_notice(&self, chat_id: i64, reply_to_message_id: Option<i64>, notice: Notice) {
        let text = with_notice(Some(notice), String::new());
        if let Err(err) = self
            .messenger
            .send_text(SendTextRequest {
                outcome: None,
                chat_id,
                text: text.trim_end(),
                reply_to_message_id,
                ephemeral: None,
                format: Some(TextFormat::Html),
                disable_link_preview: true,
            })
            .await
        {
            error!(err = %self.error_formatter.format(&err), "Send menu notice error");
        }
    }

    async fn answer(&self, callback_id: &str, notice: Option<&Notice>) {
        // Preparing the page or editing it may wait on services or a Telegram cooldown, so answer first.
        //  https://github.com/tdlib/telegram-bot-api/blob/e3e9dd8e5b3d7ab8537cd5a10dc31d5ffa8f82d1/telegram-bot-api/Client.cpp#L150
        if let Err(err) = self
            .messenger
            .answer_callback(AnswerCallbackRequest {
                callback_id,
                text: notice.map(|notice| notice.text.as_str()),
            })
            .await
        {
            error!(err = %self.error_formatter.format(&err), "Answer callback error");
        }
    }

    async fn edit(&self, message: MenuMessage, view: View) {
        if let Err(err) = self
            .messenger
            .edit_menu(EditMenuRequest {
                outcome: None,
                target: message,
                text: &view.text,
                keyboard: &view.keyboard,
            })
            .await
        {
            error!(err = %self.error_formatter.format(&err), "Edit menu error");
        }
    }

    async fn username(&self, screen: Screen) -> String {
        if !matches!(screen, Screen::HelpInline | Screen::HelpGuest) {
            return String::new();
        }
        match self.messenger.username().await {
            Ok(username) => username,
            Err(err) => {
                error!(err = %self.error_formatter.format(&err), "Get messenger username error");
                String::new()
            }
        }
    }

    async fn stats_text(&self, screen: Screen, locale: Locale) -> String {
        if screen == Screen::Stats {
            self.stats.text(locale.as_str()).await
        } else {
            String::new()
        }
    }

    async fn source_count(&self, screen: Screen) -> Option<usize> {
        if screen != Screen::Main {
            return None;
        }
        match tokio::time::timeout(SOURCE_COUNT_TIMEOUT, self.get_source_count.execute()).await {
            Ok(Ok(count)) => Some(count),
            Ok(Err(err)) => {
                warn!(err = %self.error_formatter.format(&err), "Could not count download sources");
                None
            }
            Err(_) => {
                warn!("Counting download sources timed out");
                None
            }
        }
    }
}

pub struct SetMenuLanguage<Messenger> {
    error_formatter: Arc<ErrorFormatter>,
    update_chat_cfg: Arc<chat::UpdateChatConfig>,
    open_menu: Arc<OpenMenu<Messenger>>,
    access: Arc<MenuAccess<Messenger>>,
}

impl<Messenger> SetMenuLanguage<Messenger> {
    #[must_use]
    pub const fn new(
        error_formatter: Arc<ErrorFormatter>,
        update_chat_cfg: Arc<chat::UpdateChatConfig>,
        open_menu: Arc<OpenMenu<Messenger>>,
        access: Arc<MenuAccess<Messenger>>,
    ) -> Self {
        Self {
            error_formatter,
            update_chat_cfg,
            open_menu,
            access,
        }
    }
}

pub struct SetMenuLanguageInput<'a> {
    pub target: MenuTarget<'a>,
    pub locale: Locale,
    pub button_text: Option<&'a str>,
    pub chat_cfg: &'a ChatConfig,
    pub exclude_domains: &'a ChatConfigExcludeDomains,
    pub fsm: &'a Fsm,
    pub access: MenuAccessInput<'a>,
}

impl<Messenger> Interactor<SetMenuLanguageInput<'_>> for &SetMenuLanguage<Messenger>
where
    Messenger: MessengerPort,
{
    type Output = ();
    type Err = HandlerError;

    async fn execute(self, input: SetMenuLanguageInput<'_>) -> Result<Self::Output, Self::Err> {
        if !self
            .access
            .check(&input.access, input.chat_cfg, false, input.target.message())
            .await
        {
            return Ok(());
        }
        let (chat_cfg, notice) = if input.chat_cfg.language == input.locale.as_str() {
            (input.chat_cfg.clone(), None)
        } else {
            match self
                .update_chat_cfg
                .execute(chat::UpdateChatConfigInput {
                    dto: ChatConfigUpdate::new(input.chat_cfg.tg_id).with_language(input.locale.as_str().to_owned()),
                })
                .await
            {
                Ok(chat_cfg) => (chat_cfg, None),
                Err(err) => {
                    error!(err = %self.error_formatter.format(&err), "Update error");
                    let notice = t!("lang.error", locale = input.chat_cfg.locale().as_str()).into_owned();
                    (input.chat_cfg.clone(), Some(Notice::new(notice)))
                }
            }
        };

        // A separate menu can have an older language displayed than the saved setting.
        let already_displayed = notice.is_none()
            && input
                .button_text
                .is_some_and(|text| text == language_button_text(input.locale, true));
        self.open_menu
            .as_ref()
            .show_with_edit(
                OpenMenuInput {
                    target: input.target,
                    screen: Screen::Language,
                    notice,
                    chat_cfg: &chat_cfg,
                    exclude_domains: input.exclude_domains,
                    fsm: input.fsm,
                    access: input.access,
                },
                !already_displayed,
            )
            .await
    }
}

pub struct SetMenuMediaVisibility<Messenger> {
    error_formatter: Arc<ErrorFormatter>,
    update_chat_cfg: Arc<chat::UpdateChatConfig>,
    open_menu: Arc<OpenMenu<Messenger>>,
    access: Arc<MenuAccess<Messenger>>,
}

impl<Messenger> SetMenuMediaVisibility<Messenger> {
    #[must_use]
    pub const fn new(
        error_formatter: Arc<ErrorFormatter>,
        update_chat_cfg: Arc<chat::UpdateChatConfig>,
        open_menu: Arc<OpenMenu<Messenger>>,
        access: Arc<MenuAccess<Messenger>>,
    ) -> Self {
        Self {
            error_formatter,
            update_chat_cfg,
            open_menu,
            access,
        }
    }
}

pub struct SetMenuMediaVisibilityInput<'a> {
    pub target: MenuTarget<'a>,
    pub setting: MediaVisibility,
    pub chat_cfg: &'a ChatConfig,
    pub exclude_domains: &'a ChatConfigExcludeDomains,
    pub fsm: &'a Fsm,
    pub access: MenuAccessInput<'a>,
}

impl<Messenger> Interactor<SetMenuMediaVisibilityInput<'_>> for &SetMenuMediaVisibility<Messenger>
where
    Messenger: MessengerPort,
{
    type Output = ();
    type Err = HandlerError;

    async fn execute(self, input: SetMenuMediaVisibilityInput<'_>) -> Result<Self::Output, Self::Err> {
        if !self
            .access
            .check(&input.access, input.chat_cfg, false, input.target.message())
            .await
        {
            return Ok(());
        }
        let dto = ChatConfigUpdate::new(input.chat_cfg.tg_id);
        let (dto, error_key) = match input.setting {
            MediaVisibility::Link(visible) => (dto.with_link_is_visible(visible), "link_visibility.error"),
            MediaVisibility::Captions(visible) => (dto.with_media_captions_hidden(!visible), "menu.caption_visibility_error"),
            MediaVisibility::Titles(visible) => (dto.with_media_titles_visible(visible), "menu.title_visibility_error"),
        };
        let (chat_cfg, notice) = match self.update_chat_cfg.execute(chat::UpdateChatConfigInput { dto }).await {
            Ok(chat_cfg) => (chat_cfg, None),
            Err(err) => {
                error!(err = %self.error_formatter.format(&err), "Update error");
                let notice = t!(error_key, locale = input.chat_cfg.locale().as_str()).into_owned();
                (input.chat_cfg.clone(), Some(Notice::new(notice)))
            }
        };

        self.open_menu
            .as_ref()
            .show(OpenMenuInput {
                target: input.target,
                screen: Screen::Settings,
                notice,
                chat_cfg: &chat_cfg,
                exclude_domains: input.exclude_domains,
                fsm: input.fsm,
                access: input.access,
            })
            .await
    }
}

pub struct AddMenuDomain<Messenger> {
    error_formatter: Arc<ErrorFormatter>,
    add_domain: Arc<chat::AddExcludeDomain>,
    open_menu: Arc<OpenMenu<Messenger>>,
    access: Arc<MenuAccess<Messenger>>,
    message_cache: Arc<MenuMessageCache>,
}

impl<Messenger> AddMenuDomain<Messenger> {
    #[must_use]
    pub const fn new(
        error_formatter: Arc<ErrorFormatter>,
        add_domain: Arc<chat::AddExcludeDomain>,
        open_menu: Arc<OpenMenu<Messenger>>,
        access: Arc<MenuAccess<Messenger>>,
        message_cache: Arc<MenuMessageCache>,
    ) -> Self {
        Self {
            error_formatter,
            add_domain,
            open_menu,
            access,
            message_cache,
        }
    }
}

pub struct AddMenuDomainInput<'a> {
    pub target: MenuTarget<'a>,
    pub host: Option<&'a str>,
    pub chat_cfg: &'a ChatConfig,
    pub exclude_domains: &'a ChatConfigExcludeDomains,
    pub fsm: &'a Fsm,
    pub access: MenuAccessInput<'a>,
}

impl<Messenger> Interactor<AddMenuDomainInput<'_>> for &AddMenuDomain<Messenger>
where
    Messenger: MessengerPort,
{
    type Output = ();
    type Err = HandlerError;

    async fn execute(self, input: AddMenuDomainInput<'_>) -> Result<Self::Output, Self::Err> {
        let chat_id = input.target.chat_id();
        let (target, private_notice) = self.cached_target(input.target).await;
        if !self.access.check(&input.access, input.chat_cfg, true, target.message()).await {
            if input.fsm.get_state().await.ok().flatten().as_deref() == Some(MenuState::DomainInput.as_ref()) {
                if let Err(err) = input.fsm.finish().await {
                    error!(%err, "Menu state error");
                }
            }
            if chat_id != input.chat_cfg.tg_id {
                if let Err(err) = self.message_cache.remove(chat_id, input.chat_cfg.tg_id).await {
                    error!(%err, "Remove cached menu message error");
                }
            }
            return Ok(());
        }
        let locale = input.chat_cfg.locale().as_str();
        let mut domains = input.exclude_domains.0.clone();
        let (screen, notice) = match input.host {
            None => (
                Screen::DomainAdd,
                Notice::new(t!("menu.domain_invalid", locale = locale).into_owned()),
            ),
            Some(host) if domains.iter().any(|domain| domain == host) => (
                Screen::Domains,
                Notice::new(t!("exclude_domain.already_in_list", locale = locale).into_owned()),
            ),
            Some(_) if domains.len() >= MAX_EXCLUDE_DOMAINS => (
                Screen::Domains,
                Notice::new(t!("exclude_domain.limit_reached", locale = locale).into_owned()),
            ),
            Some(host) => (Screen::Domains, self.add(chat_id, input.chat_cfg, &mut domains, host).await),
        };

        if private_notice {
            if let Err(err) = input.fsm.finish().await {
                error!(%err, "Menu state error");
            }
            if let Err(err) = self.message_cache.remove(chat_id, input.chat_cfg.tg_id).await {
                error!(%err, "Remove cached menu message error");
            }
            self.open_menu.send_notice(input.chat_cfg.tg_id, None, notice).await;
            return Ok(());
        }

        self.open_menu
            .as_ref()
            .show(OpenMenuInput {
                target,
                screen,
                notice: Some(notice),
                chat_cfg: input.chat_cfg,
                exclude_domains: &ChatConfigExcludeDomains(domains),
                fsm: input.fsm,
                access: input.access,
            })
            .await
    }
}

impl<Messenger> AddMenuDomain<Messenger>
where
    Messenger: MessengerPort,
{
    async fn cached_target<'a>(&self, target: MenuTarget<'a>) -> (MenuTarget<'a>, bool) {
        match target {
            MenuTarget::Send {
                chat_id,
                ephemeral: Some(ephemeral),
                ..
            } => {
                let message_id = match self.message_cache.get(chat_id, ephemeral.receiver_user_id).await {
                    Ok(message_id) => message_id,
                    Err(err) => {
                        error!(%err, "Read cached menu message error");
                        None
                    }
                };
                match message_id {
                    Some(ephemeral_message_id) => (
                        MenuTarget::Edit {
                            message: MenuMessage::EphemeralMessage {
                                chat_id,
                                receiver_user_id: ephemeral.receiver_user_id,
                                ephemeral_message_id,
                            },
                            callback_id: None,
                        },
                        false,
                    ),
                    None => (
                        MenuTarget::Send {
                            chat_id: ephemeral.receiver_user_id,
                            ephemeral: None,
                            command_message_id: None,
                        },
                        true,
                    ),
                }
            }
            target => (target, false),
        }
    }

    async fn add(&self, chat_id: i64, chat_cfg: &ChatConfig, domains: &mut Vec<String>, host: &str) -> Notice {
        let locale = chat_cfg.locale().as_str();
        match self
            .add_domain
            .execute(chat::ExcludeDomainInput {
                dto: ChatConfigExcludeDomain::new(chat_id, host.to_owned()),
            })
            .await
        {
            Ok(()) => {
                domains.push(host.to_owned());
                Notice::new(t!("menu.domain_added", locale = locale, domain = host).into_owned())
            }
            Err(err) => {
                let details = self.error_formatter.format(&err).into_owned();
                error!(err = %details, "Add error");
                Notice {
                    text: t!("exclude_domain.add_error", locale = locale).into_owned(),
                    details: Some(details),
                }
            }
        }
    }
}

pub struct RemoveMenuDomain<Messenger> {
    error_formatter: Arc<ErrorFormatter>,
    remove_domain: Arc<chat::RemoveExcludeDomain>,
    open_menu: Arc<OpenMenu<Messenger>>,
    access: Arc<MenuAccess<Messenger>>,
}

impl<Messenger> RemoveMenuDomain<Messenger> {
    #[must_use]
    pub const fn new(
        error_formatter: Arc<ErrorFormatter>,
        remove_domain: Arc<chat::RemoveExcludeDomain>,
        open_menu: Arc<OpenMenu<Messenger>>,
        access: Arc<MenuAccess<Messenger>>,
    ) -> Self {
        Self {
            error_formatter,
            remove_domain,
            open_menu,
            access,
        }
    }
}

pub struct RemoveMenuDomainInput<'a> {
    pub target: MenuTarget<'a>,
    pub domain: DomainKey,
    pub chat_cfg: &'a ChatConfig,
    pub exclude_domains: &'a ChatConfigExcludeDomains,
    pub fsm: &'a Fsm,
    pub access: MenuAccessInput<'a>,
}

impl<Messenger> Interactor<RemoveMenuDomainInput<'_>> for &RemoveMenuDomain<Messenger>
where
    Messenger: MessengerPort,
{
    type Output = ();
    type Err = HandlerError;

    async fn execute(self, input: RemoveMenuDomainInput<'_>) -> Result<Self::Output, Self::Err> {
        if !self.access.check(&input.access, input.chat_cfg, true, input.target.message()).await {
            return Ok(());
        }
        let mut domains = input.exclude_domains.0.clone();
        let notice = self
            .remove(input.target.chat_id(), input.chat_cfg, &mut domains, input.domain)
            .await;

        self.open_menu
            .as_ref()
            .show(OpenMenuInput {
                target: input.target,
                screen: Screen::Domains,
                notice,
                chat_cfg: input.chat_cfg,
                exclude_domains: &ChatConfigExcludeDomains(domains),
                fsm: input.fsm,
                access: input.access,
            })
            .await
    }
}

impl<Messenger> RemoveMenuDomain<Messenger> {
    async fn remove(&self, chat_id: i64, chat_cfg: &ChatConfig, domains: &mut Vec<String>, domain_key: DomainKey) -> Option<Notice> {
        let locale = chat_cfg.locale().as_str();
        let index = domain_key.position(domains)?;
        match self
            .remove_domain
            .execute(chat::ExcludeDomainInput {
                dto: ChatConfigExcludeDomain::new(chat_id, domains[index].clone()),
            })
            .await
        {
            // The notice is a callback answer, capped at 200 characters, so it leaves out the domain.
            //  https://github.com/Desiders/telers/blob/a14a34520eaeffccd1ebdbb4fffe8e44ead81bb9/telers/src/methods/answer_callback_query.rs#L12-L14
            Ok(()) => {
                domains.remove(index);
                Some(Notice::new(t!("menu.domain_removed", locale = locale).into_owned()))
            }
            Err(err) => {
                error!(err = %self.error_formatter.format(&err), "Remove error");
                Some(Notice::new(t!("exclude_domain.remove_error", locale = locale).into_owned()))
            }
        }
    }
}

// Only the add-domain prompt waits for typed input; every other screen cancels it. Finishing first keeps the state
//  stack at one entry, since `set_state` pushes onto it.
//  https://github.com/Desiders/telers/blob/a14a34520eaeffccd1ebdbb4fffe8e44ead81bb9/telers/src/fsm/storage/memory.rs#L47-L57
async fn track_input(screen: Screen, fsm: &Fsm) -> Result<(), FsmError> {
    fsm.finish().await?;
    if screen == Screen::DomainAdd {
        fsm.set_state(MenuState::DomainInput).await?;
    }
    Ok(())
}

fn with_notice(notice: Option<Notice>, text: String) -> String {
    let Some(notice) = notice else {
        return text;
    };
    match notice.details {
        Some(details) => format!(
            "{}\n{}\n\n{text}",
            html_quote(notice.text),
            html_expandable_blockquote(html_quote(details))
        ),
        None => format!("{}\n\n{text}", html_quote(notice.text)),
    }
}

// A domain screen whose domain left the list, after a removal elsewhere, falls back to the list.
fn existing_screen(screen: Screen, domains: &[String]) -> Screen {
    match screen {
        Screen::Domain { key } | Screen::DomainDelete { key } if key.position(domains).is_none() => Screen::Domains,
        screen => screen,
    }
}

struct Page<'a> {
    locale: Locale,
    is_group: bool,
    link_is_visible: bool,
    media_captions_visible: bool,
    media_titles_visible: bool,
    domains: &'a [String],
    max_file_size_in_mb: u64,
    src_url: &'a str,
    news_url: Option<&'a str>,
    username: String,
    stats: String,
    source_count: Option<usize>,
}

struct View {
    text: String,
    keyboard: Keyboard,
}

fn main_menu_text(page: &Page<'_>) -> String {
    let locale = page.locale.as_str();
    let choose = t!("menu.choose_section", locale = locale);
    let intro = start_intro(locale, page.source_count);
    format!("{intro}\n\n{choose}")
}

fn start_intro(locale: &str, source_count: Option<usize>) -> String {
    let intro = t!("menu.main", locale = locale);
    let music = t!("menu.music_recognition", locale = locale);
    let mut text = format!("{intro} {music}");
    if let Some(count) = source_count {
        text.push_str("\n\n");
        text.push_str(&t!("menu.successful_sources", locale = locale, count = count));
    }
    text
}

#[allow(clippy::too_many_lines)]
fn render(screen: Screen, page: &Page<'_>) -> View {
    let locale = page.locale.as_str();
    let label = |key: &str| t!(key, locale = locale).into_owned();
    let back = |to: Screen| open(label("menu.btn_back"), to);

    let (text, buttons) = match screen {
        Screen::Main => {
            let mut buttons = vec![
                open(label("menu.btn_settings"), Screen::Settings),
                open(label("menu.btn_language"), Screen::Language),
                open(label("menu.btn_help"), Screen::Help),
                open(label("menu.btn_stats"), Screen::Stats),
                Button {
                    text: label("menu.btn_source"),
                    action: ButtonAction::Url(page.src_url.to_owned()),
                },
            ];
            if let Some(url) = page.news_url.map(str::trim).filter(|url| !url.is_empty()) {
                buttons.insert(
                    0,
                    Button {
                        text: label("menu.btn_news"),
                        action: ButtonAction::Url(url.to_owned()),
                    },
                );
            }
            (main_menu_text(page), buttons)
        }
        Screen::Settings => (
            label(if page.is_group { "menu.group_settings" } else { "menu.settings" }),
            vec![
                Button {
                    text: with_tick(&label("menu.btn_link_visibility"), page.link_is_visible),
                    action: callback(&SetLinkVisibility {
                        visible: !page.link_is_visible,
                    }),
                },
                Button {
                    text: with_tick(&label("menu.btn_caption_visibility"), page.media_captions_visible),
                    action: callback(&SetCaptionVisibility {
                        visible: !page.media_captions_visible,
                    }),
                },
                Button {
                    text: with_tick(&label("menu.btn_title_visibility"), page.media_titles_visible),
                    action: callback(&SetTitleVisibility {
                        visible: !page.media_titles_visible,
                    }),
                },
                Button {
                    text: label("menu.btn_video_format"),
                    action: ButtonAction::Callback(OPEN_VIDEO_PREFERENCES.to_owned()),
                },
                open(label("menu.btn_domains"), Screen::Domains),
                back(Screen::Main),
            ],
        ),
        Screen::Language => (
            label("menu.language"),
            Locale::ALL
                .into_iter()
                .map(|target| Button {
                    text: language_button_text(target, target == page.locale),
                    action: callback(&SetLanguage { locale: target }),
                })
                .chain([back(Screen::Main)])
                .collect(),
        ),
        Screen::Help => (
            label("menu.help"),
            vec![
                open(label("menu.btn_help_commands"), Screen::HelpCommands),
                open(label("menu.btn_help_arguments"), Screen::HelpArguments),
                open(label("menu.btn_help_inline"), Screen::HelpInline),
                open(label("menu.btn_help_guest"), Screen::HelpGuest),
                back(Screen::Main),
            ],
        ),
        Screen::HelpCommands => (label("help.commands"), vec![back(Screen::Help)]),
        Screen::HelpArguments => {
            let source_code = html_text_link(label("start.source_code_label"), html_quote(page.src_url));
            let text = t!(
                "help.arguments",
                locale = locale,
                max_file_size_in_mb = page.max_file_size_in_mb,
                source_code = source_code,
            )
            .into_owned();
            (text, vec![back(Screen::Help)])
        }
        Screen::HelpInline => (
            t!("help.inline", locale = locale, username = page.username).into_owned(),
            vec![back(Screen::Help)],
        ),
        Screen::HelpGuest => (
            t!("help.guest", locale = locale, username = page.username).into_owned(),
            vec![back(Screen::Help)],
        ),
        Screen::Stats => (
            page.stats.clone(),
            vec![
                open(label("menu.btn_refresh"), Screen::Stats),
                back(Screen::Main),
            ],
        ),
        Screen::TrendPeriod { .. } => unreachable!("Statistics periods have a Rich Message renderer"),
        Screen::Domains => {
            let text = t!(
                "menu.domains",
                locale = locale,
                count = page.domains.len(),
                limit = MAX_EXCLUDE_DOMAINS,
            )
            .into_owned();
            let domains = page.domains.iter().map(|domain| {
                open(
                    domain.clone(),
                    Screen::Domain {
                        key: DomainKey::new(domain),
                    },
                )
            });
            let add = (page.domains.len() < MAX_EXCLUDE_DOMAINS).then(|| open(label("menu.btn_add"), Screen::DomainAdd));
            (text, domains.chain(add).chain([back(Screen::Settings)]).collect())
        }
        Screen::DomainAdd => (label("menu.domain_add"), vec![open(label("menu.btn_cancel"), Screen::Domains)]),
        Screen::Domain { key } => (
            t!("menu.domain", locale = locale, domain = domain_code(page, key)).into_owned(),
            vec![open(label("menu.btn_delete"), Screen::DomainDelete { key }), back(Screen::Domains)],
        ),
        Screen::DomainDelete { key } => (
            t!("menu.domain_delete", locale = locale, domain = domain_code(page, key)).into_owned(),
            vec![
                Button {
                    text: label("menu.btn_confirm_delete"),
                    action: callback(&DeleteDomain { domain: key }),
                },
                back(Screen::Domain { key }),
            ],
        ),
    };

    View {
        text,
        keyboard: Keyboard {
            rows: buttons.into_iter().map(|button| vec![button]).collect(),
        },
    }
}

fn open(text: String, screen: Screen) -> Button {
    Button {
        text,
        action: callback(&OpenScreen { screen }),
    }
}

// Every callback here is a short prefix and a short value, far under the 64-byte limit.
fn callback(data: &impl CallbackData) -> ButtonAction {
    ButtonAction::Callback(data.pack().expect("Menu callback data fits the limit"))
}

fn with_tick(text: &str, value: bool) -> String {
    format!("{text} [{}]", if value { "✅" } else { "❌" })
}

fn language_button_text(locale: Locale, selected: bool) -> String {
    let text = t!("lang.name", locale = locale.as_str());
    if selected {
        format!("{text} [✅]")
    } else {
        text.into_owned()
    }
}

fn domain_code(page: &Page<'_>, domain_key: DomainKey) -> String {
    domain_key
        .position(page.domains)
        .map(|index| html_code(html_quote(&page.domains[index])))
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use telers::fsm::StorageKey;

    fn page(domains: &[String]) -> Page<'_> {
        Page {
            locale: Locale::En,
            is_group: false,
            link_is_visible: true,
            media_captions_visible: false,
            media_titles_visible: true,
            domains,
            max_file_size_in_mb: 50,
            src_url: "https://example.com/source",
            news_url: None,
            username: "test_bot".to_owned(),
            stats: "stats".to_owned(),
            source_count: None,
        }
    }

    fn callbacks(view: &View) -> Vec<&str> {
        view.keyboard
            .rows
            .iter()
            .flatten()
            .filter_map(|button| match &button.action {
                ButtonAction::Callback(data) => Some(data.as_str()),
                ButtonAction::Url(_) => None,
            })
            .collect()
    }

    fn domains(count: usize) -> Vec<String> {
        (0..count).map(|index| format!("site{index}.example")).collect()
    }

    #[test]
    fn every_screen_has_one_button_per_row() {
        let domains = domains(2);
        for screen in [
            Screen::Main,
            Screen::Settings,
            Screen::Language,
            Screen::Help,
            Screen::HelpCommands,
            Screen::HelpArguments,
            Screen::HelpInline,
            Screen::HelpGuest,
            Screen::Stats,
            Screen::Domains,
            Screen::DomainAdd,
            Screen::Domain {
                key: DomainKey::new(&domains[1]),
            },
            Screen::DomainDelete {
                key: DomainKey::new(&domains[1]),
            },
        ] {
            let view = render(screen, &page(&domains));

            assert!(!view.text.is_empty(), "{screen:?}");
            assert!(view.keyboard.rows.iter().all(|row| row.len() == 1), "{screen:?}");
        }
    }

    #[test]
    fn configured_news_link_appears_before_settings() {
        let mut page = page(&[]);
        let default = render(Screen::Main, &page);
        assert_eq!(callbacks(&default)[0], "open:settings");

        page.news_url = Some(" ");
        let blank = render(Screen::Main, &page);
        assert_eq!(blank.keyboard.rows.len(), default.keyboard.rows.len());
        assert_eq!(callbacks(&blank), callbacks(&default));

        page.news_url = Some("https://example.test/news");
        let view = render(Screen::Main, &page);
        assert_eq!(view.keyboard.rows.len(), default.keyboard.rows.len() + 1);
        assert_eq!(view.keyboard.rows[0][0].text, "📰 News");
        assert!(matches!(
            &view.keyboard.rows[0][0].action,
            ButtonAction::Url(url) if url == "https://example.test/news"
        ));
        assert!(matches!(&view.keyboard.rows[1][0].action, ButtonAction::Callback(data) if data == "open:settings"));
        assert_eq!(callbacks(&view), callbacks(&default));
    }

    #[test]
    fn media_toggles_show_the_state_and_set_the_opposite() {
        let mut page = page(&[]);
        let view = render(Screen::Settings, &page);

        assert_eq!(view.keyboard.rows[0][0].text, "🔗 Link in captions [✅]");
        assert_eq!(callbacks(&view)[0], "set_link_visibility:0");
        assert_eq!(view.keyboard.rows[1][0].text, "📝 Media captions [❌]");
        assert_eq!(callbacks(&view)[1], "set_caption_visibility:1");
        assert_eq!(view.keyboard.rows[2][0].text, "🏷️ Media titles [✅]");
        assert_eq!(callbacks(&view)[2], "set_title_visibility:0");

        page.media_captions_visible = true;
        page.media_titles_visible = false;
        let view = render(Screen::Settings, &page);
        assert_eq!(view.keyboard.rows[1][0].text, "📝 Media captions [✅]");
        assert_eq!(callbacks(&view)[1], "set_caption_visibility:0");
        assert_eq!(view.keyboard.rows[2][0].text, "🏷️ Media titles [❌]");
        assert_eq!(callbacks(&view)[2], "set_title_visibility:1");
    }

    #[test]
    fn current_language_is_ticked() {
        let mut page = page(&[]);
        page.locale = Locale::Fa;
        let view = render(Screen::Language, &page);
        let labels: Vec<&str> = view.keyboard.rows.iter().flatten().map(|button| button.text.as_str()).collect();

        assert_eq!(
            labels,
            [
                "English",
                "Русский",
                "Українська",
                "العربية",
                "Español",
                "فارسی [✅]",
                "हिन्दी",
                "Bahasa Indonesia",
                "Português (Brasil)",
                "Tiếng Việt",
                "◀️ بازگشت",
            ]
        );
        assert_eq!(
            callbacks(&view),
            [
                "set_language:en",
                "set_language:ru",
                "set_language:uk",
                "set_language:ar",
                "set_language:es",
                "set_language:fa",
                "set_language:hi",
                "set_language:id",
                "set_language:pt",
                "set_language:vi",
                "open:main",
            ]
        );
    }

    #[test]
    fn domain_list_offers_add_only_below_the_limit() {
        let below = domains(MAX_EXCLUDE_DOMAINS - 1);
        let full = domains(MAX_EXCLUDE_DOMAINS);

        assert!(callbacks(&render(Screen::Domains, &page(&below))).contains(&"open:domain_add"));
        assert!(!callbacks(&render(Screen::Domains, &page(&full))).contains(&"open:domain_add"));
    }

    #[test]
    fn domain_buttons_address_the_domain_by_fingerprint() {
        let domains = domains(2);
        let view = render(Screen::Domains, &page(&domains));

        assert_eq!(view.keyboard.rows[1][0].text, "site1.example");
        assert_eq!(callbacks(&view)[1], "open:domain.32ab1009d7fbd54d");
    }

    #[test]
    fn delete_is_confirmed_before_it_happens() {
        let domains = domains(1);
        let key = DomainKey::new(&domains[0]);
        let open_confirm = callbacks(&render(Screen::Domain { key }, &page(&domains)))[0].to_owned();
        let delete = callbacks(&render(Screen::DomainDelete { key }, &page(&domains)))[0].to_owned();

        assert_eq!(open_confirm, "open:domain_delete.811f612f78b710f2");
        assert_eq!(delete, "delete_domain:811f612f78b710f2");
        assert!(open_confirm.len() <= 64);
    }

    #[test]
    fn a_domain_screen_whose_domain_left_the_list_falls_back_to_the_list() {
        let domains = domains(2);
        let gone = DomainKey::new("gone.example");
        let kept = DomainKey::new(&domains[1]);

        assert_eq!(existing_screen(Screen::Domain { key: gone }, &domains), Screen::Domains);
        assert_eq!(existing_screen(Screen::DomainDelete { key: gone }, &domains), Screen::Domains);
        assert_eq!(
            existing_screen(Screen::Domain { key: kept }, &domains),
            Screen::Domain { key: kept }
        );
    }

    #[test]
    fn error_details_follow_the_notice_in_an_expandable_quote() {
        let notice = Notice {
            text: "Failed <add>".to_owned(),
            details: Some("Connection <refused>".to_owned()),
        };

        assert_eq!(
            with_notice(Some(notice), "Menu".to_owned()),
            "Failed &lt;add&gt;\n<blockquote expandable>Connection &lt;refused&gt;</blockquote>\n\nMenu"
        );
        assert_eq!(
            with_notice(Some(Notice::new("Added".to_owned())), "Menu".to_owned()),
            "Added\n\nMenu"
        );
        assert_eq!(with_notice(None, "Menu".to_owned()), "Menu");
    }

    #[tokio::test]
    async fn only_the_add_screen_waits_for_a_domain() {
        let fsm = Fsm::new(MemoryStorage::new(), StorageKey::new(1, 2, 2, None, None));
        track_input(Screen::DomainAdd, &fsm).await.unwrap();
        track_input(Screen::DomainAdd, &fsm).await.unwrap();
        assert_eq!(fsm.get_states().await.unwrap().as_ref(), [MenuState::DomainInput.as_ref().into()]);
        track_input(Screen::Domains, &fsm).await.unwrap();
        assert_eq!(fsm.get_state().await.unwrap(), None);
    }
}
