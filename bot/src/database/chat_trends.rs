use sea_orm::{
    sea_query::{Alias, Expr, ExprTrait as _, Func, Order, Query},
    ConnectionTrait as _, DatabaseConnection, DbErr, FromQueryResult as _,
};
use time::{Date, Duration};

use super::models::chats;

#[derive(sea_orm::FromQueryResult)]
pub struct ChatDay {
    pub day: Date,
    pub count: i64,
}

pub async fn known_chat_days(conn: &DatabaseConnection, start: Date, today: Date) -> Result<Vec<ChatDay>, DbErr> {
    // Clamp older chats into one baseline bucket, using only classified non-private chats.
    let baseline = start - Duration::days(1);
    let utc_date = Func::cust(Alias::new("timezone"))
        .arg("UTC")
        .arg(Expr::col(chats::Column::CreatedAt))
        .cast_as(Alias::new("date"));
    let bucket = Expr::case(utc_date.clone().lt(baseline), baseline).finally(utc_date);
    let query = Query::select()
        .expr_as(bucket, Alias::new("day"))
        .expr_as(Expr::col(chats::Column::TgId).count(), Alias::new("count"))
        .from(chats::Entity)
        .and_where(
            Expr::col(chats::Column::ChatType)
                .cast_as(Alias::new("text"))
                .is_in(["group", "supergroup", "channel"]),
        )
        .and_where(Expr::col(chats::Column::CreatedAt).lt(today.midnight().assume_utc()))
        .group_by_col(Alias::new("day"))
        .order_by(Alias::new("day"), Order::Asc)
        .to_owned();
    conn.query_all(&query)
        .await?
        .iter()
        .map(|row| ChatDay::from_query_result(row, ""))
        .collect()
}
