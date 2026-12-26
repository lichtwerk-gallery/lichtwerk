use super::{
    ALBUM_MODIFIED_KEY, Asset, Cursor, Filter, Page, PageError, Sort, Target, Term,
    add_common_filters, add_filters, get_tag, page_cursor, push_album_cards,
};
use crate::State;
use serde::Serialize;
use sqlx::{FromRow, Postgres, QueryBuilder, types::Json};

#[derive(Serialize, FromRow)]
pub struct Album {
    id: i64,
    name: String,
    person_name: Option<String>,
    source_path: Option<String>,
    description: Option<String>,
    site_id: Option<i64>,
    site_name: Option<String>,
    media_count: i64,
    video: Option<Json<Asset>>,
}

impl Album {
    pub(super) fn id(&self) -> i64 {
        self.id
    }
}

#[derive(FromRow)]
struct AlbumRow {
    #[sqlx(flatten)]
    album: Album,
    page_key_text: String,
    page_key_int: i64,
}

#[derive(Serialize, FromRow)]
pub struct AlbumDetail {
    #[serde(flatten)]
    #[sqlx(flatten)]
    tag: Term,
    media_count: i64,
    site_id: Option<i64>,
    site_name: Option<String>,
}

pub async fn album_detail(state: &State, id: i64) -> sqlx::Result<AlbumDetail> {
    sqlx::query_as(
        "SELECT a.id,a.name,a.namespace,COALESCE(a.description,a.lua_description) AS description,
                a.source_path,a.manual_order,a.image_count AS media_count,
                a.site_id,s.name AS site_name
         FROM tags a LEFT JOIN tags s ON s.id=a.site_id
         WHERE a.id=$1 AND a.namespace='album'",
    )
    .bind(id)
    .fetch_one(&state.db)
    .await
}

/// Sort key expressions for the two arms of the album page. Both resolve
/// against the row alias `a`, which is the album tag in the card arm and the
/// media row in the video arm.
pub(super) struct SortKeys {
    pub(super) card: &'static str,
    pub(super) video: &'static str,
}

pub(super) fn album_sort_keys(sort: Option<Sort>) -> SortKeys {
    match sort {
        Some(sort) if sort.by_name() => SortKeys {
            card: "lower(a.name)",
            video: "lower(a.name)",
        },
        Some(_) => SortKeys {
            card: ALBUM_MODIFIED_KEY,
            video: "a.modified_ns",
        },
        None => SortKeys {
            card: "NULL::bigint",
            video: "NULL::bigint",
        },
    }
}

#[derive(Debug, PartialEq, Eq)]
enum AlbumKey {
    Text(String),
    Int(i64),
}

#[derive(Debug, PartialEq, Eq)]
enum AlbumPosition {
    Default {
        is_video: bool,
        id: i64,
        site_key: i64,
    },
    Sorted {
        key: AlbumKey,
        is_video: bool,
        id: i64,
        site_key: i64,
    },
}

fn album_position(
    sort: Option<Sort>,
    cursor: Option<&Cursor>,
) -> Result<Option<AlbumPosition>, PageError> {
    let Some(cursor) = cursor else {
        return Ok(None);
    };
    match (sort, cursor) {
        (
            None,
            Cursor::AlbumsDefault {
                is_video,
                id,
                site_key,
            },
        ) => Ok(Some(AlbumPosition::Default {
            is_video: *is_video,
            id: *id,
            site_key: *site_key,
        })),
        (
            Some(sort),
            Cursor::AlbumsName {
                sort: cursor_sort,
                key,
                is_video,
                id,
                site_key,
            },
        ) if sort.by_name() && *cursor_sort == sort => Ok(Some(AlbumPosition::Sorted {
            key: AlbumKey::Text(key.clone()),
            is_video: *is_video,
            id: *id,
            site_key: *site_key,
        })),
        (
            Some(sort),
            Cursor::AlbumsDate {
                sort: cursor_sort,
                key,
                is_video,
                id,
                site_key,
            },
        ) if !sort.by_name() && *cursor_sort == sort => Ok(Some(AlbumPosition::Sorted {
            key: AlbumKey::Int(*key),
            is_video: *is_video,
            id: *id,
            site_key: *site_key,
        })),
        _ => Err(PageError::InvalidCursor),
    }
}

#[derive(Clone, Copy)]
enum AlbumArm {
    Card,
    Video,
}

fn push_default_album_cursor(
    builder: &mut QueryBuilder<'_, Postgres>,
    arm: AlbumArm,
    is_video: bool,
    id: i64,
    site_key: i64,
) {
    match (arm, is_video) {
        (AlbumArm::Card, false) => {
            builder
                .push(" AND (c.album_id<")
                .push_bind(id)
                .push(" OR (c.album_id=")
                .push_bind(id)
                .push(" AND COALESCE(c.site_id,0)::bigint>")
                .push_bind(site_key)
                .push("))");
        }
        (AlbumArm::Card, true) => {
            builder.push(" AND false");
        }
        (AlbumArm::Video, true) => {
            builder.push(" AND a.id<").push_bind(id);
        }
        (AlbumArm::Video, false) => {}
    }
}

fn push_album_arm_cursor(
    builder: &mut QueryBuilder<'_, Postgres>,
    arm: AlbumArm,
    sort: Option<Sort>,
    keys: &SortKeys,
    position: Option<&AlbumPosition>,
) {
    let Some(position) = position else {
        return;
    };
    match (arm, sort, position) {
        (
            arm,
            None,
            AlbumPosition::Default {
                is_video,
                id,
                site_key,
            },
        ) => {
            push_default_album_cursor(builder, arm, *is_video, *id, *site_key);
        }
        (
            arm,
            Some(sort),
            AlbumPosition::Sorted {
                key,
                is_video,
                id,
                site_key,
            },
        ) => {
            let (key_sql, is_video_sql, id_sql, site_sql) = match arm {
                AlbumArm::Card => (
                    keys.card,
                    "false",
                    "c.album_id",
                    "COALESCE(c.site_id,0)::bigint",
                ),
                AlbumArm::Video => (keys.video, "true", "a.id", "0::bigint"),
            };
            builder
                .push(" AND (")
                .push(key_sql)
                .push(",")
                .push(is_video_sql)
                .push(",")
                .push(id_sql)
                .push(",")
                .push(site_sql)
                .push(") ")
                .push(sort.after())
                .push(" (");
            match key {
                AlbumKey::Text(text) => {
                    builder.push_bind(text.clone());
                }
                AlbumKey::Int(value) => {
                    builder.push_bind(*value);
                }
            }
            builder
                .push(",")
                .push_bind(*is_video)
                .push(",")
                .push_bind(*id)
                .push(",")
                .push_bind(*site_key)
                .push(")");
        }
        _ => {}
    }
}

fn push_album_page_keys(builder: &mut QueryBuilder<'_, Postgres>, sort: Option<Sort>) {
    match sort {
        Some(sort) if sort.by_name() => {
            builder.push(",c.sort_key::text AS page_key_text,0::bigint AS page_key_int");
        }
        Some(_) => {
            builder.push(",c.sort_key::bigint AS page_key_int,''::text AS page_key_text");
        }
        None => {
            builder.push(",0::bigint AS page_key_int,''::text AS page_key_text");
        }
    }
}

fn next_album_cursor(sort: Option<Sort>, row: &AlbumRow) -> Cursor {
    let is_video = row.album.video.is_some();
    let id = row.album.id;
    let site_key = row.album.site_id.unwrap_or(0);
    match sort {
        Some(sort) if sort.by_name() => Cursor::AlbumsName {
            sort,
            key: row.page_key_text.clone(),
            is_video,
            id,
            site_key,
        },
        Some(sort) => Cursor::AlbumsDate {
            sort,
            key: row.page_key_int,
            is_video,
            id,
            site_key,
        },
        None => Cursor::AlbumsDefault {
            is_video,
            id,
            site_key,
        },
    }
}

pub async fn albums(state: &State, filter: Filter) -> Result<Page<Album>, PageError> {
    let limit = i64::from(filter.limit.unwrap_or(72).clamp(1, 100));
    let cursor = page_cursor(&filter)?;
    let sort = filter.sort;
    let keys = album_sort_keys(sort);
    let position = album_position(sort, cursor.as_ref())?;
    let mut builder = QueryBuilder::new("WITH ");
    push_album_cards(&mut builder, filter.person, None, true);
    builder.push(
        r#"
            SELECT c.site_id,c.id,c.name,c.person_name,c.source_path,c.description,c.video,
                   c.site_name,CASE WHEN c.is_video THEN 1 ELSE c.image_count END AS media_count"#,
    );
    push_album_page_keys(&mut builder, sort);
    builder
        .push(
            r#"
            FROM (SELECT c.site_id,c.album_id AS id,false AS is_video,a.name,
                         p.name AS person_name,a.source_path,
                         COALESCE(a.description,a.lua_description) AS description,NULL::jsonb AS video,"#,
        )
        .push(keys.card)
        .push(
            r#" AS sort_key,COALESCE(c.site_id,0)::bigint AS site_key,s.name AS site_name,
                   a.image_count AS image_count
            FROM cards c
            JOIN tags a ON a.id=c.album_id AND a.namespace='album'
            LEFT JOIN tags p ON p.id=a.source_person_id
            LEFT JOIN tags s ON s.id=c.site_id WHERE true"#,
        );
    if let Some(sort) = sort
        && !sort.by_name()
    {
        builder.push(" AND ").push(keys.card).push(" IS NOT NULL");
    }
    add_common_filters(&mut builder, &filter, Target::Album);
    push_album_arm_cursor(&mut builder, AlbumArm::Card, sort, &keys, position.as_ref());
    builder
        .push(
            r#"
            UNION ALL SELECT NULL::bigint AS site_id,a.id,true AS is_video,a.name,
                   NULL::text AS person_name,NULL::text AS source_path,NULL::text AS description,
                   jsonb_build_object('id',a.id,'name',a.name,'kind',a.kind,'version',a.version,
                                      'person_id',a.person_id,'album_id',a.album_id) AS video,"#,
        )
        .push(keys.video)
        .push(
            r#" AS sort_key,0::bigint AS site_key,NULL::text AS site_name,1::bigint AS image_count
            FROM media a WHERE a.available AND a.kind='video'"#,
        );
    add_filters(&mut builder, &filter, Target::Asset);
    push_album_arm_cursor(
        &mut builder,
        AlbumArm::Video,
        sort,
        &keys,
        position.as_ref(),
    );
    builder.push(") c ");
    if let Some(sort) = sort {
        sort.order(
            &mut builder,
            &["c.sort_key", "c.is_video", "c.id", "c.site_key"],
        );
    } else {
        builder.push(" ORDER BY c.is_video,c.id DESC,c.site_key ASC");
    }
    builder.push(" LIMIT ").push_bind(limit + 1);
    let mut rows: Vec<AlbumRow> =
        crate::performance::fetch_all(&state.db, builder.build_query_as()).await?;
    let next = if rows.len() > limit as usize {
        rows.pop();
        rows.last().map(|row| next_album_cursor(sort, row))
    } else {
        None
    };
    let items = rows.into_iter().map(|row| row.album).collect();
    Ok(Page { items, next })
}

#[derive(Serialize)]
pub struct AlbumTagGroup {
    namespace: String,
    tags: Vec<Term>,
}

/// Tags assigned to the photos of an album, grouped by namespace. Album tags
/// themselves are memberships rather than labels and stay out of the list.
pub async fn album_tags(state: &State, id: i64) -> sqlx::Result<Vec<AlbumTagGroup>> {
    if get_tag(state, id).await?.namespace != "album" {
        return Err(sqlx::Error::RowNotFound);
    }
    let tags: Vec<Term> = sqlx::query_as(
        "SELECT t.id,t.name,t.namespace,COALESCE(t.description,t.lua_description) AS description,
                t.source_path,t.manual_order
         FROM media_tags album
         JOIN media m ON m.id=album.media_id AND m.available AND m.kind='image'
         JOIN media_tag_assignments r ON r.media_id=m.id
         JOIN tags t ON t.id=r.tag_id
         WHERE album.tag_id=$1 AND t.namespace<>'album'
         GROUP BY t.id
         ORDER BY t.namespace,t.name,t.id",
    )
    .bind(id)
    .fetch_all(&state.db)
    .await?;
    let mut groups: Vec<AlbumTagGroup> = Vec::new();
    for tag in tags {
        match groups
            .iter_mut()
            .find(|group| group.namespace == tag.namespace)
        {
            Some(group) => group.tags.push(tag),
            None => groups.push(AlbumTagGroup {
                namespace: tag.namespace.clone(),
                tags: vec![tag],
            }),
        }
    }
    groups.sort_by_key(|group| match group.namespace.as_str() {
        "person" => (0, String::new()),
        "" => (1, String::new()),
        namespace => (2, namespace.to_owned()),
    });
    Ok(groups)
}

#[cfg(test)]
mod tests {
    use super::{AlbumKey, AlbumPosition, album_position};
    use crate::catalog::{Cursor, PageError, Sort};

    #[test]
    fn default_cursor_keeps_the_card_or_video_identity() {
        let cursor = Cursor::AlbumsDefault {
            is_video: false,
            id: 5,
            site_key: 12,
        };
        assert_eq!(
            album_position(None, Some(&cursor)).expect("matching default cursor"),
            Some(AlbumPosition::Default {
                is_video: false,
                id: 5,
                site_key: 12,
            })
        );
        assert!(matches!(
            album_position(Some(Sort::NameAsc), Some(&cursor)),
            Err(PageError::InvalidCursor)
        ));
    }

    #[test]
    fn sorted_cursors_must_match_sort_kind_and_direction() {
        let name = Cursor::AlbumsName {
            sort: Sort::NameAsc,
            key: "trip".into(),
            is_video: false,
            id: 5,
            site_key: 0,
        };
        assert_eq!(
            album_position(Some(Sort::NameAsc), Some(&name)).expect("matching name cursor"),
            Some(AlbumPosition::Sorted {
                key: AlbumKey::Text("trip".into()),
                is_video: false,
                id: 5,
                site_key: 0,
            })
        );
        assert!(matches!(
            album_position(Some(Sort::NameDesc), Some(&name)),
            Err(PageError::InvalidCursor)
        ));
        assert!(matches!(
            album_position(Some(Sort::DateAsc), Some(&name)),
            Err(PageError::InvalidCursor)
        ));
        let date = Cursor::AlbumsDate {
            sort: Sort::DateDesc,
            key: 300,
            is_video: true,
            id: 8,
            site_key: 0,
        };
        assert_eq!(
            album_position(Some(Sort::DateDesc), Some(&date)).expect("matching date cursor"),
            Some(AlbumPosition::Sorted {
                key: AlbumKey::Int(300),
                is_video: true,
                id: 8,
                site_key: 0,
            })
        );
        assert!(matches!(
            album_position(None, Some(&date)),
            Err(PageError::InvalidCursor)
        ));
        assert!(matches!(
            album_position(
                Some(Sort::DateDesc),
                Some(&Cursor::SiteAlbumsDate {
                    site: 5,
                    sort: Sort::DateDesc,
                    key: 300,
                    id: 8,
                })
            ),
            Err(PageError::InvalidCursor)
        ));
    }
}
