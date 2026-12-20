use async_trait::async_trait;
use sea_orm::{
    sea_query::{Alias, Expr, Func},
    ColumnTrait as _, ConnectionTrait, EntityTrait as _, ExprTrait as _, FromQueryResult, QueryFilter as _, QueryOrder as _,
    QuerySelect as _,
};
use std::convert::Infallible;
use time::{Date, Duration};

use crate::{
    database::{
        interfaces::chat::ChatReader,
        models::{chats, sea_orm_active_enums},
    },
    entities::{ChatStats, ChatTypeCount, DailyChatCount},
    errors::ErrorKind,
};

pub struct SeaOrmChatReader<'a, Conn> {
    conn: &'a Conn,
}

impl<'a, Conn> SeaOrmChatReader<'a, Conn> {
    pub const fn new(conn: &'a Conn) -> Self {
        Self { conn }
    }
}

#[async_trait]
impl<Conn: ConnectionTrait> ChatReader for SeaOrmChatReader<'_, Conn> {
    async fn get_stats(&self) -> Result<ChatStats, ErrorKind<Infallible>> {
        use chats::{
            Column::{ChatType, TgId},
            Entity,
        };

        #[derive(Default, Debug, FromQueryResult)]
        struct CountResult {
            count: i64,
        }

        #[derive(Debug, FromQueryResult)]
        struct ChatTypeCountResult {
            chat_type: Option<sea_orm_active_enums::ChatType>,
            count: i64,
        }

        let query = Entity::find().select_only().expr_as(Expr::col(TgId).count(), "count");
        let count = query.into_model::<CountResult>().one(self.conn).await?.unwrap_or_default().count;

        let by_type = Entity::find()
            .select_only()
            .column(ChatType)
            .expr_as(Expr::col(TgId).count(), "count")
            .group_by(ChatType)
            .into_model::<ChatTypeCountResult>()
            .all(self.conn)
            .await?
            .into_iter()
            .map(|row| ChatTypeCount {
                kind: row.chat_type.map(Into::into),
                count: row.count,
            })
            .collect();

        Ok(ChatStats { count, by_type })
    }

    async fn count_known_chats_by_day(&self, start: Option<Date>, today: Date) -> Result<Vec<DailyChatCount>, ErrorKind<Infallible>> {
        use chats::Column::{ChatType, CreatedAt, TgId};
        use sea_orm_active_enums::ChatType::{Channel, Group, Supergroup};

        let utc_date = Func::cust(Alias::new("timezone"))
            .arg("UTC")
            .arg(Expr::col(CreatedAt))
            .cast_as(Alias::new("date"));
        let bucket = match start {
            Some(start) => {
                let baseline = start - Duration::days(1);
                Expr::case(utc_date.clone().lt(baseline), baseline).finally(utc_date).into()
            }
            None => utc_date,
        };
        let day = Expr::col(Alias::new("day"));
        let rows = chats::Entity::find()
            .select_only()
            .expr_as(bucket, "day")
            .expr_as(TgId.count(), "count")
            .filter(ChatType.is_in([Group, Supergroup, Channel]))
            .filter(CreatedAt.lt(today.midnight().assume_utc()))
            .group_by(day.clone())
            .order_by_asc(day)
            .into_tuple::<(Date, i64)>()
            .all(self.conn)
            .await?;
        Ok(rows.into_iter().map(|(day, count)| DailyChatCount { day, count }).collect())
    }
}
