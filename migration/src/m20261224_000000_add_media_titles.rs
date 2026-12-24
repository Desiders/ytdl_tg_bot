use sea_orm_migration::{
    async_trait::async_trait,
    prelude::{sea_orm, DbErr, DeriveIden, DeriveMigrationName, MigrationTrait, SchemaManager, Table},
    schema::{boolean_null, text_null},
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
                    .add_column(boolean_null(ChatConfigs::MediaTitlesVisible))
                    .to_owned(),
            )
            .await?;
        manager
            .alter_table(
                Table::alter()
                    .table(DownloadedMedia::Table)
                    .add_column(text_null(DownloadedMedia::Title))
                    .to_owned(),
            )
            .await
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .alter_table(
                Table::alter()
                    .table(DownloadedMedia::Table)
                    .drop_column(DownloadedMedia::Title)
                    .to_owned(),
            )
            .await?;
        manager
            .alter_table(
                Table::alter()
                    .table(ChatConfigs::Table)
                    .drop_column(ChatConfigs::MediaTitlesVisible)
                    .to_owned(),
            )
            .await
    }
}

#[derive(DeriveIden)]
enum ChatConfigs {
    Table,
    MediaTitlesVisible,
}

#[derive(DeriveIden)]
enum DownloadedMedia {
    Table,
    Title,
}
