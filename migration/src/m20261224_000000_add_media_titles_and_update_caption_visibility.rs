use sea_orm_migration::{
    async_trait::async_trait,
    prelude::{ColumnDef, DbErr, DeriveIden, DeriveMigrationName, MigrationTrait, SchemaManager, Table, sea_orm},
    schema::{boolean, boolean_null, text_null},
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
                    .add_column(boolean_null(ChatConfigs::MediaTitlesHidden))
                    .modify_column(ColumnDef::new(ChatConfigs::MediaCaptionsHidden).default(true))
                    .to_owned(),
            )
            .await?;
        manager
            .alter_table(
                Table::alter()
                    .table(DownloadedMedia::Table)
                    .add_column(text_null(DownloadedMedia::Title))
                    .add_column(boolean(DownloadedMedia::TitleIsGenerated).default(false))
                    .add_column(boolean(DownloadedMedia::DescriptionIsPostText).default(false))
                    .to_owned(),
            )
            .await
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .alter_table(
                Table::alter()
                    .table(ChatConfigs::Table)
                    .drop_column(ChatConfigs::MediaTitlesHidden)
                    .modify_column(ColumnDef::new(ChatConfigs::MediaCaptionsHidden).default(false))
                    .to_owned(),
            )
            .await?;
        manager
            .alter_table(
                Table::alter()
                    .table(DownloadedMedia::Table)
                    .drop_column(DownloadedMedia::Title)
                    .drop_column(DownloadedMedia::TitleIsGenerated)
                    .drop_column(DownloadedMedia::DescriptionIsPostText)
                    .to_owned(),
            )
            .await
    }
}

#[derive(DeriveIden)]
enum ChatConfigs {
    Table,
    MediaCaptionsHidden,
    MediaTitlesHidden,
}

#[derive(DeriveIden)]
enum DownloadedMedia {
    Table,
    Title,
    TitleIsGenerated,
    DescriptionIsPostText,
}
