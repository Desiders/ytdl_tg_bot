use std::{fmt::Write as _, sync::Arc};

use rust_i18n::t;
use telers::{
    errors::HandlerError,
    utils::text::{html_expandable_blockquote, html_quote},
};
use tracing::{error, warn};

use crate::{
    entities::ChatConfig,
    interactors::Interactor,
    locale::Locale,
    services::{
        downloaded_media,
        messenger::{MessengerError, MessengerPort, RichBlock, SendRichMenuRequest, SendTextRequest, TextFormat},
        node_router,
        queue::RedisJobQueue,
        stats_trends::{chart, Trends},
    },
    utils::ErrorFormatter,
    value_objects::{menu::TREND_PERIODS, ChatType},
};

pub struct Stats<Messenger> {
    error_formatter: Arc<ErrorFormatter>,
    messenger: Arc<Messenger>,
    media: Arc<downloaded_media::GetStats>,
    nodes: Arc<node_router::GetStats>,
    queue: Arc<RedisJobQueue>,
    trends: Arc<Trends>,
}

impl<Messenger> Stats<Messenger> {
    #[must_use]
    pub const fn new(
        error_formatter: Arc<ErrorFormatter>,
        messenger: Arc<Messenger>,
        media: Arc<downloaded_media::GetStats>,
        nodes: Arc<node_router::GetStats>,
        queue: Arc<RedisJobQueue>,
        trends: Arc<Trends>,
    ) -> Self {
        Self {
            error_formatter,
            messenger,
            media,
            nodes,
            queue,
            trends,
        }
    }

    pub async fn text(&self, locale: &str) -> String {
        match self.body(locale, |text| html_quote(text)).await {
            Ok(body) => {
                let title = html_quote(t!("stats.title", locale = locale).as_ref());
                format!("<b>{title}</b>\n{body}")
            }
            Err(details) => format!(
                "{}\n{}",
                t!("stats.get_error", locale = locale),
                html_expandable_blockquote(html_quote(&details))
            ),
        }
    }

    pub async fn rich_blocks(&self, language: Locale, days: Option<u8>) -> Vec<RichBlock> {
        let locale = language.as_str();
        let render_slides = async {
            let data = self.trends.load(days).await?;
            tokio::task::spawn_blocking(move || chart::render(&data, language)).await?
        };
        let (body, slides) = tokio::join!(self.body(locale, str::to_owned), render_slides);
        let mut blocks = match body {
            Ok(body) => vec![
                RichBlock::Heading(t!("stats.title", locale = locale).into_owned()),
                RichBlock::Paragraph(body),
            ],
            Err(details) => vec![
                RichBlock::Paragraph(t!("stats.get_error", locale = locale).into_owned()),
                RichBlock::ExpandableBlockquote(details),
            ],
        };
        match slides {
            Ok(slides) => blocks.push(RichBlock::PhotoSlideshow(slides.into())),
            Err(err) => {
                error!(%err, "Build trends chart failed");
                blocks.push(RichBlock::Paragraph(t!("stats.trends_unavailable", locale = locale).into_owned()));
            }
        }
        blocks
    }

    async fn body(&self, locale: &str, format_text: impl Fn(&str) -> String) -> Result<String, String> {
        let media_stats = self.media.execute(downloaded_media::GetStatsInput { top_domains_limit: 5 }).await;
        let nodes_stats = self.nodes.execute(node_router::GetStatsInput {}).await.unwrap_or_default();
        let queue_stats = match self.queue.stats().await {
            Ok(stats) => Some(stats),
            Err(err) => {
                error!(%err, "Get queue statistics error");
                None
            }
        };
        let queue_waiting = queue_stats.map_or_else(
            || t!("stats.queue_unavailable", locale = locale).into_owned(),
            |stats| stats.waiting.to_string(),
        );
        let queue_pending = queue_stats.map_or_else(
            || t!("stats.queue_unavailable", locale = locale).into_owned(),
            |stats| stats.pending.to_string(),
        );

        match media_stats {
            Ok((media_stats, chat_stats)) => {
                let mut chat_types = String::new();
                for chat_type_count in &chat_stats.by_type {
                    let type_label = match chat_type_count.kind {
                        Some(ChatType::Private) => t!("stats.chat_type_private", locale = locale),
                        Some(ChatType::Group) => t!("stats.chat_type_group", locale = locale),
                        Some(ChatType::Supergroup) => t!("stats.chat_type_supergroup", locale = locale),
                        Some(ChatType::Channel) => t!("stats.chat_type_channel", locale = locale),
                        None => t!("stats.chat_type_unknown", locale = locale),
                    };
                    let _ = writeln!(
                        chat_types,
                        "{}",
                        t!(
                            "stats.chat_type_line",
                            locale = locale,
                            chat_type = type_label,
                            count = chat_type_count.count,
                        )
                    );
                }

                let mut nodes = String::new();
                for node_stats in nodes_stats {
                    if !node_stats.available {
                        let _ = writeln!(
                            nodes,
                            "{}",
                            t!("stats.node_unavailable", locale = locale, name = format_text(&node_stats.name))
                        );
                        continue;
                    }
                    let _ = writeln!(
                        nodes,
                        "{}",
                        t!(
                            "stats.node_line",
                            locale = locale,
                            name = format_text(&node_stats.name),
                            active = node_stats.active_downloads,
                            max = node_stats.max_concurrent,
                        )
                    );
                }

                let mut top_domains = String::new();
                for (index, top_domain) in media_stats.top_domains.iter().enumerate() {
                    let _ = writeln!(
                        top_domains,
                        "{}",
                        t!(
                            "stats.top_domain_line",
                            locale = locale,
                            index = index + 1,
                            domain = format_text(&top_domain.domain),
                            count = top_domain.count,
                        )
                    );
                }

                Ok(t!(
                    "stats.body",
                    locale = locale,
                    chats_count = chat_stats.count,
                    chat_types = chat_types,
                    d1 = media_stats.last_day.count,
                    d7 = media_stats.last_week.count,
                    d30 = media_stats.last_month.count,
                    total = media_stats.total.count,
                    nodes = nodes,
                    queue_waiting = queue_waiting,
                    queue_pending = queue_pending,
                    top_domains = top_domains,
                )
                .into_owned())
            }
            Err(err) => {
                let details = self.error_formatter.format(&err);
                error!(err = %details, "Get error");
                Err(details.into_owned())
            }
        }
    }
}

pub struct StatsInput<'a> {
    pub chat_id: i64,
    pub is_group: bool,
    pub reply_to_message_id: Option<i64>,
    pub chat_cfg: Option<&'a ChatConfig>,
}

impl<Messenger> Interactor<StatsInput<'_>> for &Stats<Messenger>
where
    Messenger: MessengerPort,
{
    type Output = ();
    type Err = HandlerError;

    async fn execute(self, input: StatsInput<'_>) -> Result<Self::Output, Self::Err> {
        let locale = input.chat_cfg.map_or(Locale::En, ChatConfig::locale);
        if input.is_group {
            let blocks = self.rich_blocks(locale, Some(TREND_PERIODS[0])).await;
            match self
                .messenger
                .send_rich_menu(SendRichMenuRequest {
                    outcome: None,
                    chat_id: input.chat_id,
                    ephemeral: None,
                    reply_to_message_id: input.reply_to_message_id,
                    blocks: &blocks,
                })
                .await
            {
                Ok(_) => return Ok(()),
                Err(MessengerError::RichMessageRejected(err)) => warn!(%err, "Send group statistics chart rejected"),
                Err(err) => {
                    error!(err = %self.error_formatter.format(&err), "Send group statistics chart failed");
                    return Ok(());
                }
            }
        }

        let text = self.text(locale.as_str()).await;

        if let Err(err) = self
            .messenger
            .send_text(SendTextRequest {
                outcome: None,
                chat_id: input.chat_id,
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
