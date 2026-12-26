use super::{
    Album, Cursor, DirectoryEntry, Filter, Label, LabelError, Page, PageError, SiteEntry, Sort,
    Target, albums as catalog_albums, bulk_label, create_person, create_tag, delete_tag,
    directory as catalog_directory, label, media as catalog_media,
    site_albums as catalog_site_albums, sites as catalog_sites,
};
use crate::scan::{integration::Gallery, tick};
use anyhow::Result;
use serde_json::json;
use sqlx::{
    PgPool,
    postgres::{PgConnectOptions, PgPoolOptions},
};
use std::fs;
use uuid::Uuid;

async fn stored_counts(db: &PgPool, tag: i64) -> Result<(i64, i64, i64)> {
    Ok(
        sqlx::query_as("SELECT image_count,video_count,album_count FROM tags WHERE id=$1")
            .bind(tag)
            .fetch_one(db)
            .await?,
    )
}

async fn assert_counts(db: &PgPool, tag: i64, expected: (i64, i64, i64)) -> Result<()> {
    assert_eq!(stored_counts(db, tag).await?, expected, "tag {tag}");
    Ok(())
}

async fn person(g: &Gallery, name: &str) -> Result<i64> {
    sqlx::query_scalar(
        "SELECT id FROM tags WHERE namespace='person' AND name=$1 ORDER BY id LIMIT 1",
    )
    .bind(name)
    .fetch_one(&g.state.db)
    .await
    .map_err(Into::into)
}

async fn album_path(g: &Gallery, path: &str) -> Result<i64> {
    sqlx::query_scalar("SELECT id FROM tags WHERE namespace='album' AND source_path=$1")
        .bind(path)
        .fetch_one(&g.state.db)
        .await
        .map_err(Into::into)
}

async fn album_named(g: &Gallery, name: &str) -> Result<i64> {
    sqlx::query_scalar(
        "SELECT id FROM tags WHERE namespace='album' AND name=$1 ORDER BY id LIMIT 1",
    )
    .bind(name)
    .fetch_one(&g.state.db)
    .await
    .map_err(Into::into)
}

async fn scoped_album(g: &Gallery, name: &str, site: i64, photos: &[i64]) -> Result<i64> {
    let album = create_tag(&g.state, "album", name).await?.id;
    let response = g
        .post(&format!("/api/album/{album}/label"), json!({"tag_id":site}))
        .await?;
    assert_eq!(response.status(), 200);
    for &id in photos {
        sqlx::query("DELETE FROM media_tags WHERE media_id=$1 AND tag_namespace='album'")
            .bind(id)
            .execute(&g.state.db)
            .await?;
    }
    bulk_label(&g.state, photos, vec![site, album], None, false).await?;
    Ok(album)
}

async fn pending_count(db: &PgPool) -> Result<i64> {
    Ok(
        sqlx::query_scalar("SELECT count(*) FROM pending_tag_counters")
            .fetch_one(db)
            .await?,
    )
}

fn item_ids<T: serde::Serialize>(page: &Page<T>) -> Result<Vec<i64>> {
    page.items
        .iter()
        .map(|item| {
            Ok(serde_json::to_value(item)?["id"]
                .as_i64()
                .expect("serialized item id"))
        })
        .collect()
}

async fn set_modified_ns(g: &Gallery, values: &[(i64, i64)]) -> Result<()> {
    for &(id, modified_ns) in values {
        sqlx::query("UPDATE media SET modified_ns=$2 WHERE id=$1")
            .bind(id)
            .bind(modified_ns)
            .execute(&g.state.db)
            .await?;
    }
    Ok(())
}

#[sqlx::test]
async fn counters_follow_assignments_bulk_changes_and_album_memberships(db: PgPool) -> Result<()> {
    let g = Gallery::new(db).await?;
    let ada = person(&g, "Ada").await?;
    let sam = person(&g, "Sam").await?;
    let ada_trip = album_path(&g, "Ada/Trip").await?;
    let sam_trip = album_path(&g, "Sam/Trip").await?;
    assert_counts(&g.state.db, ada, (2, 1, 1)).await?;
    assert_counts(&g.state.db, sam, (1, 0, 1)).await?;
    assert_counts(&g.state.db, ada_trip, (2, 0, 0)).await?;
    assert_counts(&g.state.db, sam_trip, (1, 0, 0)).await?;

    let one = g.id("2.jpg").await?;
    let two = g.id("10.jpg").await?;
    let clip = g.id("clip.mp4").await?;

    let theo = create_person(&g.state, "Theo").await?.id;
    assert_counts(&g.state.db, theo, (0, 0, 0)).await?;
    bulk_label(&g.state, &[one, clip], vec![theo], None, false).await?;
    // The image is already in an album, so the person's derived album count includes it.
    assert_counts(&g.state.db, theo, (1, 1, 1)).await?;
    let page = g.get("/api/tags?scope=person&q=Theo").await?;
    assert_eq!(page["items"][0]["image_count"], 1);
    assert_eq!(page["items"][0]["video_count"], 1);
    assert_eq!(page["items"][0]["album_count"], 1);
    bulk_label(&g.state, &[one, clip], vec![theo], None, true).await?;
    assert_counts(&g.state.db, theo, (0, 0, 0)).await?;

    let extra = create_tag(&g.state, "album", "Extra").await?.id;
    bulk_label(&g.state, &[one, two], vec![extra], None, false).await?;
    assert_counts(&g.state.db, extra, (2, 0, 0)).await?;
    assert_counts(&g.state.db, ada, (2, 1, 2)).await?;

    // A direct label in either direction adds no extra album to the person.
    let response = g
        .post(
            &format!("/api/album/{extra}/label"),
            json!({"person_id":ada}),
        )
        .await?;
    assert_eq!(response.status(), 200);
    sqlx::query(
        "INSERT INTO tag_links(owner_tag_id,tag_id,owner_namespace,tag_namespace)
         VALUES($1,$2,'person','album') ON CONFLICT DO NOTHING",
    )
    .bind(ada)
    .bind(extra)
    .execute(&g.state.db)
    .await?;
    assert_counts(&g.state.db, ada, (2, 1, 2)).await?;

    // Explicit links to albums without available photos do not count.
    let empty = create_tag(&g.state, "album", "Empty").await?.id;
    let response = g
        .post(
            &format!("/api/album/{empty}/label"),
            json!({"person_id":ada}),
        )
        .await?;
    assert_eq!(response.status(), 200);
    assert_counts(&g.state.db, empty, (0, 0, 0)).await?;
    assert_counts(&g.state.db, ada, (2, 1, 2)).await?;

    bulk_label(&g.state, &[one, two], vec![extra], None, true).await?;
    assert_counts(&g.state.db, extra, (0, 0, 0)).await?;
    assert_counts(&g.state.db, ada, (2, 1, 1)).await?;
    assert_eq!(
        g.get("/api/tags?scope=person&q=Ada").await?["items"][0]["album_count"],
        1
    );

    // Restoring a photo to the explicitly linked album counts it again once.
    bulk_label(&g.state, &[one], vec![extra], None, false).await?;
    assert_counts(&g.state.db, extra, (1, 0, 0)).await?;
    assert_counts(&g.state.db, ada, (2, 1, 2)).await?;
    bulk_label(&g.state, &[one], vec![extra], None, true).await?;
    assert_counts(&g.state.db, ada, (2, 1, 1)).await?;

    bulk_label(
        &g.state,
        &[one, two],
        Vec::new(),
        Some(("album", "Bulk Album")),
        false,
    )
    .await?;
    let bulk = album_named(&g, "Bulk Album").await?;
    assert_counts(&g.state.db, bulk, (2, 0, 0)).await?;
    assert_counts(&g.state.db, ada, (2, 1, 2)).await?;
    bulk_label(&g.state, &[one, two], vec![bulk], None, true).await?;
    assert_counts(&g.state.db, bulk, (0, 0, 0)).await?;
    assert_counts(&g.state.db, ada, (2, 1, 1)).await?;
    Ok(())
}

#[sqlx::test]
async fn availability_changes_and_restoration_update_counters(db: PgPool) -> Result<()> {
    let g = Gallery::new(db).await?;
    let ada = person(&g, "Ada").await?;
    let site = create_tag(&g.state, "site", "Gallery Site").await?.id;
    let one = g.id("2.jpg").await?;
    let two = g.id("10.jpg").await?;
    let clip = g.id("clip.mp4").await?;
    let album = scoped_album(&g, "Session", site, &[one, two]).await?;
    assert_counts(&g.state.db, ada, (2, 1, 1)).await?;
    assert_counts(&g.state.db, album, (2, 0, 0)).await?;
    assert_counts(&g.state.db, site, (0, 0, 1)).await?;
    assert_eq!(
        g.get(&format!("/api/sites/{site}")).await?["album_count"],
        1
    );
    assert_eq!(
        g.get(&format!("/api/albums/{album}")).await?["media_count"],
        2
    );

    sqlx::query("UPDATE media SET available=false WHERE id=$1")
        .bind(one)
        .execute(&g.state.db)
        .await?;
    assert_counts(&g.state.db, ada, (1, 1, 1)).await?;
    assert_counts(&g.state.db, album, (1, 0, 0)).await?;
    assert_counts(&g.state.db, site, (0, 0, 1)).await?;

    sqlx::query("UPDATE media SET available=false WHERE id=$1")
        .bind(two)
        .execute(&g.state.db)
        .await?;
    assert_counts(&g.state.db, ada, (0, 1, 0)).await?;
    assert_counts(&g.state.db, album, (0, 0, 0)).await?;
    assert_counts(&g.state.db, site, (0, 0, 0)).await?;
    assert_eq!(
        g.get(&format!("/api/sites/{site}")).await?["album_count"],
        0
    );
    assert_eq!(
        g.get(&format!("/api/albums/{album}")).await?["media_count"],
        0
    );
    let albums = g.get(&format!("/api/albums?person={ada}")).await?;
    assert!(
        albums["items"]
            .as_array()
            .expect("albums")
            .iter()
            .all(|item| item["video"].is_object()),
        "{albums}"
    );

    sqlx::query("UPDATE media SET available=true WHERE id=$1")
        .bind(one)
        .execute(&g.state.db)
        .await?;
    assert_counts(&g.state.db, ada, (1, 1, 1)).await?;
    assert_counts(&g.state.db, album, (1, 0, 0)).await?;
    assert_counts(&g.state.db, site, (0, 0, 1)).await?;
    assert_eq!(
        g.get(&format!("/api/sites/{site}")).await?["album_count"],
        1
    );
    assert_eq!(
        g.get(&format!("/api/albums/{album}")).await?["media_count"],
        1
    );

    sqlx::query("UPDATE media SET available=false WHERE id=$1")
        .bind(clip)
        .execute(&g.state.db)
        .await?;
    assert_counts(&g.state.db, ada, (1, 0, 1)).await?;
    sqlx::query("UPDATE media SET available=true WHERE id=$1")
        .bind(clip)
        .execute(&g.state.db)
        .await?;
    assert_counts(&g.state.db, ada, (1, 1, 1)).await?;
    Ok(())
}

#[sqlx::test]
async fn scan_availability_changes_converge_counters(db: PgPool) -> Result<()> {
    let g = Gallery::new(db).await?;
    let ada = person(&g, "Ada").await?;
    let trip = album_path(&g, "Ada/Trip").await?;
    let source = g.state.settings.source.clone();
    fs::remove_file(source.join("Ada/Trip/2.jpg"))?;
    g.rescan().await?;
    assert_eq!(g.get("/api/status").await?["state"], "done");
    assert_counts(&g.state.db, ada, (1, 1, 1)).await?;
    assert_counts(&g.state.db, trip, (1, 0, 0)).await?;
    assert_eq!(pending_count(&g.state.db).await?, 0);

    fs::write(source.join("Ada/Trip/2.jpg"), b"restored photo")?;
    g.rescan().await?;
    assert_eq!(g.get("/api/status").await?["state"], "done");
    assert_counts(&g.state.db, ada, (2, 1, 1)).await?;
    assert_counts(&g.state.db, trip, (2, 0, 0)).await?;
    assert_eq!(pending_count(&g.state.db).await?, 0);
    Ok(())
}

#[sqlx::test]
async fn site_reassignment_repeated_names_and_tag_deletion_update_counters(
    db: PgPool,
) -> Result<()> {
    let g = Gallery::new(db).await?;
    let ada = person(&g, "Ada").await?;
    let a = create_tag(&g.state, "site", "Site A").await?.id;
    let b = create_tag(&g.state, "site", "Site B").await?.id;
    let c = create_tag(&g.state, "site", "Site C").await?.id;
    let one = g.id("2.jpg").await?;
    let two = g.id("10.jpg").await?;

    let first = scoped_album(&g, "Holiday", a, &[one]).await?;
    let second = scoped_album(&g, "Holiday", b, &[two]).await?;
    assert_eq!(stored_counts(&g.state.db, first).await?, (1, 0, 0));
    assert_eq!(stored_counts(&g.state.db, second).await?, (1, 0, 0));
    assert_counts(&g.state.db, a, (0, 0, 1)).await?;
    assert_counts(&g.state.db, b, (0, 0, 1)).await?;
    assert_counts(&g.state.db, ada, (2, 1, 2)).await?;

    bulk_label(&g.state, &[one], vec![first, a], None, true).await?;
    assert_counts(&g.state.db, first, (0, 0, 0)).await?;
    assert_counts(&g.state.db, a, (0, 0, 0)).await?;
    assert_counts(&g.state.db, ada, (2, 1, 1)).await?;
    let response = g
        .post(
            &format!("/api/album/{first}/label"),
            json!({"tag_id":a,"remove":true}),
        )
        .await?;
    assert_eq!(response.status(), 200);
    let response = g
        .post(&format!("/api/album/{first}/label"), json!({"tag_id":c}))
        .await?;
    assert_eq!(response.status(), 200);
    bulk_label(&g.state, &[one], vec![c, first], None, false).await?;
    assert_counts(&g.state.db, first, (1, 0, 0)).await?;
    assert_counts(&g.state.db, second, (1, 0, 0)).await?;
    assert_counts(&g.state.db, c, (0, 0, 1)).await?;
    assert_counts(&g.state.db, ada, (2, 1, 2)).await?;

    let linked = create_person(&g.state, "Linked").await?.id;
    let response = g
        .post(
            &format!("/api/album/{first}/label"),
            json!({"person_id":linked}),
        )
        .await?;
    assert_eq!(response.status(), 200);
    assert_counts(&g.state.db, linked, (0, 0, 1)).await?;

    delete_tag(&g.state, first).await?;
    assert_counts(&g.state.db, c, (0, 0, 0)).await?;
    assert_counts(&g.state.db, second, (1, 0, 0)).await?;
    assert_counts(&g.state.db, ada, (2, 1, 1)).await?;
    assert_counts(&g.state.db, linked, (0, 0, 0)).await?;
    assert_eq!(g.get(&format!("/api/sites/{c}")).await?["album_count"], 0);

    let temp = create_person(&g.state, "Temp").await?.id;
    bulk_label(&g.state, &[one], vec![temp], None, false).await?;
    assert_counts(&g.state.db, temp, (1, 0, 0)).await?;
    delete_tag(&g.state, temp).await?;
    assert_counts(&g.state.db, ada, (2, 1, 1)).await?;
    assert_counts(&g.state.db, second, (1, 0, 0)).await?;
    Ok(())
}

#[sqlx::test]
async fn interrupted_scan_pending_updates_drain_and_converge(db: PgPool) -> Result<()> {
    let g = Gallery::new(db).await?;
    let ada = person(&g, "Ada").await?;
    let trip = album_path(&g, "Ada/Trip").await?;
    let one = g.id("2.jpg").await?;

    // Simulate a scan batch that committed catalog changes with deferred counters.
    let mut connection = g.state.db.acquire().await?;
    sqlx::query("SET gallery.defer_counters = 'on'")
        .execute(&mut *connection)
        .await?;
    sqlx::query("UPDATE media SET available=false WHERE id=$1")
        .bind(one)
        .execute(&mut *connection)
        .await?;
    sqlx::query("RESET gallery.defer_counters")
        .execute(&mut *connection)
        .await?;
    drop(connection);
    assert!(pending_count(&g.state.db).await? > 0);
    assert_counts(&g.state.db, ada, (2, 1, 1)).await?;
    assert_counts(&g.state.db, trip, (2, 0, 0)).await?;

    tick(&g.state).await?;
    assert_eq!(pending_count(&g.state.db).await?, 0);
    assert_counts(&g.state.db, ada, (1, 1, 1)).await?;
    assert_counts(&g.state.db, trip, (1, 0, 0)).await?;
    Ok(())
}

#[sqlx::test]
async fn pending_counter_updates_drain_in_batches(db: PgPool) -> Result<()> {
    let g = Gallery::new(db).await?;
    let one = g.id("2.jpg").await?;
    let mut connection = g.state.db.acquire().await?;
    sqlx::query("SET gallery.defer_counters = 'on'")
        .execute(&mut *connection)
        .await?;
    sqlx::query(
        "INSERT INTO tags(namespace,name,tag_key)
         SELECT 'album','Batch '||n,'name:batch '||n FROM generate_series(1,300) n",
    )
    .execute(&mut *connection)
    .await?;
    sqlx::query(
        "INSERT INTO media_tags(media_id,tag_id,tag_namespace,album_site_key,imported)
         SELECT $1,id,'album',0,false FROM tags WHERE namespace='album' AND name LIKE 'Batch %'",
    )
    .bind(one)
    .execute(&mut *connection)
    .await?;
    sqlx::query("RESET gallery.defer_counters")
        .execute(&mut *connection)
        .await?;
    drop(connection);
    assert!(pending_count(&g.state.db).await? > 256);

    crate::counters::flush_pending_pool(&g.state.db).await?;
    assert_eq!(pending_count(&g.state.db).await?, 0);
    let updated: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM tags
         WHERE namespace='album' AND name LIKE 'Batch %' AND image_count=1",
    )
    .fetch_one(&g.state.db)
    .await?;
    assert_eq!(updated, 300);
    Ok(())
}

#[sqlx::test]
async fn catalog_rebuild_populates_counters_and_reinstalls_triggers(db: PgPool) -> Result<()> {
    let g = Gallery::new(db).await?;
    let response = g
        .post(
            "/api/scan/rebuild",
            json!({"confirmed":true,"confirmation":"REBUILD"}),
        )
        .await?;
    assert_eq!(response.status(), 200);
    tick(&g.state).await?;
    assert_eq!(g.get("/api/status").await?["state"], "done");
    let ada = person(&g, "Ada").await?;
    let trip = album_path(&g, "Ada/Trip").await?;
    assert_counts(&g.state.db, ada, (2, 1, 1)).await?;
    assert_counts(&g.state.db, trip, (2, 0, 0)).await?;

    // Triggers must be attached to the swapped public tables.
    let one = g.id("2.jpg").await?;
    let extra = create_tag(&g.state, "album", "After Rebuild").await?.id;
    bulk_label(&g.state, &[one], vec![extra], None, false).await?;
    assert_counts(&g.state.db, extra, (1, 0, 0)).await?;
    assert_counts(&g.state.db, ada, (2, 1, 2)).await?;
    Ok(())
}

async fn apply_migration(pool: &PgPool, sql: &str) -> Result<()> {
    sqlx::raw_sql(sql).execute(pool).await?;
    Ok(())
}

#[sqlx::test]
async fn migration_backfills_existing_catalog_counters(db: PgPool) -> Result<()> {
    let name = format!("lichtwerk_backfill_{}", Uuid::new_v4().simple());
    sqlx::query(&format!("CREATE DATABASE \"{name}\""))
        .execute(&db)
        .await?;
    let options: PgConnectOptions = (*db.connect_options()).clone().database(&name);
    let pool = PgPoolOptions::new()
        .max_connections(2)
        .connect_with(options)
        .await?;
    let outcome = async {
        apply_migration(&pool, include_str!("../../migrations/0001_init.sql")).await?;
        sqlx::raw_sql(
            "INSERT INTO tags(id,namespace,name,tag_key) VALUES
               (1,'person','P','name:p'),
               (2,'site','S','name:s'),
               (4,'album','Empty','name:empty');
             INSERT INTO tags(id,namespace,name,tag_key,site_id) VALUES
               (3,'album','A','name:a',2);
             INSERT INTO media(id,path,name,filename_order,kind,person_id,album_id,site_id,size,modified_ns,last_scan,available) VALUES
               (10,'p/a.jpg','a.jpg',decode('00','hex'),'image',1,3,2,1,0,1,true),
               (11,'p/v.mp4','v.mp4',decode('00','hex'),'video',1,NULL,NULL,1,0,1,true),
               (12,'p/missing.jpg','missing.jpg',decode('00','hex'),'image',1,3,2,1,0,1,false);
             INSERT INTO media_tags(media_id,tag_id,tag_namespace,album_site_key,imported) VALUES
               (10,1,'person',NULL,true),
               (11,1,'person',NULL,true),
               (10,3,'album',2,true),
               (12,3,'album',2,true);
             INSERT INTO tag_links(owner_tag_id,tag_id,owner_namespace,tag_namespace)
               VALUES(1,4,'person','album');",
        )
        .execute(&pool)
        .await?;
        apply_migration(
            &pool,
            include_str!("../../migrations/0002_catalog_counters.sql"),
        )
        .await?;
        assert_counts(&pool, 1, (1, 1, 1)).await?;
        assert_counts(&pool, 2, (0, 0, 1)).await?;
        assert_counts(&pool, 3, (1, 0, 0)).await?;
        assert_counts(&pool, 4, (0, 0, 0)).await?;

        sqlx::query("UPDATE media SET available=false WHERE id=10")
            .execute(&pool)
            .await?;
        assert_counts(&pool, 1, (0, 1, 0)).await?;
        assert_counts(&pool, 2, (0, 0, 0)).await?;
        assert_counts(&pool, 3, (0, 0, 0)).await?;
        sqlx::query("UPDATE media SET available=true WHERE id=10")
            .execute(&pool)
            .await?;
        assert_counts(&pool, 1, (1, 1, 1)).await?;
        assert_counts(&pool, 2, (0, 0, 1)).await?;
        assert_counts(&pool, 3, (1, 0, 0)).await?;
        Ok::<_, anyhow::Error>(())
    }
    .await;
    pool.close().await;
    sqlx::query(&format!("DROP DATABASE IF EXISTS \"{name}\" WITH (FORCE)"))
        .execute(&db)
        .await?;
    outcome
}

fn assert_scope_conflict(error: LabelError) {
    assert!(matches!(error, LabelError::ScopeConflict), "{error:?}");
}

fn page_error(error: PageError) -> anyhow::Error {
    anyhow::anyhow!("{error:?}")
}

fn cursor_token(cursor: &Cursor) -> String {
    cursor.encode().expect("test cursor encodes")
}

async fn sites(
    state: &crate::State,
    mut filter: Filter,
    cursor: Option<Cursor>,
) -> Result<Page<SiteEntry>> {
    filter.cursor = cursor.map(|cursor| cursor.encode()).transpose()?;
    catalog_sites(state, filter).await.map_err(page_error)
}

async fn site_albums(
    state: &crate::State,
    site_id: i64,
    mut filter: Filter,
    cursor: Option<Cursor>,
) -> Result<Page<Album>> {
    filter.cursor = cursor.map(|cursor| cursor.encode()).transpose()?;
    catalog_site_albums(state, site_id, filter)
        .await
        .map_err(page_error)
}

async fn albums(
    state: &crate::State,
    mut filter: Filter,
    cursor: Option<Cursor>,
) -> Result<Page<Album>> {
    filter.cursor = cursor.map(|cursor| cursor.encode()).transpose()?;
    catalog_albums(state, filter).await.map_err(page_error)
}

async fn directory(
    state: &crate::State,
    mut filter: Filter,
    cursor: Option<Cursor>,
) -> Result<Page<DirectoryEntry>> {
    filter.cursor = cursor.map(|cursor| cursor.encode()).transpose()?;
    catalog_directory(state, filter).await.map_err(page_error)
}

#[sqlx::test]
async fn sites_and_site_albums_paginate_across_sorts_and_cursors(db: PgPool) -> Result<()> {
    let g = Gallery::new(db).await?;
    let site = create_tag(&g.state, "site", "Alpha Site").await?.id;
    let site_b = create_tag(&g.state, "site", "Beta Site").await?.id;
    let first = g.id("2.jpg").await?;
    let second = g.id("10.jpg").await?;
    let holiday = scoped_album(&g, "Holiday", site, &[first]).await?;
    let weekend = scoped_album(&g, "Weekend", site, &[second]).await?;
    set_modified_ns(&g, &[(first, 2_000), (second, 1_000)]).await?;

    let filter = |sort: Option<Sort>, limit: u32| Filter {
        sort,
        limit: Some(limit),
        ..Filter::default()
    };

    let page = sites(&g.state, filter(Some(Sort::NameAsc), 1), None).await?;
    assert_eq!(item_ids(&page)?, vec![site]);
    assert_eq!(serde_json::to_value(&page.items[0])?["name"], "Alpha Site");
    assert_eq!(
        page.next,
        Some(Cursor::SiteName {
            sort: Some(Sort::NameAsc),
            key: "alpha site".into(),
            id: site,
        })
    );
    let page = sites(&g.state, filter(Some(Sort::NameAsc), 1), page.next).await?;
    assert_eq!(item_ids(&page)?, vec![site_b]);
    assert_eq!(serde_json::to_value(&page.items[0])?["name"], "Beta Site");
    assert!(page.next.is_none());

    let page = sites(&g.state, filter(Some(Sort::DateDesc), 1), None).await?;
    assert_eq!(item_ids(&page)?, vec![site_b]);
    assert_eq!(
        page.next,
        Some(Cursor::SiteDate {
            sort: Sort::DateDesc,
            id: site_b,
        })
    );
    let page = sites(&g.state, filter(Some(Sort::DateDesc), 1), page.next).await?;
    assert_eq!(item_ids(&page)?, vec![site]);
    assert!(page.next.is_none());

    match catalog_site_albums(&g.state, site_b + 1000, Filter::default()).await {
        Err(PageError::Database(sqlx::Error::RowNotFound)) => {}
        other => panic!("expected missing site, got {other:?}", other = other.err()),
    }

    let page = site_albums(&g.state, site, filter(Some(Sort::NameAsc), 1), None).await?;
    assert_eq!(item_ids(&page)?, vec![holiday]);
    assert_eq!(serde_json::to_value(&page.items[0])?["name"], "Holiday");
    assert_eq!(
        page.next,
        Some(Cursor::SiteAlbumsName {
            site,
            sort: Sort::NameAsc,
            key: "holiday".into(),
            id: holiday,
        })
    );
    let page = site_albums(&g.state, site, filter(Some(Sort::NameAsc), 1), page.next).await?;
    assert_eq!(item_ids(&page)?, vec![weekend]);
    assert_eq!(serde_json::to_value(&page.items[0])?["name"], "Weekend");
    assert!(page.next.is_none());

    let page = site_albums(&g.state, site, filter(Some(Sort::DateDesc), 1), None).await?;
    assert_eq!(item_ids(&page)?, vec![holiday]);
    assert_eq!(
        page.next,
        Some(Cursor::SiteAlbumsDate {
            site,
            sort: Sort::DateDesc,
            key: 2_000,
            id: holiday,
        })
    );
    let page = site_albums(&g.state, site, filter(Some(Sort::DateDesc), 1), page.next).await?;
    assert_eq!(item_ids(&page)?, vec![weekend]);
    assert!(page.next.is_none());

    let page = site_albums(
        &g.state,
        site,
        Filter {
            limit: Some(10),
            ..Filter::default()
        },
        None,
    )
    .await?;
    assert_eq!(item_ids(&page)?, vec![weekend, holiday]);
    assert!(page.next.is_none());
    let page = site_albums(
        &g.state,
        site,
        Filter {
            limit: Some(10),
            ..Filter::default()
        },
        Some(Cursor::SiteAlbumsDefault { site, id: weekend }),
    )
    .await?;
    assert_eq!(item_ids(&page)?, vec![holiday]);
    assert!(page.next.is_none());
    Ok(())
}

#[sqlx::test]
async fn albums_paginate_site_album_cursors_with_each_sort(db: PgPool) -> Result<()> {
    let g = Gallery::new(db).await?;
    let site = create_tag(&g.state, "site", "Gallery Site").await?.id;
    let photo = g.id("2.jpg").await?;
    let holiday = scoped_album(&g, "Holiday", site, &[photo]).await?;
    let ada_trip = album_path(&g, "Ada/Trip").await?;
    let sam_trip = album_path(&g, "Sam/Trip").await?;
    let ten = g.id("10.jpg").await?;
    let fifty = g.id("50%_off.jpg").await?;
    let clip = g.id("clip.mp4").await?;
    set_modified_ns(
        &g,
        &[(photo, 3_000), (ten, 2_000), (fifty, 1_000), (clip, 4_000)],
    )
    .await?;
    let mut trips = [ada_trip, sam_trip];
    trips.sort_unstable();
    let (trip_low, trip_high) = (trips[0], trips[1]);

    let page = albums(
        &g.state,
        Filter {
            limit: Some(1),
            ..Filter::default()
        },
        None,
    )
    .await?;
    assert_eq!(item_ids(&page)?, vec![holiday]);
    assert_eq!(
        page.next,
        Some(Cursor::AlbumsDefault {
            is_video: false,
            id: holiday,
            site_key: site,
        })
    );
    let page = albums(
        &g.state,
        Filter {
            limit: Some(1),
            ..Filter::default()
        },
        page.next,
    )
    .await?;
    assert_eq!(item_ids(&page)?, vec![trip_high]);
    assert_eq!(
        page.next,
        Some(Cursor::AlbumsDefault {
            is_video: false,
            id: trip_high,
            site_key: 0,
        })
    );

    let page = albums(
        &g.state,
        Filter {
            sort: Some(Sort::NameAsc),
            limit: Some(1),
            ..Filter::default()
        },
        Some(Cursor::AlbumsName {
            sort: Sort::NameAsc,
            key: "holiday".into(),
            is_video: false,
            id: holiday,
            site_key: site,
        }),
    )
    .await?;
    assert_eq!(item_ids(&page)?, vec![trip_low]);
    assert_eq!(
        page.next,
        Some(Cursor::AlbumsName {
            sort: Sort::NameAsc,
            key: "trip".into(),
            is_video: false,
            id: trip_low,
            site_key: 0,
        })
    );

    let page = albums(
        &g.state,
        Filter {
            sort: Some(Sort::DateDesc),
            limit: Some(1),
            ..Filter::default()
        },
        Some(Cursor::AlbumsDate {
            sort: Sort::DateDesc,
            key: 3_000,
            is_video: false,
            id: holiday,
            site_key: site,
        }),
    )
    .await?;
    assert_eq!(item_ids(&page)?, vec![ada_trip]);
    assert_eq!(
        page.next,
        Some(Cursor::AlbumsDate {
            sort: Sort::DateDesc,
            key: 2_000,
            is_video: false,
            id: ada_trip,
            site_key: 0,
        })
    );
    Ok(())
}

#[sqlx::test]
async fn directory_paginates_album_cards_and_tags(db: PgPool) -> Result<()> {
    let g = Gallery::new(db).await?;
    let site = create_tag(&g.state, "site", "Gallery Site").await?.id;
    let photo = g.id("2.jpg").await?;
    let holiday = scoped_album(&g, "Holiday", site, &[photo]).await?;
    let ada_trip = album_path(&g, "Ada/Trip").await?;
    let sam_trip = album_path(&g, "Sam/Trip").await?;
    let mut trips = [ada_trip, sam_trip];
    trips.sort_unstable();
    let (trip_low, trip_high) = (trips[0], trips[1]);

    let album_filter = |sort: Option<Sort>, limit: u32| Filter {
        scope: Some("album".to_owned()),
        sort,
        limit: Some(limit),
        ..Filter::default()
    };
    let page = directory(&g.state, album_filter(Some(Sort::NameAsc), 1), None).await?;
    assert_eq!(item_ids(&page)?, vec![holiday]);
    assert_eq!(serde_json::to_value(&page.items[0])?["name"], "Holiday");
    assert_eq!(
        page.next,
        Some(Cursor::DirectoryAlbumName {
            scope: Some("album".into()),
            namespace: None,
            sort: Some(Sort::NameAsc),
            key: "holiday".into(),
            id: holiday,
            site_key: site,
        })
    );
    let page = directory(&g.state, album_filter(Some(Sort::NameAsc), 1), page.next).await?;
    assert_eq!(item_ids(&page)?, vec![trip_low]);
    assert_eq!(serde_json::to_value(&page.items[0])?["name"], "Trip");
    assert_eq!(
        page.next,
        Some(Cursor::DirectoryAlbumName {
            scope: Some("album".into()),
            namespace: None,
            sort: Some(Sort::NameAsc),
            key: "trip".into(),
            id: trip_low,
            site_key: 0,
        })
    );
    let page = directory(&g.state, album_filter(Some(Sort::NameAsc), 1), page.next).await?;
    assert_eq!(item_ids(&page)?, vec![trip_high]);
    assert!(page.next.is_none());

    let page = directory(&g.state, album_filter(Some(Sort::DateDesc), 1), None).await?;
    assert_eq!(item_ids(&page)?, vec![holiday]);
    assert_eq!(
        page.next,
        Some(Cursor::DirectoryAlbumDate {
            scope: Some("album".into()),
            namespace: None,
            sort: Sort::DateDesc,
            id: holiday,
            site_key: site,
        })
    );
    let page = directory(&g.state, album_filter(Some(Sort::DateDesc), 1), page.next).await?;
    assert_eq!(item_ids(&page)?, vec![trip_high]);
    assert_eq!(
        page.next,
        Some(Cursor::DirectoryAlbumDate {
            scope: Some("album".into()),
            namespace: None,
            sort: Sort::DateDesc,
            id: trip_high,
            site_key: 0,
        })
    );
    let page = directory(&g.state, album_filter(Some(Sort::DateDesc), 1), page.next).await?;
    assert_eq!(item_ids(&page)?, vec![trip_low]);
    assert!(page.next.is_none());

    let page = directory(&g.state, album_filter(Some(Sort::DateAsc), 1), None).await?;
    assert_eq!(item_ids(&page)?, vec![trip_low]);
    assert_eq!(
        page.next,
        Some(Cursor::DirectoryAlbumDate {
            scope: Some("album".into()),
            namespace: None,
            sort: Sort::DateAsc,
            id: trip_low,
            site_key: 0,
        })
    );
    let page = directory(&g.state, album_filter(Some(Sort::DateAsc), 1), page.next).await?;
    assert_eq!(item_ids(&page)?, vec![trip_high]);
    assert_eq!(
        page.next,
        Some(Cursor::DirectoryAlbumDate {
            scope: Some("album".into()),
            namespace: None,
            sort: Sort::DateAsc,
            id: trip_high,
            site_key: 0,
        })
    );
    let page = directory(&g.state, album_filter(Some(Sort::DateAsc), 1), page.next).await?;
    assert_eq!(item_ids(&page)?, vec![holiday]);
    assert_eq!(page.next, None);

    let ada = person(&g, "Ada").await?;
    let page = directory(
        &g.state,
        Filter {
            sort: Some(Sort::NameAsc),
            limit: Some(1),
            ..Filter::default()
        },
        None,
    )
    .await?;
    assert_eq!(item_ids(&page)?, vec![ada]);
    assert_eq!(serde_json::to_value(&page.items[0])?["name"], "Ada");
    assert_eq!(
        page.next,
        Some(Cursor::DirectoryAlbumName {
            scope: None,
            namespace: None,
            sort: Some(Sort::NameAsc),
            key: "ada".into(),
            id: ada,
            site_key: 0,
        })
    );
    Ok(())
}

fn assert_invalid<T>(result: Result<Page<T>, PageError>, list: &str) {
    match result {
        Err(PageError::InvalidCursor) => {}
        Err(error) => panic!("{list}: expected invalid cursor rejection, got {error:?}"),
        Ok(_) => panic!("{list}: expected invalid cursor rejection, got a page"),
    }
}

#[sqlx::test]
async fn catalog_lists_reject_cursors_from_other_lists_or_orderings(db: PgPool) -> Result<()> {
    let g = Gallery::new(db).await?;
    let site = create_tag(&g.state, "site", "Gallery Site").await?.id;
    let site_cursor = Cursor::SiteName {
        sort: Some(Sort::NameAsc),
        key: "gallery site".into(),
        id: site,
    };
    let with_cursor = |cursor: Cursor| Filter {
        cursor: Some(cursor_token(&cursor)),
        ..Filter::default()
    };
    assert_invalid(
        catalog_media(&g.state, with_cursor(site_cursor.clone())).await,
        "media",
    );
    assert_invalid(
        catalog_albums(&g.state, with_cursor(site_cursor)).await,
        "albums",
    );
    assert_invalid(
        catalog_sites(&g.state, with_cursor(Cursor::MediaDefault { id: 1 })).await,
        "sites",
    );
    assert_invalid(
        catalog_site_albums(&g.state, site, with_cursor(Cursor::MediaDefault { id: 1 })).await,
        "site albums",
    );
    assert_invalid(
        catalog_directory(&g.state, with_cursor(Cursor::MediaDefault { id: 1 })).await,
        "directory",
    );

    let date_cursor = Cursor::MediaDate {
        sort: Sort::DateAsc,
        key: 100,
        id: 1,
    };
    assert_invalid(
        catalog_media(
            &g.state,
            Filter {
                sort: Some(Sort::DateDesc),
                cursor: Some(cursor_token(&date_cursor)),
                ..Filter::default()
            },
        )
        .await,
        "media sort mismatch",
    );
    assert_invalid(
        catalog_media(
            &g.state,
            Filter {
                cursor: Some(cursor_token(&date_cursor)),
                ..Filter::default()
            },
        )
        .await,
        "media default ordering",
    );
    assert_invalid(
        catalog_media(
            &g.state,
            Filter {
                sort: Some(Sort::NameAsc),
                cursor: Some(cursor_token(&Cursor::MediaDefault { id: 1 })),
                ..Filter::default()
            },
        )
        .await,
        "media explicit sort with default cursor",
    );
    let default_site = Cursor::SiteName {
        sort: None,
        key: "Gallery Site".into(),
        id: site,
    };
    assert_invalid(
        catalog_sites(
            &g.state,
            Filter {
                sort: Some(Sort::NameAsc),
                cursor: Some(cursor_token(&default_site)),
                ..Filter::default()
            },
        )
        .await,
        "site default cursor with explicit sort",
    );
    assert_invalid(
        catalog_albums(
            &g.state,
            Filter {
                sort: Some(Sort::DateDesc),
                cursor: Some(cursor_token(&Cursor::AlbumsName {
                    sort: Sort::NameAsc,
                    key: "x".into(),
                    is_video: false,
                    id: 1,
                    site_key: 0,
                })),
                ..Filter::default()
            },
        )
        .await,
        "album sort mismatch",
    );
    let tag_cursor = Cursor::DirectoryTagName {
        scope: Some("person".into()),
        namespace: None,
        sort: Some(Sort::NameAsc),
        key: "ada".into(),
        id: 1,
    };
    assert_invalid(
        catalog_directory(
            &g.state,
            Filter {
                scope: Some("general".into()),
                sort: Some(Sort::NameAsc),
                cursor: Some(cursor_token(&tag_cursor)),
                ..Filter::default()
            },
        )
        .await,
        "directory tag scope mismatch",
    );
    assert_invalid(
        catalog_directory(
            &g.state,
            Filter {
                scope: Some("person".into()),
                namespace: Some("other".into()),
                sort: Some(Sort::NameAsc),
                cursor: Some(cursor_token(&tag_cursor)),
                ..Filter::default()
            },
        )
        .await,
        "directory namespace mismatch",
    );
    let album_cursor = Cursor::DirectoryAlbumName {
        scope: Some("album".into()),
        namespace: None,
        sort: Some(Sort::NameAsc),
        key: "trip".into(),
        id: 1,
        site_key: 0,
    };
    assert_invalid(
        catalog_directory(
            &g.state,
            Filter {
                sort: Some(Sort::NameAsc),
                cursor: Some(cursor_token(&album_cursor)),
                ..Filter::default()
            },
        )
        .await,
        "directory album scope mismatch",
    );
    assert_invalid(
        catalog_site_albums(
            &g.state,
            site,
            Filter {
                cursor: Some(cursor_token(&Cursor::SiteAlbumsDefault {
                    site: site + 1,
                    id: 1,
                })),
                ..Filter::default()
            },
        )
        .await,
        "site album scope mismatch",
    );

    // A cursor carries its own keys, so a deleted anchor row does not turn the
    // next page into an error.
    let page = catalog_media(
        &g.state,
        Filter {
            cursor: Some(cursor_token(&Cursor::MediaDefault { id: i64::MAX })),
            limit: Some(1),
            ..Filter::default()
        },
    )
    .await?;
    assert_eq!(item_ids(&page)?.len(), 1);
    Ok(())
}

#[sqlx::test]
async fn date_sorted_album_pages_skip_albums_with_only_unavailable_photos(
    db: PgPool,
) -> Result<()> {
    let g = Gallery::new(db).await?;
    let site = create_tag(&g.state, "site", "Gallery Site").await?.id;
    let photo = g.id("2.jpg").await?;
    let holiday = scoped_album(&g, "Holiday", site, &[photo]).await?;
    let ada_trip = album_path(&g, "Ada/Trip").await?;
    let ten = g.id("10.jpg").await?;
    let clip = g.id("clip.mp4").await?;
    let mut connection = g.state.db.acquire().await?;
    sqlx::query("SET gallery.defer_counters = 'on'")
        .execute(&mut *connection)
        .await?;
    sqlx::query("UPDATE media SET available=false WHERE id=ANY($1)")
        .bind(&[photo, ten][..])
        .execute(&mut *connection)
        .await?;

    // The deferred counter flush leaves positive image_count on both albums while
    // their date key subquery is already NULL.
    let page = albums(
        &g.state,
        Filter {
            sort: Some(Sort::DateDesc),
            limit: Some(10),
            ..Filter::default()
        },
        None,
    )
    .await?;
    let ids = item_ids(&page)?;
    assert!(!ids.contains(&holiday), "empty site album leaked: {ids:?}");
    assert!(!ids.contains(&ada_trip), "empty album leaked: {ids:?}");
    assert!(ids.contains(&clip), "standalone video missing: {ids:?}");

    let page = albums(
        &g.state,
        Filter {
            sort: Some(Sort::DateAsc),
            limit: Some(10),
            ..Filter::default()
        },
        None,
    )
    .await?;
    let ids = item_ids(&page)?;
    assert!(!ids.contains(&holiday), "empty site album leaked: {ids:?}");
    assert!(!ids.contains(&ada_trip), "empty album leaked: {ids:?}");

    let page = site_albums(
        &g.state,
        site,
        Filter {
            sort: Some(Sort::DateDesc),
            limit: Some(10),
            ..Filter::default()
        },
        None,
    )
    .await?;
    assert!(item_ids(&page)?.is_empty(), "empty site album leaked");

    sqlx::query("RESET gallery.defer_counters")
        .execute(&mut *connection)
        .await?;
    drop(connection);
    tick(&g.state).await?;
    assert_eq!(pending_count(&g.state.db).await?, 0);
    Ok(())
}

#[sqlx::test]
async fn labels_cover_scope_conflicts_site_creation_and_self_albums(db: PgPool) -> Result<()> {
    let g = Gallery::new(db).await?;
    let first = g.id("2.jpg").await?;
    let second = g.id("10.jpg").await?;
    let site_a = create_tag(&g.state, "site", "Site A").await?.id;
    let site_b = create_tag(&g.state, "site", "Site B").await?.id;
    sqlx::query("DELETE FROM media_tags WHERE media_id=ANY($1) AND tag_namespace='album'")
        .bind(&[first, second][..])
        .execute(&g.state.db)
        .await?;

    let created = bulk_label(
        &g.state,
        &[first],
        vec![],
        Some(("site", "Site New")),
        false,
    )
    .await?;
    assert_eq!(created, 1);
    let created_site: i64 = sqlx::query_scalar("SELECT site_id FROM media WHERE id=$1")
        .bind(first)
        .fetch_one(&g.state.db)
        .await?;
    assert_eq!(
        created_site,
        create_tag(&g.state, "site", "Site New").await?.id
    );

    let conflict = bulk_label(&g.state, &[second], vec![site_a, site_b], None, false)
        .await
        .expect_err("multiple sites must conflict");
    assert_scope_conflict(conflict);

    bulk_label(&g.state, &[second], vec![site_a], None, false).await?;
    let mixed = bulk_label(
        &g.state,
        &[first, second],
        vec![],
        Some(("album", "Mixed")),
        false,
    )
    .await
    .expect_err("media on different sites must conflict");
    assert_scope_conflict(mixed);

    let album = g.album().await?;
    let before_links: i64 =
        sqlx::query_scalar("SELECT count(*) FROM tag_links WHERE owner_tag_id=$1")
            .bind(album)
            .fetch_one(&g.state.db)
            .await?;
    label(
        &g.state,
        Target::Album,
        album,
        Label {
            person_id: None,
            tag: None,
            tag_id: Some(album),
            remove: false,
        },
    )
    .await?;
    let after_links: i64 =
        sqlx::query_scalar("SELECT count(*) FROM tag_links WHERE owner_tag_id=$1")
            .bind(album)
            .fetch_one(&g.state.db)
            .await?;
    assert_eq!(after_links, before_links);
    let self_links: i64 =
        sqlx::query_scalar("SELECT count(*) FROM tag_links WHERE owner_tag_id=$1 AND tag_id=$1")
            .bind(album)
            .fetch_one(&g.state.db)
            .await?;
    assert_eq!(self_links, 0);
    Ok(())
}
