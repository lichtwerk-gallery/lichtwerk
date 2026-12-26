mod paths;
mod plugin;
mod source;

pub(crate) use paths::descriptor_path;
pub(crate) use source::MountCache;
pub use source::{
    check_media_source, check_media_source_live, check_source, open_original, setup_mounts,
};

use crate::{
    State,
    media::{self, MediaKind},
};
use anyhow::{Context, Result, ensure};
use plugin::{Tag, TagScripts};
use source::{
    Mounts, cached_check_mounts, check_mounts, configured_mounts, directory_identity,
    discover_mounts, mount_label, open_directory,
};
use sqlx::{Connection, PgConnection, Postgres, Transaction, types::Json};
use std::{
    collections::{HashMap, HashSet},
    path::Path,
    time::{Duration, UNIX_EPOCH},
};
use tokio::{
    fs,
    time::{sleep, timeout},
};

const SCAN_LOCK: i64 = 709_470_041;
const BATCH: usize = 256;
const MAX_SCAN_FAILURES: i32 = 3;
const DEFAULT_EXCLUDES: &[&str] = &["lost+found", "@eaDir"];
const CATALOG_TABLES: &[&str] = &[
    "media",
    "tags",
    "media_tags",
    "tag_links",
    "tag_covers",
    "previews",
    "cached_previews",
    "scan_lua_covers",
    "scan_lua_descriptions",
];

pub(crate) fn default_excludes() -> Vec<String> {
    DEFAULT_EXCLUDES
        .iter()
        .map(|name| (*name).to_owned())
        .collect()
}

fn is_excluded(name: &str, excludes: &[String]) -> bool {
    name.starts_with('.') || excludes.iter().any(|excluded| excluded == name)
}

pub async fn is_configured<'e>(db: impl sqlx::PgExecutor<'e>) -> sqlx::Result<bool> {
    sqlx::query_scalar!("SELECT EXISTS(SELECT 1 FROM gallery_setup) AS \"configured!\"")
        .fetch_one(db)
        .await
}

async fn is_due<'e>(db: impl sqlx::PgExecutor<'e>, interval: Duration) -> sqlx::Result<bool> {
    sqlx::query_scalar!(
        "SELECT EXISTS(SELECT 1 FROM scans WHERE state IN ('queued','running'))
          OR ($1::double precision > 0 AND COALESCE(
               (SELECT EXTRACT(epoch FROM now() - max(finished_at))::double precision FROM scans),
               $1) >= $1) AS \"due!\"",
        interval.as_secs_f64()
    )
    .fetch_one(db)
    .await
}

pub async fn complete_setup(state: &State, mounts: &Mounts) -> sqlx::Result<()> {
    let mut tx = state.db.begin().await?;
    let inserted = sqlx::query!(
        "INSERT INTO gallery_setup(mounts) VALUES ($1) ON CONFLICT(singleton) DO NOTHING",
        Json(mounts) as _
    )
    .execute(&mut *tx)
    .await?;

    if inserted.rows_affected() != 0 {
        // Record setup and queue its first job together, even in manual scan mode.
        queue(&mut *tx).await?;
    }
    tx.commit().await?;
    state.mounts.invalidate();
    Ok(())
}

pub async fn queue<'e>(db: impl sqlx::PgExecutor<'e>) -> sqlx::Result<i64> {
    sqlx::query_scalar!(
        "INSERT INTO scans DEFAULT VALUES
         ON CONFLICT ((1)) WHERE state IN ('queued','running')
         DO UPDATE SET state = scans.state RETURNING id",
    )
    .fetch_one(db)
    .await
}

pub async fn queue_rebuild(db: &sqlx::PgPool) -> sqlx::Result<Option<i64>> {
    sqlx::query_scalar!(
        "INSERT INTO scans (rebuild) SELECT true
         WHERE NOT EXISTS (SELECT 1 FROM scans WHERE state IN ('queued','running'))
         ON CONFLICT ((1)) WHERE state IN ('queued','running') DO NOTHING RETURNING id",
    )
    .fetch_optional(db)
    .await
}

pub async fn run(state: State) -> Result<()> {
    loop {
        if let Err(error) = tick(&state).await {
            tracing::error!(%error, "Indexer");
        }
        sleep(Duration::from_secs(2)).await;
    }
}

pub(crate) async fn tick(state: &State) -> Result<()> {
    if !is_configured(&state.db).await? {
        return Ok(());
    }
    // Finish counter work left by an interrupted scan even when no new scan is
    // due, so a failed or restarted indexer converges without waiting for the
    // scan interval.
    crate::counters::flush_pending_pool(&state.db).await?;
    // Check for pending work over the pool before detaching: a detached
    // connection is closed afterwards to release the advisory lock, so
    // probing the lock on every tick would force the pool to rebuild a
    // connection every two seconds even while idle.
    if !is_due(&state.db, state.settings.scan_interval).await? {
        return Ok(());
    }
    let mut connection = state.db.acquire().await?.detach();
    let locked: bool =
        sqlx::query_scalar!("SELECT pg_try_advisory_lock($1) AS \"locked!\"", SCAN_LOCK)
            .fetch_one(&mut connection)
            .await?;
    if !locked {
        return Ok(());
    }
    let outcome = run_scan_if_active(state, &mut connection).await;
    warn_sqlx_error(
        crate::counters::flush_pending_pool(&state.db).await,
        "Could not drain pending catalog counters",
    );
    release_scan_lock(&mut connection).await;
    outcome?;
    Ok(())
}

async fn run_scan_if_active(state: &State, connection: &mut PgConnection) -> Result<()> {
    let mut active: Option<i64> =
        sqlx::query_scalar!("SELECT id FROM scans WHERE state IN ('queued','running')")
            .fetch_optional(&mut *connection)
            .await?;
    if active.is_none() && !state.settings.scan_interval.is_zero() {
        let age: Option<f64> = sqlx::query_scalar!(
            "SELECT EXTRACT(epoch FROM now() - max(finished_at))::double precision FROM scans",
        )
        .fetch_one(&mut *connection)
        .await?;
        if age.is_none_or(|value| value >= state.settings.scan_interval.as_secs_f64()) {
            active = Some(queue(&mut *connection).await?);
        }
    }
    if let Some(id) = active {
        let result = scan(state, connection, id).await;
        state.mounts.invalidate();
        if let Err(error) = result {
            if error.downcast_ref::<sqlx::Error>().is_some() {
                let failures: i32 = sqlx::query_scalar!(
                    "UPDATE scans SET failures=failures+1 WHERE id=$1 RETURNING failures",
                    id
                )
                .fetch_one(&mut *connection)
                .await?;
                if failures < MAX_SCAN_FAILURES {
                    let _ = crate::counters::flush_pending_pool(&state.db).await;
                    release_scan_lock(connection).await;
                    return Err(error);
                }
            }
            tracing::warn!(id, %error, "Media scan failed");
            sqlx::query!(
                "WITH discarded AS (DELETE FROM scan_dirs WHERE scan_id=$1),
                  discarded_covers AS (DELETE FROM scan_lua_covers WHERE scan_id=$1),
                  discarded_descriptions AS (DELETE FROM scan_lua_descriptions WHERE scan_id=$1)
             UPDATE scans SET state='failed', error=$2, finished_at=now() WHERE id=$1",
                id,
                format!("{error:#}")
            )
            .execute(&mut *connection)
            .await?;
            warn_sqlx_error(
                drop_rebuild_schemas(&mut *connection, None).await,
                "Could not drop rebuild catalog schemas",
            );
        }
    }
    Ok(())
}

async fn release_scan_lock(connection: &mut PgConnection) {
    let _ = sqlx::query("SELECT pg_advisory_unlock($1)")
        .bind(SCAN_LOCK)
        .execute(connection)
        .await;
}

async fn scan(state: &State, connection: &mut PgConnection, id: i64) -> Result<()> {
    let expected = configured_mounts(&mut *connection)
        .await?
        .map(|mounts| mounts.0)
        .unwrap_or_default();
    let mounts = check_mounts(state, &expected).await?;
    let roots: Vec<_> = mounts.keys().cloned().collect();
    // Persist the mount layout and initial directories together for interrupted scans.
    sqlx::query!(
        "WITH started AS (
           UPDATE scans SET state='running', source_mounts=$2 WHERE id=$1 AND state='queued' RETURNING id
         )
         INSERT INTO scan_dirs (scan_id,path) SELECT id,unnest($3::text[]) FROM started",
        id,
        Json(&mounts) as _,
        &roots
    )
    .execute(&mut *connection)
    .await?;
    let pinned = sqlx::query!(
        "SELECT source_mounts AS \"source_mounts: Json<Mounts>\",rebuild FROM scans WHERE id=$1",
        id
    )
    .fetch_one(&mut *connection)
    .await?;
    ensure!(
        pinned.source_mounts.as_ref().map(|value| &value.0) == Some(&mounts),
        "Media mounts changed during an interrupted scan. Start a new scan."
    );

    let scripts = TagScripts::load(
        state.settings.scan_plugins_config.as_deref(),
        state.settings.tag_script.as_deref(),
        &state.settings.source,
    )
    .await?;
    let revision = sqlx::query!(
        "UPDATE scans SET lua_revision=COALESCE(lua_revision,$2)
         WHERE id=$1 AND (lua_revision IS NULL OR lua_revision=$2)",
        id,
        &scripts.revision
    )
    .execute(&mut *connection)
    .await?;
    ensure!(
        revision.rows_affected() == 1,
        "Scan plugins changed during an interrupted scan. Start a new scan."
    );
    if pinned.rebuild {
        // Scan into a staging catalog so the previous catalog stays writable
        // while a rebuild runs, then swap both catalogs atomically at publish.
        let schema = prepare_rebuild(connection, id).await?;
        scan_catalog(state, connection, id, &mounts, &scripts, Some(&schema)).await?;
    } else {
        // Collect affected counter tags in the durable pending set during the
        // scan and drain them in batches; triggers compute manual edits live.
        sqlx::query("SET gallery.defer_counters = 'on'")
            .execute(&mut *connection)
            .await?;
        let result = scan_catalog(state, connection, id, &mounts, &scripts, None).await;
        let _ = sqlx::query("RESET gallery.defer_counters")
            .execute(&mut *connection)
            .await;
        result?;
    }
    Ok(())
}

fn warn_sqlx_error<T>(result: sqlx::Result<T>, message: &str) {
    if let Err(error) = result {
        tracing::warn!(%error, "{}", message);
    }
}

fn quote_identifier(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

fn catalog_table(schema: &str, table: &str) -> String {
    format!("{}.{}", quote_identifier(schema), quote_identifier(table))
}

async fn drop_rebuild_schemas(
    connection: &mut PgConnection,
    keep: Option<&str>,
) -> sqlx::Result<()> {
    let schemas: Vec<String> = sqlx::query_scalar!(
        "SELECT nspname FROM pg_namespace
         WHERE nspname ~ '^rebuild_catalog_(old_)?[0-9]+$' ORDER BY nspname"
    )
    .fetch_all(&mut *connection)
    .await?;
    for schema in schemas {
        if keep == Some(schema.as_str()) {
            continue;
        }
        sqlx::query(&format!(
            "DROP SCHEMA IF EXISTS {} CASCADE",
            quote_identifier(&schema)
        ))
        .execute(&mut *connection)
        .await?;
    }
    Ok(())
}

async fn prepare_rebuild(connection: &mut PgConnection, scan: i64) -> sqlx::Result<String> {
    let schema = format!("rebuild_catalog_{scan}");
    let exists: bool = sqlx::query_scalar!(
        "SELECT EXISTS(SELECT 1 FROM pg_namespace WHERE nspname=$1) AS \"exists!\"",
        schema.as_str()
    )
    .fetch_one(&mut *connection)
    .await?;
    if !exists {
        let mut transaction = connection.begin().await?;
        create_rebuild_catalog(&mut transaction, &schema).await?;
        transaction.commit().await?;
    }
    sqlx::query(&format!(
        "SET search_path TO {}, public",
        quote_identifier(&schema)
    ))
    .execute(&mut *connection)
    .await?;
    drop_rebuild_schemas(connection, Some(&schema)).await?;
    Ok(schema)
}

/// Creates an empty staging catalog whose tables copy the visible catalog's
/// checks, indexes, defaults, and foreign keys, with ID sequences kept ahead
/// of the visible ones.
async fn create_rebuild_catalog(
    transaction: &mut Transaction<'_, Postgres>,
    schema: &str,
) -> sqlx::Result<()> {
    sqlx::query(&format!("CREATE SCHEMA {}", quote_identifier(schema)))
        .execute(&mut **transaction)
        .await?;
    for table in CATALOG_TABLES {
        sqlx::query(&format!(
            "CREATE TABLE {} (LIKE public.{} INCLUDING ALL)",
            catalog_table(schema, table),
            quote_identifier(table)
        ))
        .execute(&mut **transaction)
        .await?;
    }
    replay_foreign_keys(transaction, schema).await?;
    advance_staging_sequences(transaction, schema).await?;
    Ok(())
}

/// Copies foreign-key definitions from public onto the staging tables.
/// LIKE copies checks, indexes, and defaults but not foreign keys.
/// Read their definitions with public on the search path so
/// pg_get_constraintdef emits unqualified table references, then replay
/// them with the staging schema first on the search path: catalog
/// tables resolve to their staging copies while outside tables such as
/// scans stay public.
async fn replay_foreign_keys(
    transaction: &mut Transaction<'_, Postgres>,
    schema: &str,
) -> sqlx::Result<()> {
    let table_names: Vec<String> = CATALOG_TABLES
        .iter()
        .map(|table| (*table).to_owned())
        .collect();
    sqlx::query("SET LOCAL search_path = public")
        .execute(&mut **transaction)
        .await?;
    let constraints: Vec<Constraint> = sqlx::query_as!(
        Constraint,
        "SELECT c.relname::text AS \"relname!\", con.conname::text AS \"conname!\",
                    pg_get_constraintdef(con.oid) AS \"definition!\"
             FROM pg_constraint con
             JOIN pg_class c ON c.oid = con.conrelid
             JOIN pg_namespace n ON n.oid = c.relnamespace
             WHERE n.nspname = 'public' AND con.contype = 'f'
               AND c.relname = ANY($1)
             ORDER BY c.relname, con.conname",
        &table_names
    )
    .fetch_all(&mut **transaction)
    .await?;
    sqlx::query(&format!(
        "SET LOCAL search_path TO {}, public",
        quote_identifier(schema)
    ))
    .execute(&mut **transaction)
    .await?;
    for constraint in constraints {
        sqlx::query(&format!(
            "ALTER TABLE {} ADD CONSTRAINT {} {}",
            catalog_table(schema, &constraint.relname),
            quote_identifier(&constraint.conname),
            constraint.definition
        ))
        .execute(&mut **transaction)
        .await?;
    }
    Ok(())
}

/// Advances the staging ID sequences past the visible catalog so old preview
/// URLs and cache entries cannot resolve to new files after the swap.
async fn advance_staging_sequences(
    transaction: &mut Transaction<'_, Postgres>,
    schema: &str,
) -> sqlx::Result<()> {
    for table in ["media", "tags"] {
        let sequence = format!("{schema}.{table}_id_seq");
        let _: i64 = sqlx::query_scalar(&format!(
            "SELECT setval($1::regclass,
                COALESCE((SELECT last_value + CASE WHEN is_called THEN 1 ELSE 0 END
                          FROM public.{table}_id_seq), 1), false)"
        ))
        .bind(sequence)
        .fetch_one(&mut **transaction)
        .await?;
    }
    Ok(())
}

async fn publish_rebuild_catalog(
    connection: &mut PgConnection,
    scan: i64,
    schema: &str,
) -> sqlx::Result<()> {
    let old_schema = format!("rebuild_catalog_old_{scan}");
    sqlx::query(&format!("CREATE SCHEMA {}", quote_identifier(&old_schema)))
        .execute(&mut *connection)
        .await?;
    let mut locked = Vec::with_capacity(CATALOG_TABLES.len() * 2);
    for table in CATALOG_TABLES {
        locked.push(catalog_table("public", table));
        locked.push(catalog_table(schema, table));
    }
    sqlx::query(&format!(
        "LOCK TABLE {} IN ACCESS EXCLUSIVE MODE",
        locked.join(", ")
    ))
    .execute(&mut *connection)
    .await?;
    // Retirement runs under the same lock so previews written during the scan
    // are scheduled for deletion with the rest of the old cache rows.
    sqlx::query!(
        "INSERT INTO public.retired_previews (media_id,version,variant,file_suffix)
         SELECT media_id,version,variant,file_suffix FROM public.cached_previews
         ON CONFLICT DO NOTHING"
    )
    .execute(&mut *connection)
    .await?;
    sqlx::query("DROP VIEW public.media_tag_assignments,public.tag_assignments")
        .execute(&mut *connection)
        .await?;
    for table in CATALOG_TABLES {
        sqlx::query(&format!(
            "ALTER TABLE {} SET SCHEMA {}",
            catalog_table("public", table),
            quote_identifier(&old_schema)
        ))
        .execute(&mut *connection)
        .await?;
    }
    for table in CATALOG_TABLES {
        sqlx::query(&format!(
            "ALTER TABLE {} SET SCHEMA public",
            catalog_table(schema, table)
        ))
        .execute(&mut *connection)
        .await?;
    }
    sqlx::query("SELECT public.install_catalog_views()")
        .execute(&mut *connection)
        .await?;
    sqlx::query("SELECT public.install_catalog_counter_triggers()")
        .execute(&mut *connection)
        .await?;
    Ok(())
}

/// How a scan keeps derived tag counters current. Live scans defer counter
/// updates and drain the pending set between batches; rebuild scans refresh
/// all counters before they publish the staging catalog.
#[derive(Clone, Copy)]
enum CounterFlush {
    BetweenBatches,
    AtPublish,
}

async fn scan_catalog(
    state: &State,
    connection: &mut PgConnection,
    id: i64,
    mounts: &Mounts,
    scripts: &TagScripts,
    staging: Option<&str>,
) -> Result<()> {
    let script = scripts.active().then_some(scripts);
    let counters = if staging.is_none() {
        CounterFlush::BetweenBatches
    } else {
        CounterFlush::AtPublish
    };
    scan_directories(state, connection, id, mounts, script, counters).await?;
    if let Some(schema) = staging {
        ensure_source_readable(connection, id).await?;
        finish_scan(state, connection, id, mounts, script, Some(schema)).await?;
        warn_sqlx_error(
            drop_rebuild_schemas(connection, None).await,
            "Could not drop rebuild catalog schemas",
        );
    } else {
        finish_scan(state, connection, id, mounts, script, None).await?;
        crate::counters::flush_pending(connection).await?;
    }
    Ok(())
}

/// Confirms the source mounts and walks every directory recorded for the scan.
async fn scan_directories(
    state: &State,
    connection: &mut PgConnection,
    id: i64,
    mounts: &Mounts,
    script: Option<&TagScripts>,
    counters: CounterFlush,
) -> Result<()> {
    let mounted_roots = !mounts.contains_key("");
    while let Some(path) = sqlx::query_scalar!(
        "SELECT path FROM scan_dirs WHERE scan_id=$1 ORDER BY path LIMIT 1",
        id
    )
    .fetch_optional(&mut *connection)
    .await?
    {
        let name = if mounted_roots {
            path.split('/').next().unwrap_or_default()
        } else {
            ""
        };
        verify_directory_mount(state, mounts, name).await?;
        let folder = if state.settings.scan_plugins_only {
            // Plugin-only mode disables built-in person and album classification,
            // including fallback for empty plugin results.
            Folder {
                person: None,
                album: None,
            }
        } else {
            Folder::from_path(&path, mounted_roots)
        };
        let mut directory = DirectoryClassification::new(folder);
        visit(
            state,
            connection,
            id,
            &path,
            &mut directory,
            script,
            counters,
        )
        .await
        .with_context(|| format!("Could not finish scanning directory {path}"))?;
    }
    Ok(())
}

async fn verify_directory_mount(state: &State, mounts: &Mounts, name: &str) -> Result<()> {
    let identity = timeout(Duration::from_secs(5), directory_identity(state, name))
        .await
        .context("Checking the media mount timed out")??;
    ensure!(
        mounts.get(name) == Some(&identity),
        "Media mount has changed: {}",
        mount_label(name)
    );
    Ok(())
}

/// Fails a rebuild when any source entry or directory could not be read.
async fn ensure_source_readable(connection: &mut PgConnection, id: i64) -> Result<()> {
    if let Some(skipped) = sqlx::query!(
        "SELECT path,error FROM scan_skips WHERE scan_id=$1 ORDER BY path LIMIT 1",
        id
    )
    .fetch_optional(&mut *connection)
    .await?
    {
        anyhow::bail!(
            "Could not rebuild the catalog because a source entry was unreadable: {}: {}",
            skipped.path,
            skipped.error
        );
    }
    Ok(())
}

/// Publishes the scanned catalog: imported Lua covers, the final directory
/// list, completion, and the optional staging swap, in one transaction.
async fn finish_scan(
    state: &State,
    connection: &mut PgConnection,
    id: i64,
    mounts: &Mounts,
    script: Option<&TagScripts>,
    staging: Option<&str>,
) -> Result<()> {
    let mut tx = connection.begin().await?;
    if let Some(script) = script {
        publish_lua_covers(&mut tx, id, script).await?;
    }
    ensure!(
        discover_mounts(state).await? == *mounts,
        "Media mounts changed during the scan. Start a new scan."
    );
    mark_scan_complete(&mut tx, id, mounts).await?;
    crate::tag_media::promote_named_covers(&mut tx, None).await?;
    if let Some(schema) = staging {
        crate::counters::refresh_all(&mut tx).await?;
        publish_rebuild_catalog(&mut tx, id, schema).await?;
    }
    tx.commit().await?;
    Ok(())
}

async fn mark_scan_complete(
    connection: &mut PgConnection,
    id: i64,
    mounts: &Mounts,
) -> sqlx::Result<()> {
    // Unseen files are only marked unavailable: rows and assignments remain so
    // a file returning to the same path regains them. Subtrees that could not
    // be read during this scan are excluded from that reconciliation.
    sqlx::query!(
        "WITH missing AS (
           UPDATE media m SET available=false
           WHERE m.available AND m.last_scan<>$1
             AND NOT EXISTS (
               SELECT 1 FROM scan_skips s
               WHERE s.scan_id=$1
                 AND (s.path='' OR m.path=s.path OR starts_with(m.path, s.path || '/'))
             )
         ),
         clear_covers AS (DELETE FROM scan_lua_covers WHERE scan_id=$1),
         descriptions AS (
           DELETE FROM scan_lua_descriptions WHERE scan_id=$1 RETURNING tag_id,description
         ),
         publish_descriptions AS (
           UPDATE tags t SET lua_description=NULLIF(d.description,'') FROM descriptions d WHERE t.id=d.tag_id AND t.lua_description IS NULL
         ),
         remember_mounts AS (UPDATE gallery_setup SET mounts=$2)
         UPDATE scans SET state='done', finished_at=now() WHERE id=$1",
        id,
        Json(mounts) as _
    )
    .execute(&mut *connection)
    .await?;
    Ok(())
}

async fn publish_lua_covers(
    connection: &mut PgConnection,
    scan: i64,
    script: &TagScripts,
) -> Result<()> {
    let mut after = 0i64;
    loop {
        let rows = sqlx::query!(
            // The LEFT JOIN can leave m.id NULL; sqlx nullability inference
            // misses outer joins, so the "media_id?" override is required.
            "SELECT c.tag_id,c.path,m.id AS \"media_id?\" FROM scan_lua_covers c
             LEFT JOIN media m ON m.path=c.path AND m.last_scan=$1 AND m.available AND m.kind='image'
             WHERE c.scan_id=$1 AND c.tag_id>$2
               AND NOT EXISTS (
                 SELECT 1 FROM tag_covers t WHERE t.tag_id=c.tag_id
                   AND (t.lua_media_id IS NOT NULL OR t.lua_image IS NOT NULL)
               )
             ORDER BY c.tag_id LIMIT 128",
            scan,
            after
        )
        .fetch_all(&mut *connection)
        .await?;
        if rows.is_empty() {
            break;
        }
        for row in rows {
            let (tag, path, media) = (row.tag_id, row.path, row.media_id);
            let image = if media.is_none() {
                let context = format!("Could not read Lua cover {path}");
                Some(script.cover_image(path).await.with_context(|| context)?)
            } else {
                None
            };
            sqlx::query!(
                "INSERT INTO tag_covers(tag_id,lua_media_id,lua_image) VALUES($1,$2,$3)
                 ON CONFLICT(tag_id) DO UPDATE SET lua_media_id=excluded.lua_media_id,lua_image=excluded.lua_image",
                tag,
                media,
                image
            )
            .execute(&mut *connection)
            .await?;
            after = tag;
        }
    }
    Ok(())
}

pub(crate) struct FileEntry {
    pub(crate) path: String,
    pub(crate) name: String,
    pub(crate) kind: MediaKind,
    pub(crate) bytes: i64,
    pub(crate) modified: i64,
    lua_tags: Option<Vec<Tag>>,
    has_plugin_person: bool,
    has_plugin_album: bool,
}

#[derive(sqlx::FromRow)]
struct Constraint {
    relname: String,
    conname: String,
    definition: String,
}

struct Batch {
    files: Vec<FileEntry>,
    directories: Vec<String>,
}

impl Batch {
    fn new() -> Self {
        Self {
            files: Vec::with_capacity(BATCH),
            directories: Vec::with_capacity(BATCH),
        }
    }

    fn full(&self) -> bool {
        self.files.len() == BATCH || self.directories.len() == BATCH
    }

    fn clear(&mut self) {
        self.files.clear();
        self.directories.clear();
    }
}

pub fn kind(name: &str) -> Option<MediaKind> {
    let extension = Path::new(name).extension()?.to_str()?.to_ascii_lowercase();
    match extension.as_str() {
        "jpg" | "jpeg" | "png" | "gif" | "webp" | "avif" | "heic" | "heif" | "tif" | "tiff"
        | "bmp" => Some(MediaKind::Image),
        "mp4" | "m4v" | "mov" | "webm" | "mkv" | "avi" | "wmv" | "mpg" | "mpeg" | "mts" => {
            Some(MediaKind::Video)
        }
        _ => None,
    }
}

async fn record_skip(
    connection: &mut PgConnection,
    scan: i64,
    path: &str,
    error: &anyhow::Error,
) -> sqlx::Result<()> {
    let message = format!("{error:#}");
    tracing::warn!(scan, path, error = %message, "Skipped unreadable source entry");
    sqlx::query!(
        "INSERT INTO scan_skips(scan_id,path,error) VALUES($1,$2,$3)
         ON CONFLICT(scan_id,path) DO UPDATE SET error=excluded.error",
        scan,
        path,
        message.as_str()
    )
    .execute(&mut *connection)
    .await?;
    Ok(())
}

async fn skip_directory(
    connection: &mut PgConnection,
    scan: i64,
    path: &str,
    error: &anyhow::Error,
) -> sqlx::Result<()> {
    record_skip(connection, scan, path, error).await?;
    sqlx::query!(
        "DELETE FROM scan_dirs WHERE scan_id=$1
           AND (path=$2 OR ($2<>'' AND starts_with(path,$2||'/')) OR $2='')",
        scan,
        path
    )
    .execute(&mut *connection)
    .await?;
    Ok(())
}

async fn read_directory(
    connection: &mut PgConnection,
    scan: i64,
    path: &str,
    result: std::io::Result<fs::ReadDir>,
) -> Result<Option<fs::ReadDir>> {
    match result {
        Ok(entries) => Ok(Some(entries)),
        Err(error) => {
            let error =
                anyhow::Error::new(error).context(format!("Could not read directory {path}"));
            skip_directory(connection, scan, path, &error)
                .await
                .context("Could not record a skipped source directory")?;
            Ok(None)
        }
    }
}

async fn next_directory_entry(
    connection: &mut PgConnection,
    scan: i64,
    path: &str,
    result: std::io::Result<Option<fs::DirEntry>>,
) -> Result<Option<Option<fs::DirEntry>>> {
    match result {
        Ok(entry) => Ok(Some(entry)),
        Err(error) => {
            let error =
                anyhow::Error::new(error).context(format!("Could not list directory {path}"));
            skip_directory(connection, scan, path, &error)
                .await
                .context("Could not record a skipped source directory")?;
            Ok(None)
        }
    }
}

async fn checked_entry<T>(
    connection: &mut PgConnection,
    scan: i64,
    relative: &str,
    result: std::io::Result<T>,
) -> Result<Option<T>> {
    match result {
        Ok(value) => Ok(Some(value)),
        Err(error) => {
            record_skip(connection, scan, relative, &anyhow::Error::new(error))
                .await
                .context("Could not record a skipped source entry")?;
            Ok(None)
        }
    }
}

fn join_path(parent: &str, name: &str) -> String {
    if parent.is_empty() {
        name.to_owned()
    } else {
        format!("{parent}/{name}")
    }
}

/// New-file facts resolved before a batch opens its write transaction.
struct TaggedBatch {
    /// A new file falls back to the directory's person tag.
    needs_person: bool,
    /// New files resolved Lua tags to apply after upserting the media rows.
    apply_lua_tags: bool,
}

async fn existing_media_paths(
    connection: &mut PgConnection,
    files: &[FileEntry],
) -> sqlx::Result<HashSet<String>> {
    let paths: Vec<_> = files.iter().map(|file| file.path.as_str()).collect();
    if paths.is_empty() {
        return Ok(HashSet::new());
    }
    Ok(
        sqlx::query_scalar!("SELECT path FROM media WHERE path=ANY($1)", &paths as _)
            .fetch_all(&mut *connection)
            .await?
            .into_iter()
            .collect(),
    )
}

async fn tag_new_files(
    script: Option<&TagScripts>,
    folder: &Folder,
    files: &mut [FileEntry],
    existing: &HashSet<String>,
) -> Result<TaggedBatch> {
    let mut has_new_files = false;
    let mut needs_person = false;
    for file in files {
        // A catalog entry at this path, even if unavailable, already owns
        // its assignments. Only a new path is eligible for Lua import.
        if existing.contains(&file.path) {
            continue;
        }
        has_new_files = true;
        let tags = if let Some(script) = script {
            script
                .tags(&file.path, &file.name, file.kind)
                .await
                .with_context(|| format!("Could not evaluate Lua tags for {}", file.path))?
        } else {
            Vec::new()
        };
        file.has_plugin_person = tags.iter().any(|tag| tag.namespace == "person");
        file.has_plugin_album = tags.iter().any(|tag| tag.namespace == "album");
        if script.is_some() {
            file.lua_tags = Some(tags);
        }
        needs_person |= !file.has_plugin_person && folder.person.is_some();
    }
    Ok(TaggedBatch {
        needs_person,
        apply_lua_tags: has_new_files && script.is_some(),
    })
}

async fn flush_batch(
    connection: &mut PgConnection,
    scan: i64,
    directory: &mut DirectoryClassification,
    batch: &mut Batch,
    script: Option<&TagScripts>,
    counters: CounterFlush,
) -> Result<i64> {
    let existing = existing_media_paths(connection, &batch.files).await?;
    let tagged = tag_new_files(script, &directory.folder, &mut batch.files, &existing).await?;
    if batch.files.is_empty() && batch.directories.is_empty() {
        return Ok(0);
    }
    let mut tx = connection.begin().await?;
    write_batch(&mut tx, scan, directory, batch, &existing, &tagged).await?;
    tx.commit().await?;
    if matches!(counters, CounterFlush::BetweenBatches) {
        crate::counters::flush_pending_if_needed(connection).await?;
    }
    Ok(i64::try_from(batch.files.len())?)
}

async fn write_batch(
    connection: &mut PgConnection,
    scan: i64,
    directory: &mut DirectoryClassification,
    batch: &Batch,
    existing: &HashSet<String>,
    tagged: &TaggedBatch,
) -> Result<()> {
    let folder = directory.folder.clone();
    // Resolve folder identities only for namespaces that at least one media
    // file in this batch needs to take from the built-in fallback.
    let resolved_person = if tagged.needs_person {
        directory.ensure_person(connection).await?
    } else {
        directory.person_cached()
    };
    if !batch.directories.is_empty() {
        sqlx::query!(
            "INSERT INTO scan_dirs SELECT $1,unnest($2::text[]) ON CONFLICT DO NOTHING",
            scan,
            &batch.directories
        )
        .execute(&mut *connection)
        .await?;
    }
    if batch.files.is_empty() {
        return Ok(());
    }
    let persons: Vec<i64> = batch
        .files
        .iter()
        .map(|file| {
            if !existing.contains(&file.path) && folder.person.is_some() && !file.has_plugin_person
            {
                resolved_person.unwrap_or(0)
            } else {
                0
            }
        })
        .collect();
    let mut albums = Vec::with_capacity(batch.files.len());
    let mut sites = Vec::with_capacity(batch.files.len());
    for file in &batch.files {
        if existing.contains(&file.path) {
            sites.push(0);
            albums.push(0);
            continue;
        }
        let mut site_tags = file
            .lua_tags
            .iter()
            .flatten()
            .filter(|tag| tag.namespace == "site");
        let site = if let Some(tag) = site_tags.next() {
            ensure!(
                site_tags.all(|other| other.key == tag.key),
                "Media {} has more than one Site",
                file.path
            );
            Some(directory.ensure_site(connection, tag).await?)
        } else {
            None
        };
        sites.push(site.unwrap_or(0));
        let album = if !file.has_plugin_album && folder.album.is_some() {
            directory
                .ensure_album(connection, resolved_person, site)
                .await?
        } else {
            None
        };
        albums.push(album.unwrap_or(0));
    }
    media::reconcile_scan_batch(connection, scan, &persons, &albums, &sites, &batch.files).await?;
    if tagged.apply_lua_tags {
        apply_lua_tags(connection, scan, &batch.files).await?;
    }
    Ok(())
}

/// One classified entry of a scanned directory.
enum ClassifiedEntry {
    Directory(String),
    File(FileEntry),
}

async fn classify_entry(
    state: &State,
    connection: &mut PgConnection,
    id: i64,
    path: &str,
    entry: fs::DirEntry,
) -> Result<Option<ClassifiedEntry>> {
    let Ok(name) = entry.file_name().into_string() else {
        tracing::warn!(
            directory = path,
            "Skipped a source entry with a non-UTF-8 name"
        );
        return Ok(None);
    };
    if is_excluded(&name, &state.settings.scan_excludes) {
        return Ok(None);
    }
    let relative = join_path(path, &name);
    let Some(entry_type) =
        checked_entry(connection, id, &relative, entry.file_type().await).await?
    else {
        return Ok(None);
    };
    if !entry_type.is_dir() && !entry_type.is_file() {
        return Ok(None);
    }
    if entry_type.is_dir() {
        return Ok(Some(ClassifiedEntry::Directory(relative)));
    }
    let Some(kind) = kind(&name) else {
        return Ok(None);
    };
    let Some(metadata) = checked_entry(connection, id, &relative, entry.metadata().await).await?
    else {
        return Ok(None);
    };
    let Some(time) = checked_entry(connection, id, &relative, metadata.modified()).await? else {
        return Ok(None);
    };
    let nanos = match time.duration_since(UNIX_EPOCH) {
        Ok(value) => value.as_nanos() as i128,
        Err(error) => -(error.duration().as_nanos() as i128),
    };
    Ok(Some(ClassifiedEntry::File(FileEntry {
        path: relative,
        name,
        kind,
        bytes: i64::try_from(metadata.len())?,
        modified: i64::try_from(nanos)?,
        lua_tags: None,
        has_plugin_person: false,
        has_plugin_album: false,
    })))
}

async fn visit(
    state: &State,
    connection: &mut PgConnection,
    id: i64,
    path: &str,
    directory: &mut DirectoryClassification,
    script: Option<&TagScripts>,
    counters: CounterFlush,
) -> Result<()> {
    let Some(mut entries) = open_visit_directory(state, connection, id, path).await? else {
        return Ok(());
    };
    let mut batch = Batch::new();
    let mut count = 0i64;

    loop {
        let Some(entry) =
            next_directory_entry(connection, id, path, entries.next_entry().await).await?
        else {
            return Ok(());
        };
        let Some(entry) = entry else {
            break;
        };
        match classify_entry(state, connection, id, path, entry).await? {
            Some(ClassifiedEntry::Directory(relative)) => batch.directories.push(relative),
            Some(ClassifiedEntry::File(file)) => batch.files.push(file),
            None => continue,
        }
        if batch.full() {
            count += flush_batch(connection, id, directory, &mut batch, script, counters).await?;
            batch.clear();
        }
    }
    count += flush_batch(connection, id, directory, &mut batch, script, counters).await?;
    finish_directory(connection, id, path, count).await?;
    Ok(())
}

async fn open_visit_directory(
    state: &State,
    connection: &mut PgConnection,
    id: i64,
    path: &str,
) -> Result<Option<fs::ReadDir>> {
    let directory = match open_directory(state, path).await {
        Ok(directory) => directory,
        Err(error) => {
            skip_directory(connection, id, path, &error)
                .await
                .context("Could not record a skipped source directory")?;
            return Ok(None);
        }
    };
    read_directory(
        connection,
        id,
        path,
        fs::read_dir(descriptor_path(&directory)).await,
    )
    .await
}

async fn finish_directory(
    connection: &mut PgConnection,
    id: i64,
    path: &str,
    count: i64,
) -> sqlx::Result<()> {
    sqlx::query!(
        "WITH removed AS (DELETE FROM scan_dirs WHERE scan_id=$1 AND path=$2 RETURNING scan_id)
         UPDATE scans SET files=files+$3,directories=directories+1 WHERE id IN (SELECT scan_id FROM removed)",
        id,
        path,
        count
    )
    .execute(connection)
    .await?;
    Ok(())
}

// Folder-derived classification identity for a directory. The database tags
// are resolved lazily and cached within that directory's scan context.
#[derive(Clone)]
struct FolderPerson {
    name: String,
    key: String,
}

#[derive(Clone)]
struct FolderAlbum {
    name: String,
    path: String,
}

#[derive(Clone)]
struct Folder {
    person: Option<FolderPerson>,
    album: Option<FolderAlbum>,
}

impl Folder {
    fn from_path(path: &str, mounted_roots: bool) -> Self {
        let relative = if mounted_roots {
            path.split_once('/').map_or("", |(_, relative)| relative)
        } else {
            path
        };
        if relative.is_empty() {
            return Self {
                person: None,
                album: None,
            };
        }
        let mut names = relative.split('/');
        let Some(person) = names.next().filter(|name| !name.is_empty()) else {
            return Self {
                person: None,
                album: None,
            };
        };
        let key = format!("name:{}", person.to_lowercase());
        let album = names.next().filter(|name| !name.is_empty()).map(|album| {
            let path = if mounted_roots {
                let mount = path.split_once('/').map_or("", |(mount, _)| mount);
                format!("{mount}/{person}/{album}")
            } else {
                format!("{person}/{album}")
            };
            FolderAlbum {
                name: album.to_owned(),
                path,
            }
        });
        Self {
            person: Some(FolderPerson {
                name: person.to_owned(),
                key,
            }),
            album,
        }
    }
}

struct DirectoryClassification {
    folder: Folder,
    person: Option<Option<i64>>,
    albums: HashMap<Option<i64>, Option<i64>>,
    sites: HashMap<String, i64>,
}

impl DirectoryClassification {
    fn new(folder: Folder) -> Self {
        Self {
            person: folder.person.is_none().then_some(None),
            albums: HashMap::new(),
            sites: HashMap::new(),
            folder,
        }
    }

    fn person_cached(&self) -> Option<i64> {
        self.person.flatten()
    }

    async fn ensure_person(&mut self, connection: &mut PgConnection) -> sqlx::Result<Option<i64>> {
        if let Some(id) = self.person {
            return Ok(id);
        }
        let Some(folder) = self.folder.person.clone() else {
            self.person = Some(None);
            return Ok(None);
        };
        let id = resolve_person(connection, &folder).await?;
        self.person = Some(Some(id));
        Ok(Some(id))
    }

    async fn ensure_site(&mut self, connection: &mut PgConnection, tag: &Tag) -> sqlx::Result<i64> {
        if let Some(id) = self.sites.get(&tag.key) {
            return Ok(*id);
        }
        let id = sqlx::query_scalar(
            "INSERT INTO tags(namespace,name,tag_key) VALUES('site',$1,$2)
             ON CONFLICT(namespace,site_id,tag_key) DO UPDATE SET tag_key=excluded.tag_key
             RETURNING id",
        )
        .bind(&tag.name)
        .bind(&tag.key)
        .fetch_one(connection)
        .await?;
        self.sites.insert(tag.key.clone(), id);
        Ok(id)
    }

    async fn ensure_album(
        &mut self,
        connection: &mut PgConnection,
        person: Option<i64>,
        site: Option<i64>,
    ) -> sqlx::Result<Option<i64>> {
        if let Some(id) = self.albums.get(&site) {
            return Ok(*id);
        }
        let id = if let Some(folder) = self.folder.album.as_ref() {
            Some(resolve_album(connection, folder, person, site).await?)
        } else {
            None
        };
        self.albums.insert(site, id);
        Ok(id)
    }
}

async fn resolve_person(connection: &mut PgConnection, person: &FolderPerson) -> sqlx::Result<i64> {
    // Lowercase tag keys merge folders such as "Anna" and "anna" into one
    // person. source_key keeps that folder identity when the display name is
    // renamed later, so a scan resolves the renamed tag again.
    let existing: Option<i64> = sqlx::query_scalar(
        "SELECT id FROM tags
         WHERE namespace='person' AND (source_key=$1 OR tag_key=$1)
         ORDER BY (source_key=$1) DESC, id LIMIT 1",
    )
    .bind(&person.key)
    .fetch_optional(&mut *connection)
    .await?;
    if let Some(id) = existing {
        sqlx::query_scalar(
            "UPDATE tags SET source_key=COALESCE(source_key,$2) WHERE id=$1 RETURNING id",
        )
        .bind(id)
        .bind(&person.key)
        .fetch_one(&mut *connection)
        .await
    } else {
        sqlx::query_scalar(
            "INSERT INTO tags(namespace,name,tag_key,source_key) VALUES('person',$1,$2,$2)
             ON CONFLICT(namespace,site_id,tag_key) DO UPDATE
               SET source_key=COALESCE(tags.source_key,EXCLUDED.source_key)
             RETURNING id",
        )
        .bind(&person.name)
        .bind(&person.key)
        .fetch_one(&mut *connection)
        .await
    }
}

async fn resolve_album(
    connection: &mut PgConnection,
    album: &FolderAlbum,
    person: Option<i64>,
    site: Option<i64>,
) -> sqlx::Result<i64> {
    let key = format!("path:{}", album.path);
    sqlx::query_scalar(
        "INSERT INTO tags(namespace,tag_key,source_path,name,source_person_id,site_id)
         VALUES('album',$1,$2,$3,$4,$5)
         ON CONFLICT(namespace,site_id,tag_key) DO UPDATE SET tag_key=excluded.tag_key
         RETURNING id",
    )
    .bind(&key)
    .bind(&album.path)
    .bind(&album.name)
    .bind(person)
    .bind(site)
    .fetch_one(&mut *connection)
    .await
}

async fn apply_lua_tags(
    connection: &mut PgConnection,
    scan: i64,
    files: &[FileEntry],
) -> sqlx::Result<()> {
    #[derive(serde::Serialize)]
    struct Assignment<'a> {
        path: &'a str,
        #[serde(flatten)]
        tag: &'a Tag,
    }

    let assignments: Vec<_> = files
        .iter()
        .flat_map(|file| {
            file.lua_tags.iter().flatten().map(|tag| Assignment {
                path: &file.path,
                tag,
            })
        })
        .collect();
    if assignments.is_empty() {
        return Ok(());
    }
    sqlx::query(
        "WITH raw AS (
           SELECT * FROM jsonb_to_recordset($1::jsonb) AS a(path text,namespace text,name text,key text,image text,description text,plugin_priority integer)
         ), input AS (
           SELECT a.*,m.id AS media_id,m.site_key,
                  CASE WHEN a.namespace='album' THEN m.site_id END AS site_id
           FROM raw a JOIN media m ON m.path=a.path
         ), tags_written AS (
           INSERT INTO tags(namespace,name,tag_key,site_id)
           SELECT DISTINCT ON (namespace,key,site_id) namespace,name,key,site_id FROM input
           ORDER BY namespace,key,site_id,name COLLATE \"C\"
           ON CONFLICT(namespace,site_id,tag_key) DO UPDATE SET tag_key=excluded.tag_key
           RETURNING id,namespace,tag_key,site_id
         ), desired AS (
           SELECT DISTINCT a.media_id,t.id AS tag_id,t.namespace,
             CASE WHEN t.namespace='album' THEN a.site_key END AS album_site_key
           FROM input a JOIN tags_written t ON (t.namespace,t.tag_key)=(a.namespace,a.key)
             AND t.site_id IS NOT DISTINCT FROM a.site_id
           WHERE t.namespace<>'site' 
         ), covers AS (
           INSERT INTO scan_lua_covers(scan_id,tag_id,path,plugin_priority)
           SELECT DISTINCT ON (t.id) $2,t.id,a.image,a.plugin_priority FROM input a
           JOIN tags_written t ON (t.namespace,t.tag_key)=(a.namespace,a.key)
             AND t.site_id IS NOT DISTINCT FROM a.site_id
           WHERE a.image IS NOT NULL ORDER BY t.id,a.plugin_priority DESC,a.image COLLATE \"C\"
           ON CONFLICT(scan_id,tag_id) DO UPDATE SET path=excluded.path, plugin_priority=excluded.plugin_priority
             WHERE scan_lua_source_wins(excluded.plugin_priority, excluded.path,
                                        scan_lua_covers.plugin_priority, scan_lua_covers.path)
         ), descriptions AS (
           INSERT INTO scan_lua_descriptions(scan_id,tag_id,description,plugin_priority)
           SELECT DISTINCT ON (t.id) $2,t.id,a.description,a.plugin_priority FROM input a
           JOIN tags_written t ON (t.namespace,t.tag_key)=(a.namespace,a.key)
             AND t.site_id IS NOT DISTINCT FROM a.site_id
           WHERE a.description IS NOT NULL
           ORDER BY t.id,a.plugin_priority DESC,a.description COLLATE \"C\"
           ON CONFLICT(scan_id,tag_id) DO UPDATE SET
             description=excluded.description, plugin_priority=excluded.plugin_priority
             WHERE scan_lua_source_wins(excluded.plugin_priority, excluded.description,
                                        scan_lua_descriptions.plugin_priority, scan_lua_descriptions.description)
         )
         INSERT INTO media_tags(media_id,tag_id,tag_namespace,album_site_key,imported,lua_managed)
         SELECT media_id,tag_id,namespace,album_site_key,true,true FROM desired ON CONFLICT DO NOTHING",
    )
    .bind(sqlx::types::Json(assignments))
    .bind(scan)
    .execute(connection)
    .await?;
    Ok(())
}

pub async fn status(state: &State) -> Result<serde_json::Value> {
    let row = sqlx::query!(
        "SELECT id,state,files,directories,error,rebuild FROM scans ORDER BY id DESC LIMIT 1"
    )
    .fetch_optional(&state.db)
    .await?;
    let scan_id = row.as_ref().map(|row| row.id);
    let mut status = row.map_or_else(
        || serde_json::json!({"state":"idle"}),
        |row| {
            serde_json::json!({
                "id":row.id, "state":row.state, "files":row.files,
                "directories":row.directories, "error":row.error, "rebuild":row.rebuild
            })
        },
    );
    let skipped = match scan_id {
        Some(id) => sqlx::query!(
            "SELECT path,error FROM scan_skips WHERE scan_id=$1 ORDER BY path",
            id
        )
        .fetch_all(&state.db)
        .await?
        .into_iter()
        .map(|row| serde_json::json!({"path": row.path, "error": row.error}))
        .collect(),
        None => Vec::new(),
    };
    status["skipped"] = serde_json::Value::Array(skipped);
    let expected = configured_mounts(&state.db).await?;
    status["setup_complete"] = expected.is_some().into();
    status["source_online"] =
        cached_check_mounts(state, &expected.map(|mounts| mounts.0).unwrap_or_default())
            .await
            .is_ok()
            .into();
    Ok(status)
}

#[cfg(test)]
mod tests {
    use super::{Folder, MediaKind, default_excludes, is_excluded, kind};

    #[test]
    fn resolves_folder_identity_for_people_albums_nested_directories_and_mounts() {
        let root = Folder::from_path("", false);
        assert!(root.person.is_none() && root.album.is_none());

        let person = Folder::from_path("Ada", false);
        assert_eq!(person.person.expect("person").key, "name:ada");
        assert!(person.album.is_none());

        let album = Folder::from_path("Ada/Trip/Extras", false);
        assert_eq!(album.person.expect("person").name, "Ada");
        let album = album.album.expect("album");
        assert_eq!(album.name, "Trip");
        assert_eq!(album.path, "Ada/Trip");

        let mounted = Folder::from_path("m1/Ada/Trip/Extras", true);
        assert_eq!(mounted.person.expect("person").name, "Ada");
        assert_eq!(mounted.album.expect("album").path, "m1/Ada/Trip");

        let mount_root = Folder::from_path("m1", true);
        assert!(mount_root.person.is_none() && mount_root.album.is_none());

        let leading_slash = Folder::from_path("/Trip", false);
        assert!(leading_slash.person.is_none() && leading_slash.album.is_none());
        let empty_mount_root = Folder::from_path("m1//Trip", true);
        assert!(empty_mount_root.person.is_none() && empty_mount_root.album.is_none());
    }

    #[test]
    fn classifies_supported_extensions_case_insensitively() {
        assert_eq!(kind("person/album/01.HEIC"), Some(MediaKind::Image));
        assert_eq!(kind("person/album/02.Mp4"), Some(MediaKind::Video));
    }

    #[test]
    fn skips_sidecars_and_names_without_media_extensions() {
        for name in ["01.jpg.xmp", "README", "directory.mp4/README", ".jpg"] {
            assert_eq!(kind(name), None, "{name}");
        }
    }

    #[test]
    fn excludes_hidden_and_configured_directories() {
        let excludes = default_excludes();
        assert!(is_excluded(".hidden", &excludes));
        assert!(is_excluded("lost+found", &excludes));
        assert!(is_excluded("@eaDir", &excludes));
        assert!(!is_excluded("Ada", &excludes));
    }
}

#[cfg(all(test, feature = "postgres-tests"))]
pub(crate) mod integration;
