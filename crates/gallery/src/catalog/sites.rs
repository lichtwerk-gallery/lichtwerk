use super::{
    Album, Cursor, Filter, Page, PageError, Sort, Target, Term, add_common_filters,
    albums::album_sort_keys, name_sort_key, page_cursor, pattern, push_album_cards,
};
use crate::State;
use serde::Serialize;
use sqlx::{FromRow, Postgres, QueryBuilder};

#[derive(Serialize, FromRow)]
pub struct SiteEntry {
    #[serde(flatten)]
    #[sqlx(flatten)]
    tag: Term,
    album_count: i64,
}

#[derive(FromRow)]
struct SiteRow {
    #[sqlx(flatten)]
    entry: SiteEntry,
    page_name: String,
}

#[derive(FromRow)]
struct SiteAlbumRow {
    #[sqlx(flatten)]
    album: Album,
    page_key_text: String,
    page_key_int: i64,
}

#[derive(Debug, PartialEq, Eq)]
enum SitePosition {
    Name { name: String, id: i64 },
    Date { id: i64 },
}

#[derive(Debug, PartialEq, Eq)]
enum SiteAlbumPosition {
    Default { id: i64 },
    Name { key: String, id: i64 },
    Date { key: i64, id: i64 },
}

fn site_position(
    requested: Option<Sort>,
    cursor: Option<&Cursor>,
) -> Result<Option<SitePosition>, PageError> {
    let Some(cursor) = cursor else {
        return Ok(None);
    };
    match (requested, cursor) {
        (
            sort @ (None | Some(Sort::NameAsc | Sort::NameDesc)),
            Cursor::SiteName {
                sort: cursor_sort,
                key,
                id,
            },
        ) if *cursor_sort == sort => Ok(Some(SitePosition::Name {
            name: key.clone(),
            id: *id,
        })),
        (
            Some(sort @ (Sort::DateAsc | Sort::DateDesc)),
            Cursor::SiteDate {
                sort: cursor_sort,
                id,
            },
        ) if *cursor_sort == sort => Ok(Some(SitePosition::Date { id: *id })),
        _ => Err(PageError::InvalidCursor),
    }
}

fn site_album_position(
    site_id: i64,
    sort: Option<Sort>,
    cursor: Option<&Cursor>,
) -> Result<Option<SiteAlbumPosition>, PageError> {
    let Some(cursor) = cursor else {
        return Ok(None);
    };
    match (sort, cursor) {
        (None, Cursor::SiteAlbumsDefault { site, id }) if *site == site_id => {
            Ok(Some(SiteAlbumPosition::Default { id: *id }))
        }
        (
            Some(sort),
            Cursor::SiteAlbumsName {
                site,
                sort: cursor_sort,
                key,
                id,
            },
        ) if *site == site_id && sort.by_name() && *cursor_sort == sort => {
            Ok(Some(SiteAlbumPosition::Name {
                key: key.clone(),
                id: *id,
            }))
        }
        (
            Some(sort),
            Cursor::SiteAlbumsDate {
                site,
                sort: cursor_sort,
                key,
                id,
            },
        ) if *site == site_id && !sort.by_name() && *cursor_sort == sort => {
            Ok(Some(SiteAlbumPosition::Date { key: *key, id: *id }))
        }
        _ => Err(PageError::InvalidCursor),
    }
}

fn push_site_cursor(
    builder: &mut QueryBuilder<'_, Postgres>,
    sort: Sort,
    name_key: &str,
    position: &SitePosition,
) {
    match position {
        SitePosition::Name { name, id } => {
            builder
                .push(" AND (")
                .push(name_key)
                .push(",id) ")
                .push(sort.after())
                .push(" (")
                .push_bind(name.clone())
                .push(",")
                .push_bind(*id)
                .push(")");
        }
        SitePosition::Date { id } => {
            builder
                .push(" AND id ")
                .push(sort.after())
                .push(" ")
                .push_bind(*id);
        }
    }
}

fn next_site_cursor(requested: Option<Sort>, sort: Sort, row: &SiteRow) -> Cursor {
    let id = row.entry.tag.id;
    if sort.by_name() {
        Cursor::SiteName {
            sort: requested,
            key: row.page_name.clone(),
            id,
        }
    } else {
        Cursor::SiteDate { sort, id }
    }
}

fn push_site_album_cursor(
    builder: &mut QueryBuilder<'_, Postgres>,
    sort: Option<Sort>,
    card_key: &'static str,
    position: Option<&SiteAlbumPosition>,
) {
    match (sort, position) {
        (Some(sort), Some(SiteAlbumPosition::Name { key, id })) => {
            builder
                .push(" AND (")
                .push(card_key)
                .push(",a.id) ")
                .push(sort.after())
                .push(" (")
                .push_bind(key.clone())
                .push(",")
                .push_bind(*id)
                .push(")");
        }
        (Some(sort), Some(SiteAlbumPosition::Date { key, id })) => {
            builder
                .push(" AND (")
                .push(card_key)
                .push(",a.id) ")
                .push(sort.after())
                .push(" (")
                .push_bind(*key)
                .push(",")
                .push_bind(*id)
                .push(")");
        }
        (None, Some(SiteAlbumPosition::Default { id })) => {
            builder.push(" AND a.id<").push_bind(*id);
        }
        _ => {}
    }
}

fn next_site_album_cursor(site_id: i64, sort: Option<Sort>, row: &SiteAlbumRow) -> Cursor {
    let id = row.album.id();
    match sort {
        Some(sort) if sort.by_name() => Cursor::SiteAlbumsName {
            site: site_id,
            sort,
            key: row.page_key_text.clone(),
            id,
        },
        Some(sort) => Cursor::SiteAlbumsDate {
            site: site_id,
            sort,
            key: row.page_key_int,
            id,
        },
        None => Cursor::SiteAlbumsDefault { site: site_id, id },
    }
}

pub async fn sites(state: &State, filter: Filter) -> Result<Page<SiteEntry>, PageError> {
    let limit = i64::from(filter.limit.unwrap_or(72).clamp(1, 100));
    let requested = filter.sort;
    let sort = requested.unwrap_or(Sort::NameAsc);
    let name_key = name_sort_key(requested.is_some());
    let cursor = page_cursor(&filter)?;
    let position = site_position(requested, cursor.as_ref())?;
    let mut builder = QueryBuilder::new(
        "WITH page AS (
           SELECT id,name,namespace,COALESCE(description,lua_description) AS description,
                  source_path,manual_order,album_count",
    );
    if sort.by_name() {
        builder.push(",").push(name_key).push(" AS sort_key");
    }
    builder.push(" FROM tags WHERE namespace='site'");
    if let Some(query) = filter.q.as_deref().filter(|query| !query.trim().is_empty()) {
        let needle = pattern(query);
        builder
            .push(" AND (name ILIKE ")
            .push_bind(needle.clone())
            .push(" OR 'site::'||name ILIKE ")
            .push_bind(needle)
            .push(")");
    }
    if let Some(position) = &position {
        push_site_cursor(&mut builder, sort, name_key, position);
    }
    if sort.by_name() {
        sort.order(&mut builder, &[name_key, "id"]);
    } else {
        sort.order(&mut builder, &["id"]);
    }
    builder.push(" LIMIT ").push_bind(limit + 1).push(
        ") SELECT p.id,p.name,p.namespace,p.description,p.source_path,p.manual_order,
                    p.album_count::bigint AS album_count",
    );
    if sort.by_name() {
        builder.push(",p.sort_key AS page_name");
    } else {
        builder.push(",''::text AS page_name");
    }
    builder.push(" FROM page p");
    if sort.by_name() {
        sort.order(&mut builder, &["p.sort_key", "p.id"]);
    } else {
        sort.order(&mut builder, &["p.id"]);
    }
    let mut rows: Vec<SiteRow> =
        crate::performance::fetch_all(&state.db, builder.build_query_as()).await?;
    let next = if rows.len() > limit as usize {
        rows.pop();
        rows.last()
            .map(|row| next_site_cursor(requested, sort, row))
    } else {
        None
    };
    let items = rows.into_iter().map(|row| row.entry).collect();
    Ok(Page { items, next })
}

pub async fn site(state: &State, id: i64) -> sqlx::Result<SiteEntry> {
    let mut builder = QueryBuilder::new(
        "WITH page AS (
           SELECT id,name,namespace,COALESCE(description,lua_description) AS description,
                  source_path,manual_order,album_count
           FROM tags WHERE id=",
    );
    builder.push_bind(id).push(" AND namespace='site'").push(
        ") SELECT p.id,p.name,p.namespace,p.description,p.source_path,p.manual_order,
                    p.album_count::bigint AS album_count
             FROM page p",
    );
    builder
        .build_query_as()
        .fetch_optional(&state.db)
        .await?
        .ok_or(sqlx::Error::RowNotFound)
}

pub async fn site_albums(
    state: &State,
    site_id: i64,
    filter: Filter,
) -> Result<Page<Album>, PageError> {
    let limit = i64::from(filter.limit.unwrap_or(72).clamp(1, 100));
    let cursor = page_cursor(&filter)?;
    let exists: Option<i64> =
        sqlx::query_scalar("SELECT id FROM tags WHERE id=$1 AND namespace='site'")
            .bind(site_id)
            .fetch_optional(&state.db)
            .await?;
    if exists.is_none() {
        return Err(sqlx::Error::RowNotFound.into());
    }
    let sort = filter.sort;
    let keys = album_sort_keys(sort);
    let position = site_album_position(site_id, sort, cursor.as_ref())?;
    let mut builder = QueryBuilder::new("WITH ");
    push_album_cards(&mut builder, filter.person, Some(site_id), false);
    builder.push(
        r#"
            SELECT a.id,a.name,p.name AS person_name,a.source_path,
                   COALESCE(a.description,a.lua_description) AS description,c.site_id,
                   s.name AS site_name,a.image_count AS media_count,NULL::jsonb AS video"#,
    );
    match sort {
        Some(sort) if sort.by_name() => builder
            .push(",")
            .push(keys.card)
            .push("::text AS page_key_text,0::bigint AS page_key_int"),
        Some(_) => builder
            .push(",")
            .push(keys.card)
            .push("::bigint AS page_key_int,''::text AS page_key_text"),
        None => builder.push(",0::bigint AS page_key_int,''::text AS page_key_text"),
    };
    builder.push(
        r#"
            FROM cards c
            JOIN tags a ON a.id=c.album_id AND a.namespace='album'
            LEFT JOIN tags p ON p.id=a.source_person_id
            JOIN tags s ON s.id=c.site_id WHERE true"#,
    );
    if let Some(sort) = sort
        && !sort.by_name()
    {
        builder.push(" AND ").push(keys.card).push(" IS NOT NULL");
    }
    add_common_filters(&mut builder, &filter, Target::Album);
    push_site_album_cursor(&mut builder, sort, keys.card, position.as_ref());
    if let Some(sort) = sort {
        sort.order(&mut builder, &[keys.card, "a.id"]);
    } else {
        builder.push(" ORDER BY a.id DESC");
    }
    builder.push(" LIMIT ").push_bind(limit + 1);
    let mut rows: Vec<SiteAlbumRow> =
        crate::performance::fetch_all(&state.db, builder.build_query_as()).await?;
    let next = if rows.len() > limit as usize {
        rows.pop();
        rows.last()
            .map(|row| next_site_album_cursor(site_id, sort, row))
    } else {
        None
    };
    let items = rows.into_iter().map(|row| row.album).collect();
    Ok(Page { items, next })
}

#[cfg(test)]
mod tests {
    use super::{SiteAlbumPosition, SitePosition, site_album_position, site_position};
    use crate::catalog::{Cursor, PageError, Sort};

    #[test]
    fn site_cursor_matches_requested_name_or_date_sort() {
        let name = Cursor::SiteName {
            sort: Some(Sort::NameAsc),
            key: "alpha site".into(),
            id: 4,
        };
        assert_eq!(
            site_position(Some(Sort::NameAsc), Some(&name)).expect("matching name cursor"),
            Some(SitePosition::Name {
                name: "alpha site".into(),
                id: 4,
            })
        );
        assert!(matches!(
            site_position(Some(Sort::NameDesc), Some(&name)),
            Err(PageError::InvalidCursor)
        ));
        assert!(matches!(
            site_position(None, Some(&name)),
            Err(PageError::InvalidCursor)
        ));
        let default = Cursor::SiteName {
            sort: None,
            key: "Alpha Site".into(),
            id: 4,
        };
        assert_eq!(
            site_position(None, Some(&default)).expect("matching default cursor"),
            Some(SitePosition::Name {
                name: "Alpha Site".into(),
                id: 4,
            })
        );
        let date = Cursor::SiteDate {
            sort: Sort::DateDesc,
            id: 4,
        };
        assert_eq!(
            site_position(Some(Sort::DateDesc), Some(&date)).expect("matching date cursor"),
            Some(SitePosition::Date { id: 4 })
        );
        assert!(matches!(
            site_position(Some(Sort::DateAsc), Some(&date)),
            Err(PageError::InvalidCursor)
        ));
        assert!(matches!(
            site_position(Some(Sort::DateDesc), Some(&name)),
            Err(PageError::InvalidCursor)
        ));
    }

    #[test]
    fn site_album_cursor_matches_the_three_order_families() {
        let default = Cursor::SiteAlbumsDefault { site: 5, id: 9 };
        assert_eq!(
            site_album_position(5, None, Some(&default)).expect("matching default cursor"),
            Some(SiteAlbumPosition::Default { id: 9 })
        );
        assert!(matches!(
            site_album_position(5, Some(Sort::NameAsc), Some(&default)),
            Err(PageError::InvalidCursor)
        ));
        assert!(matches!(
            site_album_position(6, None, Some(&default)),
            Err(PageError::InvalidCursor)
        ));
        let name = Cursor::SiteAlbumsName {
            site: 5,
            sort: Sort::NameDesc,
            key: "trip".into(),
            id: 9,
        };
        assert_eq!(
            site_album_position(5, Some(Sort::NameDesc), Some(&name))
                .expect("matching name cursor"),
            Some(SiteAlbumPosition::Name {
                key: "trip".into(),
                id: 9,
            })
        );
        assert!(matches!(
            site_album_position(6, Some(Sort::NameDesc), Some(&name)),
            Err(PageError::InvalidCursor)
        ));
        let date = Cursor::SiteAlbumsDate {
            site: 5,
            sort: Sort::DateAsc,
            key: 2_000,
            id: 9,
        };
        assert_eq!(
            site_album_position(5, Some(Sort::DateAsc), Some(&date)).expect("matching date cursor"),
            Some(SiteAlbumPosition::Date { key: 2_000, id: 9 })
        );
        assert!(matches!(
            site_album_position(5, Some(Sort::DateAsc), Some(&name)),
            Err(PageError::InvalidCursor)
        ));
        assert!(matches!(
            site_album_position(
                5,
                None,
                Some(&Cursor::AlbumsDefault {
                    is_video: false,
                    id: 9,
                    site_key: 0
                })
            ),
            Err(PageError::InvalidCursor)
        ));
    }
}
