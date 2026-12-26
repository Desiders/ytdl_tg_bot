use async_trait::async_trait;
use sea_orm::{
    prelude::Expr,
    sea_query::{
        extension::postgres::{PgBinOper, PgExpr as _},
        Alias, Func,
    },
    ColumnTrait as _, ConnectionTrait, EntityTrait as _, ExprTrait as _, FromQueryResult, QueryFilter as _, QueryOrder as _,
    QuerySelect as _,
};
use std::{collections::BTreeMap, convert::Infallible};
use time::{Date, Duration, OffsetDateTime};

use crate::{
    database::{
        interfaces::downloaded_media::DownloadedMediaReader,
        models::{downloaded_media, sea_orm_active_enums},
    },
    entities::{DownloadedMedia, DownloadedMediaByDomainCount, DownloadedMediaCount, DownloadedMediaStats, Media, MediaCountsByType},
    errors::ErrorKind,
    value_objects::MediaType,
};

fn domain_matches(domain: &str) -> Expr {
    use downloaded_media::Column::Domain;

    let stored = Expr::col(Domain);
    let lower_domain = Func::lower(stored.clone());
    let lower_search = Func::lower(domain);
    let length = Func::char_length(stored).add(1);
    let suffix = Func::cust("right").arg(lower_search.clone()).arg(length);
    lower_domain
        .clone()
        .eq(lower_search)
        .or(suffix.eq(Expr::val(".").concat(lower_domain)))
}

fn url_contains_token(search: &str, column: downloaded_media::Column) -> Expr {
    let token = Expr::col(column);
    // Generic extractor IDs can contain regex metacharacters.
    let escaped = Func::cust("regexp_replace")
        .arg(token.clone())
        .arg(r"([\[\]\\.^$*+?(){}|])")
        .arg(r"\\\1")
        .arg("g");
    let pattern = Expr::val("(^|[/?&=])").concat(escaped).concat("([&?/#]|$)");
    token
        .clone()
        .ne("")
        .and(Func::cust("strpos").arg(search).arg(token).gt(0))
        .and(Expr::val(search).binary(PgBinOper::Regex, pattern))
}

pub struct SeaOrmDownloadedMediaReader<'a, Conn> {
    conn: &'a Conn,
}

impl<'a, Conn> SeaOrmDownloadedMediaReader<'a, Conn> {
    pub const fn new(conn: &'a Conn) -> Self {
        Self { conn }
    }
}

#[async_trait]
impl<Conn: ConnectionTrait> DownloadedMediaReader for SeaOrmDownloadedMediaReader<'_, Conn> {
    async fn get(
        &self,
        search: &str,
        domain: Option<&str>,
        audio_language: Option<&str>,
        media_type: MediaType,
        crop_start_time: Option<i32>,
        crop_end_time: Option<i32>,
        media_format_id: Option<i64>,
    ) -> Result<Option<DownloadedMedia>, ErrorKind<Infallible>> {
        use downloaded_media::{
            Column::{AudioLanguage, CropEndTime, CropStartTime, DisplayId, Domain, Id, MediaFormatId, MediaType},
            Entity,
        };

        // A page-scoped row can only be reused through its complete cache ID.
        let exact_id = media_format_id.is_some() || search.starts_with(Media::SCOPED_CACHE_ID_PREFIX);
        let id_matches = Expr::col(Id).eq(search);
        let search_matches = if exact_id {
            id_matches
        } else {
            id_matches
                .or(Expr::col(DisplayId).eq(search))
                .or(url_contains_token(search, Id))
                .or(url_contains_token(search, DisplayId))
                .and(Id.not_like(format!("{}%", Media::SCOPED_CACHE_ID_PREFIX)))
        };
        let mut query = Entity::find()
            .filter(MediaType.eq(sea_orm_active_enums::MediaType::from(media_type)))
            .filter(match media_format_id {
                Some(id) => MediaFormatId.eq(id),
                None => MediaFormatId.is_null(),
            })
            .filter(search_matches);
        query = match audio_language {
            Some(lang) => query.filter(AudioLanguage.eq(lang)),
            None if exact_id => query.filter(AudioLanguage.is_null()),
            None => query,
        };
        query = match domain {
            Some(domain) if exact_id => query.filter(Domain.eq(domain.trim_start_matches("www."))),
            Some(domain) => query.filter(domain_matches(domain)),
            None => query.filter(Domain.is_null()),
        };
        if let Some(time) = crop_start_time {
            query = query.filter(CropStartTime.eq(time));
        } else {
            query = query.filter(CropStartTime.is_null());
        }
        if let Some(time) = crop_end_time {
            query = query.filter(CropEndTime.eq(time));
        } else {
            query = query.filter(CropEndTime.is_null());
        }

        Ok(query.one(self.conn).await?.map(Into::into))
    }

    async fn get_random(
        &self,
        limit: u64,
        media_type: MediaType,
        domains: &[String],
    ) -> Result<Vec<DownloadedMedia>, ErrorKind<Infallible>> {
        use downloaded_media::{
            Column::{Domain, MediaType},
            Entity,
        };

        Ok(Entity::find()
            .filter(MediaType.eq(sea_orm_active_enums::MediaType::from(media_type)))
            .filter(Domain.is_in(domains))
            .order_by_desc(Expr::from(Func::random()))
            .limit(limit)
            .all(self.conn)
            .await?
            .into_iter()
            .map(Into::into)
            .collect())
    }

    async fn get_domains(&self) -> Result<Vec<String>, ErrorKind<Infallible>> {
        use downloaded_media::{Column::Domain, Entity};

        Ok(Entity::find()
            .select_only()
            .column(Domain)
            .distinct()
            .filter(Domain.is_not_null())
            .into_tuple::<String>()
            .all(self.conn)
            .await?)
    }

    async fn get_stats(&self) -> Result<DownloadedMediaStats, ErrorKind<Infallible>> {
        use downloaded_media::{
            Column::{CreatedAt, FileId},
            Entity,
        };

        #[derive(Default, Debug, FromQueryResult)]
        struct CountResult {
            count: i64,
        }

        async fn count_by_period<Conn>(conn: &Conn, since: Option<OffsetDateTime>) -> Result<DownloadedMediaCount, ErrorKind<Infallible>>
        where
            Conn: ConnectionTrait,
        {
            let mut query = Entity::find().select_only().expr_as(Expr::col(FileId).count(), "count");
            if let Some(since) = since {
                query = query.filter(Expr::col(CreatedAt).gte(since));
            }
            let count = query.into_model::<CountResult>().one(conn).await?.unwrap_or_default().count;
            Ok(DownloadedMediaCount { count })
        }

        let now = OffsetDateTime::now_utc();

        let count_total = count_by_period(self.conn, None).await?;
        let count_last_day = count_by_period(self.conn, Some(now - Duration::days(1))).await?;
        let count_last_week = count_by_period(self.conn, Some(now - Duration::days(7))).await?;
        let count_last_month = count_by_period(self.conn, Some(now - Duration::days(30))).await?;
        Ok(DownloadedMediaStats {
            last_day: count_last_day,
            last_week: count_last_week,
            last_month: count_last_month,
            total: count_total,
        })
    }

    async fn count_by_day(&self, start: Option<Date>, today: Date) -> Result<BTreeMap<Date, MediaCountsByType>, ErrorKind<Infallible>> {
        use downloaded_media::{
            Column::{CreatedAt, FileId, MediaType},
            Entity,
        };

        let utc_date = Func::cust(Alias::new("timezone"))
            .arg("UTC")
            .arg(Expr::col(CreatedAt))
            .cast_as(Alias::new("date"));
        let mut query = Entity::find()
            .select_only()
            .expr_as(utc_date, "day")
            .column(MediaType)
            .expr_as(FileId.count(), "count")
            .filter(CreatedAt.lt(today.midnight().assume_utc()))
            .group_by(Expr::col(Alias::new("day")))
            .group_by(MediaType);
        if let Some(start) = start {
            query = query.filter(CreatedAt.gte(start.midnight().assume_utc()));
        }

        let rows = query
            .into_tuple::<(Date, sea_orm_active_enums::MediaType, i64)>()
            .all(self.conn)
            .await?;
        let mut days = BTreeMap::<_, MediaCountsByType>::new();
        for (day, media_type, count) in rows {
            days.entry(day).or_default().set(media_type.into(), count);
        }
        Ok(days)
    }

    async fn top_domains(
        &self,
        since: Option<OffsetDateTime>,
        before: OffsetDateTime,
        limit: u64,
    ) -> Result<Vec<DownloadedMediaByDomainCount>, ErrorKind<Infallible>> {
        use downloaded_media::{
            Column::{CreatedAt, Domain},
            Entity,
        };

        let mut query = Entity::find()
            .select_only()
            .column(Domain)
            .expr_as(Expr::col(Domain).count(), "count")
            .filter(Domain.is_not_null())
            .filter(CreatedAt.lt(before))
            .group_by(Domain)
            .order_by_desc(Expr::col("count"))
            .order_by_asc(Domain)
            .limit(Some(limit));
        if let Some(since) = since {
            query = query.filter(CreatedAt.gte(since));
        }
        let rows = query.into_tuple::<(String, i64)>().all(self.conn).await?;
        Ok(rows
            .into_iter()
            .map(|(domain, count)| DownloadedMediaByDomainCount { domain, count })
            .collect())
    }
}

#[cfg(test)]
mod tests {
    use super::SeaOrmDownloadedMediaReader;
    use crate::{
        database::{
            interfaces::downloaded_media::{DownloadedMediaReader as _, DownloadedMediaRepo as _},
            models::downloaded_media::{Column, Entity},
            repos::downloaded_media::SeaOrmDownloadedMediaRepo,
        },
        entities::{DownloadedMedia, Media, MediaDescription},
        value_objects::MediaType,
    };

    use migration::{Migrator, MigratorTrait as _};
    use sea_orm::{
        sea_query::{Expr, ExprTrait as _, Query},
        ConnectOptions, ConnectionTrait as _, Database, DatabaseConnection,
    };
    use testcontainers_modules::{
        postgres::Postgres,
        testcontainers::{runners::AsyncRunner as _, ContainerAsync, ImageExt as _},
    };
    use time::{Duration, OffsetDateTime, UtcOffset};

    // Generic-extractor style id (file name plus query); `[ABC-123]` is an invalid regex range
    const FREE_TEXT_ID: &str = "12345678-720p.mp4?dload=SITE.COM - [aBcDeFgHiJk] [ABC-123] Some Title (720)";
    const CDN_DOMAIN: &str = "cdn-node.example.com";
    const YT_ID: &str = "abcdefghijk";
    const YT_DOMAIN: Option<&str> = Some("youtube.com");
    const EXAMPLE: Option<&str> = Some("example.com");

    struct Db {
        _container: ContainerAsync<Postgres>,
        conn: DatabaseConnection,
    }

    impl Db {
        async fn new() -> Self {
            let container = Postgres::default().with_tag("18-alpine").start().await.unwrap();
            let port = container.get_host_port_ipv4(5432).await.unwrap();
            let conn = Database::connect(ConnectOptions::new(format!(
                "postgres://postgres:postgres@127.0.0.1:{port}/postgres"
            )))
            .await
            .unwrap();
            Self {
                _container: container,
                conn,
            }
        }

        async fn with_rows(rows: Vec<DownloadedMedia>) -> Self {
            let db = Self::new().await;
            Migrator::up(&db.conn, None).await.unwrap();
            let repo = SeaOrmDownloadedMediaRepo::new(&db.conn);
            for row in rows {
                repo.insert_or_ignore(row).await.unwrap();
            }
            db
        }

        async fn find(&self, search: &str, domain: Option<&str>) -> Option<String> {
            self.find_with(search, domain, MediaType::Video, None, None, None).await
        }

        async fn find_with(
            &self,
            search: &str,
            domain: Option<&str>,
            media_type: MediaType,
            audio_language: Option<&str>,
            crop_start_time: Option<i32>,
            crop_end_time: Option<i32>,
        ) -> Option<String> {
            SeaOrmDownloadedMediaReader::new(&self.conn)
                .get(search, domain, audio_language, media_type, crop_start_time, crop_end_time, None)
                .await
                .unwrap()
                .map(|media| media.file_id)
        }

        async fn assert_cases(&self, domain: Option<&str>, cases: &[(&str, Option<&str>)]) {
            for (url, expected) in cases {
                assert_eq!(self.find(url, domain).await.as_deref(), *expected, "{url}");
            }
        }
    }

    fn video(file_id: &str, id: &str, display_id: Option<&str>, domain: Option<&str>) -> DownloadedMedia {
        DownloadedMedia {
            title: None,
            title_is_generated: false,
            description: None,
            media_format_id: None,
            file_id: file_id.to_owned(),
            id: id.to_owned(),
            display_id: display_id.map(ToOwned::to_owned),
            domain: domain.map(ToOwned::to_owned),
            media_type: MediaType::Video,
            created_at: OffsetDateTime::now_utc(),
            audio_language: None,
            crop_start_time: None,
            crop_end_time: None,
        }
    }

    fn long_free_text_id() -> String {
        format!("{}tail", "[Part-9] (x)*.+?|{2}\\ ".repeat(60))
    }

    #[tokio::test]
    async fn trend_queries_use_media_types_and_completed_utc_days() {
        let today = OffsetDateTime::UNIX_EPOCH.date() + Duration::days(20_000);
        let start = today - Duration::days(2);
        let start_utc = start.midnight().assume_utc();
        let today_utc = today.midnight().assume_utc();
        let row = |id, created_at, media_type, domain| DownloadedMedia {
            created_at,
            media_type,
            ..video(id, id, None, domain)
        };
        use MediaType::{Audio, Photo, Video};
        let db = Db::with_rows(vec![
            row("older", start_utc - Duration::seconds(1), Video, Some("older.example.test")),
            row("first", start_utc.to_offset(UtcOffset::from_hms(-5, 0, 0).unwrap()), Video, EXAMPLE),
            row("second", start_utc + Duration::hours(1), Photo, Some("photos.example.test")),
            row("last", today_utc - Duration::seconds(1), Audio, EXAMPLE),
            row("no-domain", today_utc - Duration::hours(1), Audio, None),
            row("today", today_utc, Video, Some("today.example.test")),
        ])
        .await;
        let reader = SeaOrmDownloadedMediaReader::new(&db.conn);
        let yesterday = today - Duration::days(1);
        let days = reader.count_by_day(Some(start), today).await.unwrap();
        assert_eq!(days.len(), 2);
        assert_eq!([Video, Audio, Photo].map(|kind| days[&start].get(kind)), [1, 0, 1]);
        assert_eq!([Video, Audio, Photo].map(|kind| days[&yesterday].get(kind)), [0, 2, 0]);
        assert_eq!(
            reader
                .count_by_day(None, today)
                .await
                .unwrap()
                .into_iter()
                .map(|(day, counts)| (day, counts.total()))
                .collect::<Vec<_>>(),
            [(start - Duration::days(1), 1), (start, 2), (yesterday, 2)],
        );
        let domains = reader.top_domains(Some(start_utc), today_utc, 20).await.unwrap();
        let ranking: Vec<_> = domains.iter().map(|row| (row.domain.as_str(), row.count)).collect();
        assert_eq!(ranking, [(EXAMPLE.unwrap(), 2), ("photos.example.test", 1)]);
    }

    #[tokio::test]
    async fn selected_formats_have_separate_cache_entries() {
        let automatic = video("automatic", "synthetic-id", None, EXAMPLE);
        let mut hd30 = video("hd30", "synthetic-id", None, EXAMPLE);
        hd30.media_format_id = Some(1);
        let mut hd60 = video("hd60", "synthetic-id", None, EXAMPLE);
        hd60.media_format_id = Some(2);
        let mut rows = vec![automatic, hd30, hd60];
        for row in &mut rows {
            row.audio_language = Some("en".into());
            row.crop_start_time = Some(0);
            row.crop_end_time = Some(10);
        }
        let audio = |file_id, media_format_id| DownloadedMedia {
            media_type: MediaType::Audio,
            media_format_id,
            ..video(file_id, "synthetic-id", None, EXAMPLE)
        };
        rows.extend([audio("automatic-audio", None), audio("selected-audio", Some(3))]);

        let db = Db::with_rows(rows).await;
        let reader = SeaOrmDownloadedMediaReader::new(&db.conn);
        for (media_format_id, expected) in [(None, "automatic"), (Some(1), "hd30"), (Some(2), "hd60")] {
            let cached = reader
                .get(
                    "synthetic-id",
                    EXAMPLE,
                    Some("en"),
                    MediaType::Video,
                    Some(0),
                    Some(10),
                    media_format_id,
                )
                .await
                .unwrap()
                .unwrap();
            assert_eq!(cached.file_id, expected);
            assert_eq!(cached.media_format_id, media_format_id);
        }
        for (search, domain, language, media_format_id) in [
            ("synthetic-id", EXAMPLE, Some("en"), 4),
            ("https://example.com/?list=synthetic-id&v=another-id", EXAMPLE, Some("en"), 1),
            ("synthetic-id", Some("other.example.com"), Some("en"), 1),
            ("synthetic-id", EXAMPLE, None, 1),
        ] {
            assert!(reader
                .get(search, domain, language, MediaType::Video, Some(0), Some(10), Some(media_format_id))
                .await
                .unwrap()
                .is_none());
        }

        SeaOrmDownloadedMediaRepo::new(&db.conn)
            .insert_or_replace(audio("replacement", Some(3)))
            .await
            .unwrap();
        for (media_format_id, file_id) in [(None, "automatic-audio"), (Some(3), "replacement")] {
            let cached = reader
                .get("synthetic-id", EXAMPLE, None, MediaType::Audio, None, None, media_format_id)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(cached.file_id, file_id);
        }
    }

    #[tokio::test]
    async fn source_text_is_nullable_and_replaced_with_cached_media() {
        let db = Db::new().await;
        let media_cache_migration = Migrator::migrations()
            .iter()
            .position(|migration| migration.name() == "m20261113_000000_add_media_cache")
            .unwrap();
        Migrator::up(&db.conn, Some(u32::try_from(media_cache_migration).unwrap()))
            .await
            .unwrap();
        let original = Query::insert()
            .into_table(Entity)
            .columns([
                Column::FileId,
                Column::Id,
                Column::Domain,
                Column::MediaType,
                Column::AudioLanguage,
                Column::CropStartTime,
                Column::CropEndTime,
            ])
            .values_panic([
                Expr::val("original"),
                Expr::val("synthetic-id"),
                Expr::val(EXAMPLE),
                Expr::val("video").cast_as("media_type"),
                Expr::val("en"),
                Expr::val(0),
                Expr::val(10),
            ])
            .to_owned();
        db.conn.execute(&original).await.unwrap();
        Migrator::up(&db.conn, None).await.unwrap();

        let reader = SeaOrmDownloadedMediaReader::new(&db.conn);
        let mut cached = reader
            .get("synthetic-id", EXAMPLE, Some("en"), MediaType::Video, Some(0), Some(10), None)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(cached.file_id, "original");
        assert!(cached.media_format_id.is_none());
        assert!(cached.title.is_none());
        assert!(cached.description.is_none());
        cached.file_id = "replacement".to_owned();
        let title = "Video by Synthetic <author>";
        cached.title = Some(title.to_owned());
        cached.title_is_generated = true;
        cached.description = Some(MediaDescription {
            text: "Synthetic <description> & опис".to_owned(),
            is_post_text: true,
        });
        SeaOrmDownloadedMediaRepo::new(&db.conn).insert_or_replace(cached).await.unwrap();
        let cached = reader
            .get("synthetic-id", EXAMPLE, Some("en"), MediaType::Video, Some(0), Some(10), None)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(cached.file_id, "replacement");
        assert_eq!(cached.title.as_deref(), Some(title));
        assert!(cached.display_title().is_none());
        let Some(MediaDescription { text, is_post_text: true }) = cached.description else {
            panic!("Expected native post text after replacing the cached file");
        };
        assert_eq!(text, "Synthetic <description> & опис");
    }

    #[tokio::test]
    async fn filters_generated_descriptions_and_titles_on_cache_hits() {
        let cases = [
            ("track", "Synthetic track", Some("Synthetic track")),
            ("preview", "Provided to YouTube by Synthetic…", None),
        ];
        let rows = cases
            .into_iter()
            .map(|(id, title, _)| {
                let mut cached = video(id, id, None, EXAMPLE);
                cached.title = Some(title.into());
                cached.description = Some(MediaDescription {
                    text: "Provided to YouTube by Synthetic Distributor\n\nSynthetic track\n\nAuto-generated by YouTube.".into(),
                    is_post_text: false,
                });
                cached
            })
            .collect();
        let db = Db::with_rows(rows).await;
        let reader = SeaOrmDownloadedMediaReader::new(&db.conn);
        for (id, title, display_title) in cases {
            let cached = reader
                .get(id, EXAMPLE, None, MediaType::Video, None, None, None)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(cached.title.as_deref(), Some(title));
            assert_eq!(cached.display_title(), display_title);
            assert!(cached.description.unwrap().display_text().is_none());
        }
    }

    #[tokio::test]
    async fn ip_and_unrelated_urls_match_nothing() {
        let db = Db::with_rows(vec![
            video("any", ".*", None, Some("wild.example")),
            video("some", ".+", None, Some("wild.example")),
            video("alt", "|", None, Some("wild.example")),
            video("empty-id", "", None, Some("wild.example")),
            video("empty-display", "someid", Some(""), Some("wild.example")),
            video("free-text", FREE_TEXT_ID, Some(FREE_TEXT_ID), Some(CDN_DOMAIN)),
            video("long", &long_free_text_id(), None, Some(CDN_DOMAIN)),
            video("nodomain", "abc", None, None),
            video("example", "zzzzzzzzzzz", None, EXAMPLE),
        ])
        .await;

        let urls = [
            "https://127.0.0.1/",
            "https://0.0.0.10/",
            "https://[::1]/",
            "https://x/",
            "https://example.com/",
            "https://example.com/watch?v=yyyyyyyyyyy",
            "https://wild.example/anything",
        ];
        for url in urls {
            for domain in [None, Some("127.0.0.1"), Some("wild.example"), EXAMPLE, Some(CDN_DOMAIN)] {
                assert_eq!(db.find(url, domain).await, None, "{url} {domain:?}");
            }
        }
    }

    #[tokio::test]
    async fn invalid_regex_id_neither_breaks_nor_leaks() {
        let db = Db::with_rows(vec![video("free-text", FREE_TEXT_ID, Some(FREE_TEXT_ID), Some(CDN_DOMAIN))]).await;
        let domain = Some(CDN_DOMAIN);

        assert_eq!(db.find(&format!("https://{CDN_DOMAIN}/other.mp4"), domain).await, None);
        assert_eq!(
            db.find(&format!("https://{CDN_DOMAIN}/{FREE_TEXT_ID}"), domain).await.as_deref(),
            Some("free-text")
        );
        assert_eq!(db.find(FREE_TEXT_ID, domain).await.as_deref(), Some("free-text"));
    }

    #[tokio::test]
    async fn long_free_text_id_is_matched_literally() {
        let id = long_free_text_id();
        let db = Db::with_rows(vec![video("long", &id, None, Some(CDN_DOMAIN))]).await;
        let domain = Some(CDN_DOMAIN);

        assert_eq!(db.find(&format!("https://{CDN_DOMAIN}/[Part-9] (x)"), domain).await, None);
        assert_eq!(
            db.find(&format!("https://{CDN_DOMAIN}/{id}"), domain).await.as_deref(),
            Some("long")
        );
        assert_eq!(db.find(&id, domain).await.as_deref(), Some("long"));
    }

    #[tokio::test]
    async fn metacharacters_in_ids_are_literal() {
        let db = Db::with_rows(vec![
            video("plus", "a+b", None, EXAMPLE),
            video("pipe", "x|y", None, EXAMPLE),
            video("parens", "clip (720)", None, EXAMPLE),
            video("dot", "dot.id", None, EXAMPLE),
            video("star", "a.b*", None, EXAMPLE),
            video("brace", "ab{2}", None, EXAMPLE),
            video("class", "[abc]", None, EXAMPLE),
            video("caret", "^top", None, EXAMPLE),
            video("dollar", "end$", None, EXAMPLE),
            video("escape", r"\d+", None, EXAMPLE),
            video("backslash", r"back\slash", None, EXAMPLE),
            video("question", "q?", None, EXAMPLE),
            video("cyrillic", "видео", None, EXAMPLE),
        ])
        .await;

        db.assert_cases(
            EXAMPLE,
            &[
                ("https://example.com/a+b", Some("plus")),
                ("https://example.com/ab", None),
                ("https://example.com/aab", None),
                ("https://example.com/x|y", Some("pipe")),
                ("https://example.com/x", None),
                ("https://example.com/y", None),
                ("https://example.com/clip (720)", Some("parens")),
                ("https://example.com/clip 720", None),
                ("https://example.com/dot.id", Some("dot")),
                ("https://example.com/dotXid", None),
                ("https://example.com/a.b*", Some("star")),
                ("https://example.com/a.bbb", None),
                ("https://example.com/axb", None),
                ("https://example.com/ab{2}", Some("brace")),
                ("https://example.com/abb", None),
                ("https://example.com/[abc]", Some("class")),
                ("https://example.com/a", None),
                ("https://example.com/^top", Some("caret")),
                ("https://example.com/top", None),
                ("https://example.com/end$", Some("dollar")),
                ("https://example.com/end", None),
                (r"https://example.com/\d+", Some("escape")),
                ("https://example.com/123", None),
                (r"https://example.com/back\slash", Some("backslash")),
                ("https://example.com/backslash", None),
                ("https://example.com/q?", Some("question")),
                ("https://example.com/q", None),
                ("https://example.com/видео", Some("cyrillic")),
            ],
        )
        .await;
    }

    #[tokio::test]
    async fn id_must_be_a_whole_token() {
        let db = Db::with_rows(vec![video("row", "abc", None, EXAMPLE)]).await;

        db.assert_cases(
            EXAMPLE,
            &[
                ("abc", Some("row")),
                ("https://example.com/abc", Some("row")),
                ("https://example.com/abc/", Some("row")),
                ("https://example.com/v/abc?x=1", Some("row")),
                ("https://example.com/?v=abc", Some("row")),
                ("https://example.com/?a=1&v=abc", Some("row")),
                ("https://example.com/?v=abc&a=1", Some("row")),
                ("https://example.com/v/abc#t=10", Some("row")),
                ("https://example.com/abcd", None),
                ("https://example.com/xabc", None),
                ("https://example.com/?v=abc1", None),
                ("https://example.com/?v=1abc", None),
                ("https://example.com/?vabc=1", None),
                ("https://example.com/?x=abc-1", None),
                ("https://example.com/ABC", None),
                ("ab", None),
            ],
        )
        .await;
    }

    #[tokio::test]
    async fn common_url_shapes_find_the_id() {
        let db = Db::with_rows(vec![video("yt", YT_ID, None, YT_DOMAIN)]).await;

        db.assert_cases(
            Some("www.youtube.com"),
            &[
                ("https://www.youtube.com/watch?v=abcdefghijk", Some("yt")),
                ("https://www.youtube.com/shorts/abcdefghijk", Some("yt")),
                ("https://www.youtube.com/embed/abcdefghijk?feature=share", Some("yt")),
                ("https://www.youtube.com/watch?v=abcdefghijk&list=PL123&index=2", Some("yt")),
                ("https://www.youtube.com/watch?list=PL123&v=abcdefghijk", Some("yt")),
                ("https://www.youtube.com/watch?v=abcdefghijk#t=30", Some("yt")),
                ("https://www.youtube.com/watch?v=ABCDEFGHIJK", None),
                ("https://www.youtube.com/watch?v=abcdefghijkl", None),
                ("https://www.youtube.com/channel/UCabcdefghijk", None),
            ],
        )
        .await;
    }

    #[tokio::test]
    async fn display_id_is_searched_too() {
        let scoped_id = format!("{}abc", Media::SCOPED_CACHE_ID_PREFIX);
        let db = Db::with_rows(vec![
            video("num", "9876543", Some("my-video-slug"), EXAMPLE),
            video("nullslug", "1122334455", None, EXAMPLE),
            video("scoped", &scoped_id, Some("scoped-slug"), EXAMPLE),
        ])
        .await;

        db.assert_cases(
            EXAMPLE,
            &[
                ("https://example.com/video/my-video-slug", Some("num")),
                ("https://example.com/v/9876543", Some("num")),
                ("my-video-slug", Some("num")),
                ("https://example.com/video/my-video", None),
                ("https://example.com/video/my-video-slug-2", None),
                ("https://example.com/p/1122334455", Some("nullslug")),
                ("https://example.com/p/112233445", None),
                ("https://example.com/video/scoped-slug", None),
                ("scoped-slug", None),
                (&scoped_id, Some("scoped")),
            ],
        )
        .await;
    }

    #[tokio::test]
    async fn exact_id_search_respects_media_type() {
        let mut audio = video("audio", YT_ID, None, YT_DOMAIN);
        audio.media_type = MediaType::Audio;
        let db = Db::with_rows(vec![video("yt", YT_ID, Some("display-slug"), YT_DOMAIN), audio]).await;

        assert_eq!(db.find(YT_ID, YT_DOMAIN).await.as_deref(), Some("yt"));
        assert_eq!(db.find("display-slug", YT_DOMAIN).await.as_deref(), Some("yt"));
        assert_eq!(db.find("abcdefghij", YT_DOMAIN).await, None);
        assert_eq!(
            db.find_with(YT_ID, YT_DOMAIN, MediaType::Audio, None, None, None).await.as_deref(),
            Some("audio")
        );
        assert_eq!(db.find_with(YT_ID, YT_DOMAIN, MediaType::Photo, None, None, None).await, None);
    }

    #[tokio::test]
    async fn domain_must_equal_or_be_a_parent_of_the_host() {
        let db = Db::with_rows(vec![
            video("yt", YT_ID, None, YT_DOMAIN),
            video("nodomain", YT_ID, None, None),
            video("legacy", "legacyid123", None, Some("www.legacy.example")),
        ])
        .await;
        let url = "https://host/watch?v=abcdefghijk";

        for host in [
            "youtube.com",
            "www.youtube.com",
            "m.youtube.com",
            "a.b.youtube.com",
            "YouTube.com",
            "WWW.YOUTUBE.COM",
        ] {
            assert_eq!(db.find(url, Some(host)).await.as_deref(), Some("yt"), "{host}");
        }
        for host in [
            "notyoutube.com",
            "youtubeXcom",
            "youtube.com.evil",
            "youtube.co",
            "youtu.be",
            "127.0.0.1",
        ] {
            assert_eq!(db.find(url, Some(host)).await, None, "{host}");
        }
        assert_eq!(db.find(url, None).await.as_deref(), Some("nodomain"));

        let legacy_url = "https://host/v/legacyid123";
        assert_eq!(db.find(legacy_url, Some("www.legacy.example")).await.as_deref(), Some("legacy"));
        assert_eq!(db.find(legacy_url, Some("legacy.example")).await, None);
        assert_eq!(db.find(legacy_url, None).await, None);
    }

    #[tokio::test]
    async fn language_and_sections_narrow_the_match() {
        let mut cropped = video("cropped", "aaaaaaaaaaa", None, YT_DOMAIN);
        cropped.crop_start_time = Some(1);
        cropped.crop_end_time = Some(2);
        let mut ru = video("ru", "bbbbbbbbbbb", None, YT_DOMAIN);
        ru.audio_language = Some("ru".to_owned());
        let db = Db::with_rows(vec![video("plain", "aaaaaaaaaaa", None, YT_DOMAIN), cropped, ru]).await;
        let url_a = "https://youtube.com/watch?v=aaaaaaaaaaa";
        let url_b = "https://youtube.com/watch?v=bbbbbbbbbbb";
        let find = |url, lang, start, end| db.find_with(url, YT_DOMAIN, MediaType::Video, lang, start, end);

        assert_eq!(find(url_a, None, None, None).await.as_deref(), Some("plain"));
        assert_eq!(find(url_a, None, Some(1), Some(2)).await.as_deref(), Some("cropped"));
        assert_eq!(find(url_a, None, Some(1), None).await, None);
        assert_eq!(find(url_a, None, Some(2), Some(3)).await, None);
        assert_eq!(find(url_a, Some("ru"), None, None).await, None);
        assert_eq!(find(url_b, None, None, None).await.as_deref(), Some("ru"));
        assert_eq!(find(url_b, Some("ru"), None, None).await.as_deref(), Some("ru"));
        assert_eq!(find(url_b, Some("en"), None, None).await, None);
        assert_eq!(find(url_b, Some("ru"), Some(1), Some(2)).await, None);
    }
}
