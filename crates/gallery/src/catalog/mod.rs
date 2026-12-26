mod albums;
mod cursor;
mod directory;
mod labels;
mod media;
mod sites;

use crate::media::MediaKind;
use serde::{Deserialize, Serialize};
use sqlx::{Postgres, QueryBuilder};

pub use cursor::{Cursor, KeyBytes};

pub use albums::{Album, AlbumDetail, AlbumTagGroup, album_detail, album_tags, albums};
pub use directory::{
    DirectoryEntry, Options, Term, create_person, create_tag, delete_tag, directory, get_tag,
    normalize_description, options, tag_parts, update_tag,
};
pub use labels::{Label, LabelError, Labels, Target, bulk_label, label, labels};
pub use media::{Asset, media};
pub use sites::{SiteEntry, site, site_albums, sites};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Sort {
    NameAsc,
    NameDesc,
    DateAsc,
    DateDesc,
}

impl Sort {
    fn by_name(self) -> bool {
        matches!(self, Self::NameAsc | Self::NameDesc)
    }

    fn direction(self) -> &'static str {
        match self {
            Self::NameAsc | Self::DateAsc => " ASC",
            Self::NameDesc | Self::DateDesc => " DESC",
        }
    }

    fn after(self) -> &'static str {
        match self {
            Self::NameAsc | Self::DateAsc => ">",
            Self::NameDesc | Self::DateDesc => "<",
        }
    }

    fn order(self, builder: &mut QueryBuilder<'_, Postgres>, columns: &[&str]) {
        let mut separated = builder.push(" ORDER BY ").separated(",");
        for column in columns {
            separated.push(*column).push_unseparated(self.direction());
        }
    }
}

/// SQL sort key for album cards ordered by date: the newest available photo
/// in the album. The album tag row must be aliased as `a`.
pub(super) const ALBUM_MODIFIED_KEY: &str = "(SELECT max(m.modified_ns) FROM media_tags r JOIN media m ON m.id=r.media_id WHERE r.tag_id=a.id AND m.available AND m.kind='image')";

/// Sort key for directory-style tag names. Omitting `sort` keeps the
/// original case-sensitive binary order; an explicit name sort compares
/// case-insensitively.
pub(super) fn name_sort_key(explicit_sort: bool) -> &'static str {
    if explicit_sort { "lower(name)" } else { "name" }
}

/// Failure of a paged catalog query. A cursor that does not match the
/// requested list, ordering, or scope is reported explicitly instead of being
/// interpreted against unrelated keys, so callers reload from the start.
#[derive(Debug)]
pub enum PageError {
    Database(sqlx::Error),
    InvalidCursor,
}

impl From<sqlx::Error> for PageError {
    fn from(error: sqlx::Error) -> Self {
        Self::Database(error)
    }
}

impl std::fmt::Display for PageError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Database(error) => write!(formatter, "{error}"),
            Self::InvalidCursor => formatter.write_str("invalid page cursor"),
        }
    }
}

impl std::error::Error for PageError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Database(error) => Some(error),
            Self::InvalidCursor => None,
        }
    }
}

pub(super) fn page_cursor(filter: &Filter) -> Result<Option<Cursor>, PageError> {
    match filter.cursor.as_deref() {
        Some(value) => Cursor::decode(value)
            .map(Some)
            .ok_or(PageError::InvalidCursor),
        None => Ok(None),
    }
}

#[derive(Debug, Deserialize, Default)]
pub struct Filter {
    pub cursor: Option<String>,
    pub sort: Option<Sort>,
    pub person: Option<i64>,
    pub album: Option<i64>,
    pub gallery: Option<i64>,
    pub kind: Option<KindFilter>,
    pub tags: Option<String>,
    pub q: Option<String>,
    pub scope: Option<String>,
    pub namespace: Option<String>,
    pub initial: Option<char>,
    pub limit: Option<u32>,
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
pub enum KindFilter {
    Known(MediaKind),
    Unknown(serde::de::IgnoredAny),
}

#[derive(Serialize)]
pub struct Page<T> {
    items: Vec<T>,
    #[serde(serialize_with = "serialize_cursor")]
    next: Option<Cursor>,
}

fn serialize_cursor<S>(next: &Option<Cursor>, serializer: S) -> Result<S::Ok, S::Error>
where
    S: serde::Serializer,
{
    match next {
        Some(cursor) => {
            let text = cursor
                .encode()
                .map_err(<S::Error as serde::ser::Error>::custom)?;
            serializer.serialize_some(&text)
        }
        None => serializer.serialize_none(),
    }
}

fn add_common_filters(builder: &mut QueryBuilder<'_, Postgres>, filter: &Filter, target: Target) {
    if let Some(text) = filter.q.as_deref().filter(|text| !text.trim().is_empty()) {
        builder.push(" AND a.name ILIKE ").push_bind(pattern(text));
    }
    let selected = filter
        .tags
        .as_deref()
        .unwrap_or("")
        .split(',')
        .take(12)
        .filter_map(|id| id.parse::<i64>().ok());
    for id in selected {
        builder.push(target.tagged_filter()).push_bind(id).push(")");
    }
}

fn add_filters(builder: &mut QueryBuilder<'_, Postgres>, filter: &Filter, target: Target) {
    add_common_filters(builder, filter, target);
    if let Some(id) = filter.person {
        match target {
            Target::Asset => {
                // A person is a typed media-tag edge, never a Site. Using the
                // generic assignment view here needlessly queries media again.
                builder
                    .push(
                        " AND a.id IN (SELECT media_id FROM media_tags
                         WHERE tag_namespace='person' AND tag_id=",
                    )
                    .push_bind(id)
                    .push(")");
            }
            Target::Album => {
                builder
                    .push(" AND a.id IN (SELECT owner_tag_id FROM tag_links WHERE tag_id=")
                    .push_bind(id)
                    .push(")");
            }
        }
    }
}

/// The album tag is the card identity, including its optional Site.
pub(super) fn push_album_cards<'a>(
    builder: &mut QueryBuilder<'a, Postgres>,
    person: Option<i64>,
    site: Option<i64>,
    include_standalone: bool,
) {
    if let Some(person) = person {
        // Start with this person's actual edges, rather than evaluating a
        // correlated person-membership test for every album in the catalog.
        // UNION merges derived photo membership and both direct label paths.
        builder
            .push(
                "person_albums AS MATERIALIZED (
                   SELECT ar.tag_id AS album_id
                   FROM media_tags pr
                   JOIN media m ON m.id=pr.media_id AND m.available AND m.kind='image'
                   JOIN media_tags ar ON ar.media_id=pr.media_id AND ar.tag_namespace='album'
                   WHERE pr.tag_namespace='person' AND pr.tag_id=",
            )
            .push_bind(person)
            .push(
                " UNION
                  SELECT l.owner_tag_id FROM tag_links l
                  WHERE l.owner_namespace='album' AND l.tag_id=",
            )
            .push_bind(person)
            .push(
                " UNION
                  SELECT l.tag_id FROM tag_links l
                  WHERE l.tag_namespace='album' AND l.owner_tag_id=",
            )
            .push_bind(person)
            .push(
                "), cards AS (
                   SELECT a.id AS album_id,a.site_id FROM person_albums pa
                   JOIN tags a ON a.id=pa.album_id AND a.namespace='album'
                   WHERE true",
            );
    } else {
        builder.push(
            "cards AS (
               SELECT a.id AS album_id,a.site_id FROM tags a
               WHERE a.namespace='album'",
        );
    }
    if let Some(site) = site {
        builder.push(" AND a.site_id=").push_bind(site);
    } else if !include_standalone {
        builder.push(" AND a.site_id IS NOT NULL");
    }
    // Stored image_count tracks available photo memberships; empty albums
    // (including directly linked ones) stay out of every card list.
    builder.push(" AND a.image_count>0)");
}

fn pattern(text: &str) -> String {
    format!(
        "%{}%",
        text.trim()
            .chars()
            .take(120)
            .collect::<String>()
            .replace('\\', "\\\\")
            .replace('%', "\\%")
            .replace('_', "\\_")
    )
}

#[cfg(test)]
mod tests {
    use super::pattern;

    #[test]
    fn prepares_search_patterns_for_like_queries() {
        assert_eq!(pattern("  sun  "), "%sun%");
        assert_eq!(pattern("50%_off\\"), "%50\\%\\_off\\\\%");
        let long = "é".repeat(121);
        assert_eq!(pattern(&long), format!("%{}%", "é".repeat(120)));
    }
}

#[cfg(all(test, feature = "postgres-tests"))]
mod integration;
