use sea_orm_migration::{
    async_trait::async_trait,
    prelude::{sea_orm, Alias, ColumnDef, DbErr, DeriveIden, DeriveMigrationName, MigrationTrait, SchemaManager, Table},
    schema::{string, text, text_null},
};

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        use DownloadRequestCache::{Description, FileId, Key, MediaType, Options, SourceId, SourceUrl, Url};

        manager
            .create_table(
                Table::create()
                    .table(DownloadRequestCache::Table)
                    .col(string(Key).primary_key())
                    .col(text(Url))
                    .col(text(Options))
                    .col(string(FileId))
                    .col(ColumnDef::new(MediaType).custom(Alias::new("media_type")).not_null())
                    .col(text(SourceId))
                    .col(text(SourceUrl))
                    .col(text_null(Description))
                    .to_owned(),
            )
            .await
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .drop_table(Table::drop().table(DownloadRequestCache::Table).to_owned())
            .await
    }
}

#[derive(DeriveIden)]
enum DownloadRequestCache {
    Table,
    Key,
    Url,
    Options,
    FileId,
    MediaType,
    SourceId,
    SourceUrl,
    Description,
}
