use std::error::Error;

use rust_i18n::t;
use tracing::error;

use super::{open, MenuTarget, OpenMenu};
use crate::{
    locale::Locale,
    services::{
        messenger::{ButtonStyle, EditRichMenuRequest, MessengerPort, RichBlock, SendRichMenuRequest},
        stats_trends::chart,
    },
    value_objects::menu::{Screen, TREND_PERIODS},
};

impl<Messenger: MessengerPort> OpenMenu<Messenger> {
    pub(super) async fn show_stats(&self, screen: Screen, target: MenuTarget<'_>, language: Locale) {
        let chat_id = target.chat_id();
        let locale = language.as_str();
        let days = match screen {
            Screen::TrendPeriod { days } => days,
            _ => Some(TREND_PERIODS[0]),
        };
        let periods = TREND_PERIODS
            .into_iter()
            .map(Some)
            .chain([None])
            .map(|period| {
                let label = match period {
                    Some(days) => t!("stats.trends_period", locale = locale, days = days),
                    None => t!("stats.trends_all_time", locale = locale),
                };
                let (text, style) = if period == days {
                    (format!("✓ {label}"), ButtonStyle::Success)
                } else {
                    (label.into_owned(), ButtonStyle::Default)
                };
                (open(text, Screen::TrendPeriod { days: period }), style)
            })
            .collect();
        let render_chart = async {
            let data = self.trends.load(days).await?;
            let end = data.today.previous_day();
            let chart = tokio::task::spawn_blocking(move || chart::render(&data, language)).await??;
            Ok::<_, Box<dyn Error + Send + Sync>>((end, chart))
        };
        let (mut blocks, chart) = tokio::join!(self.stats.rich_blocks(locale), render_chart);
        blocks.push(RichBlock::StyledButtons(periods));
        blocks.push(RichBlock::Buttons(vec![
            open(t!("menu.btn_refresh", locale = locale).into_owned(), Screen::TrendPeriod { days }),
            open(t!("menu.btn_back", locale = locale).into_owned(), Screen::Main),
        ]));
        match chart {
            Ok((end, chart)) => {
                let date = end.map_or_else(String::new, |date| date.to_string());
                blocks.push(RichBlock::Paragraph(
                    t!("stats.trends_as_of", locale = locale, date = date, chats = chart.chats).into_owned(),
                ));
                blocks.push(RichBlock::Photo(chart.png));
            }
            Err(err) => {
                error!(%err, "Build trends chart failed");
                blocks.push(RichBlock::Paragraph(t!("stats.trends_unavailable", locale = locale).into_owned()));
            }
        }
        let result = match target {
            MenuTarget::Send { ephemeral, .. } => self
                .messenger
                .send_rich_menu(SendRichMenuRequest {
                    outcome: None,
                    chat_id,
                    ephemeral,
                    reply_to_message_id: None,
                    blocks: &blocks,
                })
                .await
                .map(drop),
            MenuTarget::Edit { message, .. } => {
                self.messenger
                    .edit_rich_menu(EditRichMenuRequest {
                        outcome: None,
                        target: message,
                        blocks: &blocks,
                    })
                    .await
            }
        };
        if let Err(err) = result {
            error!(err = %self.error_formatter.format(&err), "Show statistics menu failed");
        }
    }
}
