use std::fs;
use std::path::Path;
use std::process::Command;

#[test]
fn fmt_preserves_block_comments_in_a_multifile_directory() {
    assert_fmt_fixture("block-comments");
}

#[test]
fn fmt_aligns_trailing_comments_in_a_multifile_directory() {
    assert_fmt_fixture("trailing-comments");
}

fn assert_fmt_fixture(name: &str) {
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../carina-core/tests/fixtures/fmt_smoke")
        .join(name);
    let project = tempfile::tempdir().unwrap();
    let files = [
        "main.crn",
        "exports.crn",
        "providers.crn",
        "backend.crn",
        "module/arguments.crn",
        "module/attributes.crn",
    ];
    fs::create_dir(project.path().join("module")).unwrap();
    for file in files {
        let canonical = fs::read_to_string(fixture.join(file)).unwrap();
        let messy = canonical
            .lines()
            .map(|line| {
                line.trim_start()
                    .replace(" = ", "=")
                    .replace("  #", " #")
                    .replace("  //", " //")
            })
            .collect::<Vec<_>>()
            .join("\n");
        assert_ne!(messy, canonical);
        fs::write(project.path().join(file), messy).unwrap();
    }
    // Exercise directory formatting for the root project and its module.
    for directory in [project.path().to_path_buf(), project.path().join("module")] {
        for args in [["fmt", "."].as_slice(), ["fmt", "--check", "."].as_slice()] {
            let output = Command::new(env!("CARGO_BIN_EXE_carina"))
                .current_dir(&directory)
                .args(args)
                .output()
                .unwrap();
            assert!(output.status.success(), "{args:?}: {output:?}");
        }
    }
    for file in files {
        assert_eq!(
            fs::read_to_string(project.path().join(file)).unwrap(),
            fs::read_to_string(fixture.join(file)).unwrap(),
            "formatted {file}"
        );
    }
}
