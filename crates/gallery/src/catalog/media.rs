use super::{
    Cursor, Filter, KeyBytes, KindFilter, Page, PageError, Sort, Target, Term, add_filters,
    get_tag, page_cursor,
};
use crate::{State, media::MediaKind};
use serde::{Deserialize, Serialize};
use sqlx::{FromRow, Postgres, QueryBuilder};

#[derive(Serialize, Deserialize, FromRow)]
pub struct Asset {
    id: i64,
    name: String,
    kind: MediaKind,
    version: i64,
    person_id: Option<i64>,
    album_id: Option<i64>,
}

#[derive(FromRow)]
struct MediaRow {
    #[sqlx(flatten)]
    asset: Asset,
    page_int: i64,
    page_position: i64,
    page_path: String,
    page_bytes: Vec<u8>,
}

/// Ordering applied by the media list: an explicit sort, one of the anchored
/// orderings, or the default newest-id-first order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MediaOrder {
    Sorted(Sort),
    Manual { tag_id: i64 },
    Album { tag_id: i64 },
    Default,
}

impl MediaOrder {
    fn from_filter(sort: Option<Sort>, anchor: Option<&Term>) -> Self {
        match (sort, anchor) {
            (Some(sort), _) => Self::Sorted(sort),
            (None, Some(tag)) if tag.manual_order => Self::Manual { tag_id: tag.id },
            (None, Some(tag)) if tag.namespace == "album" => Self::Album { tag_id: tag.id },
            (None, _) => Self::Default,
        }
    }
}

/// Validated keyset position extracted from a cursor for the active ordering.
#[derive(Debug, PartialEq, Eq)]
enum MediaPosition {
    Default {
        id: i64,
    },
    Name {
        key: KeyBytes,
        id: i64,
    },
    Date {
        key: i64,
        id: i64,
    },
    Album {
        key: KeyBytes,
        path: String,
        id: i64,
    },
    Manual {
        position: i64,
        key: KeyBytes,
        path: String,
        id: i64,
    },
}

fn media_position(
    order: MediaOrder,
    cursor: Option<&Cursor>,
) -> Result<Option<MediaPosition>, PageError> {
    let Some(cursor) = cursor else {
        return Ok(None);
    };
    match (order, cursor) {
        (MediaOrder::Default, Cursor::MediaDefault { id }) => {
            Ok(Some(MediaPosition::Default { id: *id }))
        }
        (
            MediaOrder::Sorted(sort),
            Cursor::MediaName {
                sort: cursor_sort,
                key,
                id,
            },
        ) if sort.by_name() && *cursor_sort == sort => Ok(Some(MediaPosition::Name {
            key: key.clone(),
            id: *id,
        })),
        (
            MediaOrder::Sorted(sort),
            Cursor::MediaDate {
                sort: cursor_sort,
                key,
                id,
            },
        ) if !sort.by_name() && *cursor_sort == sort => {
            Ok(Some(MediaPosition::Date { key: *key, id: *id }))
        }
        (MediaOrder::Album { tag_id }, Cursor::MediaAlbum { tag, key, path, id })
            if *tag == tag_id =>
        {
            Ok(Some(MediaPosition::Album {
                key: key.clone(),
                path: path.clone(),
                id: *id,
            }))
        }
        (
            MediaOrder::Manual { tag_id },
            Cursor::MediaManual {
                tag,
                position,
                key,
                path,
                id,
            },
        ) if *tag == tag_id => Ok(Some(MediaPosition::Manual {
            position: *position,
            key: key.clone(),
            path: path.clone(),
            id: *id,
        })),
        _ => Err(PageError::InvalidCursor),
    }
}

const MANUAL_POSITION: &str = "COALESCE(g.position,9223372036854775807)";

fn push_page_columns(builder: &mut QueryBuilder<'_, Postgres>, order: MediaOrder) {
    match order {
        MediaOrder::Default => {
            builder.push(
                ",a.id AS page_int,0::bigint AS page_position,''::text AS page_path,''::bytea AS page_bytes",
            );
        }
        MediaOrder::Sorted(sort) if sort.by_name() => {
            builder.push(
                ",0::bigint AS page_int,0::bigint AS page_position,''::text AS page_path,a.filename_order AS page_bytes",
            );
        }
        MediaOrder::Sorted(_) => {
            builder.push(
                ",a.modified_ns AS page_int,0::bigint AS page_position,''::text AS page_path,''::bytea AS page_bytes",
            );
        }
        MediaOrder::Album { .. } => {
            builder.push(
                ",0::bigint AS page_int,0::bigint AS page_position,a.path AS page_path,a.filename_order AS page_bytes",
            );
        }
        MediaOrder::Manual { .. } => {
            builder
                .push(",0::bigint AS page_int,")
                .push(MANUAL_POSITION)
                .push(" AS page_position,a.path AS page_path,a.filename_order AS page_bytes");
        }
    }
}

fn push_media_order(
    builder: &mut QueryBuilder<'_, Postgres>,
    order: MediaOrder,
    position: Option<&MediaPosition>,
) {
    match order {
        MediaOrder::Default => {
            if let Some(MediaPosition::Default { id }) = position {
                builder.push(" AND a.id<").push_bind(*id);
            }
            builder.push(" ORDER BY a.id DESC");
        }
        MediaOrder::Sorted(sort) => {
            let key = if sort.by_name() {
                "a.filename_order"
            } else {
                "a.modified_ns"
            };
            match position {
                Some(MediaPosition::Name {
                    key: cursor_key,
                    id,
                }) => {
                    builder
                        .push(" AND (")
                        .push(key)
                        .push(",a.id) ")
                        .push(sort.after())
                        .push(" (")
                        .push_bind(cursor_key.as_slice().to_vec())
                        .push(",")
                        .push_bind(*id)
                        .push(")");
                }
                Some(MediaPosition::Date {
                    key: cursor_key,
                    id,
                }) => {
                    builder
                        .push(" AND (")
                        .push(key)
                        .push(",a.id) ")
                        .push(sort.after())
                        .push(" (")
                        .push_bind(*cursor_key)
                        .push(",")
                        .push_bind(*id)
                        .push(")");
                }
                _ => {}
            }
            sort.order(builder, &[key, "a.id"]);
        }
        MediaOrder::Album { .. } => {
            if let Some(MediaPosition::Album { key, path, id }) = position {
                builder
                    .push(" AND (a.filename_order,a.path COLLATE \"C\",a.id)>(")
                    .push_bind(key.as_slice().to_vec())
                    .push(",")
                    .push_bind(path.clone())
                    .push(",")
                    .push_bind(*id)
                    .push(")");
            }
            builder.push(" ORDER BY a.filename_order,a.path COLLATE \"C\",a.id");
        }
        MediaOrder::Manual { .. } => {
            if let Some(MediaPosition::Manual {
                position: cursor_position,
                key,
                path,
                id,
            }) = position
            {
                builder
                    .push(" AND (")
                    .push(MANUAL_POSITION)
                    .push(",a.filename_order,a.path COLLATE \"C\",a.id)>(")
                    .push_bind(*cursor_position)
                    .push(",")
                    .push_bind(key.as_slice().to_vec())
                    .push(",")
                    .push_bind(path.clone())
                    .push(",")
                    .push_bind(*id)
                    .push(")");
            }
            builder
                .push(" ORDER BY ")
                .push(MANUAL_POSITION)
                .push(",a.filename_order,a.path COLLATE \"C\",a.id");
        }
    }
}

fn next_media_cursor(order: MediaOrder, row: &MediaRow) -> Cursor {
    match order {
        MediaOrder::Default => Cursor::MediaDefault { id: row.asset.id },
        MediaOrder::Sorted(sort) if sort.by_name() => Cursor::MediaName {
            sort,
            key: KeyBytes::new(row.page_bytes.clone()),
            id: row.asset.id,
        },
        MediaOrder::Sorted(sort) => Cursor::MediaDate {
            sort,
            key: row.page_int,
            id: row.asset.id,
        },
        MediaOrder::Album { tag_id } => Cursor::MediaAlbum {
            tag: tag_id,
            key: KeyBytes::new(row.page_bytes.clone()),
            path: row.page_path.clone(),
            id: row.asset.id,
        },
        MediaOrder::Manual { tag_id } => Cursor::MediaManual {
            tag: tag_id,
            position: row.page_position,
            key: KeyBytes::new(row.page_bytes.clone()),
            path: row.page_path.clone(),
            id: row.asset.id,
        },
    }
}

pub async fn media(state: &State, filter: Filter) -> Result<Page<Asset>, PageError> {
    let limit = i64::from(filter.limit.unwrap_or(72).clamp(1, 100));
    let cursor = page_cursor(&filter)?;
    let anchor = if let Some(id) = filter.gallery.or(filter.album) {
        Some(get_tag(state, id).await?)
    } else {
        None
    };
    let order = MediaOrder::from_filter(filter.sort, anchor.as_ref());
    let position = media_position(order, cursor.as_ref())?;
    let mut builder =
        QueryBuilder::new("SELECT a.id,a.name,a.kind,a.version,a.person_id,a.album_id");
    push_page_columns(&mut builder, order);
    builder.push(" FROM media a");
    if let Some(tag) = &anchor {
        builder
            .push(" JOIN media_tag_assignments g ON g.media_id=a.id AND g.tag_id=")
            .push_bind(tag.id);
    }
    builder.push(" WHERE a.available");
    if filter.album.is_some() || anchor.as_ref().is_some_and(|tag| tag.namespace == "album") {
        builder.push(" AND a.kind='image'");
    }
    match &filter.kind {
        Some(KindFilter::Known(kind)) => builder.push(" AND a.kind=").push_bind(*kind),
        Some(KindFilter::Unknown(_)) => builder.push(" AND false"),
        None => &mut builder,
    };
    if let (Some(album), Some(gallery)) = (filter.album, filter.gallery)
        && album != gallery
    {
        builder
            .push(" AND a.id IN (SELECT media_id FROM media_tags WHERE tag_id=")
            .push_bind(album)
            .push(")");
    }
    add_filters(&mut builder, &filter, Target::Asset);
    push_media_order(&mut builder, order, position.as_ref());
    builder.push(" LIMIT ").push_bind(limit + 1);
    let mut rows: Vec<MediaRow> =
        crate::performance::fetch_all(&state.db, builder.build_query_as()).await?;
    let next = if rows.len() > limit as usize {
        rows.pop();
        rows.last().map(|row| next_media_cursor(order, row))
    } else {
        None
    };
    let items = rows.into_iter().map(|row| row.asset).collect();
    Ok(Page { items, next })
}

#[cfg(test)]
mod tests {
    use super::{MediaOrder, MediaPosition, media_position};
    use crate::catalog::{Cursor, KeyBytes, PageError, Sort, Term};

    fn tag(manual_order: bool, namespace: &str) -> Term {
        Term {
            id: 7,
            name: "Anchor".into(),
            namespace: namespace.into(),
            description: None,
            source_path: None,
            manual_order,
        }
    }

    #[test]
    fn picks_the_ordering_from_explicit_sort_and_anchor_kind() {
        let manual = tag(true, "theme");
        let album = tag(false, "album");
        let plain = tag(false, "theme");
        assert_eq!(
            MediaOrder::from_filter(Some(Sort::NameAsc), Some(&manual)),
            MediaOrder::Sorted(Sort::NameAsc)
        );
        assert_eq!(
            MediaOrder::from_filter(None, Some(&manual)),
            MediaOrder::Manual { tag_id: 7 }
        );
        assert_eq!(
            MediaOrder::from_filter(None, Some(&album)),
            MediaOrder::Album { tag_id: 7 }
        );
        assert_eq!(
            MediaOrder::from_filter(None, Some(&plain)),
            MediaOrder::Default
        );
        assert_eq!(MediaOrder::from_filter(None, None), MediaOrder::Default);
    }

    #[test]
    fn accepts_only_cursors_matching_the_active_ordering() {
        let name_cursor = Cursor::MediaName {
            sort: Sort::NameAsc,
            key: KeyBytes::new(vec![1, 2, 3]),
            id: 9,
        };
        let position = media_position(MediaOrder::Sorted(Sort::NameAsc), Some(&name_cursor))
            .expect("matching name cursor");
        assert_eq!(
            position,
            Some(MediaPosition::Name {
                key: KeyBytes::new(vec![1, 2, 3]),
                id: 9,
            })
        );
        assert!(matches!(
            media_position(MediaOrder::Sorted(Sort::NameDesc), Some(&name_cursor)),
            Err(PageError::InvalidCursor)
        ));
        assert!(matches!(
            media_position(MediaOrder::Sorted(Sort::DateAsc), Some(&name_cursor)),
            Err(PageError::InvalidCursor)
        ));
        let date_cursor = Cursor::MediaDate {
            sort: Sort::DateDesc,
            key: 200,
            id: 9,
        };
        assert_eq!(
            media_position(MediaOrder::Sorted(Sort::DateDesc), Some(&date_cursor))
                .expect("matching date cursor"),
            Some(MediaPosition::Date { key: 200, id: 9 })
        );
        assert!(matches!(
            media_position(MediaOrder::Default, Some(&date_cursor)),
            Err(PageError::InvalidCursor)
        ));
    }

    #[test]
    fn manual_cursor_must_belong_to_the_same_tag_and_order_kind() {
        let manual = Cursor::MediaManual {
            tag: 7,
            position: 3,
            key: KeyBytes::new(vec![4]),
            path: "A/b.jpg".into(),
            id: 9,
        };
        assert_eq!(
            media_position(MediaOrder::Manual { tag_id: 7 }, Some(&manual))
                .expect("matching manual cursor"),
            Some(MediaPosition::Manual {
                position: 3,
                key: KeyBytes::new(vec![4]),
                path: "A/b.jpg".into(),
                id: 9,
            })
        );
        assert!(matches!(
            media_position(MediaOrder::Manual { tag_id: 8 }, Some(&manual)),
            Err(PageError::InvalidCursor)
        ));
        assert!(matches!(
            media_position(MediaOrder::Album { tag_id: 7 }, Some(&manual)),
            Err(PageError::InvalidCursor)
        ));
        assert!(matches!(
            media_position(
                MediaOrder::Manual { tag_id: 7 },
                Some(&Cursor::MediaDefault { id: 9 })
            ),
            Err(PageError::InvalidCursor)
        ));
    }

    #[test]
    fn album_cursor_is_accepted_only_by_the_album_order() {
        let album = Cursor::MediaAlbum {
            tag: 7,
            key: KeyBytes::new(vec![5]),
            path: "A/b.jpg".into(),
            id: 3,
        };
        assert_eq!(
            media_position(MediaOrder::Album { tag_id: 7 }, Some(&album))
                .expect("matching album cursor"),
            Some(MediaPosition::Album {
                key: KeyBytes::new(vec![5]),
                path: "A/b.jpg".into(),
                id: 3,
            })
        );
        assert!(matches!(
            media_position(MediaOrder::Album { tag_id: 8 }, Some(&album)),
            Err(PageError::InvalidCursor)
        ));
        assert!(matches!(
            media_position(MediaOrder::Default, Some(&album)),
            Err(PageError::InvalidCursor)
        ));
        assert!(matches!(
            media_position(MediaOrder::Default, Some(&Cursor::MediaDefault { id: 3 }))
                .expect("default cursor"),
            Some(MediaPosition::Default { id: 3 })
        ));
    }
}
