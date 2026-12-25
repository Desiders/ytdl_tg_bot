use std::{
    future::{ready, Future},
    sync::{Arc, Mutex},
    time::Duration,
};

use froodi::Inject;
use migration::{Migrator, MigratorTrait as _};
use rust_i18n::t;
use sea_orm::{ConnectOptions, Database};
use telers::{
    event::EventReturn,
    filters::CommandObject,
    fsm::{MemoryStorage, StorageKey},
    types::{Message, MessageText},
    Extension,
};
use testcontainers_modules::{
    postgres::Postgres,
    testcontainers::{runners::AsyncRunner as _, ContainerAsync, ImageExt as _},
};
use tokio::time::{sleep, timeout};

use super::{
    config::{ChangeMediaVisibility, MAX_EXCLUDE_DOMAINS},
    menu::{
        AddMenuDomain, AddMenuDomainInput, Fsm, MenuTarget, OpenMenu, OpenMenuInput, RemoveMenuDomain, RemoveMenuDomainInput,
        SetMenuLanguage, SetMenuLanguageInput, SetMenuMediaVisibility, SetMenuMediaVisibilityInput,
    },
    stats::{Stats, StatsInput},
    test_support, Interactor,
};
use crate::{
    database::{SeaOrmTxManager, TxManager, TxManagerFactories},
    entities::{language::Language, Chat, ChatConfig, ChatConfigExcludeDomain, ChatConfigExcludeDomains, MediaOptions, OwnChatConfig},
    handlers::config::change_media_visibility,
    locale::Locale,
    services::{
        chat, downloaded_media,
        menu_access::{MenuAccess, MenuAccessInput},
        menu_message_cache::MenuMessageCache,
        messenger::{
            AnswerCallbackRequest, AnswerGuestRequest, AnswerInlineErrorRequest, AnswerInlineQueryRequest, Button, ButtonAction,
            DeleteMessageRequest, EditCaptionRequest, EditMediaByIdRequest, EditMenuRequest, EditRichMenuRequest, EditTextRequest,
            EphemeralMessage, Keyboard, MenuMessage, MessengerError, MessengerPort, RichBlock, SendMediaByIdRequest, SendMediaGroupRequest,
            SendMenuRequest, SendRichMenuRequest, SendTextRequest, SentMessage, UploadAudioRequest, UploadPhotoRequest,
            UploadPhotoUrlRequest, UploadVideoRequest, UploadedMedia,
        },
        node_router, queue,
        stats_trends::Trends,
    },
    utils::ErrorFormatter,
    value_objects::{
        format::OPEN_VIDEO_PREFERENCES,
        menu::{DomainKey, MediaVisibility, MenuState, Screen},
        ChatType,
    },
};

const CHAT_ID: i64 = 1;
const CALLBACK_ID: &str = "synthetic-callback";
const EDIT: MenuTarget<'static> = MenuTarget::Edit {
    message: MenuMessage::ChatMessage {
        chat_id: CHAT_ID,
        message_id: 2,
    },
    callback_id: Some(CALLBACK_ID),
};

fn access_input(chat_id: i64, callback_id: Option<&'static str>) -> MenuAccessInput<'static> {
    let is_group = chat_id != CHAT_ID;
    MenuAccessInput {
        chat_id,
        chat_type: if is_group { ChatType::Group } else { ChatType::Private },
        user_id: Some(CHAT_ID),
        is_bot: false,
        sender_chat_id: None,
        menu_owner_id: is_group.then_some(CHAT_ID),
        callback_id,
        ephemeral_message_id: is_group.then_some(2),
    }
}

struct RecordingMessenger(Arc<Mutex<Vec<String>>>, Arc<Mutex<Option<MessengerError>>>);

impl RecordingMessenger {
    fn record(&self, event: String) {
        self.0.lock().unwrap().push(event);
    }
}

impl MessengerPort for RecordingMessenger {
    async fn is_chat_administrator(&self, _: i64, user_id: i64) -> Result<bool, MessengerError> {
        Ok(user_id == CHAT_ID)
    }
    async fn answer_guest(&self, _: AnswerGuestRequest<'_>) -> Result<String, MessengerError> {
        unreachable!()
    }
    async fn username(&self) -> Result<String, MessengerError> {
        Ok("test_bot".into())
    }
    async fn send_menu(&self, request: SendMenuRequest<'_>) -> Result<(), MessengerError> {
        if let Some(ephemeral) = request.ephemeral {
            self.record(format!(
                "ephemeral send {}:{}:{:?}",
                request.chat_id, ephemeral.receiver_user_id, ephemeral.reply_to_ephemeral_message_id
            ));
        }
        self.record(format!("send {}", menu(request.text, request.keyboard)));
        match self.1.lock().unwrap().take() {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }
    async fn edit_menu(&self, request: EditMenuRequest<'_>) -> Result<(), MessengerError> {
        if let MenuMessage::EphemeralMessage {
            chat_id,
            receiver_user_id,
            ephemeral_message_id,
        } = request.target
        {
            self.record(format!("ephemeral edit {chat_id}:{receiver_user_id}:{ephemeral_message_id}"));
        }
        self.record(format!("edit {}", menu(request.text, request.keyboard)));
        Ok(())
    }
    async fn answer_callback(&self, request: AnswerCallbackRequest<'_>) -> Result<(), MessengerError> {
        assert_eq!(request.callback_id, CALLBACK_ID);
        self.record(format!("answer {:?}", request.text));
        Ok(())
    }
    async fn send_text(&self, request: SendTextRequest<'_>) -> Result<SentMessage, MessengerError> {
        if let Some(thread) = request.message_thread_id {
            self.record(format!("thread {thread}"));
        }
        if let Some(ephemeral) = request.ephemeral {
            self.record(format!(
                "ephemeral notice {}:{}:{:?} {}",
                request.chat_id, ephemeral.receiver_user_id, ephemeral.reply_to_ephemeral_message_id, request.text,
            ));
            return self.1.lock().unwrap().take().map_or(Ok(SentMessage { message_id: 0 }), Err);
        }
        self.record(format!("notice {} {}", request.chat_id, request.text));
        if let Some(message_id) = request.reply_to_message_id {
            self.record(format!("reply {message_id}"));
        }
        Ok(SentMessage { message_id: 3 })
    }
    async fn edit_text(&self, request: EditTextRequest<'_>) -> Result<(), MessengerError> {
        self.record(format!("edit text {}", request.text));
        Ok(())
    }
    fn send_rich_menu(&self, request: SendRichMenuRequest<'_>) -> impl Future<Output = Result<MenuMessage, MessengerError>> + Send {
        let mut lines = vec![];
        rich_blocks(request.blocks, &mut lines);
        self.record(format!("send rich {}", lines.join("\n")));
        let chat_id = request.chat_id;
        let target = match request.ephemeral {
            Some(receiver) => {
                self.record(format!(
                    "ephemeral rich {chat_id}:{}:{:?}",
                    receiver.receiver_user_id, receiver.reply_to_ephemeral_message_id
                ));
                MenuMessage::EphemeralMessage {
                    chat_id,
                    receiver_user_id: receiver.receiver_user_id,
                    ephemeral_message_id: 2,
                }
            }
            None => MenuMessage::ChatMessage { chat_id, message_id: 3 },
        };
        ready(self.1.lock().unwrap().take().map_or(Ok(target), Err))
    }
    fn edit_rich_menu(&self, request: EditRichMenuRequest<'_>) -> impl Future<Output = Result<(), MessengerError>> + Send {
        let mut lines = vec![];
        rich_blocks(request.blocks, &mut lines);
        if let MenuMessage::EphemeralMessage {
            chat_id,
            receiver_user_id,
            ephemeral_message_id,
        } = request.target
        {
            self.record(format!("ephemeral edit {chat_id}:{receiver_user_id}:{ephemeral_message_id}"));
        }
        self.record(format!("edit rich {}", lines.join("\n")));
        ready(Ok(()))
    }
    async fn edit_caption(&self, _: EditCaptionRequest<'_>) -> Result<(), MessengerError> {
        unreachable!()
    }
    fn delete_ephemeral_message(
        &self,
        chat_id: i64,
        receiver_user_id: i64,
        ephemeral_message_id: i64,
    ) -> impl Future<Output = Result<(), MessengerError>> + Send {
        self.record(format!("ephemeral delete {chat_id}:{receiver_user_id}:{ephemeral_message_id}"));
        ready(Ok(()))
    }
    async fn delete_message(&self, request: DeleteMessageRequest<'_>) -> Result<(), MessengerError> {
        self.record(format!("delete {}:{}", request.chat_id, request.message_id));
        Err(MessengerError::new("Synthetic delete failure"))
    }
    async fn answer_inline_error(&self, _: AnswerInlineErrorRequest<'_>) -> Result<(), MessengerError> {
        unreachable!()
    }
    async fn answer_inline_query(&self, _: AnswerInlineQueryRequest<'_>) -> Result<(), MessengerError> {
        unreachable!()
    }
    async fn upload_video(&self, _: UploadVideoRequest<'_>) -> Result<UploadedMedia, MessengerError> {
        unreachable!()
    }
    async fn upload_audio(&self, _: UploadAudioRequest<'_>) -> Result<UploadedMedia, MessengerError> {
        unreachable!()
    }
    async fn upload_photo(&self, _: UploadPhotoRequest<'_>) -> Result<UploadedMedia, MessengerError> {
        unreachable!()
    }
    async fn upload_photo_url(&self, _: UploadPhotoUrlRequest<'_>) -> Result<UploadedMedia, MessengerError> {
        unreachable!()
    }
    async fn send_video_by_id(&self, _: SendMediaByIdRequest<'_>) -> Result<SentMessage, MessengerError> {
        unreachable!()
    }
    async fn send_audio_by_id(&self, _: SendMediaByIdRequest<'_>) -> Result<SentMessage, MessengerError> {
        unreachable!()
    }
    async fn send_photo_by_id(&self, _: SendMediaByIdRequest<'_>) -> Result<SentMessage, MessengerError> {
        unreachable!()
    }
    async fn edit_video_by_id(&self, _: EditMediaByIdRequest<'_>) -> Result<(), MessengerError> {
        unreachable!()
    }
    async fn edit_audio_by_id(&self, _: EditMediaByIdRequest<'_>) -> Result<(), MessengerError> {
        unreachable!()
    }
    async fn edit_photo_by_id(&self, _: EditMediaByIdRequest<'_>) -> Result<(), MessengerError> {
        unreachable!()
    }
    async fn send_media_group(&self, _: SendMediaGroupRequest<'_>) -> Result<Option<SentMessage>, MessengerError> {
        unreachable!()
    }
}

// The keyboard is recorded too, since toggling link visibility changes only a button.
fn menu(text: &str, keyboard: &Keyboard) -> String {
    let buttons: Vec<String> = keyboard
        .rows
        .iter()
        .flatten()
        .map(|button| match &button.action {
            ButtonAction::Callback(data) => format!("[{} {data}]", button.text),
            ButtonAction::Url(url) => format!("[{} {url}]", button.text),
        })
        .collect();
    format!("{text}\n{}", buttons.join(" "))
}

fn rich_blocks(blocks: &[RichBlock], lines: &mut Vec<String>) {
    fn button_data(button: &Button) -> String {
        match &button.action {
            ButtonAction::Callback(data) | ButtonAction::Url(data) => format!("[{} {data}]", button.text),
        }
    }

    for block in blocks {
        match block {
            RichBlock::Heading(text) | RichBlock::Paragraph(text) | RichBlock::ExpandableBlockquote(text) => lines.push(text.clone()),
            RichBlock::PhotoSlideshow(slides) => {
                assert!(slides.iter().all(|bytes| bytes.starts_with(b"\x89PNG\r\n\x1a\n")));
                lines.push(format!("[chart slideshow: {} photos]", slides.len()));
            }
            RichBlock::Choice { button, selected, .. } => {
                let marker = if *selected { "◉" } else { "○" };
                lines.push(format!("{marker} {}", button_data(button)));
            }
            RichBlock::Buttons(buttons) => lines.push(buttons.iter().map(button_data).collect::<Vec<_>>().join(" ")),
            RichBlock::StyledButtons(buttons) => lines.push(
                buttons
                    .iter()
                    .map(|(button, style)| format!("{style:?} {}", button_data(button)))
                    .collect::<Vec<_>>()
                    .join(" "),
            ),
        }
    }
}

struct Fixture {
    events: Arc<Mutex<Vec<String>>>,
    menu_send_error: Arc<Mutex<Option<MessengerError>>>,
    tx_manager: Arc<Box<dyn TxManager>>,
    formatter: Arc<ErrorFormatter>,
    stats: Arc<Stats<RecordingMessenger>>,
    open_menu: Arc<OpenMenu<RecordingMessenger>>,
    access: Arc<MenuAccess<RecordingMessenger>>,
    message_cache: Arc<MenuMessageCache>,
    fsm: Fsm,
    _postgres: ContainerAsync<Postgres>,
    _redis: queue::test_support::Fixture,
}

struct Saved {
    config: ChatConfig,
    exclude_domains: ChatConfigExcludeDomains,
}

impl Fixture {
    async fn new(domains: &[String]) -> Self {
        Self::with_connect_options(domains, |_| {}).await
    }

    async fn with_connect_options(domains: &[String], configure: impl FnOnce(&mut ConnectOptions)) -> Self {
        let postgres = Postgres::default().with_tag("18-alpine").start().await.unwrap();
        let port = postgres.get_host_port_ipv4(5432).await.unwrap();
        let mut options = ConnectOptions::new(format!("postgres://postgres:postgres@127.0.0.1:{port}/postgres"));
        configure(&mut options);
        let conn = Database::connect(options).await.unwrap();
        Migrator::up(&conn, None).await.unwrap();

        let tx_manager: Arc<Box<dyn TxManager>> = Arc::new(Box::new(SeaOrmTxManager::new(
            Arc::new(conn),
            Arc::new(TxManagerFactories::default()),
        )));

        chat::SaveChat::new(tx_manager.clone())
            .execute(chat::SaveChatInput {
                chat: Chat::new(CHAT_ID, None, ChatType::Private),
                chat_config: ChatConfig::new(CHAT_ID, false, "en".into()),
            })
            .await
            .unwrap();
        for domain in domains {
            chat::AddExcludeDomain::new(tx_manager.clone())
                .execute(chat::ExcludeDomainInput {
                    dto: ChatConfigExcludeDomain::new(CHAT_ID, domain.clone()),
                })
                .await
                .unwrap();
        }

        let redis = queue::test_support::Fixture::new().await;
        let message_cache = Arc::new(MenuMessageCache::new(redis.connection()));

        let events = Arc::new(Mutex::new(Vec::new()));
        let menu_send_error = Arc::new(Mutex::new(None));
        let formatter = Arc::new(ErrorFormatter::new("test"));
        let messenger = Arc::new(RecordingMessenger(events.clone(), menu_send_error.clone()));
        let access = Arc::new(MenuAccess::new(messenger.clone(), formatter.clone()));
        let stats = Arc::new(Stats::new(
            formatter.clone(),
            messenger.clone(),
            Arc::new(downloaded_media::GetStats::new(tx_manager.clone())),
            Arc::new(node_router::GetStats::new(test_support::router(1))),
            redis.queue.clone(),
            Arc::new(Trends::new(tx_manager.clone())),
        ));

        Self {
            events,
            menu_send_error,
            stats: stats.clone(),
            open_menu: Arc::new(OpenMenu::new(
                Arc::new(test_support::config()),
                formatter.clone(),
                messenger,
                stats,
                Arc::new(downloaded_media::GetSourceCount::new(tx_manager.clone())),
                access.clone(),
                message_cache.clone(),
            )),
            access,
            message_cache,
            formatter,
            fsm: Fsm::new(MemoryStorage::new(), StorageKey::new(1, CHAT_ID, CHAT_ID, None, None)),
            tx_manager,
            _postgres: postgres,
            _redis: redis,
        }
    }

    async fn add_downloaded_video(&self, id: &str, domain: Option<&str>) {
        downloaded_media::AddVideo::new(self.tx_manager.clone())
            .execute(downloaded_media::AddMediaInput {
                file_id: format!("file-{id}"),
                id: id.into(),
                display_id: None,
                title: None,
                title_is_generated: false,
                description: None,
                media_format_id: None,
                domain: domain.map(ToOwned::to_owned),
                audio_language: Language::default(),
                sections: None,
                overwrite_cache: false,
            })
            .await
            .unwrap();
    }

    async fn chat(&self) -> Saved {
        self.chat_by_id(CHAT_ID).await
    }

    async fn chat_by_id(&self, chat_id: i64) -> Saved {
        let reader = self.tx_manager.chat_config_reader();
        Saved {
            config: reader.get(chat_id).await.unwrap().unwrap(),
            exclude_domains: reader.get_exclude_domains(chat_id).await.unwrap(),
        }
    }

    // The menu `OpenMenu` draws for the saved chat, to compare an interactor's result against.
    async fn saved_menu(&self, screen: Screen) -> String {
        let Saved { config, exclude_domains } = self.chat().await;
        self.open_menu
            .as_ref()
            .execute(OpenMenuInput {
                access: access_input(CHAT_ID, Some(CALLBACK_ID)),
                target: EDIT,
                screen,
                notice: None,
                chat_cfg: &config,
                exclude_domains: &exclude_domains,
                fsm: &self.fsm,
            })
            .await
            .unwrap();

        let edit = self.events.lock().unwrap().pop().unwrap();
        edit.strip_prefix("edit ").unwrap().to_owned()
    }

    fn events(&self) -> Vec<String> {
        self.events.lock().unwrap().clone()
    }

    async fn send_visibility_command(&self, message: MessageText, config: &ChatConfig) {
        let interactor = Arc::new(ChangeMediaVisibility::new(
            self.formatter.clone(),
            Arc::new(RecordingMessenger(self.events.clone(), self.menu_send_error.clone())),
            Arc::new(chat::UpdateChatConfig::new(self.tx_manager.clone())),
        ));
        let command = CommandObject::extract(&message.text).unwrap();
        let result = change_media_visibility(
            Message::Text(message),
            command,
            Extension(OwnChatConfig(Some(config.clone()))),
            Inject(interactor),
        )
        .await
        .unwrap();
        assert_eq!(result, EventReturn::Finish);
    }

    async fn add(&self, host: &str) {
        let Saved { config, exclude_domains } = self.chat().await;
        AddMenuDomain::new(
            self.formatter.clone(),
            Arc::new(chat::AddExcludeDomain::new(self.tx_manager.clone())),
            self.open_menu.clone(),
            self.access.clone(),
            self.message_cache.clone(),
        )
        .execute(AddMenuDomainInput {
            access: access_input(CHAT_ID, None),
            target: MenuTarget::Send {
                chat_id: CHAT_ID,
                ephemeral: None,
                command_message_id: None,
            },
            host: Some(host),
            chat_cfg: &config,
            exclude_domains: &exclude_domains,
            fsm: &self.fsm,
        })
        .await
        .unwrap();
    }

    async fn remove(&self, domain: DomainKey) {
        let Saved { config, exclude_domains } = self.chat().await;
        RemoveMenuDomain::new(
            self.formatter.clone(),
            Arc::new(chat::RemoveExcludeDomain::new(self.tx_manager.clone())),
            self.open_menu.clone(),
            self.access.clone(),
        )
        .execute(RemoveMenuDomainInput {
            access: access_input(CHAT_ID, Some(CALLBACK_ID)),
            target: EDIT,
            domain,
            chat_cfg: &config,
            exclude_domains: &exclude_domains,
            fsm: &self.fsm,
        })
        .await
        .unwrap();
    }
}

fn domains(count: usize) -> Vec<String> {
    (0..count).map(|index| format!("site{index}.example")).collect()
}

#[tokio::test]
async fn private_statistics_place_the_buttons_below_the_chart() {
    use crate::value_objects::menu::OpenScreen;
    use telers::callback_data::CallbackData as _;

    let fixture = Fixture::new(&[]).await;
    let Saved { config, exclude_domains } = fixture.chat().await;
    let open = |screen| {
        fixture.open_menu.as_ref().execute(OpenMenuInput {
            access: access_input(CHAT_ID, Some(CALLBACK_ID)),
            target: EDIT,
            screen,
            notice: None,
            chat_cfg: &config,
            exclude_domains: &exclude_domains,
            fsm: &fixture.fsm,
        })
    };
    open(OpenScreen::unpack("open:trends").unwrap().screen).await.unwrap();
    let events = fixture.events();
    assert_eq!(events[0], "answer None");
    assert!(events[1].starts_with("edit rich Statistics\n- Total chats: 1"));
    assert_eq!(events[1].matches("[chart slideshow: 3 photos]").count(), 1);
    let (_, buttons) = events[1].split_once("\n[chart slideshow: 3 photos]\n").unwrap();
    assert!(buttons.contains("✓ 30 days"));
    assert!(buttons.contains("[All time open:trend.all]"));
    let callback = buttons
        .split_whitespace()
        .find(|word| *word == "open:trend.60]")
        .unwrap()
        .trim_end_matches(']');
    let screen = OpenScreen::unpack(callback).unwrap().screen;
    assert_eq!(screen, Screen::TrendPeriod { days: Some(60) });

    let mut group = Chat::new(-42, None, ChatType::Group);
    group.created_at -= time::Duration::days(1);
    chat::SaveChat::new(fixture.tx_manager.clone())
        .execute(chat::SaveChatInput {
            chat: group,
            chat_config: ChatConfig::new(-42, false, "en".into()),
        })
        .await
        .unwrap();
    open(screen).await.unwrap();
    let events = fixture.events();
    assert!(events[3].starts_with("edit rich Statistics\n- Total chats: 2"));
    assert_eq!(events[3].matches("[chart slideshow: 3 photos]").count(), 1);
    let (_, buttons) = events[3].split_once("\n[chart slideshow: 3 photos]\n").unwrap();
    assert!(buttons.contains("✓ 60 days"));
    let refresh = t!("menu.btn_refresh", locale = "en");
    let back = t!("menu.btn_back", locale = "en");
    let actions = format!("[{refresh} open:trend.60] [{back} open:main]");
    assert_eq!(buttons.lines().last(), Some(actions.as_str()));
}

#[tokio::test]
async fn group_statistics_show_the_chart_in_the_menu_and_public_reply() {
    const GROUP_ID: i64 = -2;
    const DOMAIN: &str = "media.example.test";
    let fixture = Fixture::new(&[]).await;
    fixture.add_downloaded_video("stats-video", Some(DOMAIN)).await;
    let Saved { config, exclude_domains } = fixture.chat().await;
    for (screen, period) in [(Screen::Stats, 30), (Screen::TrendPeriod { days: Some(60) }, 60)] {
        fixture
            .open_menu
            .as_ref()
            .execute(OpenMenuInput {
                access: access_input(GROUP_ID, Some(CALLBACK_ID)),
                target: MenuTarget::Edit {
                    message: MenuMessage::EphemeralMessage {
                        chat_id: GROUP_ID,
                        receiver_user_id: CHAT_ID,
                        ephemeral_message_id: 2,
                    },
                    callback_id: Some(CALLBACK_ID),
                },
                screen,
                notice: None,
                chat_cfg: &config,
                exclude_domains: &exclude_domains,
                fsm: &fixture.fsm,
            })
            .await
            .unwrap();
        let events = std::mem::take(&mut *fixture.events.lock().unwrap());
        assert_eq!(&events[..2], ["answer None", "ephemeral edit -2:1:2"]);
        assert!(events[2].starts_with("edit rich Statistics"));
        assert!(!events[2].contains(DOMAIN));
        let (_, buttons) = events[2].split_once("\n[chart slideshow: 3 photos]\n").unwrap();
        assert!(buttons.contains(&format!("✓ {period} days")));
        let refresh = t!("menu.btn_refresh", locale = "en");
        assert!(buttons.contains(&format!("[{refresh} open:trend.{period}]")));
    }

    let public_stats = || {
        fixture.stats.as_ref().execute(StatsInput {
            chat_id: GROUP_ID,
            is_group: true,
            reply_to_message_id: Some(7),
            chat_cfg: Some(&config),
        })
    };
    public_stats().await.unwrap();
    let events = std::mem::take(&mut *fixture.events.lock().unwrap());
    assert_eq!(events.len(), 1);
    assert!(events[0].starts_with("send rich Statistics"));
    assert!(!events[0].contains(DOMAIN));
    assert!(events[0].ends_with("\n[chart slideshow: 3 photos]"));

    *fixture.menu_send_error.lock().unwrap() = Some(MessengerError::RichMessageRejected("Synthetic media rejection".into()));
    public_stats().await.unwrap();
    let events = std::mem::take(&mut *fixture.events.lock().unwrap());
    assert!(events[1].starts_with("notice -2 <b>Statistics</b>"));
    assert!(!events[1].contains(DOMAIN));
    assert_eq!(events[2], "reply 7");

    *fixture.menu_send_error.lock().unwrap() = Some(MessengerError::new("Synthetic transport error"));
    public_stats().await.unwrap();
    assert_eq!(fixture.events().len(), 1);
}

#[tokio::test]
async fn statistics_answer_immediately_and_stay_available_when_redis_stalls() {
    let fixture = Fixture::new(&[]).await;
    fixture._redis.queue.ensure_group().await.unwrap();
    let Saved { config, exclude_domains } = fixture.chat().await;
    let mut conn = fixture._redis.connection();
    let _: () = redis::cmd("CLIENT")
        .arg("PAUSE")
        .arg(30_000)
        .arg("ALL")
        .query_async(&mut conn)
        .await
        .unwrap();

    let mut opening = Box::pin(fixture.open_menu.as_ref().execute(OpenMenuInput {
        access: access_input(CHAT_ID, Some(CALLBACK_ID)),
        target: EDIT,
        screen: Screen::Stats,
        notice: None,
        chat_cfg: &config,
        exclude_domains: &exclude_domains,
        fsm: &fixture.fsm,
    }));
    tokio::select! {
        result = &mut opening => panic!("Statistics did not wait for the paused queue: {result:?}"),
        () = sleep(Duration::from_millis(100)) => {}
    }
    assert_eq!(fixture.events(), ["answer None"]);

    timeout(Duration::from_secs(5), opening).await.unwrap().unwrap();
    let events = fixture.events();
    assert_eq!(events.len(), 2, "{events:?}");
    assert!(events[1].starts_with("edit rich "));
    assert!(events[1].contains(t!("stats.queue_unavailable", locale = "en").as_ref()));
}

#[tokio::test]
async fn the_add_screen_arms_the_domain_prompt_and_another_screen_clears_it() {
    let fixture = Fixture::new(&[]).await;
    let Saved { config, exclude_domains } = fixture.chat().await;

    for chat_id in [CHAT_ID, -2] {
        let fsm = Fsm::new(MemoryStorage::new(), StorageKey::new(1, chat_id, CHAT_ID, None, None));
        for screen in [Screen::DomainAdd, Screen::Domains] {
            let target = if chat_id == CHAT_ID {
                EDIT
            } else {
                MenuTarget::Edit {
                    message: MenuMessage::EphemeralMessage {
                        chat_id,
                        receiver_user_id: CHAT_ID,
                        ephemeral_message_id: 2,
                    },
                    callback_id: Some(CALLBACK_ID),
                }
            };
            fixture
                .open_menu
                .as_ref()
                .execute(OpenMenuInput {
                    target,
                    screen,
                    notice: None,
                    chat_cfg: &config,
                    exclude_domains: &exclude_domains,
                    fsm: &fsm,
                    access: access_input(chat_id, Some(CALLBACK_ID)),
                })
                .await
                .unwrap();

            let expected = (screen == Screen::DomainAdd).then(|| MenuState::DomainInput.as_ref().into());
            assert_eq!(fsm.get_state().await.unwrap(), expected, "{screen:?}");
            let message_id = (chat_id != CHAT_ID && screen == Screen::DomainAdd).then_some(2);
            assert_eq!(fixture.message_cache.get(chat_id, CHAT_ID).await.unwrap(), message_id);
        }
    }
}

#[tokio::test]
async fn removing_a_domain_deletes_that_domain_and_answers_before_editing() {
    let fixture = Fixture::new(&domains(2)).await;
    let before = fixture.chat().await.exclude_domains;

    // Not the first row, so removing by position 0 instead of by fingerprint fails.
    fixture.remove(DomainKey::new(&before.0[1])).await;

    let after = fixture.chat().await.exclude_domains;
    assert_eq!(after.0, [before.0[0].clone()]);

    let events = fixture.events();
    assert_eq!(events.len(), 2, "{events:?}");
    assert_eq!(events[0], r#"answer Some("Domain removed")"#);
    assert_eq!(events[1], format!("edit {}", fixture.saved_menu(Screen::Domains).await));
}

#[tokio::test]
async fn removing_a_domain_that_already_left_changes_nothing() {
    let fixture = Fixture::new(&domains(2)).await;

    fixture.remove(DomainKey::new("gone.example")).await;

    let after = fixture.chat().await.exclude_domains;
    assert_eq!(after.0.len(), 2);

    let events = fixture.events();
    assert_eq!(events[0], "answer None");
    assert_eq!(events[1], format!("edit {}", fixture.saved_menu(Screen::Domains).await));
}

#[tokio::test]
async fn adding_a_domain_saves_it_and_heads_the_menu_with_the_notice() {
    let fixture = Fixture::new(&[]).await;

    fixture.add("new.example").await;

    let after = fixture.chat().await.exclude_domains;
    assert_eq!(after.0, ["new.example"]);

    let sent = fixture.events().remove(0);
    let menu = fixture.saved_menu(Screen::Domains).await;
    assert_eq!(sent, format!("send Domain new.example added\n\n{menu}"));
}

#[tokio::test]
async fn adding_a_domain_already_in_the_list_is_refused() {
    let fixture = Fixture::new(&domains(2)).await;

    fixture.add("site0.example").await;

    let after = fixture.chat().await.exclude_domains;
    assert_eq!(after.0, domains(2));

    let sent = fixture.events().remove(0);
    let notice = t!("exclude_domain.already_in_list", locale = "en");
    let menu = fixture.saved_menu(Screen::Domains).await;
    assert_eq!(sent, format!("send {notice}\n\n{menu}"));
}

#[tokio::test]
async fn adding_a_domain_to_a_full_list_is_refused() {
    let fixture = Fixture::new(&domains(MAX_EXCLUDE_DOMAINS)).await;

    fixture.add("new.example").await;

    let after = fixture.chat().await.exclude_domains;
    assert_eq!(after.0.len(), MAX_EXCLUDE_DOMAINS);
    assert!(!after.0.contains(&"new.example".to_owned()));

    let sent = fixture.events().remove(0);
    let notice = t!("exclude_domain.limit_reached", locale = "en");
    let menu = fixture.saved_menu(Screen::Domains).await;
    assert_eq!(sent, format!("send {notice}\n\n{menu}"));
}

#[tokio::test]
async fn choosing_a_language_saves_it_and_redraws_the_menu_in_it() {
    let fixture = Fixture::new(&[]).await;
    let Saved { config, exclude_domains } = fixture.chat().await;

    SetMenuLanguage::new(
        fixture.formatter.clone(),
        Arc::new(chat::UpdateChatConfig::new(fixture.tx_manager.clone())),
        fixture.open_menu.clone(),
        fixture.access.clone(),
    )
    .execute(SetMenuLanguageInput {
        access: access_input(CHAT_ID, Some(CALLBACK_ID)),
        target: EDIT,
        locale: Locale::Ru,
        button_text: Some("Русский"),
        chat_cfg: &config,
        exclude_domains: &exclude_domains,
        fsm: &fixture.fsm,
    })
    .await
    .unwrap();

    assert_eq!(fixture.chat().await.config.locale(), Locale::Ru);

    let edit = fixture.events().remove(1);
    assert_eq!(edit, format!("edit {}", fixture.saved_menu(Screen::Language).await));
}

#[tokio::test]
async fn choosing_the_saved_language_only_redraws_an_outdated_menu() {
    let fixture = Fixture::new(&[]).await;
    let Saved { config, exclude_domains } = fixture.chat().await;
    let interactor = SetMenuLanguage::new(
        fixture.formatter.clone(),
        Arc::new(chat::UpdateChatConfig::new(fixture.tx_manager.clone())),
        fixture.open_menu.clone(),
        fixture.access.clone(),
    );

    for (button_text, should_redraw) in [("English [✅]", false), ("English", true)] {
        let start = fixture.events().len();
        interactor
            .execute(SetMenuLanguageInput {
                access: access_input(CHAT_ID, Some(CALLBACK_ID)),
                target: EDIT,
                locale: Locale::En,
                button_text: Some(button_text),
                chat_cfg: &config,
                exclude_domains: &exclude_domains,
                fsm: &fixture.fsm,
            })
            .await
            .unwrap();

        assert_eq!(fixture.chat().await.config.updated_at, config.updated_at);
        let events = fixture.events();
        assert_eq!(events[start], "answer None");
        assert_eq!(events.len() - start, if should_redraw { 2 } else { 1 });
        if should_redraw {
            assert_eq!(events[start + 1], format!("edit {}", fixture.saved_menu(Screen::Language).await));
        }
    }
}

#[tokio::test]
async fn toggling_link_visibility_saves_it_and_redraws_the_settings() {
    let fixture = Fixture::new(&[]).await;
    let Saved { config, exclude_domains } = fixture.chat().await;
    assert!(config.link_is_visible);

    SetMenuMediaVisibility::new(
        fixture.formatter.clone(),
        Arc::new(chat::UpdateChatConfig::new(fixture.tx_manager.clone())),
        fixture.open_menu.clone(),
        fixture.access.clone(),
    )
    .execute(SetMenuMediaVisibilityInput {
        access: access_input(CHAT_ID, Some(CALLBACK_ID)),
        target: EDIT,
        setting: MediaVisibility::Link(false),
        chat_cfg: &config,
        exclude_domains: &exclude_domains,
        fsm: &fixture.fsm,
    })
    .await
    .unwrap();

    assert!(!fixture.chat().await.config.link_is_visible);

    let (_, config, _) = chat::SaveChat::new(fixture.tx_manager.clone())
        .execute(chat::SaveChatInput {
            chat: Chat::new(CHAT_ID, None, ChatType::Private),
            chat_config: ChatConfig::new(CHAT_ID, false, "en".into()),
        })
        .await
        .unwrap();
    assert!(!config.link_is_visible);

    let edit = fixture.events().remove(1);
    assert_eq!(edit, format!("edit {}", fixture.saved_menu(Screen::Settings).await));
}

#[tokio::test]
async fn visibility_commands_toggle_saved_personal_settings() {
    use telers::types::{ChatPrivate, User};

    let fixture = Fixture::new(&[]).await;
    let user = User::new(CHAT_ID, false, "Synthetic user");
    let config = fixture.chat().await.config;
    assert!(config.media_titles_hidden.is_none());
    for (command, reply, titles_hidden, captions_hidden, link_visible) in [
        (
            "/change_title_visibility",
            "Media titles are now <b>hidden</b>.",
            Some(true),
            true,
            true,
        ),
        (
            "/change_caption_visibility",
            "Media captions are now <b>visible</b>.",
            Some(true),
            false,
            true,
        ),
        (
            "/change_link_visibility",
            "Source links are now <b>hidden</b> in captions.",
            Some(true),
            false,
            false,
        ),
        (
            "/change_title_visibility",
            "Media titles are now <b>visible</b>.",
            Some(false),
            false,
            false,
        ),
        (
            "/change_caption_visibility",
            "Media captions are now <b>hidden</b>.",
            Some(false),
            true,
            false,
        ),
    ] {
        // The same snapshot models multiple commands received before a write becomes visible.
        fixture
            .send_visibility_command(
                MessageText::new(8, 1, ChatPrivate::new(CHAT_ID), command).from(user.clone()),
                &config,
            )
            .await;
        let saved = fixture.chat().await.config;
        assert_eq!(
            (saved.media_titles_hidden, saved.media_captions_hidden, saved.link_is_visible),
            (titles_hidden, captions_hidden, link_visible)
        );
        assert_eq!(fixture.events.lock().unwrap().pop().unwrap(), format!("notice {CHAT_ID} {reply}"));
    }
}

#[tokio::test]
async fn group_visibility_commands_confirm_in_the_originating_topic() {
    use telers::types::{ChatGroup, ChatSupergroup, User};

    const GROUP_ID: i64 = -2;
    const TOPIC_ID: i64 = 6;

    let fixture = Fixture::new(&[]).await;
    let user = User::new(CHAT_ID, false, "Synthetic user");
    let config = fixture.chat().await.config;
    let (_, group, _) = chat::SaveChat::new(fixture.tx_manager.clone())
        .execute(chat::SaveChatInput {
            chat: Chat::new(GROUP_ID, None, ChatType::Supergroup),
            chat_config: ChatConfig::new(GROUP_ID, false, "en".into()),
        })
        .await
        .unwrap();
    let group_command = |text| {
        MessageText::new(8, 1, ChatSupergroup::new(GROUP_ID).is_forum(true), text)
            .from(user.clone())
            .is_topic_message(true)
            .message_thread_id(TOPIC_ID)
    };
    for (command, send_error, text, subsequent_events) in [
        (
            "/change_title_visibility",
            None,
            "Media titles are now <b>hidden</b>.",
            vec![format!("delete {GROUP_ID}:8")],
        ),
        (
            "/change_caption_visibility",
            Some(MessengerError::AdministratorRequired("Synthetic permission failure".into())),
            "Media captions are now <b>visible</b>.",
            vec![
                format!("thread {TOPIC_ID}"),
                format!("notice {GROUP_ID} Media captions are now <b>visible</b>."),
                "reply 8".into(),
            ],
        ),
        (
            "/change_link_visibility",
            Some(MessengerError::new("Synthetic transport failure")),
            "Source links are now <b>hidden</b> in captions.",
            vec![],
        ),
    ] {
        *fixture.menu_send_error.lock().unwrap() = send_error;
        fixture.send_visibility_command(group_command(command), &config).await;
        let events = std::mem::take(&mut *fixture.events.lock().unwrap());
        assert_eq!(events[0], format!("thread {TOPIC_ID}"));
        assert_eq!(events[1], format!("ephemeral notice {GROUP_ID}:{CHAT_ID}:None {text}"));
        assert_eq!(events[2..], subsequent_events);
    }

    fixture
        .send_visibility_command(
            MessageText::new(0, 1, ChatGroup::new(GROUP_ID), "/change_title_visibility")
                .from(user.clone())
                .ephemeral_message_id(9)
                .receiver_user(user.clone()),
            &config,
        )
        .await;
    assert_eq!(
        std::mem::take(&mut *fixture.events.lock().unwrap()),
        [format!(
            "ephemeral notice {GROUP_ID}:{CHAT_ID}:Some(9) Media titles are now <b>visible</b>."
        )],
    );

    fixture
        .send_visibility_command(
            group_command("/change_title_visibility").sender_chat(ChatGroup::new(GROUP_ID)),
            &config,
        )
        .await;
    assert_eq!(fixture.events(), Vec::<String>::new());
    let personal = fixture.chat().await.config;
    assert!(!personal.hides_media_titles());
    assert!(!personal.media_captions_hidden);
    assert!(!personal.link_is_visible);
    let saved_group = fixture.chat_by_id(GROUP_ID).await.config;
    assert_eq!(saved_group.updated_at, group.updated_at);
}

#[tokio::test]
async fn preference_interactors_reject_another_menu_user_before_saving() {
    let fixture = Fixture::new(&[]).await;
    let Saved { config, exclude_domains } = fixture.chat().await;
    let mut access = access_input(-2, Some(CALLBACK_ID));
    access.user_id = Some(3);
    let target = || MenuTarget::Edit {
        message: MenuMessage::EphemeralMessage {
            chat_id: -2,
            receiver_user_id: CHAT_ID,
            ephemeral_message_id: 2,
        },
        callback_id: Some(CALLBACK_ID),
    };
    let update_chat_cfg = Arc::new(chat::UpdateChatConfig::new(fixture.tx_manager.clone()));

    SetMenuLanguage::new(
        fixture.formatter.clone(),
        update_chat_cfg.clone(),
        fixture.open_menu.clone(),
        fixture.access.clone(),
    )
    .execute(SetMenuLanguageInput {
        target: target(),
        locale: Locale::Ru,
        button_text: None,
        chat_cfg: &config,
        exclude_domains: &exclude_domains,
        fsm: &fixture.fsm,
        access,
    })
    .await
    .unwrap();
    SetMenuMediaVisibility::new(
        fixture.formatter.clone(),
        update_chat_cfg,
        fixture.open_menu.clone(),
        fixture.access.clone(),
    )
    .execute(SetMenuMediaVisibilityInput {
        target: target(),
        setting: MediaVisibility::Link(!config.link_is_visible),
        chat_cfg: &config,
        exclude_domains: &exclude_domains,
        fsm: &fixture.fsm,
        access,
    })
    .await
    .unwrap();

    let saved = fixture.chat().await.config;
    assert_eq!(saved.locale(), config.locale());
    assert_eq!(saved.link_is_visible, config.link_is_visible);
    let denied = format!("answer Some({:?})", t!("menu.not_owner", locale = "en"));
    assert_eq!(fixture.events(), [denied.clone(), denied]);
}

#[tokio::test]
async fn group_menu_keeps_personal_settings_separate_from_chat_domains() {
    const GROUP_ID: i64 = -2;
    let fixture = Fixture::new(&[]).await;
    chat::SaveChat::new(fixture.tx_manager.clone())
        .execute(chat::SaveChatInput {
            chat: Chat::new(GROUP_ID, None, ChatType::Group),
            chat_config: ChatConfig::new(GROUP_ID, false, "en".into()),
        })
        .await
        .unwrap();
    let group = fixture.chat_by_id(GROUP_ID).await;
    assert!(!group.config.link_is_visible);
    assert!(group.config.media_titles_hidden.is_none());
    let fsm = Fsm::new(MemoryStorage::new(), StorageKey::new(1, GROUP_ID, CHAT_ID, None, None));
    let message = MenuMessage::EphemeralMessage {
        chat_id: GROUP_ID,
        receiver_user_id: CHAT_ID,
        ephemeral_message_id: 2,
    };
    let target = || MenuTarget::Edit {
        message,
        callback_id: Some(CALLBACK_ID),
    };
    let mut personal = fixture.chat().await.config;
    assert!(personal.media_captions_hidden);
    assert!(personal.media_titles_hidden.is_none());
    let update_chat_cfg = Arc::new(chat::UpdateChatConfig::new(fixture.tx_manager.clone()));

    SetMenuLanguage::new(
        fixture.formatter.clone(),
        update_chat_cfg.clone(),
        fixture.open_menu.clone(),
        fixture.access.clone(),
    )
    .execute(SetMenuLanguageInput {
        access: access_input(GROUP_ID, Some(CALLBACK_ID)),
        target: target(),
        locale: Locale::Ru,
        button_text: None,
        chat_cfg: &personal,
        exclude_domains: &group.exclude_domains,
        fsm: &fsm,
    })
    .await
    .unwrap();
    personal = fixture.chat().await.config;

    let set_visibility = SetMenuMediaVisibility::new(
        fixture.formatter.clone(),
        update_chat_cfg,
        fixture.open_menu.clone(),
        fixture.access.clone(),
    );
    for setting in [
        MediaVisibility::Captions(true),
        MediaVisibility::Titles(false),
        MediaVisibility::Link(false),
    ] {
        set_visibility
            .execute(SetMenuMediaVisibilityInput {
                access: access_input(GROUP_ID, Some(CALLBACK_ID)),
                target: target(),
                setting,
                chat_cfg: &personal,
                exclude_domains: &group.exclude_domains,
                fsm: &fsm,
            })
            .await
            .unwrap();
        personal = fixture.chat().await.config;
    }
    assert_eq!(personal.media_titles_hidden, Some(true));
    let media_options = MediaOptions::default().with_caption_preferences(Some(&personal));
    assert!(media_options.hide_title);
    assert!(!media_options.hide_caption);
    let group_config = fixture.chat_by_id(GROUP_ID).await.config;
    assert!(group_config.media_titles_hidden.is_none());
    assert!(group_config.media_captions_hidden);
    let settings = fixture.events().pop().unwrap();
    assert!(settings.contains(t!("menu.group_settings", locale = "ru").as_ref()));
    assert!(settings.contains(OPEN_VIDEO_PREFERENCES));

    fixture.events.lock().unwrap().clear();
    fsm.set_state(MenuState::DomainInput).await.unwrap();
    fixture.message_cache.set(GROUP_ID, CHAT_ID, 2).await.unwrap();
    AddMenuDomain::new(
        fixture.formatter.clone(),
        Arc::new(chat::AddExcludeDomain::new(fixture.tx_manager.clone())),
        fixture.open_menu.clone(),
        fixture.access.clone(),
        fixture.message_cache.clone(),
    )
    .execute(AddMenuDomainInput {
        access: access_input(GROUP_ID, None),
        target: MenuTarget::Send {
            chat_id: GROUP_ID,
            ephemeral: Some(EphemeralMessage {
                receiver_user_id: CHAT_ID,
                reply_to_ephemeral_message_id: None,
            }),
            command_message_id: None,
        },
        host: Some("group.example"),
        chat_cfg: &personal,
        exclude_domains: &group.exclude_domains,
        fsm: &fsm,
    })
    .await
    .unwrap();
    let changed = fixture.chat_by_id(GROUP_ID).await;
    assert_eq!(changed.exclude_domains.0, ["group.example"]);
    assert!(fixture.chat().await.exclude_domains.0.is_empty());
    let events = fixture.events();
    assert_eq!(events.len(), 2, "{events:?}");
    assert_eq!(events[0], "ephemeral edit -2:1:2");
    assert!(events[1].contains(t!("menu.domain_added", locale = "ru", domain = "group.example").as_ref()));

    RemoveMenuDomain::new(
        fixture.formatter.clone(),
        Arc::new(chat::RemoveExcludeDomain::new(fixture.tx_manager.clone())),
        fixture.open_menu.clone(),
        fixture.access.clone(),
    )
    .execute(RemoveMenuDomainInput {
        access: access_input(GROUP_ID, Some(CALLBACK_ID)),
        target: target(),
        domain: DomainKey::new("group.example"),
        chat_cfg: &personal,
        exclude_domains: &changed.exclude_domains,
        fsm: &fsm,
    })
    .await
    .unwrap();
    let after = fixture.chat_by_id(GROUP_ID).await;
    assert!(after.exclude_domains.0.is_empty());
    assert_eq!(after.config.language, group.config.language);
    assert_eq!(after.config.link_is_visible, group.config.link_is_visible);
    let personal = fixture.chat().await;
    assert_eq!(personal.config.locale(), Locale::Ru);
    assert!(!personal.config.link_is_visible);
    assert!(personal.exclude_domains.0.is_empty());
}

#[tokio::test]
async fn a_missing_cached_group_menu_sends_a_notice_without_changing_its_scope() {
    const GROUP_ID: i64 = -2;
    let fixture = Fixture::new(&[]).await;
    chat::SaveChat::new(fixture.tx_manager.clone())
        .execute(chat::SaveChatInput {
            chat: Chat::new(GROUP_ID, None, ChatType::Group),
            chat_config: ChatConfig::new(GROUP_ID, false, "en".into()),
        })
        .await
        .unwrap();
    let group = fixture.chat_by_id(GROUP_ID).await;
    let personal = fixture.chat().await.config;
    let fsm = Fsm::new(MemoryStorage::new(), StorageKey::new(1, GROUP_ID, CHAT_ID, None, None));
    fsm.set_state(MenuState::DomainInput).await.unwrap();

    AddMenuDomain::new(
        fixture.formatter.clone(),
        Arc::new(chat::AddExcludeDomain::new(fixture.tx_manager.clone())),
        fixture.open_menu.clone(),
        fixture.access.clone(),
        fixture.message_cache.clone(),
    )
    .execute(AddMenuDomainInput {
        target: MenuTarget::Send {
            chat_id: GROUP_ID,
            ephemeral: Some(EphemeralMessage {
                receiver_user_id: CHAT_ID,
                reply_to_ephemeral_message_id: None,
            }),
            command_message_id: None,
        },
        host: Some("group.example"),
        chat_cfg: &personal,
        exclude_domains: &group.exclude_domains,
        fsm: &fsm,
        access: access_input(GROUP_ID, None),
    })
    .await
    .unwrap();

    assert_eq!(fixture.chat_by_id(GROUP_ID).await.exclude_domains.0, ["group.example"]);
    assert!(fixture.chat().await.exclude_domains.0.is_empty());
    assert_eq!(fixture.events(), ["notice 1 Domain group.example added"]);
    assert!(fsm.get_state().await.unwrap().is_none());
    assert!(fixture.message_cache.get(GROUP_ID, CHAT_ID).await.unwrap().is_none());
}

#[tokio::test]
async fn menu_delivery_keeps_failed_commands_and_reports_missing_permissions() {
    let fixture = Fixture::new(&[]).await;
    fixture.add_downloaded_video("example", Some("archive.example.org")).await;
    let Saved {
        mut config,
        exclude_domains,
    } = fixture.chat().await;
    for (screen, send_error, locale) in [
        (Screen::Main, None, Locale::En),
        (Screen::Language, None, Locale::En),
        (Screen::Main, Some(MessengerError::new("Synthetic menu send failure")), Locale::En),
        (
            Screen::Main,
            Some(MessengerError::AdministratorRequired("Synthetic permission failure".into())),
            Locale::Ru,
        ),
        (
            Screen::Language,
            Some(MessengerError::AdministratorRequired("Synthetic permission failure".into())),
            Locale::Uk,
        ),
    ] {
        fixture.events.lock().unwrap().clear();
        let should_delete = screen == Screen::Main && send_error.is_none();
        let should_notify = matches!(&send_error, Some(MessengerError::AdministratorRequired(_)));
        *fixture.menu_send_error.lock().unwrap() = send_error;
        config.language = locale.as_str().to_owned();
        fixture
            .open_menu
            .as_ref()
            .execute(OpenMenuInput {
                access: access_input(-2, None),
                target: MenuTarget::Send {
                    chat_id: -2,
                    ephemeral: Some(EphemeralMessage {
                        receiver_user_id: CHAT_ID,
                        reply_to_ephemeral_message_id: None,
                    }),
                    command_message_id: Some(7),
                },
                screen,
                notice: None,
                chat_cfg: &config,
                exclude_domains: &exclude_domains,
                fsm: &fixture.fsm,
            })
            .await
            .unwrap();

        let events = fixture.events();
        let notice_events = if should_notify {
            1 + usize::from(screen == Screen::Main)
        } else {
            0
        };
        assert_eq!(events.len(), 2 + usize::from(should_delete) + notice_events, "{events:?}");
        assert_eq!(events[0], "ephemeral send -2:1:None");
        assert!(events[1].starts_with("send "));
        let locale = locale.as_str();
        let sources = t!("menu.successful_sources", locale = locale, count = 1);
        let intro = t!("menu.main", locale = locale);
        let music = t!("menu.music_recognition", locale = locale);
        let greeting = format!("{intro} {music}\n\n{sources}");
        if screen == Screen::Main {
            let choose = t!("menu.choose_section", locale = locale);
            assert!(events[1].starts_with(&format!("send {greeting}\n\n{choose}")));
        } else {
            assert!(!events[1].contains(sources.as_ref()));
        }
        if should_delete {
            assert_eq!(events[2], "delete -2:7");
        } else if should_notify {
            let admin_notice = t!("menu.bot_admin_required", locale = locale);
            if screen == Screen::Main {
                assert_eq!(events[2], format!("notice -2 {greeting}\n\n{admin_notice}"));
                assert_eq!(events[3], "reply 7");
            } else {
                assert_eq!(events[2], format!("notice -2 {admin_notice}"));
            }
        }
    }
}

#[tokio::test]
async fn menu_delivery_for_private_start_does_not_send_a_group_notice() {
    let fixture = Fixture::new(&[]).await;
    let Saved { config, exclude_domains } = fixture.chat().await;
    assert!(fixture
        .saved_menu(Screen::Main)
        .await
        .contains("Sources with successful downloads — 0."));
    for (id, domain) in [
        ("one", Some("first.example.co.uk")),
        ("two", Some("first.example.co.uk")),
        ("three", Some("MEDIA.Example.co.uk.")),
        ("four", Some("example.co.uk")),
        ("five", Some("another.co.uk")),
        ("six", Some("example.net")),
        ("seven", None),
        ("eight", Some("")),
    ] {
        fixture.add_downloaded_video(id, domain).await;
    }
    let main_menu = fixture.saved_menu(Screen::Main).await;
    let locale = config.locale().as_str();
    let intro = t!("menu.main", locale = locale);
    let music = t!("menu.music_recognition", locale = locale);
    let choose = t!("menu.choose_section", locale = locale);
    assert!(main_menu.starts_with(&format!("{intro} {music}\n\nSources with successful downloads — 3.\n\n{choose}")));
    assert!(!main_menu.contains(t!("menu.bot_admin_required", locale = locale).as_ref()));

    for send_error in [
        None,
        Some(MessengerError::AdministratorRequired("Synthetic permission failure".into())),
    ] {
        fixture.events.lock().unwrap().clear();
        *fixture.menu_send_error.lock().unwrap() = send_error;
        fixture
            .open_menu
            .as_ref()
            .execute(OpenMenuInput {
                access: access_input(CHAT_ID, None),
                target: MenuTarget::Send {
                    chat_id: CHAT_ID,
                    ephemeral: None,
                    command_message_id: None,
                },
                screen: Screen::Main,
                notice: None,
                chat_cfg: &config,
                exclude_domains: &exclude_domains,
                fsm: &fixture.fsm,
            })
            .await
            .unwrap();

        assert_eq!(fixture.events(), [format!("send {main_menu}")]);
    }
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn rich_format_selects_and_confirms_one_current_choice() {
    use crate::{
        entities::{CachedMedia, CachedMediaFormat, JobTarget, MediaFormat, Params},
        interactors::format::{Open, OpenInput, Select, SelectInput, FORMAT_FSM_DESTINY},
        value_objects::{
            format::{Action, Choice, SelectFormat, View},
            MediaType, SelectedFormat,
        },
    };

    use std::hash::{BuildHasher as _, BuildHasherDefault, DefaultHasher};
    use telers::callback_data::CallbackData as _;
    use uuid::Uuid;

    let db = Fixture::with_connect_options(&[], |options| {
        options.max_connections(1);
    })
    .await;
    let Fixture { _redis: fixture, .. } = &db;
    fixture.queue.ensure_group().await.unwrap();
    let storage = MemoryStorage::new();
    let fsm = Fsm::new(
        storage.clone(),
        StorageKey::new(1, CHAT_ID, CHAT_ID, None, None).destiny(FORMAT_FSM_DESTINY),
    );
    let other_fsm = Fsm::new(storage, StorageKey::new(1, 2, 2, None, None).destiny(FORMAT_FSM_DESTINY));
    let events = Arc::new(Mutex::new(vec![]));
    let messenger = Arc::new(RecordingMessenger(events.clone(), Arc::new(Mutex::new(None))));
    // Repeated text could compress enough to fit in the old URL index.
    let alphabet = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let hasher = BuildHasherDefault::<DefaultHasher>::default();
    let signature: String = (0..440)
        .flat_map(|index| hasher.hash_one(index).to_le_bytes())
        .map(|byte| char::from(alphabet[usize::from(byte & 63)]))
        .collect();
    let mut media = CachedMedia {
        id: Uuid::now_v7(),
        url: format!("https://source.example.test/video?signature={signature}"),
        source_id: "synthetic-video".into(),
        source_url: "https://source.example.test/canonical/video".into(),
        audio_language: String::new(),
        max_file_size: 1_000_000,
        title: Some("Synthetic video".into()),
        description: Some("Synthetic description".into()),
        uploader: Some("Synthetic uploader".into()),
        formats: vec![
            CachedMediaFormat {
                id: 0,
                media_type: MediaType::Video,
                format: MediaFormat {
                    id: None,
                    format_id: "video1+audio1".into(),
                    format_note: None,
                    ext: "mp4".into(),
                    width: Some(1276),
                    height: Some(718),
                    fps: Some(59.94),
                    vcodec: Some("avc1".into()),
                    acodec: Some("aac".into()),
                    abr: None,
                    aspect_ratio: None,
                    filesize_approx: None,
                },
            },
            CachedMediaFormat {
                id: 0,
                media_type: MediaType::Video,
                format: MediaFormat {
                    id: None,
                    format_id: "video2+audio2".into(),
                    format_note: None,
                    ext: "webm".into(),
                    width: Some(1276),
                    height: Some(718),
                    fps: Some(59.94),
                    vcodec: Some("vp9".into()),
                    acodec: Some("opus".into()),
                    abr: None,
                    aspect_ratio: None,
                    filesize_approx: Some(1000),
                },
            },
            CachedMediaFormat {
                id: 0,
                media_type: MediaType::Audio,
                format: MediaFormat {
                    id: None,
                    format_id: "audio2".into(),
                    format_note: None,
                    ext: "webm".into(),
                    width: None,
                    height: None,
                    fps: None,
                    vcodec: Some("none".into()),
                    acodec: Some("opus".into()),
                    abr: Some(128.0),
                    aspect_ratio: None,
                    filesize_approx: None,
                },
            },
        ],
    };
    for (index, format_id) in [(1, "video3+audio3"), (2, "audio3")] {
        let mut duplicate_label = media.formats[index].clone();
        duplicate_label.format.format_id = format_id.into();
        media.formats.push(duplicate_label);
    }
    let mut smaller_video = media.formats[0].clone();
    smaller_video.format.format_id = "video4+audio1".into();
    smaller_video.format.width = Some(640);
    smaller_video.format.height = Some(360);
    media.formats.push(smaller_video);
    let tx = db.tx_manager.begin().await.unwrap();
    let media = tx.media_repo().replace(media).await.unwrap();
    tx.commit().await.unwrap();
    let opener = Arc::new(Open::new(
        messenger.clone(),
        test_support::router(1),
        db.tx_manager.clone(),
        db.formatter.clone(),
    ));
    let interactor = Select::new(messenger, db.tx_manager.clone(), opener.clone(), fixture.queue.clone());
    let url = media.url.parse().unwrap();
    let chat_cfg = ChatConfig::new(CHAT_ID, false, "en".into());
    let params = Params([("crop".into(), "00:00:10-00:00:20".into())].into());
    let open_input = || OpenInput {
        media_options: MediaOptions {
            has_spoiler: true,
            start_timestamp: Some(125),
            ..MediaOptions::default()
        },
        access: access_input(CHAT_ID, None),
        message_id: 10,
        url: Some(&url),
        params: &params,
        chat_cfg: &chat_cfg,
        fsm: &fsm,
    };
    timeout(Duration::from_secs(5), async {
        opener
            .execute(OpenInput {
                message_id: 9,
                ..open_input()
            })
            .await
            .unwrap();
        opener.execute(open_input()).await.unwrap();
    })
    .await
    .unwrap();
    let last_event = || events.lock().unwrap().last().unwrap().clone();
    let menu = last_event();
    assert!(menu.starts_with("edit rich "));
    assert!(menu.contains("Synthetic video"));
    assert!(!menu.contains("◉") && !menu.contains("[Download"));
    assert!(!menu.contains("[Cancel"));
    let labels = [
        "MP4 · avc1 + aac · 59.94 fps",
        "WEBM · vp9 + opus · 59.94 fps · ≈1 MB · #video2+audio2",
        "WEBM · opus · 128 kbps · #audio2",
        "WEBM · vp9 + opus · 59.94 fps · ≈1 MB · #video3+audio3",
        "WEBM · opus · 128 kbps · #audio3",
        "MP4 · avc1 + aac · 59.94 fps",
    ];
    let assert_options = |menu: &str, visible: &[usize]| {
        for (index, (entry, label)) in media.formats.iter().zip(labels).enumerate() {
            let data = SelectFormat {
                action: Action::Choose(Choice::Format(entry.id)),
            }
            .pack()
            .unwrap();
            let option = format!("○ [{label} {data}]");
            assert_eq!(menu.lines().any(|line| line == option), visible.contains(&index), "{option}");
        }
    };
    let browse_audio = SelectFormat {
        action: Action::Browse(View::Audio { page: 0 }),
    };
    let browse_resolution = |resolution, collapsed| SelectFormat {
        action: Action::Browse(View::Video {
            resolution,
            page: 0,
            collapsed,
        }),
    };
    let browse_video = browse_resolution(None, false);
    let collapse_video = browse_resolution(None, true);
    let large = browse_resolution(Some((1276, 718)), false);
    let small = browse_resolution(Some((640, 360)), false);
    let collapse_small = browse_resolution(Some((640, 360)), true);
    for action in [&browse_video, &browse_audio, &large, &small, &collapse_video, &collapse_small] {
        assert_eq!(SelectFormat::unpack(&action.pack().unwrap()).unwrap().action, action.action);
    }
    let video_tab = browse_video.pack().unwrap();
    let audio_tab = browse_audio.pack().unwrap();
    let collapse_default = collapse_video.pack().unwrap();
    assert!(menu.contains(&format!("[▸ Video {video_tab}] [Audio {audio_tab}]")));
    let active_resolution = format!("▾ 1276×718 {collapse_default}]");
    let (above_resolution, below_resolution) = menu.split_once(&active_resolution).unwrap();
    assert!(above_resolution.contains("○ [Best available "));
    assert!(below_resolution.lines().nth(1).unwrap().starts_with(&format!("○ [{} ", labels[0])));
    assert!(menu.contains(&format!("640×360 {}]", small.pack().unwrap())));
    assert_options(&menu, &[0, 1, 3]);
    let video = Choice::Format(media.formats[1].id);
    let audio = Choice::Format(media.formats[2].id);
    let input = |data| SelectInput {
        access: access_input(CHAT_ID, Some(CALLBACK_ID)),
        rich_message_id: Some(3),
        data,
        chat_cfg: &chat_cfg,
        fsm: &fsm,
    };
    let choose_video = SelectFormat {
        action: Action::Choose(video),
    };
    let confirm_video = SelectFormat {
        action: Action::Confirm(video),
    };
    let choose_best = SelectFormat {
        action: Action::Choose(Choice::BestVideo),
    };
    let confirm_best = SelectFormat {
        action: Action::Confirm(Choice::BestVideo),
    };
    let best_selection = format!("◉ [Best available {}]", choose_best.pack().unwrap());
    let best_download = format!("[Download {}]", confirm_best.pack().unwrap());
    interactor.execute(input(&choose_best)).await.unwrap();
    interactor.execute(input(&collapse_video)).await.unwrap();
    let menu = last_event();
    assert!(menu.contains(&format!("▸ 1276×718 {video_tab}]")));
    assert!(menu.contains(&best_selection) && menu.contains(&best_download));
    assert_options(&menu, &[]);
    interactor.execute(input(&browse_video)).await.unwrap();
    let menu = last_event();
    assert!(menu.contains(&format!("▾ 1276×718 {collapse_default}]")));
    assert!(menu.contains(&best_selection) && menu.contains(&best_download));
    assert_options(&menu, &[0, 1, 3]);

    interactor.execute(input(&choose_video)).await.unwrap();
    let menu = last_event();
    assert!(menu.contains(&format!("◉ [{}", labels[1])) && menu.contains("[Download"));
    interactor.execute(input(&collapse_video)).await.unwrap();
    let menu = last_event();
    assert!(menu.contains(&format!("▸ 1276×718 {video_tab}]")));
    assert!(menu.contains("○ [Best available") && !menu.contains("◉") && !menu.contains("[Download"));
    assert_options(&menu, &[]);
    interactor.execute(input(&confirm_video)).await.unwrap();
    assert!(last_event().contains("selected format"));

    interactor.execute(input(&small)).await.unwrap();
    let menu = last_event();
    assert!(menu.contains(&format!("▾ 640×360 {}]", collapse_small.pack().unwrap())));
    assert!(!menu.contains("◉") && !menu.contains("[Download"));
    assert_options(&menu, &[5]);
    interactor.execute(input(&confirm_video)).await.unwrap();
    assert!(last_event().contains("selected format"));

    interactor.execute(input(&large)).await.unwrap();
    interactor.execute(input(&choose_video)).await.unwrap();
    assert!(last_event().contains("[Download"));
    interactor.execute(input(&browse_audio)).await.unwrap();
    let menu = last_event();
    assert!(menu.contains(&format!("[Video {video_tab}] [▸ Audio {audio_tab}]")));
    assert!(!menu.contains("1276×718") && !menu.contains("640×360"));
    assert!(!menu.contains("◉") && !menu.contains("[Download"));
    assert_options(&menu, &[2, 4]);
    interactor.execute(input(&choose_video)).await.unwrap();
    assert!(!last_event().contains("[Download"));
    interactor.execute(input(&confirm_video)).await.unwrap();
    assert!(last_event().contains("selected format"));

    let choose_audio = SelectFormat {
        action: Action::Choose(audio),
    };
    interactor.execute(input(&choose_audio)).await.unwrap();
    let menu = last_event();
    assert!(menu.contains(&format!("◉ [{}", labels[2])) && menu.contains("[Download"));
    assert!(!menu.contains("[Cancel"));
    assert_eq!(menu.matches("◉").count(), 1);
    assert_eq!(fixture.queue.stats().await.unwrap().waiting, 0);

    interactor.execute(input(&confirm_video)).await.unwrap();
    assert!(events.lock().unwrap().last().unwrap().contains("selected format"));
    let confirm_audio = SelectFormat {
        action: Action::Confirm(audio),
    };
    interactor
        .execute(SelectInput {
            rich_message_id: Some(2),
            ..input(&confirm_audio)
        })
        .await
        .unwrap();
    assert!(events.lock().unwrap().last().unwrap().contains("expired"));
    interactor
        .execute(SelectInput {
            access: MenuAccessInput {
                chat_id: 2,
                user_id: Some(2),
                ..access_input(CHAT_ID, Some(CALLBACK_ID))
            },
            chat_cfg: &ChatConfig::new(2, false, "en".into()),
            fsm: &other_fsm,
            ..input(&confirm_audio)
        })
        .await
        .unwrap();
    assert!(events.lock().unwrap().last().unwrap().contains("expired"));
    assert_eq!(fixture.queue.stats().await.unwrap().waiting, 0);

    {
        // Hold the only connection so Browse reads the selection and waits for the
        // catalog while Confirm clears the selection and shows the preparing notice.
        let catalog_read_blocker = db.tx_manager.begin().await.unwrap();
        let browse = tokio::task::unconstrained(interactor.execute(input(&browse_video)));
        let confirm = tokio::task::unconstrained(interactor.execute(input(&confirm_audio)));
        tokio::pin!(browse, confirm);
        assert!(futures_util::poll!(&mut browse).is_pending());
        assert!(futures_util::poll!(&mut confirm).is_pending());
        catalog_read_blocker.rollback().await.unwrap();
        let (browse, confirm) = tokio::join!(browse, confirm);
        browse.unwrap();
        confirm.unwrap();
    }
    assert_eq!(
        events
            .lock()
            .unwrap()
            .iter()
            .rfind(|event| event.starts_with("edit rich "))
            .unwrap(),
        "edit rich Preparing the file..."
    );
    let job = fixture
        .queue
        .read_next(&mut fixture.connection(), "test")
        .await
        .unwrap()
        .unwrap()
        .job;
    assert_eq!(job.media_type, MediaType::Audio);
    assert_eq!(job.params.0, params.0);
    assert_eq!(job.media_options, open_input().media_options);
    let selected = job.selected_media.as_ref().unwrap();
    assert_eq!(selected.media_format_id, media.formats[2].id);
    assert_eq!(selected.source_id, media.source_id);
    assert_eq!(selected.source_url.as_str(), media.source_url);
    assert_eq!(selected.uploader, media.uploader);
    assert_eq!(
        Some(&selected.format),
        SelectedFormat::new(&media.formats[2].format, MediaType::Audio).as_ref()
    );
    assert_eq!(job.progress_message_id, Some(3));
    assert!(matches!(
        job.target,
        JobTarget::Command {
            chat_id: CHAT_ID,
            message_id: 10
        }
    ));
    interactor.execute(input(&confirm_audio)).await.unwrap();
    assert!(events.lock().unwrap().last().unwrap().contains("expired"));
    assert!(fixture.queue.read_next(&mut fixture.connection(), "test").await.unwrap().is_none());
    let mut before_hiding_link = chat_cfg.clone();
    before_hiding_link.link_is_visible = true;
    let group_fsm = Fsm::new(
        MemoryStorage::new(),
        StorageKey::new(1, -7, CHAT_ID, None, None).destiny(FORMAT_FSM_DESTINY),
    );
    events.lock().unwrap().clear();
    opener
        .execute(OpenInput {
            access: MenuAccessInput {
                ephemeral_message_id: None,
                ..access_input(-7, None)
            },
            chat_cfg: &before_hiding_link,
            fsm: &group_fsm,
            ..open_input()
        })
        .await
        .unwrap();
    assert_eq!(events.lock().unwrap().get(2).map(String::as_str), Some("delete -7:10"));
    assert!(last_event().contains(t!("format.group_choose_format", locale = "en").as_ref()));
    let group_input = |data| SelectInput {
        access: access_input(-7, Some(CALLBACK_ID)),
        rich_message_id: Some(0),
        fsm: &group_fsm,
        ..input(data)
    };
    interactor
        .execute(SelectInput {
            chat_cfg: &before_hiding_link,
            ..group_input(&choose_video)
        })
        .await
        .unwrap();
    assert!(last_event().contains("[Download"));
    interactor
        .execute(SelectInput {
            access: MenuAccessInput {
                menu_owner_id: Some(2),
                ..access_input(-7, Some(CALLBACK_ID))
            },
            ..group_input(&confirm_video)
        })
        .await
        .unwrap();
    assert_eq!(fixture.queue.stats().await.unwrap().waiting, 0);
    events.lock().unwrap().clear();
    interactor.execute(group_input(&confirm_video)).await.unwrap();
    assert!(events
        .lock()
        .unwrap()
        .iter()
        .any(|event| event == "edit rich Preparing the file..."));
    assert_eq!(last_event(), "ephemeral delete -7:1:2");
    let group_job = fixture
        .queue
        .read_next(&mut fixture.connection(), "test")
        .await
        .unwrap()
        .unwrap()
        .job;
    assert!(matches!(
        group_job.target,
        JobTarget::Command {
            chat_id: -7,
            message_id: 10
        }
    ));
    assert_eq!(group_job.progress_message_id, None);
    assert_eq!(group_job.chat_cfg.tg_id, CHAT_ID);
    assert!(!group_job.link_is_visible);
    assert!(!group_job.chat_cfg.link_is_visible);
    assert_eq!(group_job.selected_media.unwrap().media_format_id, media.formats[1].id);
    let cached = db
        .tx_manager
        .media_reader()
        .get_by_url(&media.url, "", 1_000_000)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(cached.description.as_deref(), Some("Synthetic description"));
    assert_eq!(cached.formats[1].format.acodec.as_deref(), Some("opus"));

    opener.execute(open_input()).await.unwrap();
    interactor.execute(input(&choose_video)).await.unwrap();
    let mut refreshed = cached;
    refreshed.formats.swap(0, 1);
    refreshed.formats[0].format.filesize_approx = Some(2000);
    let tx = db.tx_manager.begin().await.unwrap();
    let refreshed = tx.media_repo().replace(refreshed).await.unwrap();
    tx.commit().await.unwrap();
    assert_eq!(refreshed.id, media.id);
    assert_eq!(refreshed.formats[0].id, media.formats[1].id);
    interactor.execute(input(&confirm_video)).await.unwrap();
    let reordered_job = fixture
        .queue
        .read_next(&mut fixture.connection(), "test")
        .await
        .unwrap()
        .unwrap()
        .job;
    assert_eq!(reordered_job.media_type, MediaType::Video);
    assert_eq!(
        reordered_job.selected_media.map(|media| media.format),
        SelectedFormat::new(&media.formats[1].format, MediaType::Video)
    );

    opener.execute(open_input()).await.unwrap();
    interactor.execute(input(&choose_video)).await.unwrap();
    let mut changed = refreshed;
    changed.title = None;
    changed.formats[0].format.fps = Some(30.0);
    let tx = db.tx_manager.begin().await.unwrap();
    let changed = tx.media_repo().replace(changed).await.unwrap();
    tx.commit().await.unwrap();
    assert_ne!(changed.formats[0].id, media.formats[1].id);
    assert!(db.tx_manager.media_reader().get(media.id).await.unwrap().unwrap().title.is_none());
    interactor.execute(input(&confirm_video)).await.unwrap();
    let menu = events.lock().unwrap().last().unwrap().clone();
    assert!(menu.starts_with("edit rich ") && !menu.contains("[Download") && !menu.contains("◉"));
    assert!(!menu.contains("Synthetic video"));
    assert!(fixture.queue.read_next(&mut fixture.connection(), "test").await.unwrap().is_none());

    let mut previous = changed;
    let new_source_url = "https://source.example.test/canonical/replacement";
    for (source_id, source_url) in [
        (media.source_id.as_str(), new_source_url),
        ("synthetic-replacement", new_source_url),
    ] {
        let mut replacement = previous.clone();
        replacement.source_id = source_id.into();
        replacement.source_url = source_url.into();
        let tx = db.tx_manager.begin().await.unwrap();
        let replacement = tx.media_repo().replace(replacement).await.unwrap();
        tx.commit().await.unwrap();
        assert_eq!(replacement.id, previous.id);
        let persisted = db.tx_manager.media_reader().get(replacement.id).await.unwrap().unwrap();
        assert_eq!(persisted.source_id, source_id);
        assert_eq!(persisted.source_url, source_url);
        assert_eq!(persisted.formats.len(), previous.formats.len());
        for (old, new) in previous.formats.iter().zip(&persisted.formats) {
            assert_ne!(old.id, new.id);
        }
        previous = persisted;
    }

    previous.formats.retain(|entry| entry.format.format_id != "video4+audio1");
    let tx = db.tx_manager.begin().await.unwrap();
    let mut previous = tx.media_repo().replace(previous).await.unwrap();
    tx.commit().await.unwrap();
    opener.execute(open_input()).await.unwrap();
    let menu = last_event();
    assert!(menu.contains(&format!("[▾ 1276×718 {collapse_default}]")) && !menu.contains("640×360"));
    assert!(menu.contains(labels[0]));
    interactor.execute(input(&collapse_video)).await.unwrap();
    let menu = last_event();
    assert!(menu.contains(&format!("[▸ 1276×718 {video_tab}]")) && !menu.contains(labels[0]));
    interactor.execute(input(&browse_video)).await.unwrap();
    assert!(last_event().contains(labels[0]));

    // Some extractors report dimensions only after download.
    for entry in &mut previous.formats {
        if entry.media_type == MediaType::Video {
            entry.format.width = None;
            entry.format.height = None;
            entry.format.vcodec = None;
        }
    }
    let tx = db.tx_manager.begin().await.unwrap();
    let media = tx.media_repo().replace(previous).await.unwrap();
    tx.commit().await.unwrap();
    opener.execute(open_input()).await.unwrap();
    let menu = last_event();
    assert!(menu.contains("[▸ Video ") && menu.contains("[Audio ") && !menu.contains("0×0"));
    let entry = &media.formats[0];
    let choice = Choice::Format(entry.id);
    interactor
        .execute(input(&SelectFormat {
            action: Action::Choose(choice),
        }))
        .await
        .unwrap();
    assert!(last_event().contains("[Download "));
    let selected = SelectedFormat::new(&entry.format, entry.media_type).unwrap();
    let mut output = entry.format.clone();
    output.height = Some(480);
    output.width = Some(640);
    assert!(selected.matches_video_output(&output));
}

#[tokio::test]
async fn group_video_preferences_require_the_ephemeral_recipient() {
    use crate::{
        interactors::format::preferences,
        value_objects::{format::VideoPreferenceAction, video_preferences::VideoPreferences},
    };

    let fixture = Fixture::new(&[]).await;
    let messenger = Arc::new(RecordingMessenger(fixture.events.clone(), fixture.menu_send_error.clone()));
    let opener = preferences::Open::new(messenger.clone());
    let chat_cfg = fixture.chat().await.config;
    let setter = preferences::Set::new(
        messenger,
        Arc::new(chat::UpdateChatConfig::new(fixture.tx_manager.clone())),
        fixture.formatter.clone(),
    );
    let set = |access| {
        setter.execute(preferences::SetInput {
            access,
            rich_message_id: Some(0),
            action: VideoPreferenceAction::MaxHeight(Some(720)),
            back_to: Screen::Settings,
            chat_cfg: &chat_cfg,
        })
    };
    for access in [
        MenuAccessInput {
            ephemeral_message_id: None,
            ..access_input(-7, Some(CALLBACK_ID))
        },
        MenuAccessInput {
            menu_owner_id: Some(2),
            ..access_input(-7, Some(CALLBACK_ID))
        },
        MenuAccessInput {
            menu_owner_id: None,
            ..access_input(-7, Some(CALLBACK_ID))
        },
    ] {
        set(access).await.unwrap();
    }
    assert_eq!(fixture.chat().await.config.video_preferences, VideoPreferences::default());
    let group = access_input(-7, Some(CALLBACK_ID));
    opener
        .execute(preferences::OpenInput {
            access: group,
            message_id: Some(0),
            chat_cfg: &chat_cfg,
        })
        .await
        .unwrap();
    let events = fixture.events();
    assert_eq!(events[events.len() - 2], "ephemeral edit -7:1:2");
    assert!(events.last().unwrap().ends_with("[◀️ Back open:settings]"));
    set(group).await.unwrap();
    assert_eq!(fixture.chat().await.config.video_preferences.max_height, Some(720));
    assert!(fixture.events().last().unwrap().ends_with("[◀️ Back open:settings]"));

    fixture
        .open_menu
        .as_ref()
        .execute(OpenMenuInput {
            access: group,
            target: MenuTarget::Edit {
                message: MenuMessage::EphemeralMessage {
                    chat_id: -7,
                    receiver_user_id: CHAT_ID,
                    ephemeral_message_id: 2,
                },
                callback_id: Some(CALLBACK_ID),
            },
            screen: Screen::Settings,
            notice: None,
            chat_cfg: &chat_cfg,
            exclude_domains: &fixture.chat().await.exclude_domains,
            fsm: &fixture.fsm,
        })
        .await
        .unwrap();
    let events = fixture.events();
    assert_eq!(events[events.len() - 2], "ephemeral edit -7:1:2");
    assert!(events
        .last()
        .unwrap()
        .starts_with(&format!("edit {}", t!("menu.group_settings", locale = "en"))));

    *fixture.menu_send_error.lock().unwrap() = Some(MessengerError::AdministratorRequired("BOT_NOT_ADMIN".into()));
    opener
        .execute(preferences::OpenInput {
            access: MenuAccessInput {
                ephemeral_message_id: None,
                ..access_input(-7, None)
            },
            message_id: Some(9),
            chat_cfg: &chat_cfg,
        })
        .await
        .unwrap();
    let events = fixture.events();
    assert!(events.ends_with(&[
        format!("notice -7 {}", t!("menu.bot_admin_required", locale = "en")),
        "reply 9".into()
    ]));
}

#[tokio::test]
async fn rich_video_preferences_save_only_for_the_menu_owner() {
    use crate::{
        interactors::format::preferences,
        value_objects::{
            format::{SetVideoPreference, VideoPreferenceAction},
            video_preferences::{VideoCodec, VideoContainer, VideoPreferences},
        },
    };
    use telers::callback_data::CallbackData as _;

    let fixture = Fixture::new(&[]).await;
    assert!(fixture.saved_menu(Screen::Settings).await.contains(OPEN_VIDEO_PREFERENCES));
    let messenger = Arc::new(RecordingMessenger(fixture.events.clone(), fixture.menu_send_error.clone()));
    let opener = preferences::Open::new(messenger.clone());
    let chat_cfg = fixture.chat().await.config;
    opener
        .execute(preferences::OpenInput {
            access: access_input(CHAT_ID, None),
            message_id: Some(2),
            chat_cfg: &chat_cfg,
        })
        .await
        .unwrap();
    let rendered = fixture.events().pop().unwrap();
    assert!(rendered.starts_with("send rich Video format preferences"));
    assert!(rendered.contains("Success [▸ Auto (1080p) video_preference:height.auto]"));
    assert!(rendered.contains("Success [▸ Auto video_preference:codec.auto]"));
    assert!(rendered.contains("Success [▸ Auto video_preference:container.auto]"));
    assert!(rendered.contains("Default [360p video_preference:height.360]"));
    assert!(rendered.contains("Default [1440p video_preference:height.1440]"));
    assert!(rendered.contains("Default [2160p video_preference:height.2160]"));
    assert!(rendered.contains("Danger [Reset preferences video_preference:reset]"));
    assert!(rendered.ends_with("[◀️ Back open:main]"));
    let setter = preferences::Set::new(
        messenger,
        Arc::new(chat::UpdateChatConfig::new(fixture.tx_manager.clone())),
        fixture.formatter.clone(),
    );
    let set = |action, access| {
        setter.execute(preferences::SetInput {
            access,
            rich_message_id: Some(3),
            action,
            back_to: Screen::Main,
            chat_cfg: &chat_cfg,
        })
    };
    let wrong_user = MenuAccessInput {
        user_id: Some(CHAT_ID + 1),
        ..access_input(CHAT_ID, Some(CALLBACK_ID))
    };
    set(VideoPreferenceAction::MaxHeight(Some(720)), wrong_user).await.unwrap();
    assert_eq!(fixture.chat().await.config.video_preferences, VideoPreferences::default());
    assert!(SetVideoPreference::unpack("video_preference:height.999").is_err());

    let access = access_input(CHAT_ID, Some(CALLBACK_ID));
    for height in [360, 1440, 2160] {
        let data = SetVideoPreference::unpack(&format!("video_preference:height.{height}")).unwrap();
        set(data.action, access).await.unwrap();
        assert_eq!(fixture.chat().await.config.video_preferences.max_height, Some(height));
    }
    let av1 = SetVideoPreference::unpack("video_preference:codec.av1").unwrap();
    set(av1.action, access).await.unwrap();
    let preferences = fixture.chat().await.config.video_preferences;
    assert_eq!(preferences.max_height, Some(2160));
    assert_eq!(preferences.codec, Some(VideoCodec::Av1));
    let rendered = fixture.events().pop().unwrap();
    assert!(rendered.starts_with("edit rich Video format preferences"));
    assert!(rendered.contains("Success [Auto (1080p) video_preference:height.auto]"));
    assert!(rendered.contains("Default [▸ 2160p video_preference:height.2160]"));
    assert!(rendered.contains("Default [▸ AV1 video_preference:codec.av1]"));
    assert!(rendered.ends_with("[◀️ Back open:main]"));

    let hevc = SetVideoPreference::unpack("video_preference:codec.hevc").unwrap();
    set(hevc.action, access).await.unwrap();
    let mov = SetVideoPreference::unpack("video_preference:container.mov").unwrap();
    set(mov.action, access).await.unwrap();
    let preferences = fixture.chat().await.config.video_preferences;
    assert_eq!(preferences.codec, Some(VideoCodec::Hevc));
    assert_eq!(preferences.container, Some(VideoContainer::Mov));
    let rendered = fixture.events().pop().unwrap();
    assert!(rendered.contains("Default [▸ H.265 video_preference:codec.hevc]"));
    assert!(rendered.contains("Default [▸ MOV video_preference:container.mov]"));

    let mkv = SetVideoPreference::unpack("video_preference:container.mkv").unwrap();
    set(mkv.action, access).await.unwrap();
    assert_eq!(fixture.chat().await.config.video_preferences.container, Some(VideoContainer::Mkv));
    let rendered = fixture.events().pop().unwrap();
    assert!(rendered.contains("Default [▸ MKV video_preference:container.mkv]"));

    set(VideoPreferenceAction::Reset, access).await.unwrap();
    assert_eq!(fixture.chat().await.config.video_preferences, VideoPreferences::default());
    let rendered = fixture.events().pop().unwrap();
    assert!(rendered.contains("Success [▸ Auto video_preference:container.auto]"));
    assert!(rendered.contains("Default [MKV video_preference:container.mkv]"));
}
