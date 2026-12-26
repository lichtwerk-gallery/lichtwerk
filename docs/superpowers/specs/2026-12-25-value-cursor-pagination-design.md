# Value-encoded pagination cursors

## Context

Catalog lists page with keyset pagination, but cursors carried only a row id.
Each page query re-read the anchor row's sort keys from the database and
compared against them. When the anchor row disappeared between two pages, the
tuple comparison silently produced no rows, so an emptied page had to run a
second existence query to tell "end of list" from a vanished anchor and return
`StaleCursor`. Deleting content therefore made the next page fail, and every
list repeated the same sort-key decision in its cursor predicate, inner
`ORDER BY`, outer re-order, and stale-anchor check.

## Decision

Cursors encode the sort-key values of the last returned row, like keyset
pagination normally does. The wire token is URL-safe base64 over a small JSON
payload (`{"k":...}`), and every list emits only its own variants:

- Media: default id; name/date sort key plus id; album
  `(tag, filename_order, path, id)`; and manual
  `(tag, position, filename_order, path, id)`. The album template binds the
  cursor to the requested album tag just like the manual template binds its tag.
- Albums: default `(is_video, id, site_key)`; name or date sort key plus
  `(is_video, id, site_key)`.
- Site albums: default `(site, id)`; name or date sort key plus `(site, id)`.
  Site-album variants carry the originating site and reject a continuation
  submitted to another site.
- Directory albums and directory tags: the originating `scope` and `namespace`
  filter, the sort discriminator, the name or date key, and the row id (plus
  `site_key` for directory album cards). The implicit default name sort is
  distinguished from an explicit `sort=name_*` request.
- Sites: sort discriminator, name key (or id for date sorts), and id.

Each list selects the needed key columns next to its items, derives the next
cursor from the last returned row, and compares the cursor's bound values
directly in the page predicate. Token decoding happens in the catalog layer
(`page_cursor`) before position validation, so malformed or undecodable tokens
map to the typed `PageError::InvalidCursor` and HTTP 400 `invalid_cursor`
instead of falling out of query extraction. Validation lives in pure per-list
helpers (`media_position`, `directory_tag_position`,
`directory_album_position`, `site_position`, `site_album_position`,
`album_position`) that reject a cursor from another list, ordering, scope,
tag, site, or namespace with `PageError::InvalidCursor`.

## Trade-offs

- Cursors are larger because names, keys, and paths travel base64-encoded in
  the token. They are opaque to callers but are not confidential: the token
  exposes sort-key metadata (source-relative media path, filename order bytes,
  modified timestamps, names) to callers who can already read the listing, and
  replay places the token in request URIs where full-URI logs could retain it.
  Do not put secrets or fields the listing does not already expose into the
  token.
- A deleted or filtered-out anchor no longer invalidates a cursor: the next
  page resumes from the stored position, and `StaleCursor` no longer exists.
  Wrong-list, wrong-ordering, and wrong-scope cursors remain rejected.
- Cursors are positions, not snapshots. If another client reorders a
  manual-order gallery between pages, an asset that moved after its saved
  position can appear again; clients recover with a fresh listing. A release
  that changes the cursor payload format is likewise a cutover: tokens from the
  other version are rejected with `invalid_cursor`, so clients restart from
  page one.
- Date-sorted album card queries require a non-NULL date sort key so an album
  whose photos just became unavailable is skipped immediately, even while its
  stored counter is still waiting for a deferred flush.
- Bound cursor values must match the SQL expression type and collation
  (`lower(name)` text, `COALESCE(position, max)` bigint, `path COLLATE "C"`),
  and text fields reject NUL characters during validation. The cursor shape
  and per-list acceptance tests cover that mapping without asserting generated
  SQL text.
