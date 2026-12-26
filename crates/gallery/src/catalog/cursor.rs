use super::Sort;
use base64::Engine as _;
use serde::{Deserialize, Serialize, de::Error as _};

/// A binary sort key carried inside a cursor. Encoded as URL-safe base64 inside
/// the JSON payload so arbitrary bytes stay valid UTF-8.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KeyBytes(Vec<u8>);

impl KeyBytes {
    pub fn new(bytes: Vec<u8>) -> Self {
        Self(bytes)
    }

    pub fn as_slice(&self) -> &[u8] {
        &self.0
    }
}

impl Serialize for KeyBytes {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(&self.0))
    }
}

impl<'de> Deserialize<'de> for KeyBytes {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = String::deserialize(deserializer)?;
        let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .decode(value)
            .map_err(D::Error::custom)?;
        Ok(Self(bytes))
    }
}

/// Position where a paged list continues. Each list emits only its own cursor
/// variants, carrying the sort key values of the last returned row. List
/// functions reject a cursor that does not match the requested ordering or
/// scope, so callers only ever treat the encoded token as opaque.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "k", rename_all = "snake_case")]
pub enum Cursor {
    MediaDefault {
        id: i64,
    },
    MediaName {
        sort: Sort,
        key: KeyBytes,
        id: i64,
    },
    MediaDate {
        sort: Sort,
        key: i64,
        id: i64,
    },
    MediaAlbum {
        tag: i64,
        key: KeyBytes,
        path: String,
        id: i64,
    },
    MediaManual {
        tag: i64,
        position: i64,
        key: KeyBytes,
        path: String,
        id: i64,
    },
    AlbumsDefault {
        is_video: bool,
        id: i64,
        site_key: i64,
    },
    AlbumsName {
        sort: Sort,
        key: String,
        is_video: bool,
        id: i64,
        site_key: i64,
    },
    AlbumsDate {
        sort: Sort,
        key: i64,
        is_video: bool,
        id: i64,
        site_key: i64,
    },
    SiteAlbumsDefault {
        site: i64,
        id: i64,
    },
    SiteAlbumsName {
        site: i64,
        sort: Sort,
        key: String,
        id: i64,
    },
    SiteAlbumsDate {
        site: i64,
        sort: Sort,
        key: i64,
        id: i64,
    },
    DirectoryAlbumName {
        scope: Option<String>,
        namespace: Option<String>,
        sort: Option<Sort>,
        key: String,
        id: i64,
        site_key: i64,
    },
    DirectoryAlbumDate {
        scope: Option<String>,
        namespace: Option<String>,
        sort: Sort,
        id: i64,
        site_key: i64,
    },
    DirectoryTagName {
        scope: Option<String>,
        namespace: Option<String>,
        sort: Option<Sort>,
        key: String,
        id: i64,
    },
    DirectoryTagDate {
        scope: Option<String>,
        namespace: Option<String>,
        sort: Sort,
        id: i64,
    },
    SiteName {
        sort: Option<Sort>,
        key: String,
        id: i64,
    },
    SiteDate {
        sort: Sort,
        id: i64,
    },
}

impl Cursor {
    pub fn encode(&self) -> Result<String, serde_json::Error> {
        let bytes = serde_json::to_vec(self)?;
        Ok(base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes))
    }

    /// Reverses [`Self::encode`], rejecting anything that is not a well-formed
    /// cursor this API can issue.
    pub fn decode(value: &str) -> Option<Self> {
        let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .decode(value)
            .ok()?;
        let cursor: Self = serde_json::from_slice(&bytes).ok()?;
        cursor.well_formed().then_some(cursor)
    }

    fn well_formed(&self) -> bool {
        match self {
            Self::MediaDefault { id } => *id > 0,
            Self::SiteAlbumsDefault { site, id } => *site > 0 && *id > 0,
            Self::MediaName { sort, id, .. } => sort.by_name() && *id > 0,
            Self::MediaDate { sort, id, .. } => !sort.by_name() && *id > 0,
            Self::MediaAlbum { tag, path, id, .. } => {
                *tag > 0 && text_key_well_formed(path) && *id > 0
            }
            Self::MediaManual { tag, path, id, .. } => {
                *tag > 0 && text_key_well_formed(path) && *id > 0
            }
            Self::AlbumsDefault {
                is_video,
                id,
                site_key,
            } => album_key_well_formed(*is_video, *id, *site_key),
            Self::AlbumsName {
                sort,
                key,
                is_video,
                id,
                site_key,
            } => {
                sort.by_name()
                    && text_key_well_formed(key)
                    && album_key_well_formed(*is_video, *id, *site_key)
            }
            Self::AlbumsDate {
                sort,
                is_video,
                id,
                site_key,
                ..
            } => !sort.by_name() && album_key_well_formed(*is_video, *id, *site_key),
            Self::SiteAlbumsName {
                site,
                sort,
                key,
                id,
            } => *site > 0 && sort.by_name() && text_key_well_formed(key) && *id > 0,
            Self::SiteAlbumsDate { site, sort, id, .. } => *site > 0 && !sort.by_name() && *id > 0,
            Self::DirectoryAlbumName {
                scope,
                namespace,
                sort,
                key,
                id,
                site_key,
            } => {
                optional_text_well_formed(scope.as_deref())
                    && optional_text_well_formed(namespace.as_deref())
                    && sort.is_none_or(|sort| sort.by_name())
                    && text_key_well_formed(key)
                    && *id > 0
                    && *site_key >= 0
            }
            Self::DirectoryAlbumDate {
                scope,
                namespace,
                sort,
                id,
                site_key,
            } => {
                optional_text_well_formed(scope.as_deref())
                    && optional_text_well_formed(namespace.as_deref())
                    && !sort.by_name()
                    && *id > 0
                    && *site_key >= 0
            }
            Self::DirectoryTagName {
                scope,
                namespace,
                sort,
                key,
                id,
            } => {
                optional_text_well_formed(scope.as_deref())
                    && optional_text_well_formed(namespace.as_deref())
                    && sort.is_none_or(|sort| sort.by_name())
                    && text_key_well_formed(key)
                    && *id > 0
            }
            Self::DirectoryTagDate {
                scope,
                namespace,
                sort,
                id,
            } => {
                optional_text_well_formed(scope.as_deref())
                    && optional_text_well_formed(namespace.as_deref())
                    && !sort.by_name()
                    && *id > 0
            }
            Self::SiteName { sort, key, id } => {
                sort.is_none_or(|sort| sort.by_name()) && text_key_well_formed(key) && *id > 0
            }
            Self::SiteDate { sort, id } => !sort.by_name() && *id > 0,
        }
    }
}

fn text_key_well_formed(key: &str) -> bool {
    !key.contains('\0')
}

fn optional_text_well_formed(value: Option<&str>) -> bool {
    value.is_none_or(text_key_well_formed)
}

fn album_key_well_formed(is_video: bool, id: i64, site_key: i64) -> bool {
    id > 0 && site_key >= 0 && !(is_video && site_key != 0)
}

#[cfg(test)]
mod tests {
    use super::{Cursor, KeyBytes};
    use crate::catalog::Sort;
    use base64::Engine as _;
    use serde_json::{Value, json};

    fn token(cursor: &Cursor) -> String {
        cursor.encode().expect("cursor encodes")
    }

    fn wire(value: Value) -> String {
        base64::engine::general_purpose::URL_SAFE_NO_PAD
            .encode(serde_json::to_vec(&value).expect("fixture encodes"))
    }

    #[test]
    fn cursors_round_trip_with_their_sort_keys() {
        let key = KeyBytes::new(vec![0, 1, 2, 200, 255]);
        let cases = [
            Cursor::MediaDefault { id: 42 },
            Cursor::MediaName {
                sort: Sort::NameAsc,
                key: key.clone(),
                id: 7,
            },
            Cursor::MediaDate {
                sort: Sort::DateDesc,
                key: i64::MAX,
                id: 7,
            },
            Cursor::MediaAlbum {
                tag: 3,
                key: key.clone(),
                path: "Ada/Trip/\"quoted\".jpg".into(),
                id: 9,
            },
            Cursor::MediaManual {
                tag: 3,
                position: i64::MAX,
                key: key.clone(),
                path: "Ada/Trip/10.jpg".into(),
                id: 11,
            },
            Cursor::AlbumsDefault {
                is_video: false,
                id: 5,
                site_key: 12,
            },
            Cursor::AlbumsName {
                sort: Sort::NameDesc,
                key: "holiday".into(),
                is_video: true,
                id: 6,
                site_key: 0,
            },
            Cursor::AlbumsDate {
                sort: Sort::DateDesc,
                key: 2_000,
                is_video: false,
                id: 5,
                site_key: 12,
            },
            Cursor::SiteAlbumsDefault { site: 2, id: 5 },
            Cursor::SiteAlbumsName {
                site: 2,
                sort: Sort::NameAsc,
                key: "trip".into(),
                id: 8,
            },
            Cursor::SiteAlbumsDate {
                site: 2,
                sort: Sort::DateAsc,
                key: 1_000,
                id: 8,
            },
            Cursor::DirectoryAlbumName {
                scope: Some("album".into()),
                namespace: None,
                sort: None,
                key: "Holiday".into(),
                id: 5,
                site_key: 12,
            },
            Cursor::DirectoryAlbumDate {
                scope: Some("album".into()),
                namespace: None,
                sort: Sort::DateAsc,
                id: 5,
                site_key: 12,
            },
            Cursor::DirectoryTagName {
                scope: Some("person".into()),
                namespace: Some("person".into()),
                sort: Some(Sort::NameDesc),
                key: "ada".into(),
                id: 3,
            },
            Cursor::DirectoryTagDate {
                scope: Some("person".into()),
                namespace: Some("person".into()),
                sort: Sort::DateDesc,
                id: 3,
            },
            Cursor::SiteName {
                sort: None,
                key: "Alpha Site".into(),
                id: 4,
            },
            Cursor::SiteDate {
                sort: Sort::DateDesc,
                id: 4,
            },
        ];
        for cursor in cases {
            let encoded = token(&cursor);
            assert_eq!(Cursor::decode(&encoded), Some(cursor), "{encoded}");
        }
    }

    #[test]
    fn rejects_tokens_the_api_could_not_have_issued() {
        let stale = [
            String::new(),
            "!!!".into(),
            base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(b"m42"),
            base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(b"{}"),
            wire(json!({"k": "unknown"})),
            wire(json!({"k": "media_default"})),
            wire(json!({"k": "media_default", "id": 0})),
            wire(json!({"k": "media_default", "id": -5})),
            wire(json!({"k": "media_default", "id": "7"})),
            wire(json!({"k": "media_name", "sort": "date_asc", "key": "AA", "id": 7})),
            wire(json!({"k": "media_date", "sort": "name_asc", "key": 7, "id": 7})),
            wire(json!({"k": "media_name", "sort": "name_asc", "key": "not base64!", "id": 7})),
            wire(
                json!({"k": "media_manual", "tag": 0, "position": 1, "key": "AA", "path": "x", "id": 7}),
            ),
            wire(json!({"k": "albums_default", "is_video": true, "id": 5, "site_key": 2})),
            wire(
                json!({"k": "albums_name", "sort": "date_desc", "key": "x", "is_video": false, "id": 5, "site_key": 0}),
            ),
            wire(
                json!({"k": "directory_tag_date", "scope": null, "namespace": null, "sort": "name_asc", "id": 3}),
            ),
            wire(
                json!({"k": "directory_tag_name", "scope": null, "namespace": null, "sort": "date_desc", "key": "a", "id": 3}),
            ),
            wire(json!({"k": "site_name", "sort": "date_asc", "key": "a", "id": 4})),
            wire(json!({"k": "site_date", "sort": "name_desc", "id": 4})),
        ];
        for value in stale {
            assert_eq!(Cursor::decode(&value), None, "{value:?}");
        }
    }

    #[test]
    fn rejects_nul_characters_in_text_cursor_fields() {
        let stale = [
            wire(json!({"k": "media_album", "tag": 3, "key": "AA", "path": "a\u{0}b", "id": 9})),
            wire(
                json!({"k": "media_manual", "tag": 3, "position": 1, "key": "AA", "path": "a\u{0}b", "id": 9}),
            ),
            wire(
                json!({"k": "albums_name", "sort": "name_asc", "key": "a\u{0}b", "is_video": false, "id": 5, "site_key": 0}),
            ),
            wire(
                json!({"k": "site_albums_name", "site": 2, "sort": "name_asc", "key": "a\u{0}b", "id": 8}),
            ),
            wire(
                json!({"k": "directory_album_name", "scope": null, "namespace": null, "sort": null, "key": "a\u{0}b", "id": 5, "site_key": 0}),
            ),
            wire(
                json!({"k": "directory_tag_name", "scope": "person", "namespace": null, "sort": "name_asc", "key": "a\u{0}b", "id": 3}),
            ),
            wire(
                json!({"k": "directory_tag_name", "scope": "per\u{0}son", "namespace": null, "sort": "name_asc", "key": "a", "id": 3}),
            ),
            wire(
                json!({"k": "directory_tag_date", "scope": null, "namespace": "na\u{0}me", "sort": "date_asc", "id": 3}),
            ),
            wire(json!({"k": "site_name", "sort": "name_asc", "key": "a\u{0}b", "id": 4})),
        ];
        for value in stale {
            assert_eq!(Cursor::decode(&value), None, "{value:?}");
        }
    }
}
