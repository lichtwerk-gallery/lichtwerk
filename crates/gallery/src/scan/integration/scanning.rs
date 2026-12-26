use super::*;

#[sqlx::test]
async fn imports_person_media_and_skips_sidecars(db: PgPool) -> Result<()> {
    let g = Gallery::new(db).await?;
    let page = g.get("/api/media").await?;
    assert_eq!(page["items"].as_array().expect("items").len(), 4);
    let videos = g.get("/api/media?kind=video").await?;
    assert_eq!(videos["items"][0]["name"], "clip.mp4");
    assert!(videos["items"][0]["album_id"].is_null());
    Ok(())
}

#[sqlx::test]
async fn failed_scan_retains_catalog_until_source_recovers(db: PgPool) -> Result<()> {
    let g = Gallery::new(db).await?;
    let source = &g.state.settings.source;
    fs::remove_file(source.join("Ada/clip.mp4"))?;
    let offline = g.root.join("offline");
    fs::rename(source, &offline)?;
    fs::create_dir(source)?;
    g.rescan().await?;
    assert_eq!(
        g.get("/api/media?kind=video").await?["items"][0]["name"],
        "clip.mp4"
    );
    assert_eq!(g.get("/api/status").await?["source_online"], false);
    fs::remove_dir(source)?;
    fs::rename(offline, source)?;
    g.rescan().await?;
    assert_eq!(g.get("/api/media?kind=video").await?["items"], json!([]));
    Ok(())
}

#[sqlx::test]
async fn excluded_folders_and_empty_directories_do_not_create_tags(db: PgPool) -> Result<()> {
    let mut g = Gallery::unconfigured(db).await?;
    Arc::get_mut(&mut g.state.settings)
        .expect("fixture owns settings")
        .scan_excludes
        .push("Custom".into());
    let source = &g.state.settings.source;
    fs::create_dir_all(source.join("Empty/Nested"))?;
    fs::create_dir_all(source.join("OnlyNotes"))?;
    fs::write(source.join("OnlyNotes/readme.txt"), b"note")?;
    fs::create_dir_all(source.join("lost+found"))?;
    fs::write(source.join("lost+found/recovered.jpg"), b"recovered")?;
    fs::create_dir_all(source.join("@eaDir/Ada"))?;
    fs::write(source.join("@eaDir/Ada/thumb.jpg"), b"thumb")?;
    fs::create_dir_all(source.join("Ada/@eaDir"))?;
    fs::write(source.join("Ada/@eaDir/nested.jpg"), b"nested thumb")?;
    fs::create_dir_all(source.join("Custom"))?;
    fs::write(source.join("Custom/private.jpg"), b"private")?;
    fs::create_dir_all(source.join(".hidden"))?;
    fs::write(source.join(".hidden/hidden.jpg"), b"hidden")?;
    assert_eq!(g.post("/api/setup", json!({})).await?.status(), 200);
    tick(&g.state).await?;
    assert_eq!(g.get("/api/status").await?["state"], "done");

    let paths: Vec<String> = sqlx::query_scalar("SELECT path FROM media ORDER BY path")
        .fetch_all(&g.state.db)
        .await?;
    assert_eq!(
        paths,
        [
            "Ada/Trip/10.jpg",
            "Ada/Trip/2.jpg",
            "Ada/clip.mp4",
            "Sam/Trip/50%_off.jpg"
        ]
    );
    let people: Vec<String> =
        sqlx::query_scalar("SELECT name FROM tags WHERE namespace='person' ORDER BY name")
            .fetch_all(&g.state.db)
            .await?;
    assert_eq!(people, ["Ada", "Sam"]);
    let albums: Vec<String> =
        sqlx::query_scalar("SELECT DISTINCT name FROM tags WHERE namespace='album' ORDER BY name")
            .fetch_all(&g.state.db)
            .await?;
    assert_eq!(albums, ["Trip"]);
    Ok(())
}

#[cfg(unix)]
#[sqlx::test]
async fn unreadable_directory_is_skipped_and_only_its_subtree_stays_unchanged(
    db: PgPool,
) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let g = Gallery::new(db).await?;
    let source = g.state.settings.source.clone();
    fs::create_dir_all(source.join("Secret/Deep"))?;
    fs::write(source.join("Secret/Deep/inside.jpg"), b"secret")?;
    fs::create_dir_all(source.join("Zoe/Trip"))?;
    g.rescan().await?;
    assert_eq!(g.get("/api/status").await?["state"], "done");
    let secret = source.join("Secret");
    fs::set_permissions(&secret, fs::Permissions::from_mode(0o000))?;

    fs::write(source.join("Zoe/Trip/after.jpg"), b"later")?;
    fs::remove_file(source.join("Ada/clip.mp4"))?;
    let result = g.rescan().await;
    fs::set_permissions(&secret, fs::Permissions::from_mode(0o755))?;
    result?;

    let status = g.get("/api/status").await?;
    assert_eq!(status["state"], "done", "{status}");
    let skipped = status["skipped"].as_array().expect("skipped entries");
    assert_eq!(skipped.len(), 1, "{status}");
    assert_eq!(skipped[0]["path"], "Secret");
    assert!(skipped[0]["error"].is_string());

    let available: bool =
        sqlx::query_scalar("SELECT available FROM media WHERE path='Secret/Deep/inside.jpg'")
            .fetch_one(&g.state.db)
            .await?;
    assert!(available);
    assert_eq!(g.get("/api/media?kind=video").await?["items"], json!([]));
    let imported: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM media WHERE path='Zoe/Trip/after.jpg' AND available",
    )
    .fetch_one(&g.state.db)
    .await?;
    assert_eq!(imported, 1);
    Ok(())
}

#[sqlx::test]
async fn replaced_file_keeps_tags_but_invalidates_preview(db: PgPool) -> Result<()> {
    let g = Gallery::new(db).await?;
    let id = g.id("2.jpg").await?;
    let tag = catalog::create_tag(&g.state, "", "Keep").await?.id;
    catalog::bulk_label(&g.state, &[id], vec![tag], None, false).await?;
    fs::write(g.state.settings.source.join("Ada/Trip/2.jpg"), b"new")?;
    g.rescan().await?;
    let page = g.get(&format!("/api/media?tags={tag}")).await?;
    assert_eq!(page["items"][0]["id"], id);
    assert_eq!(page["items"][0]["version"], 2);
    let response = g
        .request(
            Request::get(format!("/api/preview/{id}/1/grid"))
                .header("cookie", &g.cookie)
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(response.status(), 404);
    Ok(())
}

#[sqlx::test]
async fn repeated_scan_requests_share_one_job(db: PgPool) -> Result<()> {
    let g = Gallery::new(db).await?;
    let (a, b) = tokio::try_join!(queue(&g.state.db), queue(&g.state.db))?;
    assert_eq!(a, b);
    tick(&g.state).await?;
    assert_ne!(queue(&g.state.db).await?, a);
    Ok(())
}

#[sqlx::test]
async fn paths_cannot_escape_source(db: PgPool) -> Result<()> {
    let g = Gallery::new(db).await?;
    for path in ["../outside", "/etc/passwd", "Ada/../Sam"] {
        assert!(super::super::open_original(&g.state, path).await.is_err());
    }
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(&g.root, g.state.settings.source.join("link"))?;
        assert!(
            super::super::open_original(&g.state, "link/source")
                .await
                .is_err()
        );
        assert!(
            super::super::open_directory(&g.state, "link")
                .await
                .is_err()
        );
    }
    Ok(())
}

#[sqlx::test]
async fn persistent_database_errors_fail_scan_after_retry_limit(db: PgPool) -> Result<()> {
    let g = Gallery::new(db).await?;
    let source = &g.state.settings.source;
    let mut state = 0x1234_5678_9abc_def0u64;
    let mut component = |length: usize| -> String {
        (0..length)
            .map(|_| {
                state = state
                    .wrapping_mul(6_364_136_223_846_793_005)
                    .wrapping_add(1_442_695_040_888_963_407);
                let alphabet = b"abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789";
                char::from(alphabet[(state >> 33) as usize % alphabet.len()])
            })
            .collect()
    };
    let mut long = source.join("Ada");
    let mut first_component = String::new();
    for index in 0..13 {
        let name = component(236);
        if index == 0 {
            first_component = name.clone();
        }
        long.push(name);
    }
    fs::create_dir_all(&long)?;
    fs::write(long.join("deep.jpg"), b"deep path")?;
    let queued = queue(&g.state.db).await?;

    let first = tick(&g.state)
        .await
        .expect_err("the first database error is retried");
    let first = format!("{first:#}");
    assert!(
        first.contains("index row size") || first.contains("btree"),
        "{first}"
    );
    let status = g.get("/api/status").await?;
    assert_eq!(status["id"], queued);
    assert_eq!(status["state"], "running");
    assert!(tick(&g.state).await.is_err());
    let failures: i32 = sqlx::query_scalar("SELECT failures FROM scans WHERE id=$1")
        .bind(queued)
        .fetch_one(&g.state.db)
        .await?;
    assert_eq!(failures, 2);

    tick(&g.state).await?;
    let status = g.get("/api/status").await?;
    assert_eq!(status["id"], queued);
    assert_eq!(status["state"], "failed");
    assert!(
        status["error"]
            .as_str()
            .is_some_and(|error| error.contains("index row size") || error.contains("btree")),
        "{status}"
    );
    let failures: i32 = sqlx::query_scalar("SELECT failures FROM scans WHERE id=$1")
        .bind(queued)
        .fetch_one(&g.state.db)
        .await?;
    assert_eq!(failures, 3);
    let remaining: i64 = sqlx::query_scalar("SELECT count(*) FROM scan_dirs WHERE scan_id=$1")
        .bind(queued)
        .fetch_one(&g.state.db)
        .await?;
    assert_eq!(remaining, 0);

    fs::remove_dir_all(source.join("Ada").join(first_component))?;
    g.rescan().await?;
    assert_eq!(g.get("/api/status").await?["state"], "done");
    Ok(())
}

#[sqlx::test]
async fn scan_status_reports_queued_and_offline_source(db: PgPool) -> Result<()> {
    let g = Gallery::new(db).await?;
    assert_eq!(g.get("/api/status").await?["state"], "done");
    let body = decode(g.post("/api/scan", json!({})).await?).await?;
    let status = g.get("/api/status").await?;
    assert_eq!(status["id"], body["id"]);
    assert_eq!(status["state"], "queued");
    fs::rename(&g.state.settings.source, g.root.join("offline"))?;
    tick(&g.state).await?;
    let status = g.get("/api/status").await?;
    assert_eq!(status["state"], "failed");
    assert_eq!(status["source_online"], false);
    assert!(
        status["error"]
            .as_str()
            .is_some_and(|error| error.contains("Media directory is unavailable"))
    );
    Ok(())
}

#[sqlx::test]
async fn fresh_catalog_waits_for_confirmed_setup(db: PgPool) -> Result<()> {
    let mut g = Gallery::unconfigured(db).await?;
    Arc::get_mut(&mut g.state.settings)
        .expect("fixture owns settings")
        .scan_interval = Duration::from_secs(60);
    tick(&g.state).await?;
    let status = g.get("/api/status").await?;
    assert_eq!(status["setup_complete"], false);
    assert_eq!(status["source_online"], true);
    assert_eq!(status["state"], "idle");
    assert_eq!(g.post("/api/scan", json!({})).await?.status(), 409);
    assert_eq!(g.get("/api/media").await?["items"], json!([]));

    let (a, b) = tokio::try_join!(
        g.post("/api/setup", json!({})),
        g.post("/api/setup", json!({})),
    )?;
    assert_eq!(a.status(), 200);
    assert_eq!(b.status(), 200);
    assert_eq!(g.get("/api/status").await?["state"], "queued");
    // A fresh worker state observes the persisted approval and queued job.
    let restarted = g.state.clone();
    tick(&restarted).await?;
    assert_eq!(g.get("/api/status").await?["state"], "done");
    assert_eq!(g.post("/api/setup", json!({})).await?.status(), 200);
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM scans")
        .fetch_one(&g.state.db)
        .await?;
    assert_eq!(count, 1);
    Ok(())
}

#[sqlx::test]
async fn imports_multiple_mounts_and_rejects_missing_or_replaced_directories(
    db: PgPool,
) -> Result<()> {
    let mut g = Gallery::unconfigured(db).await?;
    let mountinfo = g.root.join("mountinfo");
    Arc::get_mut(&mut g.state.settings)
        .expect("fixture owns settings")
        .mountinfo = Some(mountinfo.clone());
    let source = &g.state.settings.source;
    fs::create_dir(source.join("m1"))?;
    fs::rename(source.join("Ada"), source.join("m1/Ada"))?;
    fs::create_dir_all(source.join("m2/Ada/Trip"))?;
    fs::write(source.join("m2/Ada/Trip/2.jpg"), b"second library")?;
    fs::write(source.join("m2/Loose.jpg"), b"unassigned")?;
    let mount = |name| {
        format!(
            "1 0 0:1 /{name} {}/{name} ro - ext4 /dev/example ro\n",
            source.display()
        )
    };
    let both = format!("{}{}", mount("m1"), mount("m2"));
    fs::write(&mountinfo, &both)?;
    assert_eq!(g.post("/api/setup", json!({})).await?.status(), 200);
    tick(&g.state).await?;
    assert_eq!(g.get("/api/status").await?["state"], "done");

    let paths: Vec<String> = sqlx::query_scalar("SELECT path FROM media ORDER BY path")
        .fetch_all(&g.state.db)
        .await?;
    assert_eq!(
        paths,
        [
            "m1/Ada/Trip/10.jpg",
            "m1/Ada/Trip/2.jpg",
            "m1/Ada/clip.mp4",
            "m2/Ada/Trip/2.jpg",
            "m2/Loose.jpg"
        ]
    );
    let albums = g.get("/api/albums").await?;
    let mut album_paths: Vec<_> = albums["items"]
        .as_array()
        .expect("albums")
        .iter()
        .filter_map(|album| album["source_path"].as_str())
        .collect();
    album_paths.sort_unstable();
    assert_eq!(album_paths, ["m1/Ada/Trip", "m2/Ada/Trip"]);
    let people: Vec<String> = sqlx::query_scalar("SELECT name FROM tags WHERE namespace='person'")
        .fetch_all(&g.state.db)
        .await?;
    assert_eq!(people, ["Ada"]);

    let id: i64 = sqlx::query_scalar("SELECT id FROM media WHERE path='m2/Ada/Trip/2.jpg'")
        .fetch_one(&g.state.db)
        .await?;
    let original = || -> Result<_> {
        Ok(Request::get(format!("/api/original/{id}"))
            .header("cookie", &g.cookie)
            .body(Body::empty())?)
    };
    let response = g.request(original()?).await?;
    assert_eq!(response.status(), 200);
    assert_eq!(
        to_bytes(response.into_body(), 1024).await?,
        "second library"
    );

    fs::write(&mountinfo, mount("m1"))?;
    g.rescan().await?;
    let status = g.get("/api/status").await?;
    assert_eq!(status["state"], "failed");
    assert_eq!(status["source_online"], false);
    assert!(
        status["error"]
            .as_str()
            .is_some_and(|error| error.contains("unavailable: m2"))
    );
    assert_eq!(
        g.get("/api/media").await?["items"]
            .as_array()
            .expect("media")
            .len(),
        5
    );

    fs::rename(source.join("m2"), g.root.join("offline"))?;
    fs::create_dir_all(source.join("m2/Ada/Trip"))?;
    fs::write(source.join("m2/Ada/Trip/2.jpg"), b"wrong library")?;
    fs::write(&mountinfo, both)?;
    g.rescan().await?;
    let status = g.get("/api/status").await?;
    assert_eq!(status["state"], "failed");
    assert_eq!(status["source_online"], false);
    assert!(
        status["error"]
            .as_str()
            .is_some_and(|error| error.contains("changed: m2"))
    );
    assert_eq!(g.request(original()?).await?.status(), 503);
    assert_eq!(
        g.get("/api/media").await?["items"]
            .as_array()
            .expect("media")
            .len(),
        5
    );

    fs::rename(source.join("m2"), g.root.join("replacement"))?;
    fs::rename(g.root.join("offline"), source.join("m2"))?;
    g.rescan().await?;
    assert_eq!(g.get("/api/status").await?["state"], "done");
    assert_eq!(g.request(original()?).await?.status(), 200);
    Ok(())
}

#[sqlx::test]
async fn unreadable_entry_helpers_record_skips(db: PgPool) -> Result<()> {
    let g = Gallery::new(db).await?;
    let scan: Option<i64> = sqlx::query_scalar("SELECT max(id) FROM scans")
        .fetch_one(&g.state.db)
        .await?;
    let scan = scan.expect("scan row");
    let mut connection = g.state.db.acquire().await?;
    let io_error = || std::io::Error::new(std::io::ErrorKind::PermissionDenied, "denied");
    assert!(
        read_directory(&mut connection, scan, "helper-dir", Err(io_error()))
            .await?
            .is_none()
    );
    assert!(
        next_directory_entry(&mut connection, scan, "helper-dir", Err(io_error()))
            .await?
            .is_none()
    );
    assert!(
        checked_entry::<u8>(&mut connection, scan, "helper-dir/a.jpg", Err(io_error()))
            .await?
            .is_none()
    );
    let skipped: Vec<String> =
        sqlx::query_scalar("SELECT path FROM scan_skips WHERE scan_id=$1 ORDER BY path")
            .bind(scan)
            .fetch_all(&g.state.db)
            .await?;
    assert_eq!(skipped, ["helper-dir", "helper-dir/a.jpg"]);
    Ok(())
}

#[sqlx::test]
async fn directory_classification_resolves_people_sites_and_albums_once(db: PgPool) -> Result<()> {
    use super::super::plugin::Tag;

    let g = Gallery::new(db).await?;
    let mut connection = g.state.db.acquire().await?;
    let mut root = DirectoryClassification::new(super::super::Folder::from_path("", false));
    assert_eq!(root.ensure_person(&mut connection).await?, None);
    assert_eq!(root.ensure_person(&mut connection).await?, None);
    assert_eq!(root.ensure_album(&mut connection, None, None).await?, None);
    let mut raw_root = DirectoryClassification {
        folder: super::super::Folder {
            person: None,
            album: None,
        },
        person: None,
        albums: Default::default(),
        sites: Default::default(),
    };
    assert_eq!(raw_root.ensure_person(&mut connection).await?, None);

    let mut person =
        DirectoryClassification::new(super::super::Folder::from_path("Cache Person", false));
    let first = person
        .ensure_person(&mut connection)
        .await?
        .expect("person created");
    let people: Vec<i64> = sqlx::query_scalar(
        "SELECT id FROM tags WHERE namespace='person' AND tag_key='name:cache person'",
    )
    .fetch_all(&mut *connection)
    .await?;
    assert_eq!(people, [first]);
    assert_eq!(person.ensure_person(&mut connection).await?, Some(first));
    let people: Vec<i64> = sqlx::query_scalar(
        "SELECT id FROM tags WHERE namespace='person' AND tag_key='name:cache person'",
    )
    .fetch_all(&mut *connection)
    .await?;
    assert_eq!(people, [first]);

    let mut classified =
        DirectoryClassification::new(super::super::Folder::from_path("Cache Person/Trip", false));
    assert_eq!(
        classified.ensure_person(&mut connection).await?,
        Some(first)
    );
    let album = classified
        .ensure_album(&mut connection, Some(first), None)
        .await?
        .expect("album created");
    let albums: Vec<(i64, String, Option<i64>)> = sqlx::query_as(
        "SELECT id,name,source_person_id FROM tags
         WHERE namespace='album' AND source_path='Cache Person/Trip'",
    )
    .fetch_all(&mut *connection)
    .await?;
    assert_eq!(albums, [(album, "Trip".to_owned(), Some(first))]);
    assert_eq!(
        classified
            .ensure_album(&mut connection, Some(first), None)
            .await?,
        Some(album)
    );
    let albums: Vec<(i64, String, Option<i64>)> = sqlx::query_as(
        "SELECT id,name,source_person_id FROM tags
         WHERE namespace='album' AND source_path='Cache Person/Trip'",
    )
    .fetch_all(&mut *connection)
    .await?;
    assert_eq!(albums, [(album, "Trip".to_owned(), Some(first))]);

    let tag = Tag {
        namespace: "site".into(),
        name: "Cache Site".into(),
        key: "name:cache site".into(),
        image: None,
        description: None,
        plugin_priority: 0,
    };
    let site = person.ensure_site(&mut connection, &tag).await?;
    let sites: Vec<i64> = sqlx::query_scalar(
        "SELECT id FROM tags WHERE namespace='site' AND tag_key='name:cache site'",
    )
    .fetch_all(&mut *connection)
    .await?;
    assert_eq!(sites, [site]);
    assert_eq!(person.ensure_site(&mut connection, &tag).await?, site);
    let sites: Vec<i64> = sqlx::query_scalar(
        "SELECT id FROM tags WHERE namespace='site' AND tag_key='name:cache site'",
    )
    .fetch_all(&mut *connection)
    .await?;
    assert_eq!(sites, [site]);
    Ok(())
}

#[sqlx::test]
async fn pre_epoch_file_timestamps_are_recorded_as_negative_nanoseconds(db: PgPool) -> Result<()> {
    let g = Gallery::new(db).await?;
    let path = g.state.settings.source.join("Ada/Trip/old.jpg");
    fs::write(&path, b"old photo")?;
    fs::File::options().write(true).open(&path)?.set_times(
        fs::FileTimes::new()
            .set_modified(std::time::SystemTime::UNIX_EPOCH - Duration::from_secs(60)),
    )?;
    let modified_time = fs::metadata(&path)?.modified()?;
    let before_epoch = std::time::UNIX_EPOCH
        .duration_since(modified_time)
        .expect("pre-epoch timestamp");
    g.rescan().await?;
    let modified: i64 =
        sqlx::query_scalar("SELECT modified_ns FROM media WHERE path='Ada/Trip/old.jpg'")
            .fetch_one(&g.state.db)
            .await?;
    assert_eq!(modified, -i64::try_from(before_epoch.as_nanos())?);
    assert!(modified < 0);
    Ok(())
}
