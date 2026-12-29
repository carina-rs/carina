use std::fs;
use std::path::Path;
use std::process::Command;

#[test]
fn fmt_preserves_map_comments_in_a_multifile_directory() {
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../carina-core/tests/fixtures/fmt_smoke/map-comments");
    let project = tempfile::tempdir().unwrap();
    let filenames = ["main.crn", "exports.crn", "providers.crn", "backend.crn"];
    for filename in filenames {
        fs::copy(fixture.join(filename), project.path().join(filename)).unwrap();
    }
    let main = project.path().join("main.crn");
    let source = fs::read_to_string(&main).unwrap();
    let messy = source
        .replace("bucket_name /* key */ =", "bucket_name\n/* key */\n=")
        .replace("version  # policy version", "version\n# policy version")
        .replace("  # bucket name", ", # bucket name")
        .replace("  # read access", " # read access")
        .replace("  // placeholder", " // placeholder");
    assert_ne!(messy, source);
    fs::write(main, messy).unwrap();

    let output = Command::new(env!("CARGO_BIN_EXE_carina"))
        .current_dir(project.path())
        .args(["fmt", "."])
        .output()
        .unwrap();
    assert!(output.status.success(), "carina fmt failed: {output:?}");
    for filename in filenames {
        assert_eq!(
            fs::read_to_string(project.path().join(filename)).unwrap(),
            fs::read_to_string(fixture.join(filename)).unwrap(),
            "formatted {filename}"
        );
    }

    let output = Command::new(env!("CARGO_BIN_EXE_carina"))
        .current_dir(project.path())
        .args(["fmt", "--check", "."])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "carina fmt --check failed: {output:?}"
    );
}
