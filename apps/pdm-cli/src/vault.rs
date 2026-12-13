//! `pdm-cli vault`: the folder-tree commands of the vault pilot.
//!
//!   pdm-cli vault scan <vault-dir> [--json]
//!   pdm-cli vault export --to <dir> --org <name> [--dry-run]
//!   pdm-cli vault verify --vault <dir> --org <name>
//!   pdm-cli vault reindex --vault <dir> --org <name> [--json]
//!
//! See `docs/vault-folder-tree.md`. `scan` reads a directory only; the others talk to the
//! database (and, for `export`, the blob store) named by `--database-url` or
//! `PDM_DATABASE_URL` and `PDM_STORAGE_LOCAL` / the S3 settings, like the server.
use std::path::Path;
use std::process::ExitCode;

use clap::Subcommand;
use pdm_vault::scan as pdm_vault_scan;
use sqlx::PgPool;

#[derive(Subcommand, Clone)]
pub enum VaultCmd {
    /// Print the folder tree's index: projects, folders, items, versions, releases, issues.
    Scan {
        /// The vault directory.
        vault_dir: String,
        /// Print the index as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Export the database and blob store into a folder tree. Items keep their ids; every
    /// version goes into .history and every release into revisions/<label>/. Writes only to
    /// the new directory: the old database and blob store stay unchanged.
    Export {
        /// The directory to write the tree into.
        #[arg(long)]
        to: String,
        /// The organization to export.
        #[arg(long)]
        org: String,
        /// Report the plan and what cannot be mapped, without writing anything.
        #[arg(long)]
        dry_run: bool,
    },
    /// Check an exported tree against the database: ids, version counts, SHA-256 recomputed
    /// from the bytes on disk, head, releases and properties. Exits non-zero on any
    /// difference.
    Verify {
        /// The vault directory.
        #[arg(long)]
        vault: String,
        /// The organization the tree serves.
        #[arg(long)]
        org: String,
    },
    /// Report what rebuilding the database index from the tree would change: items to add, to
    /// archive, and items whose path moved. Changes nothing.
    Reindex {
        /// The vault directory.
        #[arg(long)]
        vault: String,
        /// The organization the tree serves.
        #[arg(long)]
        org: String,
        /// Print the report as JSON.
        #[arg(long)]
        json: bool,
    },
}

/// Run a vault command that needs no database (`scan`).
pub async fn run_scan(cmd: VaultCmd) -> ExitCode {
    match cmd {
        VaultCmd::Scan { vault_dir, json } => {
            match pdm_vault::scan(Path::new(&vault_dir)).await {
                Ok(index) => {
                    if json {
                        match serde_json::to_string_pretty(&index) {
                            Ok(text) => println!("{text}"),
                            Err(e) => {
                                eprintln!("error: cannot serialize the index: {e}");
                                return ExitCode::FAILURE;
                            }
                        }
                    } else {
                        print_index(&index, Path::new(&vault_dir));
                    }
                    ExitCode::SUCCESS
                }
                Err(e) => {
                    eprintln!("error: {e}");
                    ExitCode::FAILURE
                }
            }
        }
        other => {
            eprintln!("error: `{}` needs a database; run it with PDM_DATABASE_URL set", describe(&other));
            ExitCode::FAILURE
        }
    }
}

/// Run a vault command that needs the database (and, for `export`, the blob store).
pub async fn run_db(cmd: VaultCmd, pool: &PgPool) -> ExitCode {
    match cmd {
        VaultCmd::Export { to, org, dry_run } => {
            let store = match pdm_storage::Backend::from_env() {
                Ok(backend) => backend,
                Err(e) => {
                    eprintln!("error: blob store: {e}");
                    return ExitCode::FAILURE;
                }
            };
            let store = match pdm_storage::BlobStore::create(&store).await {
                Ok(store) => store,
                Err(e) => {
                    eprintln!("error: blob store: {e}");
                    return ExitCode::FAILURE;
                }
            };
            match pdm_vault::export(pool, &store, &org, Path::new(&to), dry_run).await {
                Ok(report) => {
                    let verb = if report.dry_run { "would export" } else { "exported" };
                    println!(
                        "{verb} org '{}' into {}: {} projects, {} folders, {} items, {} versions, {} releases, {} properties, {} bytes",
                        org,
                        report.vault_dir.display(),
                        report.projects,
                        report.folders,
                        report.items,
                        report.versions,
                        report.releases,
                        report.properties,
                        report.bytes
                    );
                    for note in &report.notes {
                        println!("note: {note}");
                    }
                    if report.dry_run {
                        println!("dry run: nothing was written");
                    }
                    ExitCode::SUCCESS
                }
                Err(e) => {
                    eprintln!("error: {e}");
                    ExitCode::FAILURE
                }
            }
        }

        VaultCmd::Verify { vault, org } => {
            match pdm_vault::verify_export(pool, &org, Path::new(&vault)).await {
                Ok(report) => {
                    println!(
                        "verified {} items, {} versions, {} releases",
                        report.items, report.versions, report.releases
                    );
                    if report.diffs.is_empty() {
                        println!("OK: the tree rebuilds the database exactly");
                        ExitCode::SUCCESS
                    } else {
                        for diff in &report.diffs {
                            println!("difference: {diff}");
                        }
                        eprintln!("{} differences found", report.diffs.len());
                        ExitCode::FAILURE
                    }
                }
                Err(e) => {
                    eprintln!("error: {e}");
                    ExitCode::FAILURE
                }
            }
        }

        VaultCmd::Reindex { vault, org, json } => {
            match pdm_vault::reindex_diff(pool, &org, Path::new(&vault)).await {
                Ok(report) => {
                    if json {
                        match serde_json::to_string_pretty(&report) {
                            Ok(text) => println!("{text}"),
                            Err(e) => {
                                eprintln!("error: cannot serialize the report: {e}");
                                return ExitCode::FAILURE;
                            }
                        }
                    } else {
                        println!("reindex report (nothing changed):");
                        println!("  to add: {}", report.to_add.len());
                        for item in &report.to_add {
                            println!("    {}  {}  ({})", item.part_number, item.rel_path, item.id);
                        }
                        println!("  to archive: {}", report.to_archive.len());
                        for item in &report.to_archive {
                            println!("    {}  {}  ({})", item.part_number, item.rel_path, item.id);
                        }
                        println!("  moved: {}", report.moved.len());
                        for move_ in &report.moved {
                            println!(
                                "    {}  {} -> {}  ({})",
                                move_.part_number, move_.from, move_.to, move_.id
                            );
                        }
                        for note in &report.notes {
                            println!("  note: {note}");
                        }
                    }
                    ExitCode::SUCCESS
                }
                Err(e) => {
                    eprintln!("error: {e}");
                    ExitCode::FAILURE
                }
            }
        }

        VaultCmd::Scan { .. } => {
            // Handled by run_scan before the database opens.
            ExitCode::SUCCESS
        }
    }
}

/// The command name, for messages.
fn describe(cmd: &VaultCmd) -> &'static str {
    match cmd {
        VaultCmd::Export { .. } => "vault export",
        VaultCmd::Verify { .. } => "vault verify",
        VaultCmd::Reindex { .. } => "vault reindex",
        VaultCmd::Scan { .. } => "vault scan",
    }
}

/// The human-readable index: the tree, then the issues.
fn print_index(index: &pdm_vault::VaultIndex, vault_dir: &Path) {
    println!(
        "vault {} at {}: {} projects, {} items, {} issues",
        index.vault_id,
        vault_dir.display(),
        index.projects.len(),
        index.items.len(),
        index.issues.len()
    );
    for project in &index.projects {
        println!("project {}", project.name);
        for item in &project.items {
            print_item("", item);
        }
        for folder in &project.subfolders {
            print_folder("  ", folder);
        }
    }
    for issue in &index.issues {
        println!("issue {:?} {}: {}", issue.kind, issue.path, issue.detail);
    }
}

fn print_folder(indent: &str, folder: &pdm_vault_scan::FolderNode) {
    println!("{indent}{}", folder.name);
    for item in &folder.items {
        print_item(&format!("{indent}  "), item);
    }
    for sub in &folder.subfolders {
        print_folder(&format!("{indent}  "), sub);
    }
}

fn print_item(indent: &str, item: &pdm_vault_scan::ItemRef) {
    println!("{indent}{}  {}  ({})", item.part_number, item.rel_path, item.id);
}