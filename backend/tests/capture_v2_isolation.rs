//! Capture V2 is the only capture architecture. These checks read files in this repository
//! only: no database, no Docker.
//!
//! * the capture binary has no V1 recorder and refuses the retired V1 subcommands;
//! * capture compose has no recorder switch and no V1 archive collectors;
//! * migration `0071` (a Capture V2 catalog schema that no code reads; V2 keeps its catalog
//!   on disk) stays out of the release chain and is embedded only so databases that already
//!   applied it still pass the checksum check;
//! * every deploy updates capture to the release; there is no capture pin or switch.
//!
//! The DB-level proof (a fresh and a production-shaped database never get the unused
//! catalog) is in `capture_v2_release_db.rs`; the migrator rules are lib tests in `db.rs`.

use std::path::{Path, PathBuf};
use std::process::Command;

fn repo() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("..")
}

fn sql_files(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|n| n.ends_with(".sql"))
        .collect();
    names.sort();
    names
}

#[test]
fn the_release_migrations_do_not_contain_the_capture_v2_catalog() {
    let dir = repo().join("backend/migrations");
    for name in sql_files(&dir) {
        assert!(!name.starts_with("0071_"), "{name} is in the release chain");
        let sql = std::fs::read_to_string(dir.join(&name)).unwrap();
        assert!(
            !sql.contains("capture_v2_"),
            "{name} touches the Capture V2 catalog"
        );
    }
    assert!(sql_files(&dir).iter().any(|n| n.starts_with("0072_")));
}

#[test]
fn the_unused_capture_v2_catalog_schema_is_only_embedded_for_checksums() {
    let deferred = sql_files(&repo().join("backend/migrations-capture-v2"));
    assert_eq!(deferred, vec!["0071_capture_v2_catalog.sql".to_string()]);
    let dockerfile = std::fs::read_to_string(repo().join("docker/backend.Dockerfile")).unwrap();
    assert!(dockerfile.contains("COPY backend/migrations ./migrations"));
    assert!(
        dockerfile.contains("COPY backend/migrations-capture-v2 ./migrations-capture-v2"),
        "the image needs the 0071 file to checksum-check databases that applied it"
    );
    assert!(dockerfile.contains("COPY backend/build.rs ./build.rs"));
}

#[test]
fn production_capture_runs_only_capture_v2_and_follows_every_release() {
    let capture = std::fs::read_to_string(repo().join("docker-compose.capture.yml")).unwrap();
    assert!(
        !capture.contains("CAPTURE_RECORDER"),
        "capture V2 is unconditional; a recorder switch would reintroduce V1"
    );
    for retired in ["\"rtds\"", "\"data-api\"", "\"polygon\""] {
        assert!(
            !capture.contains(retired),
            "retired V1 collector {retired} is defined"
        );
    }
    let dev = std::fs::read_to_string(repo().join("docker-compose.capture.dev.yml")).unwrap();
    assert!(!dev.contains("CAPTURE_RECORDER"));
    assert!(!repo().join("deploy/capture-v2").exists());
    let binary = std::fs::read_to_string(repo().join("backend/src/bin/clob_capture.rs")).unwrap();
    assert!(binary.contains("run_capture_v2(cache, cfg).await"));
    assert!(
        !binary.contains("run_drive"),
        "the V1 drive loop is back in pom-clob-capture"
    );
    assert!(!binary.contains("CAPTURE_RECORDER"));
    for retired in [
        "\"probe\"",
        "\"rtds\"",
        "\"data-api\"",
        "\"polygon\"",
        "\"retain\"",
        "\"rollup\"",
    ] {
        assert!(
            binary.contains(retired),
            "{retired} must be listed as retired"
        );
    }
    let workflow =
        std::fs::read_to_string(repo().join(".github/workflows/production-deploy.yml")).unwrap();
    // Every deploy updates capture: no switch, no capture pin.
    assert!(!workflow.contains("recreate_capture"));
    assert!(!workflow.contains("RECREATE_CAPTURE"));
    assert!(!capture.contains("POM_CAPTURE_IMAGE"));
    let release =
        std::fs::read_to_string(repo().join(".github/workflows/backend-image.yml")).unwrap();
    assert!(
        !release.contains("ci-ssh-production-deploy"),
        "publishing a backend image must never deploy it"
    );
}

#[test]
fn deploy_scripts_update_capture_and_verify_it() {
    let status = Command::new("bash")
        .arg(repo().join("scripts/ci/test-capture-isolation.sh"))
        .current_dir(repo())
        .status()
        .expect("bash");
    assert!(
        status.success(),
        "scripts/ci/test-capture-isolation.sh failed"
    );
}
