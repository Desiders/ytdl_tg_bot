mod config;
mod database;
mod di_container;
mod entities;
mod errors;
mod filters;
mod handlers;
mod handlers_utils;
mod interactors;
mod locale;
mod middlewares;
mod services;
mod utils;
mod value_objects;
mod worker;

use froodi::telers::setup_async_default;
use services::node_router::NodeRouter;
use std::borrow::Cow;

use telers::{
    client::{
        telegram::{APIServer, BareFilesPathWrapper},
        Reqwest,
    },
    enums::{
        ChatType::Private,
        MessageType::{Audio, Text, Video, VideoNote, Voice},
    },
    event::{simple::Handler as SimpleHandler, telegram::Handler},
    filters::{CallbackData, ChatType, Command, Filter as _, MessageType, SmartFilter, State},
    fsm::MemoryStorage,
    middlewares::outer::FSMContext,
    Bot, Dispatcher, Router,
};
use tokio_util::sync::CancellationToken;
use tracing::{error, info};
use tracing_subscriber::{fmt, layer::SubscriberExt as _, util::SubscriberInitExt as _, EnvFilter};

use crate::{
    filters::{
        command_without_args, is_audio_inline_result, is_auto_inline_result, is_command, is_exclude_domain, is_via_bot,
        is_video_inline_result, random_cmd_is_enabled, text_contains_host_with_reply, text_contains_url, text_contains_url_with_reply,
        text_empty, url_is_blacklisted, url_is_skippable_by_param, GuestMention,
    },
    handlers::{audio, chosen_inline, format, guest, inline_query, lang, menu, photo, shazam, start, stats, video},
    interactors::format::FORMAT_FSM_DESTINY,
    middlewares::{CleanUrlMiddleware, CreateChatMiddleware, ReactionMiddleware},
    services::messenger::{telegram::TelegramMessenger, MessengerPort as _},
    utils::{on_shutdown, on_startup},
    value_objects::{
        format::{SelectFormat, SetVideoPreference, OPEN_VIDEO_PREFERENCES},
        menu::{DeleteDomain, MenuState, OpenScreen, SetCaptionVisibility, SetLanguage, SetLinkVisibility, SetTitleVisibility},
    },
};

type Messenger = TelegramMessenger;

rust_i18n::i18n!("locales", fallback = "en");

#[tokio::main(flavor = "multi_thread")]
#[allow(clippy::too_many_lines)]
async fn main() {
    let config_path = config::get_path();
    let config = config::parse_from_fs(&*config_path).unwrap();

    tracing_subscriber::registry()
        .with(fmt::layer())
        .with(EnvFilter::builder().parse_lossy(config.logging.dirs.as_ref()))
        .init();

    info!(
        config_path = %config_path,
        log_filter = %config.logging.dirs,
        yt_toolkit_url = %config.yt_toolkit.url,
        telegram_bot_api_url = %config.telegram_bot_api.url,
        capabilities_refresh_interval = config.download.capabilities_refresh_interval,
        max_file_size = config.yt_dlp.max_file_size,
        "Loaded bot config"
    );

    let base_url = format!("{}/bot{{token}}/{{method_name}}", config.telegram_bot_api.url);
    let files_url = format!("{}/file/bot{{token}}/{{path}}", config.telegram_bot_api.url);

    let api_server = APIServer::new(&base_url, &files_url, true, BareFilesPathWrapper);
    let bot = Bot::with_client(
        config.bot.token.clone(),
        Reqwest::default().with_api_server(Cow::Owned(api_server.clone())),
    );

    let container = di_container::init::<Messenger>(config.clone(), bot.clone(), api_server);
    let node_router = container.get::<NodeRouter>().await.unwrap();
    let cfg = container.get::<config::Config>().await.unwrap();
    let username = container.get::<Messenger>().await.unwrap().username().await.unwrap();
    let fsm_storage = (*container.get::<MemoryStorage>().await.unwrap()).clone();

    let format_router = Router::new("format")
        .on_message(|observer| {
            observer
                .register_outer_middleware(FSMContext::new(fsm_storage.clone()).destiny(FORMAT_FSM_DESTINY))
                .register_inner_middleware(CleanUrlMiddleware)
                .register(
                    Handler::new(format::open::<Messenger>)
                        .filter(MessageType::one(Text))
                        .filter(Command::many(["format", "f"]))
                        .filter(text_contains_url_with_reply)
                        .filter(url_is_blacklisted.invert()),
                )
                .register(
                    Handler::new(format::open::<Messenger>)
                        .filter(Command::many(["format", "f"]))
                        .filter(command_without_args.invert())
                        .filter(text_contains_url_with_reply.invert()),
                )
        })
        .on_callback_query(|observer| {
            observer
                .register_outer_middleware(FSMContext::new(fsm_storage.clone()).destiny(FORMAT_FSM_DESTINY))
                .register(Handler::new(format::select::<Messenger>).filter(CallbackData::<SelectFormat>::new()))
        });

    let video_preferences_router = Router::new("video preferences")
        .on_message(|observer| {
            observer.register(
                Handler::new(format::open_preferences::<Messenger>)
                    .filter(Command::many(["format", "f"]))
                    .filter(command_without_args)
                    .filter(text_contains_url_with_reply.invert()),
            )
        })
        .on_callback_query(|observer| {
            observer
                .register(
                    Handler::new(format::open_preferences_from_menu::<Messenger>)
                        .filter(SmartFilter::callback_query().data().matches(|data| data == OPEN_VIDEO_PREFERENCES)),
                )
                .register(Handler::new(format::set_preference::<Messenger>).filter(CallbackData::<SetVideoPreference>::new()))
        });

    let download_router = Router::new("download")
        .on_guest_message(|observer| {
            observer
                .filter(GuestMention::new(bot.id, username))
                .register_inner_middleware(CleanUrlMiddleware)
                .register(
                    Handler::new(guest::download::<Messenger>)
                        .filter(text_contains_url_with_reply)
                        .filter(url_is_blacklisted.invert()),
                )
        })
        .on_message(|observer| {
            observer
                .register_outer_middleware(FSMContext::new(fsm_storage.clone()))
                .register_inner_middleware(CleanUrlMiddleware)
                .register_inner_middleware(ReactionMiddleware)
                .register(
                    Handler::new(video::download::<Messenger>)
                        .filter(MessageType::one(Text))
                        .filter(Command::many(["vd", "video", "video_download"]))
                        .filter(text_contains_url_with_reply)
                        .filter(url_is_blacklisted.invert()),
                )
                .register(
                    Handler::new(audio::download::<Messenger>)
                        .filter(MessageType::one(Text))
                        .filter(Command::many(["ad", "audio", "audio_download"]))
                        .filter(text_contains_url_with_reply)
                        .filter(url_is_blacklisted.invert()),
                )
                .register(
                    Handler::new(photo::download::<Messenger>)
                        .filter(MessageType::one(Text))
                        .filter(Command::many(["pd", "photo", "photo_download"]))
                        .filter(text_contains_url_with_reply)
                        .filter(url_is_blacklisted.invert()),
                )
                .register(
                    Handler::new(video::random::<Messenger>)
                        .filter(MessageType::one(Text))
                        .filter(Command::many(["rv", "random_video"]))
                        .filter(random_cmd_is_enabled),
                )
                .register(
                    Handler::new(audio::random::<Messenger>)
                        .filter(MessageType::one(Text))
                        .filter(Command::many(["ra", "random_audio"]))
                        .filter(random_cmd_is_enabled),
                )
                .register(
                    Handler::new(handlers::config::add_exclude_domain::<Messenger>)
                        .filter(MessageType::one(Text))
                        .filter(Command::many(["add_ed", "add_exclude_domain"]))
                        .filter(text_contains_host_with_reply),
                )
                .register(
                    Handler::new(handlers::config::remove_exclude_domain::<Messenger>)
                        .filter(MessageType::one(Text))
                        .filter(Command::many(["rm_ed", "remove_ed", "rm_exclude_domain", "remove_exclude_domain"]))
                        .filter(text_contains_host_with_reply),
                )
                .register(
                    Handler::new(handlers::config::change_link_visibility::<Messenger>)
                        .filter(ChatType::one(Private))
                        .filter(MessageType::one(Text))
                        .filter(Command::one("change_link_visibility")),
                )
                .register(
                    Handler::new(handlers::config::change_link_visibility_private_only::<Messenger>)
                        .filter(ChatType::one(Private).invert())
                        .filter(MessageType::one(Text))
                        .filter(Command::one("change_link_visibility")),
                )
                .register(
                    Handler::new(video::download_auto::<Messenger>)
                        .filter(ChatType::one(Private))
                        .filter(text_contains_url_with_reply)
                        .filter(url_is_blacklisted.invert())
                        .filter(is_via_bot.invert())
                        .filter(is_exclude_domain.invert()),
                )
                .register(
                    Handler::new(video::download_auto_quiet::<Messenger>)
                        .filter(text_contains_url)
                        .filter(url_is_blacklisted.invert())
                        .filter(url_is_skippable_by_param.invert())
                        .filter(is_via_bot.invert())
                        .filter(is_exclude_domain.invert()),
                )
        })
        .on_inline_query(|observer| {
            observer
                .register_inner_middleware(CleanUrlMiddleware)
                .register(
                    Handler::new(inline_query::select_by_url::<Messenger>)
                        .filter(text_contains_url)
                        .filter(url_is_blacklisted.invert()),
                )
                .register(Handler::new(inline_query::select_by_text::<Messenger>).filter(text_empty.invert()))
        })
        .on_chosen_inline_result(|observer| {
            observer
                .register_inner_middleware(CleanUrlMiddleware)
                .register(
                    Handler::new(chosen_inline::download_auto::<Messenger>)
                        .filter(is_auto_inline_result)
                        .filter(text_contains_url.or(text_empty.invert())),
                )
                .register(
                    Handler::new(chosen_inline::download_video::<Messenger>)
                        .filter(is_video_inline_result)
                        .filter(text_contains_url.or(text_empty.invert())),
                )
                .register(
                    Handler::new(chosen_inline::download_audio::<Messenger>)
                        .filter(is_audio_inline_result)
                        .filter(text_contains_url.or(text_empty.invert())),
                )
        });

    let menu_router = Router::new("menu").on_callback_query(|observer| {
        observer
            .register_outer_middleware(FSMContext::new(fsm_storage.clone()))
            .register(Handler::new(menu::open_screen::<Messenger>).filter(CallbackData::<OpenScreen>::new()))
            .register(Handler::new(menu::set_language::<Messenger>).filter(CallbackData::<SetLanguage>::new()))
            .register(
                Handler::new(menu::set_media_visibility::<Messenger, SetLinkVisibility>).filter(CallbackData::<SetLinkVisibility>::new()),
            )
            .register(
                Handler::new(menu::set_media_visibility::<Messenger, SetCaptionVisibility>)
                    .filter(CallbackData::<SetCaptionVisibility>::new()),
            )
            .register(
                Handler::new(menu::set_media_visibility::<Messenger, SetTitleVisibility>).filter(CallbackData::<SetTitleVisibility>::new()),
            )
            .register(Handler::new(menu::remove_domain::<Messenger>).filter(CallbackData::<DeleteDomain>::new()))
    });

    let router = setup_async_default(Router::new("main"), container.clone())
        .on_update(|observer| observer.register_outer_middleware(CreateChatMiddleware))
        .on_message(|observer| {
            observer
                .register_outer_middleware(FSMContext::new(fsm_storage.clone()))
                .register(Handler::new(menu::open_main::<Messenger>).filter(Command::one("start")))
                .register(
                    Handler::new(menu::open_help::<Messenger>)
                        .filter(ChatType::one(Private))
                        .filter(Command::one("help")),
                )
                .register(
                    Handler::new(menu::open_stats::<Messenger>)
                        .filter(ChatType::one(Private))
                        .filter(Command::one("stats")),
                )
                .register(
                    Handler::new(menu::open_language::<Messenger>)
                        .filter(Command::many(["lang", "language"]))
                        .filter(command_without_args),
                )
                .register(Handler::new(start::<Messenger>).filter(Command::one("help")))
                .register(Handler::new(stats::<Messenger>).filter(Command::one("stats")))
                .register(Handler::new(shazam::<Messenger>).filter(Command::many(["shazam", "sh"])))
                .register(Handler::new(lang::<Messenger>).filter(Command::many(["lang", "language"])))
                .register(
                    Handler::new(menu::add_domain::<Messenger>)
                        .filter(MessageType::one(Text))
                        .filter(State::one(MenuState::DomainInput))
                        .filter(is_command.invert()),
                )
                .register(
                    Handler::new(shazam::<Messenger>)
                        .filter(ChatType::one(Private))
                        .filter(MessageType::many([Voice, Audio, Video, VideoNote]))
                        .filter(is_via_bot.invert()),
                )
        })
        .on_startup(|observer| observer.register(SimpleHandler::new(on_startup, (bot.clone(), node_router.clone(), cfg.clone()))))
        .on_shutdown(|observer| observer.register(SimpleHandler::new(on_shutdown, ())))
        .include(format_router)
        .include(video_preferences_router)
        .include(menu_router)
        .include(download_router);

    let dispatcher = Dispatcher::builder()
        .allowed_updates(router.resolve_used_update_types())
        .main_router(router.configure_default())
        .bot(bot)
        .build();

    let shutdown = CancellationToken::new();
    let download_dispatcher = worker::spawn_dispatcher(container.clone(), shutdown.clone()).await;

    match dispatcher.run_polling().await {
        Ok(()) => {
            info!("Bot stopped");
        }
        Err(err) => {
            error!(error = %err, "Bot stopped");
        }
    }

    // Stop accepting new work, then bound the time spent draining in-flight jobs.
    shutdown.cancel();
    let _ = download_dispatcher.await;

    container.close().await;
}
