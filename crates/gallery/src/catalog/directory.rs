use super::{
    Cursor, Filter, Page, PageError, Sort, name_sort_key, page_cursor, pattern, push_album_cards,
};
use crate::State;
use serde::{Deserialize, Serialize};
use sqlx::{FromRow, PgConnection, Postgres, QueryBuilder};

#[derive(Serialize, Deserialize, FromRow)]
pub struct Term {
    pub id: i64,
    pub name: String,
    pub namespace: String,
    pub description: Option<String>,
    pub source_path: Option<String>,
    pub manual_order: bool,
}

#[derive(Serialize, FromRow)]
pub struct DirectoryEntry {
    #[serde(flatten)]
    #[sqlx(flatten)]
    tag: Term,
    site_id: Option<i64>,
    site_name: Option<String>,
    media_count: Option<i64>,
    album_count: Option<i64>,
    video_count: Option<i64>,
    image_count: Option<i64>,
}

#[derive(FromRow)]
struct DirectoryRow {
    #[sqlx(flatten)]
    entry: DirectoryEntry,
    page_name: String,
}

#[derive(Serialize)]
pub struct Options {
    people: Vec<Term>,
    albums: Vec<Term>,
    tags: Vec<Term>,
}

#[derive(Debug, PartialEq, Eq)]
enum DirectoryTagPosition {
    Name { name: String, id: i64 },
    Date { id: i64 },
}

#[derive(Debug, PartialEq, Eq)]
enum DirectoryAlbumPosition {
    Name {
        name: String,
        id: i64,
        site_key: i64,
    },
    Date {
        id: i64,
        site_key: i64,
    },
}

fn directory_tag_position(
    requested: Option<Sort>,
    cursor: Option<&Cursor>,
    scope: Option<&str>,
    namespace: Option<&str>,
) -> Result<Option<DirectoryTagPosition>, PageError> {
    let Some(cursor) = cursor else {
        return Ok(None);
    };
    match (requested, cursor) {
        (
            sort @ (None | Some(Sort::NameAsc | Sort::NameDesc)),
            Cursor::DirectoryTagName {
                scope: cursor_scope,
                namespace: cursor_namespace,
                sort: cursor_sort,
                key,
                id,
            },
        ) if *cursor_sort == sort
            && cursor_scope.as_deref() == scope
            && cursor_namespace.as_deref() == namespace =>
        {
            Ok(Some(DirectoryTagPosition::Name {
                name: key.clone(),
                id: *id,
            }))
        }
        (
            Some(sort @ (Sort::DateAsc | Sort::DateDesc)),
            Cursor::DirectoryTagDate {
                scope: cursor_scope,
                namespace: cursor_namespace,
                sort: cursor_sort,
                id,
            },
        ) if *cursor_sort == sort
            && cursor_scope.as_deref() == scope
            && cursor_namespace.as_deref() == namespace =>
        {
            Ok(Some(DirectoryTagPosition::Date { id: *id }))
        }
        _ => Err(PageError::InvalidCursor),
    }
}

fn directory_album_position(
    requested: Option<Sort>,
    cursor: Option<&Cursor>,
    scope: Option<&str>,
    namespace: Option<&str>,
) -> Result<Option<DirectoryAlbumPosition>, PageError> {
    let Some(cursor) = cursor else {
        return Ok(None);
    };
    match (requested, cursor) {
        (
            sort @ (None | Some(Sort::NameAsc | Sort::NameDesc)),
            Cursor::DirectoryAlbumName {
                scope: cursor_scope,
                namespace: cursor_namespace,
                sort: cursor_sort,
                key,
                id,
                site_key,
            },
        ) if *cursor_sort == sort
            && cursor_scope.as_deref() == scope
            && cursor_namespace.as_deref() == namespace =>
        {
            Ok(Some(DirectoryAlbumPosition::Name {
                name: key.clone(),
                id: *id,
                site_key: *site_key,
            }))
        }
        (
            Some(sort @ (Sort::DateAsc | Sort::DateDesc)),
            Cursor::DirectoryAlbumDate {
                scope: cursor_scope,
                namespace: cursor_namespace,
                sort: cursor_sort,
                id,
                site_key,
            },
        ) if *cursor_sort == sort
            && cursor_scope.as_deref() == scope
            && cursor_namespace.as_deref() == namespace =>
        {
            Ok(Some(DirectoryAlbumPosition::Date {
                id: *id,
                site_key: *site_key,
            }))
        }
        _ => Err(PageError::InvalidCursor),
    }
}

pub async fn directory(state: &State, filter: Filter) -> Result<Page<DirectoryEntry>, PageError> {
    let album_scope = matches!(filter.scope.as_deref(), None | Some("") | Some("album"))
        && matches!(filter.namespace.as_deref(), None | Some("album"));
    if album_scope {
        directory_albums(state, &filter).await
    } else {
        directory_tags(state, &filter).await
    }
}

fn push_directory_album_cursor(
    builder: &mut QueryBuilder<'_, Postgres>,
    sort: Sort,
    name_key: &str,
    position: &DirectoryAlbumPosition,
) {
    match position {
        DirectoryAlbumPosition::Name { name, id, site_key } => {
            builder
                .push(" AND (")
                .push(name_key)
                .push(",e.id,COALESCE(e.site_id,0)::bigint) ")
                .push(sort.after())
                .push(" (")
                .push_bind(name.clone())
                .push(",")
                .push_bind(*id)
                .push(",")
                .push_bind(*site_key)
                .push(")");
        }
        DirectoryAlbumPosition::Date { id, site_key } => {
            builder
                .push(" AND (e.id,COALESCE(e.site_id,0)::bigint) ")
                .push(sort.after())
                .push(" (")
                .push_bind(*id)
                .push(",")
                .push_bind(*site_key)
                .push(")");
        }
    }
}

fn next_directory_album_cursor(
    requested: Option<Sort>,
    sort: Sort,
    scope: Option<&str>,
    namespace: Option<&str>,
    row: &DirectoryRow,
) -> Cursor {
    let id = row.entry.tag.id;
    let site_key = row.entry.site_id.unwrap_or(0);
    let scope = scope.map(str::to_owned);
    let namespace = namespace.map(str::to_owned);
    if sort.by_name() {
        Cursor::DirectoryAlbumName {
            scope,
            namespace,
            sort: requested,
            key: row.page_name.clone(),
            id,
            site_key,
        }
    } else {
        Cursor::DirectoryAlbumDate {
            scope,
            namespace,
            sort,
            id,
            site_key,
        }
    }
}

fn push_directory_tag_cursor(
    builder: &mut QueryBuilder<'_, Postgres>,
    sort: Sort,
    name_key: &str,
    position: &DirectoryTagPosition,
) {
    match position {
        DirectoryTagPosition::Name { name, id } => {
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
        DirectoryTagPosition::Date { id } => {
            builder
                .push(" AND id ")
                .push(sort.after())
                .push(" ")
                .push_bind(*id);
        }
    }
}

fn next_directory_tag_cursor(
    requested: Option<Sort>,
    sort: Sort,
    scope: Option<&str>,
    namespace: Option<&str>,
    row: &DirectoryRow,
) -> Cursor {
    let id = row.entry.tag.id;
    let scope = scope.map(str::to_owned);
    let namespace = namespace.map(str::to_owned);
    if sort.by_name() {
        Cursor::DirectoryTagName {
            scope,
            namespace,
            sort: requested,
            key: row.page_name.clone(),
            id,
        }
    } else {
        Cursor::DirectoryTagDate {
            scope,
            namespace,
            sort,
            id,
        }
    }
}

fn push_directory_tag_filters(builder: &mut QueryBuilder<'_, Postgres>, filter: &Filter) {
    match filter.scope.as_deref() {
        Some("person") => builder.push(" AND namespace='person'"),
        Some("album") => builder.push(" AND false"),
        Some("general") => builder.push(" AND namespace NOT IN ('person','album')"),
        _ => &mut *builder,
    };
    if let Some(namespace) = filter.namespace.as_deref() {
        builder
            .push(" AND namespace=")
            .push_bind(namespace.to_owned());
    }
    if filter.scope.as_deref() == Some("person") {
        match filter.initial {
            Some('#') => {
                builder.push(" AND name COLLATE \"C\" !~ '^[A-Za-z]'");
            }
            Some(letter) if letter.is_ascii_alphabetic() => {
                builder
                    .push(" AND name COLLATE \"C\" ILIKE ")
                    .push_bind(format!("{letter}%"));
            }
            _ => {}
        }
    }
    if let Some(query) = filter.q.as_deref().filter(|query| !query.trim().is_empty()) {
        let needle = pattern(query);
        builder
            .push(" AND (name ILIKE ")
            .push_bind(needle.clone())
            .push(" OR namespace||'::'||name ILIKE ")
            .push_bind(needle)
            .push(")");
    }
}

async fn directory_albums(
    state: &State,
    filter: &Filter,
) -> Result<Page<DirectoryEntry>, PageError> {
    let limit = i64::from(filter.limit.unwrap_or(72).clamp(1, 100));
    let requested = filter.sort;
    let sort = requested.unwrap_or(Sort::NameAsc);
    let name_key = name_sort_key(requested.is_some());
    let cursor = page_cursor(filter)?;
    let scope = filter.scope.as_deref();
    let namespace = filter.namespace.as_deref();
    let position = directory_album_position(requested, cursor.as_ref(), scope, namespace)?;
    let mut builder = QueryBuilder::new("WITH ");
    push_album_cards(&mut builder, None, None, true);
    let include_tags =
        filter.scope.as_deref() != Some("album") && filter.namespace.as_deref() != Some("album");
    builder.push(", entries AS (");
    if include_tags {
        builder.push(
            "SELECT t.id,NULL::bigint AS site_id,NULL::text AS site_name,t.name,t.namespace,
                    COALESCE(t.description,t.lua_description) AS description,t.source_path,
                    t.manual_order,false AS is_album
             FROM tags t WHERE t.namespace<>'album'
             UNION ALL ",
        );
    }
    builder.push(
        "SELECT c.album_id AS id,c.site_id,s.name AS site_name,a.name,'album'::text AS namespace,
                COALESCE(a.description,a.lua_description) AS description,a.source_path,
                a.manual_order,true AS is_album
         FROM cards c
         JOIN tags a ON a.id=c.album_id AND a.namespace='album'
         LEFT JOIN tags s ON s.id=c.site_id
       ), page AS (
         SELECT e.id,e.site_id,e.site_name,e.name,e.namespace,e.description,e.source_path,
                e.manual_order,e.is_album",
    );
    if sort.by_name() {
        builder.push(",").push(name_key).push(" AS sort_key");
    }
    builder.push(" FROM entries e WHERE true");
    if let Some(query) = filter.q.as_deref().filter(|query| !query.trim().is_empty()) {
        let needle = pattern(query);
        builder
            .push(" AND (e.name ILIKE ")
            .push_bind(needle.clone())
            .push(" OR e.namespace||'::'||e.name ILIKE ")
            .push_bind(needle)
            .push(")");
    }
    if let Some(position) = &position {
        push_directory_album_cursor(&mut builder, sort, name_key, position);
    }
    if sort.by_name() {
        sort.order(
            &mut builder,
            &[name_key, "e.id", "COALESCE(e.site_id,0)::bigint"],
        );
    } else {
        sort.order(&mut builder, &["e.id", "COALESCE(e.site_id,0)::bigint"]);
    }
    builder.push(" LIMIT ").push_bind(limit + 1).push(
        ") SELECT c.id,c.site_id,c.site_name,c.name,c.namespace,c.description,c.source_path,
                     c.manual_order,
                     CASE WHEN c.is_album THEN tc.image_count END AS media_count,
                     CASE WHEN c.namespace='person' THEN tc.album_count END AS album_count,
                     CASE WHEN c.namespace='person' THEN tc.video_count END AS video_count,
                     CASE WHEN c.namespace='person' THEN tc.image_count END AS image_count",
    );
    if sort.by_name() {
        builder.push(",c.sort_key AS page_name");
    } else {
        builder.push(",''::text AS page_name");
    }
    builder.push(" FROM page c JOIN tags tc ON tc.id=c.id");
    if sort.by_name() {
        sort.order(
            &mut builder,
            &["c.sort_key", "c.id", "COALESCE(c.site_id,0)::bigint"],
        );
    } else {
        sort.order(&mut builder, &["c.id", "COALESCE(c.site_id,0)::bigint"]);
    }
    let mut rows: Vec<DirectoryRow> =
        crate::performance::fetch_all(&state.db, builder.build_query_as()).await?;
    let next = if rows.len() > limit as usize {
        rows.pop();
        rows.last()
            .map(|row| next_directory_album_cursor(requested, sort, scope, namespace, row))
    } else {
        None
    };
    let items = rows.into_iter().map(|row| row.entry).collect();
    Ok(Page { items, next })
}

async fn directory_tags(state: &State, filter: &Filter) -> Result<Page<DirectoryEntry>, PageError> {
    let limit = i64::from(filter.limit.unwrap_or(72).clamp(1, 100));
    let requested = filter.sort;
    let sort = requested.unwrap_or(Sort::NameAsc);
    let name_key = name_sort_key(requested.is_some());
    let cursor = page_cursor(filter)?;
    let scope = filter.scope.as_deref();
    let namespace = filter.namespace.as_deref();
    let position = directory_tag_position(requested, cursor.as_ref(), scope, namespace)?;
    let mut builder = QueryBuilder::new(
        "WITH page AS (
           SELECT id,name,namespace,COALESCE(description,lua_description) AS description,
                  source_path,manual_order",
    );
    if sort.by_name() {
        builder.push(",").push(name_key).push(" AS sort_key");
    }
    builder.push(" FROM tags WHERE true");
    push_directory_tag_filters(&mut builder, filter);
    if let Some(position) = &position {
        push_directory_tag_cursor(&mut builder, sort, name_key, position);
    }
    if sort.by_name() {
        sort.order(&mut builder, &[name_key, "id"]);
    } else {
        sort.order(&mut builder, &["id"]);
    }
    builder.push(" LIMIT ").push_bind(limit + 1).push(
        ") SELECT c.id,NULL::bigint AS site_id,NULL::text AS site_name,c.name,c.namespace,
                     c.description,c.source_path,c.manual_order,NULL::bigint AS media_count,
                     CASE WHEN c.namespace='person' THEN t.album_count END AS album_count,
                     CASE WHEN c.namespace='person' THEN t.video_count END AS video_count,
                     CASE WHEN c.namespace='person' THEN t.image_count END AS image_count",
    );
    if sort.by_name() {
        builder.push(",c.sort_key AS page_name");
    } else {
        builder.push(",''::text AS page_name");
    }
    builder.push(" FROM page c JOIN tags t ON t.id=c.id");
    if sort.by_name() {
        sort.order(&mut builder, &["c.sort_key", "c.id"]);
    } else {
        sort.order(&mut builder, &["c.id"]);
    }
    let mut rows: Vec<DirectoryRow> =
        crate::performance::fetch_all(&state.db, builder.build_query_as()).await?;
    let next = if rows.len() > limit as usize {
        rows.pop();
        rows.last()
            .map(|row| next_directory_tag_cursor(requested, sort, scope, namespace, row))
    } else {
        None
    };
    let items = rows.into_iter().map(|row| row.entry).collect();
    Ok(Page { items, next })
}

pub async fn options(state: &State, filter: Filter) -> sqlx::Result<Options> {
    async fn group(state: &State, needle: &str, namespace: &str) -> sqlx::Result<Vec<Term>> {
        sqlx::query_as!(
            Term,
            "SELECT id,name,namespace,COALESCE(description,lua_description) AS description,source_path,manual_order FROM tags
             WHERE (($2 = '*' AND namespace NOT IN ('person','album')) OR namespace=$2)
               AND (name ILIKE $1 OR namespace||'::'||name ILIKE $1)
             ORDER BY name,id LIMIT 100",
            needle,
            namespace
        )
        .fetch_all(&state.db)
        .await
    }
    let needle = pattern(filter.q.as_deref().unwrap_or(""));
    let (people, albums, tags) = tokio::try_join!(
        group(state, &needle, "person"),
        group(state, &needle, "album"),
        group(state, &needle, "*"),
    )?;
    Ok(Options {
        people,
        albums,
        tags,
    })
}

pub async fn get_tag(state: &State, id: i64) -> sqlx::Result<Term> {
    sqlx::query_as!(
        Term,
        "SELECT id,name,namespace,COALESCE(description,lua_description) AS description,source_path,manual_order FROM tags WHERE id=$1",
        id
    )
    .fetch_one(&state.db)
    .await
}

pub fn tag_parts(input: &str) -> Option<(String, &str)> {
    let (namespace, name) = input.trim().split_once("::").unwrap_or(("", input.trim()));
    let name = name.trim();
    if name.is_empty()
        || name.chars().count() > 120
        || name.chars().any(char::is_control)
        || name.contains("::")
        || namespace.len() > 32
        || !namespace
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || c == b'-' || c == b'_')
    {
        return None;
    }
    Some((namespace.to_ascii_lowercase(), name))
}

pub(super) async fn upsert_tag(
    connection: &mut PgConnection,
    namespace: &str,
    name: &str,
) -> sqlx::Result<Term> {
    upsert_scoped_tag(connection, namespace, name, None).await
}

pub(super) async fn upsert_scoped_tag(
    connection: &mut PgConnection,
    namespace: &str,
    name: &str,
    site: Option<i64>,
) -> sqlx::Result<Term> {
    sqlx::query_as(
        "INSERT INTO tags(namespace,name,tag_key,site_id) VALUES($1,$2,$3,$4)
         ON CONFLICT(namespace,site_id,tag_key) DO UPDATE SET tag_key=excluded.tag_key
         RETURNING id,name,namespace,COALESCE(description,lua_description) AS description,source_path,manual_order",
    )
    .bind(namespace)
    .bind(name)
    .bind(format!("name:{}", name.to_lowercase()))
    .bind(site)
    .fetch_one(connection)
    .await
}

pub async fn create_person(state: &State, name: &str) -> sqlx::Result<Term> {
    upsert_tag(&mut *state.db.acquire().await?, "person", name).await
}

pub async fn create_tag(state: &State, namespace: &str, name: &str) -> sqlx::Result<Term> {
    upsert_tag(&mut *state.db.acquire().await?, namespace, name).await
}

pub async fn update_tag(
    state: &State,
    id: i64,
    name: Option<&str>,
    description: Option<Option<&str>>,
) -> sqlx::Result<Term> {
    let (set_description, description) = match description {
        Some(description) => (true, description),
        None => (false, None),
    };
    // Imported albums key their identity by source path, so renaming only
    // changes the display name. Other tags keep their key in step with the
    // name; imported people retain their folder identity in source_key.
    let tag_key = name.map(|name| format!("name:{}", name.to_lowercase()));
    sqlx::query_as!(
        Term,
        "UPDATE tags SET
           name=COALESCE($2,name),
           tag_key=CASE WHEN $3::text IS NOT NULL AND source_path IS NULL THEN $3::text ELSE tag_key END,
           description=CASE WHEN $4 THEN $5 ELSE description END
         WHERE id=$1
         RETURNING id,name,namespace,COALESCE(description,lua_description) AS description,source_path,manual_order",
        id,
        name,
        tag_key.as_deref(),
        set_description,
        description
    )
    .fetch_one(&state.db)
    .await
}

pub async fn delete_tag(state: &State, id: i64) -> sqlx::Result<()> {
    let mut transaction = state.db.begin().await?;
    let existing: Option<i64> = sqlx::query_scalar("SELECT id FROM tags WHERE id=$1 FOR UPDATE")
        .bind(id)
        .fetch_optional(&mut *transaction)
        .await?;
    if existing.is_none() {
        return Err(sqlx::Error::RowNotFound);
    }
    // Detach folder-derived references before removing the tag; assignments
    // and dependent rows cascade with the tag itself.
    for statement in [
        "UPDATE media SET person_id=NULL WHERE person_id=$1",
        "UPDATE media SET album_id=NULL WHERE album_id=$1",
        "UPDATE tags SET source_person_id=NULL WHERE source_person_id=$1",
    ] {
        sqlx::query(statement)
            .bind(id)
            .execute(&mut *transaction)
            .await?;
    }
    sqlx::query("DELETE FROM tags WHERE id=$1")
        .bind(id)
        .execute(&mut *transaction)
        .await?;
    transaction.commit().await?;
    Ok(())
}

pub fn normalize_description(input: &str) -> Option<&str> {
    let text = input.trim();
    (!text.contains('\0') && text.chars().count() <= 4000).then_some(text)
}

#[cfg(test)]
mod tests {
    use super::{
        DirectoryAlbumPosition, DirectoryTagPosition, directory_album_position,
        directory_tag_position, tag_parts,
    };
    use crate::catalog::{Cursor, PageError, Sort};

    #[test]
    fn normalizes_namespace_and_preserves_display_name() {
        assert_eq!(
            tag_parts("  PERSON_2::  Renée Example  "),
            Some(("person_2".into(), "Renée Example"))
        );
        assert_eq!(tag_parts("  Outdoor  "), Some((String::new(), "Outdoor")));
    }

    #[test]
    fn rejects_invalid_tags() {
        for input in [
            "",
            "person:: ",
            "person::a::b",
            "two words::Ada",
            "bad!::Ada",
            "a\nb",
        ] {
            assert_eq!(tag_parts(input), None, "{input:?}");
        }
    }

    #[test]
    fn enforces_namespace_and_unicode_name_limits() {
        let namespace = "a".repeat(32);
        let name = "é".repeat(120);
        assert!(tag_parts(&format!("{namespace}::{name}")).is_some());
        assert!(tag_parts(&format!("{namespace}a::{name}")).is_none());
        assert!(tag_parts(&format!("{namespace}::{name}é")).is_none());
    }

    #[test]
    fn tag_cursor_matches_requested_name_or_date_sort_and_scope() {
        let explicit = Cursor::DirectoryTagName {
            scope: Some("person".into()),
            namespace: Some("person".into()),
            sort: Some(Sort::NameAsc),
            key: "ada".into(),
            id: 4,
        };
        assert_eq!(
            directory_tag_position(
                Some(Sort::NameAsc),
                Some(&explicit),
                Some("person"),
                Some("person")
            )
            .expect("matching name cursor"),
            Some(DirectoryTagPosition::Name {
                name: "ada".into(),
                id: 4,
            })
        );
        assert!(matches!(
            directory_tag_position(
                Some(Sort::NameDesc),
                Some(&explicit),
                Some("person"),
                Some("person")
            ),
            Err(PageError::InvalidCursor)
        ));
        assert!(matches!(
            directory_tag_position(
                Some(Sort::NameAsc),
                Some(&explicit),
                Some("general"),
                Some("person")
            ),
            Err(PageError::InvalidCursor)
        ));
        assert!(matches!(
            directory_tag_position(
                Some(Sort::NameAsc),
                Some(&explicit),
                Some("person"),
                Some("other")
            ),
            Err(PageError::InvalidCursor)
        ));
        assert!(matches!(
            directory_tag_position(None, Some(&explicit), Some("person"), Some("person")),
            Err(PageError::InvalidCursor)
        ));
        let default = Cursor::DirectoryTagName {
            scope: None,
            namespace: None,
            sort: None,
            key: "Ada".into(),
            id: 4,
        };
        assert_eq!(
            directory_tag_position(None, Some(&default), None, None)
                .expect("matching default cursor"),
            Some(DirectoryTagPosition::Name {
                name: "Ada".into(),
                id: 4,
            })
        );
        assert!(matches!(
            directory_tag_position(Some(Sort::NameAsc), Some(&default), None, None),
            Err(PageError::InvalidCursor)
        ));
        let date = Cursor::DirectoryTagDate {
            scope: Some("person".into()),
            namespace: None,
            sort: Sort::DateDesc,
            id: 4,
        };
        assert_eq!(
            directory_tag_position(Some(Sort::DateDesc), Some(&date), Some("person"), None)
                .expect("matching date cursor"),
            Some(DirectoryTagPosition::Date { id: 4 })
        );
        assert!(matches!(
            directory_tag_position(Some(Sort::DateAsc), Some(&date), Some("person"), None),
            Err(PageError::InvalidCursor)
        ));
        assert!(matches!(
            directory_tag_position(Some(Sort::DateDesc), Some(&date), Some("general"), None),
            Err(PageError::InvalidCursor)
        ));
        assert!(matches!(
            directory_tag_position(
                Some(Sort::DateDesc),
                Some(&explicit),
                Some("person"),
                Some("person")
            ),
            Err(PageError::InvalidCursor)
        ));
    }

    #[test]
    fn album_cursor_keeps_name_id_site_key_and_scope() {
        let name = Cursor::DirectoryAlbumName {
            scope: Some("album".into()),
            namespace: None,
            sort: Some(Sort::NameDesc),
            key: "trip".into(),
            id: 9,
            site_key: 12,
        };
        assert_eq!(
            directory_album_position(Some(Sort::NameDesc), Some(&name), Some("album"), None)
                .expect("matching album name cursor"),
            Some(DirectoryAlbumPosition::Name {
                name: "trip".into(),
                id: 9,
                site_key: 12,
            })
        );
        assert!(matches!(
            directory_album_position(Some(Sort::NameAsc), Some(&name), Some("album"), None),
            Err(PageError::InvalidCursor)
        ));
        assert!(matches!(
            directory_album_position(None, Some(&name), Some("album"), None),
            Err(PageError::InvalidCursor)
        ));
        assert!(matches!(
            directory_album_position(Some(Sort::NameDesc), Some(&name), None, None),
            Err(PageError::InvalidCursor)
        ));
        let date = Cursor::DirectoryAlbumDate {
            scope: Some("album".into()),
            namespace: None,
            sort: Sort::DateAsc,
            id: 9,
            site_key: 0,
        };
        assert_eq!(
            directory_album_position(Some(Sort::DateAsc), Some(&date), Some("album"), None)
                .expect("matching album date cursor"),
            Some(DirectoryAlbumPosition::Date { id: 9, site_key: 0 })
        );
        assert!(matches!(
            directory_album_position(Some(Sort::DateAsc), Some(&name), Some("album"), None),
            Err(PageError::InvalidCursor)
        ));
        assert!(matches!(
            directory_album_position(
                Some(Sort::NameAsc),
                Some(&Cursor::DirectoryTagName {
                    scope: Some("album".into()),
                    namespace: None,
                    sort: Some(Sort::NameAsc),
                    key: "x".into(),
                    id: 1,
                }),
                Some("album"),
                None
            ),
            Err(PageError::InvalidCursor)
        ));
    }
}
