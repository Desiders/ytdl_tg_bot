use sea_orm_migration::{
    async_trait::async_trait,
    prelude::{ColumnDef, DbErr, DeriveIden, DeriveMigrationName, Expr, MigrationTrait, Query, SchemaManager, Table, sea_orm},
    sea_query::ExprTrait as _,
};

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .alter_table(
                Table::alter()
                    .table(ChatConfigs::Table)
                    .modify_column(ColumnDef::new(ChatConfigs::MediaCaptionsHidden).null().default(Expr::null()))
                    .to_owned(),
            )
            .await
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .execute(
                Query::update()
                    .table(ChatConfigs::Table)
                    .value(ChatConfigs::MediaCaptionsHidden, false)
                    .and_where(Expr::col(ChatConfigs::MediaCaptionsHidden).is_null())
                    .to_owned(),
            )
            .await?;
        manager
            .alter_table(
                Table::alter()
                    .table(ChatConfigs::Table)
                    .modify_column(ColumnDef::new(ChatConfigs::MediaCaptionsHidden).not_null().default(false))
                    .to_owned(),
            )
            .await
    }
}

#[derive(DeriveIden)]
enum ChatConfigs {
    Table,
    MediaCaptionsHidden,
}
