//! 使用独立临时项目验证实际检索入口，不依赖本仓库规模或模糊查询排名。

use starcode_cli::core::tools::codebase_search::search_codebase;
use std::path::Path;

fn fixture() -> tempfile::TempDir {
    let dir = tempfile::tempdir().expect("temporary project");
    std::fs::create_dir(dir.path().join("src")).expect("source directory");
    std::fs::write(
        dir.path().join("src/shortlist.rs"),
        "pub fn orion_shortlist_selector(names: &[&str]) -> Vec<String> {\n    names.iter().filter(|name| name.starts_with(\"orion\")).map(|name| (*name).to_owned()).collect()\n}\n",
    )
    .expect("shortlist source");
    std::fs::write(
        dir.path().join("src/unrelated.rs"),
        "pub fn unrelated_counter(value: usize) -> usize { value + 1 }\n",
    )
    .expect("unrelated source");
    dir
}

fn search(root: &Path, query: &str) -> String {
    search_codebase(root, query, None).expect("codebase search")
}

#[test]
fn exact_identifier_returns_the_matching_file_and_source() {
    let project = fixture();
    let output = search(project.path(), "orion_shortlist_selector");

    let first_file = output
        .lines()
        .find(|line| line.starts_with("src/"))
        .expect("ranked source file");
    assert!(first_file.starts_with("src/shortlist.rs:"), "{output}");
    assert!(
        output.contains("pub fn orion_shortlist_selector"),
        "{output}"
    );
    assert!(output.contains("```"), "source must be fenced: {output}");
}

#[test]
fn lexical_words_recall_the_identifier_without_a_model() {
    let project = fixture();
    let output = search(project.path(), "orion shortlist selector");

    assert!(output.contains("src/shortlist.rs:"), "{output}");
    assert!(!output.contains("No relevant code found"), "{output}");
}

#[test]
fn project_state_and_gitignored_files_are_not_searchable() {
    let project = fixture();
    std::fs::create_dir(project.path().join(".star")).expect("state directory");
    std::fs::create_dir(project.path().join("ignored")).expect("ignored directory");
    std::fs::write(project.path().join(".gitignore"), "ignored/\n").expect("ignore rules");
    for path in [".star/private.rs", "ignored/private.rs"] {
        std::fs::write(
            project.path().join(path),
            "pub fn excluded_directory_marker() -> bool { true }\n",
        )
        .expect("excluded source");
    }

    let output = search(project.path(), "excluded_directory_marker");

    assert!(output.contains("CodebaseSearch: 0 result(s)"), "{output}");
    assert!(
        !output.contains("pub fn excluded_directory_marker"),
        "{output}"
    );
}

#[test]
fn empty_project_returns_a_diagnostic_instead_of_a_false_match() {
    let project = tempfile::tempdir().expect("empty project");
    let output = search(project.path(), "missing_unique_identifier");

    assert!(output.contains("CodebaseSearch: 0 result(s)"), "{output}");
    assert!(output.contains("No relevant code found"), "{output}");
    assert!(output.contains("Diagnosis:"), "{output}");
}

#[test]
fn search_roots_do_not_share_results() {
    let first = fixture();
    let second = tempfile::tempdir().expect("second project");
    std::fs::write(
        second.path().join("different.rs"),
        "pub fn orion_shortlist_selector() -> bool { false }\n",
    )
    .expect("second source");

    let first_output = search(first.path(), "orion_shortlist_selector");
    let second_output = search(second.path(), "orion_shortlist_selector");

    assert!(first_output.contains("src/shortlist.rs:"), "{first_output}");
    assert!(!first_output.contains("different.rs:"), "{first_output}");
    assert!(second_output.contains("different.rs:"), "{second_output}");
    assert!(
        !second_output.contains("src/shortlist.rs:"),
        "{second_output}"
    );
}
