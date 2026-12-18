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
    pub(super) async fn show_trends(&self, screen: Screen, target: MenuTarget<'_>, locale: Locale) {
        let chat_id = target.chat_id();
        let locale = locale.as_str();
        let (days, snapshot) = match screen {
            Screen::TrendPeriod { snapshot, days } => (days, Ok(self.trends.get(chat_id, snapshot).map(|row| (snapshot, row)))),
            _ => (TREND_PERIODS[0], self.trends.open(chat_id).await.map(Some)),
        };
        let mut blocks = vec![RichBlock::Heading(t!("stats.trends_title", locale = locale).into_owned())];
        match snapshot {
            Ok(Some((id, snapshot))) => {
                let selected = TREND_PERIODS.map(|period| {
                    let label = t!("stats.trends_period", locale = locale, days = period);
                    let (text, style) = if period == days {
                        (format!("✓ {label}"), ButtonStyle::Success)
                    } else {
                        (label.into_owned(), ButtonStyle::Default)
                    };
                    (
                        open(
                            text,
                            Screen::TrendPeriod {
                                snapshot: id,
                                days: period,
                            },
                        ),
                        style,
                    )
                });
                blocks.push(RichBlock::StyledButtons(selected.into()));
                let end = snapshot.today.previous_day();
                let chart = tokio::task::spawn_blocking(move || chart::render(&snapshot, days))
                    .await
                    .map_err(Into::into)
                    .and_then(|result| result);
                match chart {
                    Ok(chart) => {
                        let date = end.map_or_else(String::new, |date| date.to_string());
                        blocks.push(RichBlock::Paragraph(
                            t!("stats.trends_as_of", locale = locale, date = date, chats = chart.chats).into_owned(),
                        ));
                        blocks.push(RichBlock::Photo(chart.png));
                        let legend = if chart.shows_deliveries {
                            "stats.trends_axes"
                        } else {
                            "stats.trends_pending"
                        };
                        blocks.push(RichBlock::Paragraph(t!(legend, locale = locale).into_owned()));
                    }
                    Err(err) => {
                        error!(%err, "Render trends chart failed");
                        blocks.push(RichBlock::Paragraph(t!("stats.trends_unavailable", locale = locale).into_owned()));
                    }
                }
            }
            Ok(None) => blocks.push(RichBlock::Paragraph(t!("stats.trends_expired", locale = locale).into_owned())),
            Err(err) => {
                error!(%err, "Load trends snapshot failed");
                blocks.push(RichBlock::Paragraph(t!("stats.trends_unavailable", locale = locale).into_owned()));
            }
        }
        blocks.push(RichBlock::Buttons(vec![
            open(t!("menu.btn_refresh", locale = locale).into_owned(), Screen::Trends),
            open(t!("stats.trends_overview", locale = locale).into_owned(), Screen::Stats),
            open(t!("menu.btn_back", locale = locale).into_owned(), Screen::Main),
        ]));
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
            error!(err = %self.error_formatter.format(&err), "Show trends menu failed");
        }
    }
}
