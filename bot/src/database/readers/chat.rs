use async_trait::async_trait;
use sea_orm::{
    sea_query::{Alias, Expr, Func},
    ColumnTrait as _, ConnectionTrait, EntityTrait as _, ExprTrait as _, FromQueryResult, QueryFilter as _, QueryOrder as _,
    QuerySelect as _,
};
use std::convert::Infallible;
use time::Date;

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

    async fn count_new_chats_by_day(&self, start: Option<Date>, today: Date) -> Result<Vec<DailyChatCount>, ErrorKind<Infallible>> {
        use chats::Column::{ChatType, CreatedAt, TgId};

        let utc_date = Func::cust(Alias::new("timezone"))
            .arg("UTC")
            .arg(Expr::col(CreatedAt))
            .cast_as(Alias::new("date"));
        let day = Expr::col(Alias::new("day"));
        let mut query = chats::Entity::find()
            .select_only()
            .expr_as(utc_date, "day")
            .column(ChatType)
            .expr_as(TgId.count(), "count")
            .filter(CreatedAt.lt(today.midnight().assume_utc()))
            .group_by(day.clone())
            .group_by(ChatType)
            .order_by_asc(day);
        if let Some(start) = start {
            query = query.filter(CreatedAt.gte(start.midnight().assume_utc()));
        }
        let rows = query
            .into_tuple::<(Date, Option<sea_orm_active_enums::ChatType>, i64)>()
            .all(self.conn)
            .await?;
        Ok(rows
            .into_iter()
            .map(|(day, kind, count)| DailyChatCount {
                day,
                kind: kind.map(Into::into),
                count,
            })
            .collect())
    }
}

#[cfg(test)]
mod tests {
    use migration::{Migrator, MigratorTrait as _};
    use sea_orm::{Database, EntityTrait as _, Set};
    use testcontainers_modules::{
        postgres::Postgres,
        testcontainers::{runners::AsyncRunner as _, ImageExt as _},
    };
    use time::{Duration, OffsetDateTime};

    use super::{chats, sea_orm_active_enums, ChatReader as _, SeaOrmChatReader};
    use crate::value_objects::ChatType;

    #[tokio::test]
    async fn new_chat_counts_group_saved_types_on_completed_utc_days() {
        let container = Postgres::default().with_tag("18-alpine").start().await.unwrap();
        let port = container.get_host_port_ipv4(5432).await.unwrap();
        let conn = Database::connect(format!("postgres://postgres:postgres@127.0.0.1:{port}/postgres"))
            .await
            .unwrap();
        Migrator::up(&conn, None).await.unwrap();

        let start = OffsetDateTime::UNIX_EPOCH.date() + Duration::days(20_000);
        let today = start + Duration::days(1);
        let mut rows = Vec::new();
        use sea_orm_active_enums::ChatType::{Channel, Group, Private, Supergroup};
        for (tg_id, kind, day) in [
            (1, Some(Private), start),
            (2, Some(Private), start),
            (3, Some(Group), start),
            (4, Some(Supergroup), start),
            (5, Some(Channel), start),
            (6, None, start),
            (7, Some(Group), start - Duration::days(1)),
            (8, Some(Group), today),
        ] {
            let created_at = day.midnight().assume_utc();
            rows.push(chats::ActiveModel {
                tg_id: Set(tg_id),
                chat_type: Set(kind),
                created_at: Set(created_at),
                updated_at: Set(created_at),
                ..Default::default()
            });
        }
        chats::Entity::insert_many(rows).exec(&conn).await.unwrap();

        let reader = SeaOrmChatReader::new(&conn);
        let rows = reader.count_new_chats_by_day(Some(start), today).await.unwrap();
        assert!(rows.iter().all(|row| row.day == start));
        assert_eq!(rows.len(), 5);
        for (kind, count) in [
            (Some(ChatType::Private), 2),
            (Some(ChatType::Group), 1),
            (Some(ChatType::Supergroup), 1),
            (Some(ChatType::Channel), 1),
            (None, 1),
        ] {
            assert!(rows.iter().any(|row| row.kind == kind && row.count == count));
        }
        let all_time = reader.count_new_chats_by_day(None, today).await.unwrap();
        assert_eq!(all_time.len(), 6);
        assert_eq!(all_time[0].day, start - Duration::days(1));
    }
}
