use froodi::{
    async_impl::Container,
    boxed, declare, instance, registry,
    DefaultScope::{App, Request},
    Inject, InstantiateErrorKind,
};
use redis::aio::ConnectionManager;
use reqwest::Client;
use sea_orm::{ConnectOptions, Database, DatabaseConnection};
use std::{
    sync::{Arc, Mutex},
    time::Duration,
};
use telers::{client::telegram::APIServer, fsm::MemoryStorage, Bot};
use tracing::{error, info};
use uuid::ContextV7;

use crate::{
    config::{
        BotConfig, ChatConfig, Config, DatabaseConfig, DownloadConfig, RedisConfig, TelegramBotApiConfig, TimeoutsConfig,
        TrackingParamsConfig, YtDlpConfig,
    },
    database::{SeaOrmTxManager, TxManager, TxManagerFactories},
    interactors::{
        audio, auto, chosen_inline, config, enqueue_download, format, inline_query, lang, menu, photo, post, shazam, start, stats, video,
    },
    services::{
        chat,
        download::media,
        downloaded_media, file_download, get_media, menu_access,
        menu_message_cache::MenuMessageCache,
        messenger::telegram::TelegramMessenger,
        node_router::{self, DownloaderServiceTarget, NodeRouter},
        progress_throttle::ProgressThrottle,
        queue::RedisJobQueue,
        send_media,
        stats_trends::{DeliveryStats, TrendSnapshots},
    },
    utils::{ErrorFormatter, UrlCleaner},
};

#[froodi::fragment(cfg_registry(cfg))]
registry! {
    scope(App) [
        provide(instance(cfg.clone())),
        provide(instance(cfg.bot)),
        provide(instance(cfg.chat)),
        provide(instance(cfg.timeouts)),
        provide(instance(cfg.blacklisted)),
        provide(instance(cfg.logging)),
        provide(instance(cfg.database)),
        provide(instance(cfg.redis.clone())),
        provide(instance(cfg.redis.queue)),
        provide(instance(cfg.yt_dlp)),
        provide(instance(cfg.yt_toolkit)),
        provide(instance(cfg.download)),
        provide(instance(cfg.telegram_bot_api)),
        provide(instance(cfg.domains_with_reactions)),
        provide(instance(cfg.random_cmd)),
        provide(instance(cfg.audio_first)),
        provide(instance(cfg.tracking_params)),
    ]
}

#[froodi::fragment(tg_messenger_registry(bot, api_server))]
registry! {
    scope(App) [
        provide(instance(bot)),
        provide(instance(api_server)),
        provide(|Inject(cfg): Inject<BotConfig>| Ok(ErrorFormatter::new(cfg.token.clone()))),
    ],
    provide(
        App,
        |Inject(bot): Inject<Bot>, Inject(error_formatter): Inject<ErrorFormatter>, Inject(cfg): Inject<TimeoutsConfig>, Inject(progress_throttle): Inject<ProgressThrottle>, Inject(stats): Inject<DeliveryStats>| async move {
            Ok(TelegramMessenger::new(bot, error_formatter, cfg, progress_throttle).with_delivery_stats(stats))
        },
    ),
}

#[froodi::fragment(node_router_registry)]
registry! {
    scope(App) [
        provide(|| Ok(DownloaderServiceTarget::from_env())),
        provide(|
            Inject(downloader_cfg): Inject<DownloadConfig>,
            Inject(yt_dlp_cfg): Inject<YtDlpConfig>,
            Inject(service_target): Inject<DownloaderServiceTarget>| {
                Ok(NodeRouter::new(&(*downloader_cfg).clone().into(), yt_dlp_cfg.max_file_size, service_target))
            },
        ),
    ],
}

#[froodi::fragment(database_registry)]
registry! {
    provide(
        App,
        |Inject(cfg): Inject<DatabaseConfig>| async move {
            let mut options = ConnectOptions::new(cfg.get_postgres_url());
            options
                .max_connections(cfg.max_connections)
                .acquire_timeout(Duration::from_secs(cfg.acquire_timeout_secs))
                .connect_timeout(Duration::from_secs(cfg.connect_timeout_secs))
                .sqlx_logging(false);

            match Database::connect(options).await {
                Ok(database_conn) => {
                    info!("Database conn created");
                    Ok(database_conn)
                }
                Err(err) => {
                    error!(%err, "Create database conn error");
                    Err(InstantiateErrorKind::Custom(err.into()))
                }
            }
        },
        finalizer = |conn: Arc<DatabaseConnection>| async move {
            match conn.close_by_ref().await {
                Ok(()) => {
                    info!("Database conn closed");
                },
                Err(err) => {
                    error!(%err, "Close database conn error");
                },
            }
        },
    ),
    provide(App, || async move { Ok(TxManagerFactories::default()) }),
    provide(App, || Ok(DeliveryStats::default())),
    provide(App, |Inject(conn): Inject<DatabaseConnection>, Inject(deliveries): Inject<DeliveryStats>| async move {
        Ok(TrendSnapshots::new(conn, deliveries))
    }),
    provide(
        Request,
        |Inject(pool): Inject<DatabaseConnection>, Inject(factories): Inject<TxManagerFactories>| async move {
            Ok(boxed!(SeaOrmTxManager::new(pool, factories); TxManager))
        },
    ),
}

#[froodi::fragment(queue_registry)]
registry! {
    provide(
        App,
        |Inject(cfg): Inject<RedisConfig>| async move {
            match redis::Client::open(cfg.get_url()) {
                Ok(client) => Ok(client),
                Err(err) => {
                    error!(%err, "Open Redis client error");
                    Err(InstantiateErrorKind::Custom(err.into()))
                }
            }
        },
    ),
    provide(
        App,
        |Inject(client): Inject<redis::Client>| async move {
            match ConnectionManager::new((*client).clone()).await {
                Ok(conn) => Ok(conn),
                Err(err) => {
                    error!(%err, "Create Redis conn error");
                    Err(InstantiateErrorKind::Custom(err.into()))
                }
            }
        },
    ),
    provide(
        App,
        |Inject(conn): Inject<ConnectionManager>, Inject(cfg)| async move { Ok(RedisJobQueue::new((*conn).clone(), cfg)) },
    ),
    provide(
        App,
        |Inject(conn): Inject<ConnectionManager>| async move { Ok(ProgressThrottle::new((*conn).clone())) },
    ),
    provide(
        App,
        |Inject(conn): Inject<ConnectionManager>| async move { Ok(MenuMessageCache::new((*conn).clone())) },
    ),
}

#[froodi::fragment(interactors_registry)]
registry! {
    scope(App) [
        provide(|| async move { Ok(Mutex::new(ContextV7::new())) }),
        provide(|| async move { Ok(MemoryStorage::new()) }),
        provide(|| async move { Ok(Client::new()) }),
        provide(|Inject(cfg): Inject<TrackingParamsConfig>| async move {
            match UrlCleaner::from_embedded_rules(&cfg) {
                Ok(cleaner) => Ok(cleaner),
                Err(err) => {
                    error!(%err, "Compile URL cleaner rules error");
                    Err(InstantiateErrorKind::Custom(err.into()))
                }
            }
        }),

        provide(|Inject(messenger): Inject<Messenger>| async move { Ok(send_media::upload::SendVideo::new(messenger)) }),
        provide(|Inject(messenger): Inject<Messenger>| async move { Ok(send_media::upload::SendAudio::new(messenger)) }),
        provide(|Inject(messenger): Inject<Messenger>| async move { Ok(send_media::upload::SendPhoto::new(messenger)) }),
        provide(|Inject(messenger): Inject<Messenger>, Inject(download_photo), Inject(upload_photo)| async move {
            Ok(send_media::upload::SendPhotoUrl::new(messenger, download_photo, upload_photo))
        }),
        provide(|Inject(messenger): Inject<Messenger>| async move { Ok(send_media::id::EditVideo::new(messenger)) }),
        provide(|Inject(messenger): Inject<Messenger>| async move { Ok(send_media::id::EditAudio::new(messenger)) }),
        provide(|Inject(messenger): Inject<Messenger>| async move { Ok(send_media::id::SendVideo::new(messenger)) }),
        provide(|Inject(messenger): Inject<Messenger>| async move { Ok(send_media::id::SendAudio::new(messenger)) }),
        provide(|Inject(messenger): Inject<Messenger>| async move { Ok(send_media::id::SendPhoto::new(messenger)) }),
        provide(|Inject(messenger): Inject<Messenger>| async move { Ok(send_media::id::EditPhoto::new(messenger)) }),
        provide(|Inject(messenger): Inject<Messenger>, Inject(upload_photo), Inject(cfg): Inject<ChatConfig>| async move {
            Ok(send_media::id::SendPlaylist::new(messenger, upload_photo, cfg.receiver_chat_id))
        }),

        provide(|
            Inject(cfg),
            Inject(error_formatter),
            Inject(messenger): Inject<Messenger>| async move {
                Ok(start::Start::new(cfg, error_formatter, messenger))
            }
        ),
        provide(|
            Inject(client),
            Inject(cfg)| async move { Ok(get_media::GetShortMediaByURL::new(client, cfg)) }
        ),
        provide(|
            Inject(client),
            Inject(cfg)| async move { Ok(get_media::SearchMediaInfo::new(client, cfg)) }
        ),

        provide(|
            Inject(bot),
            Inject(client),
            Inject(api_server),
            Inject(cfg): Inject<TelegramBotApiConfig>,
            Inject(bot_cfg): Inject<BotConfig>| async move {
                Ok(file_download::TelegramFileDownloader::new(bot, client, api_server, &cfg, &bot_cfg))
            }
        ),

        provide(|Inject(node_router)| async move { Ok(node_router::GetStats::new(node_router)) }),
        provide(|Inject(node_router)| async move { Ok(media::DownloadVideo::new(node_router)) }),
        provide(|Inject(node_router)| async move { Ok(media::DownloadAudio::new(node_router)) }),
        provide(|Inject(node_router)| async move { Ok(media::DownloadPhoto::new(node_router)) }),

        provide(|
            Inject(messenger): Inject<Messenger>,
            Inject(queue)| async move {
                Ok(enqueue_download::EnqueueCommandDownload::new(messenger, queue))
            }
        ),
        provide(|
            Inject(messenger): Inject<Messenger>,
            Inject(queue)| async move {
                Ok(enqueue_download::EnqueueInlineDownload::new(messenger, queue))
            }
        ),
        provide(|
            Inject(messenger): Inject<Messenger>,
            Inject(enqueue_download)| async move {
                Ok(enqueue_download::EnqueueGuestDownload::new(messenger, enqueue_download))
            }
        ),

        provide(|
            Inject(error_formatter),
            Inject(messenger): Inject<Messenger>,
            Inject(get_basic_info_media)| async move {
                Ok(inline_query::SelectByUrl::new(error_formatter, messenger, get_basic_info_media))
            }
        ),
        provide(|
            Inject(error_formatter),
            Inject(messenger): Inject<Messenger>,
            Inject(get_basic_info_media)| async move {
                Ok(inline_query::SelectByText::new(error_formatter, messenger, get_basic_info_media))
            }
        ),
    ],

    scope(Request) [
        provide(|
            Inject(messenger): Inject<Messenger>,
            Inject(node_router),
            Inject(tx_manager),
            Inject(error_formatter)| async move {
                Ok(format::Open::new(messenger, node_router, tx_manager, error_formatter))
            }
        ),
        provide(|
            Inject(messenger): Inject<Messenger>,
            Inject(tx_manager),
            Inject(open),
            Inject(queue)| async move {
                Ok(format::Select::new(messenger, tx_manager, open, queue))
            }
        ),
        provide(|Inject(messenger): Inject<Messenger>| async move { Ok(format::preferences::Open::new(messenger)) }),
        provide(|
            Inject(messenger): Inject<Messenger>,
            Inject(update_chat_cfg),
            Inject(error_formatter)| async move {
                Ok(format::preferences::Set::new(messenger, update_chat_cfg, error_formatter))
            }
        ),
        provide(|Inject(tx_manager)| async move { Ok(chat::SaveChat::new(tx_manager)) }),
        provide(|Inject(tx_manager)| async move { Ok(chat::GetChatConfig::new(tx_manager)) }),
        provide(|Inject(tx_manager)| async move { Ok(chat::AddExcludeDomain::new(tx_manager)) }),
        provide(|Inject(tx_manager)| async move { Ok(chat::RemoveExcludeDomain::new(tx_manager)) }),
        provide(|Inject(tx_manager)| async move { Ok(chat::UpdateChatConfig::new(tx_manager)) }),
        provide(|Inject(tx_manager)| async move { Ok(downloaded_media::AddVideo::new(tx_manager)) }),
        provide(|Inject(tx_manager)| async move { Ok(downloaded_media::AddAudio::new(tx_manager)) }),
        provide(|Inject(tx_manager)| async move { Ok(downloaded_media::AddPhoto::new(tx_manager)) }),
        provide(|
            Inject(node_router),
            Inject(messenger): Inject<Messenger>,
            Inject(error_formatter)| async move {
                Ok(post::Display::new(node_router, messenger, error_formatter))
            }
        ),
        provide(|Inject(tx_manager)| async move { Ok(downloaded_media::GetStats::new(tx_manager)) }),
        provide(|Inject(tx_manager)| async move { Ok(downloaded_media::GetSourceCount::new(tx_manager)) }),
        provide(|Inject(cfg), Inject(tx_manager)| async move { Ok(downloaded_media::GetRandomVideo::new(cfg, tx_manager)) }),
        provide(|Inject(cfg), Inject(tx_manager)| async move { Ok(downloaded_media::GetRandomAudio::new(cfg, tx_manager)) }),

        provide(|
            Inject(error_formatter),
            Inject(messenger): Inject<Messenger>,
            Inject(get_media_stats),
            Inject(get_node_stats),
            Inject(queue)| async move {
                Ok(stats::Stats::new(error_formatter, messenger, get_media_stats, get_node_stats, queue))
            }
        ),
        provide(|
            Inject(error_formatter),
            Inject(messenger): Inject<Messenger>,
            Inject(file_downloader),
            Inject(node_router),
            Inject(search_media),
            Inject(enqueue_download)| async move {
                Ok(shazam::Shazam::new(error_formatter, messenger, file_downloader, node_router, search_media, enqueue_download))
            }
        ),
        provide(|
            Inject(error_formatter),
            Inject(messenger): Inject<Messenger>,
            Inject(update_chat_cfg)| async move {
                Ok(config::ChangeLinkVisibility::new(error_formatter, messenger, update_chat_cfg))
            }
        ),
        provide(|
            Inject(error_formatter),
            Inject(messenger): Inject<Messenger>,
            Inject(update_chat_cfg),
            Inject(access)| async move {
                Ok(lang::Lang::new(error_formatter, messenger, update_chat_cfg, access))
            }
        ),
        provide(|
            Inject(cfg),
            Inject(error_formatter),
            Inject(messenger): Inject<Messenger>,
            Inject(stats),
            Inject(trends),
            Inject(get_source_count),
            Inject(access),
            Inject(menu_message_cache)| async move {
                Ok(menu::OpenMenu::new(cfg, error_formatter, messenger, stats, trends, get_source_count, access, menu_message_cache))
            }
        ),
        provide(|
            Inject(messenger): Inject<Messenger>,
            Inject(error_formatter)| async move {
                Ok(menu_access::MenuAccess::new(messenger, error_formatter))
            }
        ),
        provide(|
            Inject(error_formatter),
            Inject(update_chat_cfg),
            Inject(open_menu),
            Inject(access)| async move {
                Ok(menu::SetMenuLanguage::<Messenger>::new(error_formatter, update_chat_cfg, open_menu, access))
            }
        ),
        provide(|
            Inject(error_formatter),
            Inject(update_chat_cfg),
            Inject(open_menu),
            Inject(access)| async move {
                Ok(menu::SetMenuLinkVisibility::<Messenger>::new(error_formatter, update_chat_cfg, open_menu, access))
            }
        ),
        provide(|
            Inject(error_formatter),
            Inject(add_domain),
            Inject(open_menu),
            Inject(access),
            Inject(menu_message_cache)| async move {
                Ok(menu::AddMenuDomain::<Messenger>::new(error_formatter, add_domain, open_menu, access, menu_message_cache))
            }
        ),
        provide(|
            Inject(error_formatter),
            Inject(remove_domain),
            Inject(open_menu),
            Inject(access)| async move {
                Ok(menu::RemoveMenuDomain::<Messenger>::new(error_formatter, remove_domain, open_menu, access))
            }
        ),
        provide(|
            Inject(error_formatter),
            Inject(messenger): Inject<Messenger>,
            Inject(add_domain),
            Inject(access)| async move {
                Ok(config::AddExcludeDomain::new(error_formatter, messenger, add_domain, access))
            }
        ),
        provide(|
            Inject(error_formatter),
            Inject(messenger): Inject<Messenger>,
            Inject(remove_domain),
            Inject(access)| async move {
                Ok(config::RemoveExcludeDomain::new(error_formatter, messenger, remove_domain, access))
            }
        ),

        provide(|
            Inject(node_router),
            Inject(url_cleaner),
            Inject(tx_manager)| async move {
                Ok(get_media::GetVideoByURL::new(node_router, url_cleaner, tx_manager))
            }
        ),
        provide(|
            Inject(node_router),
            Inject(url_cleaner),
            Inject(tx_manager)| async move {
                Ok(get_media::GetAudioByURL::new(node_router, url_cleaner, tx_manager))
            }
        ),
        provide(|
            Inject(node_router),
            Inject(url_cleaner),
            Inject(tx_manager)| async move {
                Ok(get_media::GetPhotoByURL::new(node_router, url_cleaner, tx_manager))
            }
        ),

        provide(|
            Inject(cfg),
            Inject(error_formatter),
            Inject(messenger): Inject<Messenger>,
            Inject(get_media),
            Inject(media_downloader),
            Inject(upload_media): Inject<send_media::upload::SendVideo<Messenger>>,
            Inject(send_media_by_id): Inject<send_media::id::SendVideo<Messenger>>,
            Inject(send_playlist): Inject<send_media::id::SendPlaylist<Messenger>>,
            Inject(upload_photo): Inject<send_media::upload::SendPhotoUrl<Messenger>>,
            Inject(add_photo): Inject<downloaded_media::AddPhoto>,
            Inject(add_downloaded_media)| async move {
                Ok(video::Download::new(
                    cfg, error_formatter, messenger, get_media,
                    media_downloader,
                    upload_media, send_media_by_id, send_playlist, add_downloaded_media, upload_photo, add_photo,
                ))
            }
        ),
        provide(|
            Inject(cfg),
            Inject(error_formatter),
            Inject(get_media),
            Inject(media_downloader),
            Inject(upload_media): Inject<send_media::upload::SendVideo<Messenger>>,
            Inject(send_media_by_id): Inject<send_media::id::SendVideo<Messenger>>,
            Inject(send_playlist): Inject<send_media::id::SendPlaylist<Messenger>>,
            Inject(upload_photo): Inject<send_media::upload::SendPhotoUrl<Messenger>>,
            Inject(add_photo): Inject<downloaded_media::AddPhoto>,
            Inject(add_downloaded_media)| async move {
                Ok(video::DownloadQuiet::new(
                    cfg, error_formatter, get_media,
                    media_downloader,
                    upload_media, send_media_by_id, send_playlist, add_downloaded_media, upload_photo, add_photo,
                ))
            }
        ),
        provide(|
            Inject(error_formatter),
            Inject(get_media),
            Inject(send_playlist): Inject<send_media::id::SendPlaylist<Messenger>>| async move {
                Ok(video::Random::new(error_formatter, get_media, send_playlist))
            }
        ),
        provide(|
            Inject(cfg),
            Inject(error_formatter),
            Inject(messenger): Inject<Messenger>,
            Inject(get_media),
            Inject(media_downloader),
            Inject(upload_media): Inject<send_media::upload::SendAudio<Messenger>>,
            Inject(send_media_by_id): Inject<send_media::id::SendAudio<Messenger>>,
            Inject(send_playlist): Inject<send_media::id::SendPlaylist<Messenger>>,
            Inject(add_downloaded_media)| async move {
                Ok(audio::Download::new(
                    cfg, error_formatter, messenger, get_media,
                    media_downloader,
                    upload_media, send_media_by_id, send_playlist, add_downloaded_media,
                ))
            }
        ),
        provide(|
            Inject(error_formatter),
            Inject(get_media),
            Inject(send_playlist): Inject<send_media::id::SendPlaylist<Messenger>>| async move {
                Ok(audio::Random::new(error_formatter, get_media, send_playlist))
            }
        ),
        provide(|
            Inject(cfg),
            Inject(error_formatter),
            Inject(messenger): Inject<Messenger>,
            Inject(get_media),
            Inject(upload_media): Inject<send_media::upload::SendPhotoUrl<Messenger>>,
            Inject(send_media_by_id): Inject<send_media::id::SendPhoto<Messenger>>,
            Inject(send_playlist): Inject<send_media::id::SendPlaylist<Messenger>>,
            Inject(add_downloaded_media)| async move {
                Ok(photo::Download::new(
                    cfg, error_formatter, messenger, get_media,
                    upload_media, send_media_by_id, send_playlist, add_downloaded_media,
                ))
            }
        ),
        provide(|
            Inject(cfg),
            Inject(error_formatter),
            Inject(media_downloader),
            Inject(upload_media): Inject<send_media::upload::SendAudio<Messenger>>,
            Inject(send_media_by_id): Inject<send_media::id::SendAudio<Messenger>>,
            Inject(send_playlist): Inject<send_media::id::SendPlaylist<Messenger>>,
            Inject(add_downloaded_media)| async move {
                Ok(auto::AudioFulfiller::new(
                    cfg, error_formatter, media_downloader,
                    upload_media, send_media_by_id, send_playlist, add_downloaded_media,
                ))
            }
        ),
        provide(|
            Inject(cfg),
            Inject(error_formatter),
            Inject(upload_media): Inject<send_media::upload::SendPhotoUrl<Messenger>>,
            Inject(send_media_by_id): Inject<send_media::id::SendPhoto<Messenger>>,
            Inject(send_playlist): Inject<send_media::id::SendPlaylist<Messenger>>,
            Inject(add_downloaded_media)| async move {
                Ok(auto::PhotoFulfiller::new(
                    cfg, error_formatter,
                    upload_media, send_media_by_id, send_playlist, add_downloaded_media,
                ))
            }
        ),
        provide(|
            Inject(post): Inject<post::Display<Messenger>>,
            Inject(audio_first),
            Inject(get_video),
            Inject(get_audio),
            Inject(get_photo),
            Inject(video): Inject<video::DownloadQuiet<Messenger>>,
            Inject(audio): Inject<auto::AudioFulfiller<Messenger>>,
            Inject(photo): Inject<auto::PhotoFulfiller<Messenger>>| async move {
                Ok(auto::AutoQuiet::new(post, audio_first, get_video, get_audio, get_photo, video, audio, photo))
            }
        ),
        provide(|
            Inject(post): Inject<post::Display<Messenger>>,
            Inject(audio_first),
            Inject(get_video),
            Inject(get_audio),
            Inject(get_photo),
            Inject(video): Inject<video::Download<Messenger>>,
            Inject(audio): Inject<audio::Download<Messenger>>,
            Inject(photo): Inject<photo::Download<Messenger>>| async move {
                Ok(auto::Auto::new(post, audio_first, get_video, get_audio, get_photo, video, audio, photo))
            }
        ),
        provide(|
            Inject(cfg),
            Inject(error_formatter),
            Inject(messenger): Inject<Messenger>,
            Inject(get_media),
            Inject(download_media),
            Inject(upload_media): Inject<send_media::upload::SendVideo<Messenger>>,
            Inject(edit_media_by_id): Inject<send_media::id::EditVideo<Messenger>>,
            Inject(add_downloaded_media)| async move {
                Ok(chosen_inline::DownloadVideo::new(
                    cfg, error_formatter, messenger, get_media, download_media,
                    upload_media, edit_media_by_id, add_downloaded_media,
                ))
            }
        ),
        provide(|
            Inject(cfg),
            Inject(error_formatter),
            Inject(messenger): Inject<Messenger>,
            Inject(get_media),
            Inject(download_media),
            Inject(upload_media): Inject<send_media::upload::SendAudio<Messenger>>,
            Inject(edit_media_by_id): Inject<send_media::id::EditAudio<Messenger>>,
            Inject(add_downloaded_media)| async move {
                Ok(chosen_inline::DownloadAudio::new(
                    cfg, error_formatter, messenger, get_media, download_media,
                    upload_media, edit_media_by_id, add_downloaded_media,
                ))
            }
        ),
        provide(|
            Inject(cfg),
            Inject(error_formatter),
            Inject(messenger): Inject<Messenger>,
            Inject(get_media),
            Inject(upload_media): Inject<send_media::upload::SendPhotoUrl<Messenger>>,
            Inject(edit_media_by_id): Inject<send_media::id::EditPhoto<Messenger>>,
            Inject(add_downloaded_media)| async move {
                Ok(chosen_inline::DownloadPhoto::new(
                    cfg, error_formatter, messenger, get_media,
                    upload_media, edit_media_by_id, add_downloaded_media,
                ))
            }
        ),
        provide(|
            Inject(post): Inject<post::Display<Messenger>>,
            Inject(audio_first),
            Inject(get_video),
            Inject(get_audio),
            Inject(get_photo),
            Inject(video): Inject<chosen_inline::DownloadVideo<Messenger>>,
            Inject(audio): Inject<chosen_inline::DownloadAudio<Messenger>>,
            Inject(photo): Inject<chosen_inline::DownloadPhoto<Messenger>>| async move {
                Ok(chosen_inline::DownloadAuto::new(post, audio_first, get_video, get_audio, get_photo, video, audio, photo))
            }
        ),
    ],
}

pub(super) fn init<Messenger>(cfg: Config, bot: Bot, api_server: APIServer) -> Container
where
    Messenger: Send + Sync + 'static,
{
    let registry = registry! {
        provide(App, declare::<Messenger>()),
        extend_fragment(
            cfg_registry!(cfg),
            tg_messenger_registry!(bot, api_server),
            node_router_registry!(),
            interactors_registry!(),
            database_registry!(),
            queue_registry!(),
        ),
    };
    Container::new(registry)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::services::queue::test_support::Fixture;
    use std::borrow::Cow;
    use telers::client::{telegram::BareFilesPathWrapper, Reqwest};

    #[tokio::test]
    async fn telegram_messenger_resolves_with_async_progress_throttle() {
        let fixture = Fixture::new().await;
        let api_server = APIServer::new(
            "http://127.0.0.1/bot{token}/{method_name}",
            "http://127.0.0.1/file/bot{token}/{path}",
            true,
            BareFilesPathWrapper,
        );
        let bot = Bot::with_client("123:synthetic", Reqwest::default().with_api_server(Cow::Owned(api_server.clone())));
        let conn = fixture.connection();
        let container = Container::new(registry! {
            provide(App, declare::<TelegramMessenger>()),
            scope(App) [
                provide(instance(BotConfig { token: "123:synthetic".into(), src_url: "https://example.test".into(), news_url: None })),
                provide(instance(TimeoutsConfig::default())),
                provide(instance(DeliveryStats::default())),
            ],
            provide(App, move || {
                let conn = conn.clone();
                async move { Ok(ProgressThrottle::new(conn)) }
            }),
            extend_fragment(tg_messenger_registry!(bot, api_server)),
        });

        container.get::<TelegramMessenger>().await.unwrap();
    }
}
