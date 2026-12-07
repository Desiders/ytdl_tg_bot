use sea_orm_migration::prelude::*;

pub const INDEX_BY_ID: &str = "idx_downloaded_media_id_domain_type";
pub const INDEX_BY_LANGUAGE: &str = "idx_downloaded_media_id_domain_type_lang";
pub const INDEX_BY_SECTION: &str = "idx_downloaded_media_id_domain_type_lang_sections";

#[derive(DeriveIden)]
pub enum DownloadedMedia {
    Table,
    FileId,
    Id,
    Domain,
    MediaType,
    AudioLanguage,
    CropStartTime,
    CropEndTime,
    FormatKey,
    CacheId,
}

pub async fn drop_cache_index(manager: &SchemaManager<'_>, name: &str) -> Result<(), DbErr> {
    // Older deployments created the lookup indexes as table constraints.
    let constraint = Query::select()
        .column("conname")
        .from(("pg_catalog", "pg_constraint"))
        .and_where(Expr::col("conrelid").eq(Func::cust("to_regclass").arg(DownloadedMedia::Table.to_string())))
        .and_where(Expr::col("conname").eq(name))
        .to_owned();

    if manager.get_connection().query_one(&constraint).await?.is_some() {
        manager
            .alter_table(
                Table::alter()
                    .table(DownloadedMedia::Table)
                    .drop_constraint(Alias::new(name))
                    .to_owned(),
            )
            .await
    } else {
        manager
            .drop_index(Index::drop().table(DownloadedMedia::Table).name(name).to_owned())
            .await
    }
}
