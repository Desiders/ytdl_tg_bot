use sea_orm_migration::{async_trait::async_trait, prelude::*, schema::string_null};

use crate::downloaded_media::{DownloadedMedia, INDEX_BY_ID, INDEX_BY_LANGUAGE, drop_cache_index};

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        drop_cache_index(manager, INDEX_BY_ID).await?;

        manager
            .alter_table(
                Table::alter()
                    .table(DownloadedMedia::Table)
                    .add_column(string_null(DownloadedMedia::AudioLanguage).default(Expr::null()))
                    .to_owned(),
            )
            .await?;

        manager
            .create_index(
                Index::create()
                    .table(DownloadedMedia::Table)
                    .name(INDEX_BY_LANGUAGE)
                    .col(DownloadedMedia::Id)
                    .col(DownloadedMedia::Domain)
                    .col(DownloadedMedia::MediaType)
                    .col(DownloadedMedia::AudioLanguage)
                    .unique()
                    .to_owned(),
            )
            .await
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        drop_cache_index(manager, INDEX_BY_LANGUAGE).await?;

        manager
            .alter_table(
                Table::alter()
                    .table(DownloadedMedia::Table)
                    .drop_column(DownloadedMedia::AudioLanguage)
                    .to_owned(),
            )
            .await?;

        manager
            .create_index(
                Index::create()
                    .table(DownloadedMedia::Table)
                    .name(INDEX_BY_ID)
                    .col(DownloadedMedia::Id)
                    .col(DownloadedMedia::Domain)
                    .col(DownloadedMedia::MediaType)
                    .unique()
                    .to_owned(),
            )
            .await
    }
}
