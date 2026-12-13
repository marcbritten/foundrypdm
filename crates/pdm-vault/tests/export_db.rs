//! The migration round trip against a real database: export the database and blob store into
//! a folder tree, verify the tree rebuilds it, move an item in the tree and check identity,
//! reindex, and read the files without FoundryPDM.
//!
//! Ignored by default: needs `PDM_TEST_DATABASE_URL` pointing to an isolated Postgres
//! database. The blob store is a fresh local directory per run.

use std::path::Path;

use chrono::Utc;
use pdm_vault::layout::*;
use sqlx::postgres::PgPoolOptions;
use uuid::Uuid;

async fn seed_database() -> Result<(sqlx::PgPool, String, Uuid, Uuid, Uuid, Uuid), Box<dyn std::error::Error>> {
    let url = std::env::var("PDM_TEST_DATABASE_URL")
        .map_err(|_| "PDM_TEST_DATABASE_URL must point to an isolated Postgres database")?;
    let pool = PgPoolOptions::new().max_connections(5).connect(&url).await?;
    pdm_db::migrate(&pool).await?;

    let suffix = Uuid::new_v4();
    let org = pdm_db::create_org(&pool, &format!("vault-e2e-{suffix}")).await?;
    let user = pdm_db::create_user(&pool, org.id, &format!("e2e-{suffix}@acme.com"), "E2E", "editor", None).await?;
    let project = pdm_db::create_project(&pool, org.id, "Fixtures", "").await?;
    let folder = pdm_db::create_folder(&pool, org.id, project.id, None, "Brackets").await?;
    Ok((pool, org.name, org.id, user.id, project.id, folder.id))
}

/// A file record, its blobs, versions, a release and properties, all with explicit ids.
async fn seed_item_files(
    pool: &sqlx::PgPool,
    org_id: Uuid,
    user_id: Uuid,
    item_id: Uuid,
    filename: &str,
    versions: &[(&[u8], Option<Uuid>)],
) -> Result<Vec<Uuid>, Box<dyn std::error::Error>> {
    let file_id = Uuid::new_v4();
    sqlx::query("INSERT INTO files (id, item_id, filename, mime_type) VALUES ($1, $2, $3, '')")
        .bind(file_id)
        .bind(item_id)
        .bind(filename)
        .execute(pool)
        .await?;

    let mut version_ids = Vec::new();
    for (seq, (bytes, base)) in versions.iter().enumerate() {
        let sha = sha256_hex(bytes);
        let blob_id = Uuid::new_v4();
        sqlx::query(
            "INSERT INTO file_blobs (id, org_id, sha256, size_bytes, storage_key)
             VALUES ($1, $2, $3, $4, $3)",
        )
        .bind(blob_id)
        .bind(org_id)
        .bind(&sha)
        .bind(bytes.len() as i64)
        .execute(pool)
        .await?;
        let version_id = Uuid::new_v4();
        sqlx::query(
            "INSERT INTO file_versions
                (id, file_id, seq, version, revision, blob_id, author_id, committed_at,
                 commit_message, base_version_id, native_format)
             VALUES ($1, $2, $3, $4, 1, $5, $6, $7, $8, $9, '')",
        )
        .bind(version_id)
        .bind(file_id)
        .bind(seq as i32 + 1)
        .bind(seq as i32 + 1)
        .bind(blob_id)
        .bind(user_id)
        .bind(Utc::now())
        .bind(format!("seed {}", seq + 1))
        .bind(base)
        .execute(pool)
        .await?;
        version_ids.push(version_id);
    }
    Ok(version_ids)
}

#[tokio::test]
#[ignore = "requires PDM_TEST_DATABASE_URL pointing to an isolated Postgres database"]
async fn export_and_verify_roundtrip() -> Result<(), Box<dyn std::error::Error>> {
    let (pool, org_name, org_id, user_id, project_id, folder_id) = seed_database().await?;

    // Two items: one in a folder with two versions and a release, one directly in the project.
    let item_a = pdm_db::create_item(&pool, org_id, project_id, Some(folder_id), "100-0042", "Bracket, left", "GEN", Some(user_id)).await?;
    let item_b = pdm_db::create_item(&pool, org_id, project_id, None, "100-0001", "Base plate", "GEN", None).await?;

    let v1_a = b"bracket v1 bytes".to_vec();
    let v2_a = b"bracket v2 bytes, wider".to_vec();
    let v1_b = b"root v1 bytes".to_vec();
    let a_versions = seed_item_files(&pool, org_id, user_id, item_a.id, "Bracket.sc", &[(&v1_a, None), (&v2_a, None)]).await?;
    seed_item_files(&pool, org_id, user_id, item_b.id, "Root.step", &[(&v1_b, None)]).await?;
    // Release A pins the first version of item A.
    sqlx::query(
        "INSERT INTO file_revisions (id, item_id, label, version_id, released_by, released_at, release_note, scheme)
         VALUES ($1, $2, 'A', $3, $4, $5, 'first release', 'alpha')",
    )
    .bind(Uuid::new_v4())
    .bind(item_a.id)
    .bind(a_versions[0])
    .bind(user_id)
    .bind(Utc::now())
    .execute(&pool)
    .await?;
    // Properties: text, number and a computed one that must stay out of the tree.
    sqlx::query(
        "INSERT INTO properties (id, item_id, prop_key, value_type, value, computed)
         VALUES ($1, $2, 'material', 'text', $3, FALSE),
                ($4, $2, 'thickness', 'number', $5, FALSE),
                ($6, $2, 'mass', 'number', $7, TRUE)",
    )
    .bind(Uuid::new_v4())
    .bind(item_a.id)
    .bind(serde_json::json!("6061-T6"))
    .bind(Uuid::new_v4())
    .bind(serde_json::json!(2.5))
    .bind(Uuid::new_v4())
    .bind(serde_json::json!(0.42))
    .execute(&pool)
    .await?;

    // A fresh blob store holding the seeded bytes.
    let blob_dir = std::env::temp_dir().join(format!("pdm-vault-e2e-blobs-{}", Uuid::new_v4()));
    std::fs::create_dir_all(&blob_dir)?;
    let store = pdm_storage::BlobStore::create(&pdm_storage::Backend::Local(blob_dir.clone())).await?;
    store.put_content_addressed(&v1_a).await?;
    store.put_content_addressed(&v2_a).await?;
    store.put_content_addressed(&v1_b).await?;

    let vault_dir = std::env::temp_dir().join(format!("pdm-vault-e2e-tree-{}", Uuid::new_v4()));

    // 1. The dry run writes nothing and reports the plan.
    let dry = pdm_vault::export(&pool, &store, "no-such-org-yet", &vault_dir, true).await;
    assert!(dry.is_err(), "an unknown org must be refused");
    let dry = pdm_vault::export(&pool, &store, &org_name, &vault_dir, true).await?;
    assert!(dry.dry_run);
    assert_eq!(dry.projects, 1);
    assert_eq!(dry.items, 2);
    assert_eq!(dry.versions, 3);
    assert_eq!(dry.releases, 1);
    assert!(!vault_dir.join(VLT_DIR).join(VAULT_TOML).exists(), "the dry run writes nothing");

    // 2. The real export builds the tree.
    let report = pdm_vault::export(&pool, &store, &org_name, &vault_dir, false).await?;
    assert_eq!(report.items, 2);
    assert_eq!(report.versions, 3);
    assert_eq!(report.releases, 1);

    // 3. The tree is the structure: scan it back.
    let index = pdm_vault::scan(&vault_dir).await?;
    assert_eq!(index.items.len(), 2);
    assert!(index.issues.is_empty(), "{:?}", index.issues);
    let a = index.item(item_a.id).expect("item A keeps its id in the tree");
    assert_eq!(a.part_number, "100-0042");
    assert_eq!(a.rel_path, "Fixtures/Brackets/100-0042");
    assert_eq!(a.versions, 2);
    assert_eq!(a.releases, vec!["A".to_string()]);
    assert_eq!(a.item.head.as_ref().map(|h| h.seq), Some(2));
    assert_eq!(a.working_sha.as_deref(), Some(sha256_hex(&v2_a).as_str()));
    let b = index.item(item_b.id).expect("item B keeps its id in the tree");
    assert_eq!(b.rel_path, "Fixtures/100-0001");
    assert_eq!(b.versions, 1);

    // The working file and the release bytes are the database's bytes.
    assert_eq!(std::fs::read(vault_dir.join("Fixtures/Brackets/100-0042/Bracket.sc"))?, v2_a);
    assert_eq!(
        std::fs::read(vault_dir.join("Fixtures/Brackets/100-0042/revisions/A/Bracket.sc"))?,
        v1_a
    );
    assert_eq!(std::fs::read(vault_dir.join("Fixtures/100-0001/Root.step"))?, v1_b);

    // 4. item.toml is plain TOML, readable without FoundryPDM: a standalone parser reads the
    //    identity, the head and the properties.
    let item_text = std::fs::read_to_string(vault_dir.join("Fixtures/Brackets/100-0042/item.toml"))?;
    assert!(item_text.contains("schema = 1"));
    assert!(item_text.contains(&format!("id = \"{}\"", item_a.id)));
    let parsed: ItemToml = toml::from_str(&item_text)?;
    assert_eq!(parsed.id, item_a.id);
    assert_eq!(parsed.part_number, "100-0042");
    assert_eq!(parsed.properties.get("material"), Some(&toml::Value::String("6061-T6".into())));
    assert_eq!(parsed.properties.get("thickness"), Some(&toml::Value::Float(2.5)));
    assert!(!parsed.properties.contains_key("mass"), "computed properties stay out");

    // 5. Verify: the tree rebuilds the database exactly.
    let verify = pdm_vault::verify_export(&pool, &org_name, &vault_dir).await?;
    assert!(verify.diffs.is_empty(), "{:#?}", verify.diffs);
    assert_eq!(verify.items, 2);
    assert_eq!(verify.versions, 3);
    assert_eq!(verify.releases, 1);

    // 6. A move in a file manager: the item keeps its id, history and links; the diff reports
    //    both paths; verify still passes (it matches by id).
    std::fs::create_dir_all(vault_dir.join("Fixtures/Plates"))?;
    std::fs::rename(
        vault_dir.join("Fixtures/Brackets/100-0042"),
        vault_dir.join("Fixtures/Plates/Bracket"),
    )?;
    let moved = pdm_vault::scan(&vault_dir).await?;
    let a = moved.item(item_a.id).expect("the moved item keeps its id");
    assert_eq!(a.rel_path, "Fixtures/Plates/Bracket");
    assert_eq!(a.versions, 2);
    assert_eq!(a.releases, vec!["A".to_string()]);
    let diff = pdm_vault::diff_indexes(&index, &moved);
    assert_eq!(diff.moved.len(), 1);
    assert_eq!(diff.moved[0].id, item_a.id);
    assert_eq!(diff.moved[0].from, "Fixtures/Brackets/100-0042");
    assert_eq!(diff.moved[0].to, "Fixtures/Plates/Bracket");
    let verify = pdm_vault::verify_export(&pool, &org_name, &vault_dir).await?;
    assert!(verify.diffs.is_empty(), "{:#?}", verify.diffs);

    // 7. Reindex reports what a database rebuild would change: item A moved.
    let reindex = pdm_vault::reindex_diff(&pool, &org_name, &vault_dir).await?;
    assert!(reindex.to_add.is_empty(), "{:?}", reindex.to_add);
    assert!(reindex.to_archive.is_empty(), "{:?}", reindex.to_archive);
    assert_eq!(reindex.moved.len(), 1);
    assert_eq!(reindex.moved[0].id, item_a.id);
    assert_eq!(reindex.moved[0].from, "Fixtures/Brackets/100-0042");
    assert_eq!(reindex.moved[0].to, "Fixtures/Plates/Bracket");

    // 8. A copy of the item folder is flagged; the original keeps the id.
    std::fs::rename(vault_dir.join("Fixtures/Plates/Bracket"), vault_dir.join("Fixtures/Plates/Bracket2"))?;
    std::fs::create_dir_all(vault_dir.join("Fixtures/Plates/Bracket"))?;
    for name in ["item.toml", "Bracket.sc", ".history"] {
        let from = vault_dir.join("Fixtures/Plates/Bracket2").join(name);
        let to = vault_dir.join("Fixtures/Plates/Bracket").join(name);
        if from.is_dir() {
            copy_dir_recursive(&from, &to)?;
        } else {
            std::fs::copy(&from, &to)?;
        }
    }
    let copied = pdm_vault::scan(&vault_dir).await?;
    assert!(
        copied.issues.iter().any(|i| i.kind == pdm_vault::ScanIssueKind::DuplicateId),
        "{:?}",
        copied.issues
    );

    // Cleanup: the tree and the blob store; the database rows stay in the isolated test DB.
    std::fs::remove_dir_all(&vault_dir)?;
    std::fs::remove_dir_all(&blob_dir)?;
    Ok(())
}

fn copy_dir_recursive(from: &Path, to: &Path) -> Result<(), Box<dyn std::error::Error>> {
    std::fs::create_dir_all(to)?;
    for entry in std::fs::read_dir(from)? {
        let entry = entry?;
        let target = to.join(entry.file_name());
        if entry.file_type()?.is_dir() {
            copy_dir_recursive(&entry.path(), &target)?;
        } else {
            std::fs::copy(entry.path(), target)?;
        }
    }
    Ok(())
}