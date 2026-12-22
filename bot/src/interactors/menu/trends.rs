use rust_i18n::t;

use super::{open, MenuTarget, OpenMenu};
use crate::{
    locale::Locale,
    services::messenger::{ButtonStyle, EditRichMenuRequest, MessengerError, MessengerPort, RichBlock, SendRichMenuRequest},
    value_objects::menu::{Screen, TREND_PERIODS},
};

impl<Messenger: MessengerPort> OpenMenu<Messenger> {
    pub(super) async fn show_stats(&self, screen: Screen, target: &MenuTarget<'_>, language: Locale) -> Result<(), MessengerError> {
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
        let mut blocks = self.stats.rich_blocks(language, days).await;
        blocks.push(RichBlock::StyledButtons(periods));
        blocks.push(RichBlock::Buttons(vec![
            open(t!("menu.btn_refresh", locale = locale).into_owned(), Screen::TrendPeriod { days }),
            open(t!("menu.btn_back", locale = locale).into_owned(), Screen::Main),
        ]));
        match *target {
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
        }
    }
}
