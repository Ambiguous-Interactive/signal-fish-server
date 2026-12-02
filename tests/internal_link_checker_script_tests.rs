#![cfg(test)]

mod common;

use common::{bash_command, repo_root, unique_temp_dir, write_file};
use std::fs;
use std::path::Path;
#[cfg(unix)]
use std::process::Command;

const CHECKER_FILES: [&str; 3] = [
    "check-internal-links.sh",
    "check_internal_links.py",
    "markdown_code_spans.py",
];

fn install_checker(root: &Path) {
    for name in CHECKER_FILES {
        let source = repo_root().join("scripts").join(name);
        let content = fs::read_to_string(&source)
            .unwrap_or_else(|error| panic!("Failed to read {}: {error}", source.display()));
        write_file(&root.join("scripts").join(name), &content);
    }
}

fn run_git(root: &Path, arguments: &str) {
    let output = bash_command()
        .arg("-lc")
        .arg(format!("git {arguments}"))
        .env_remove("GIT_INDEX_FILE")
        .current_dir(root)
        .output()
        .unwrap_or_else(|error| panic!("Failed to run git {arguments}: {error}"));
    assert!(
        output.status.success(),
        "git {arguments} failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

fn init_fixture(files: &[(&str, &str)]) -> tempfile::TempDir {
    let root = unique_temp_dir("internal-links");
    install_checker(root.path());
    run_git(root.path(), "init -q");
    run_git(root.path(), "config user.email test@example.com");
    run_git(root.path(), "config user.name test");
    for (relative_path, content) in files {
        write_file(&root.path().join(relative_path), content);
    }
    run_git(root.path(), "add -A");
    run_git(root.path(), "commit -qm fixture");
    root
}

fn run_checker(root: &Path, arguments: &[&str]) -> (i32, String) {
    let mut command = bash_command();
    command.arg("scripts/check-internal-links.sh");
    for argument in arguments {
        command.arg(argument);
    }
    let output = command
        .env_remove("GIT_INDEX_FILE")
        .current_dir(root)
        .output()
        .unwrap_or_else(|error| panic!("Failed to run internal link checker: {error}"));

    let mut combined = String::from_utf8_lossy(&output.stdout).to_string();
    combined.push_str(&String::from_utf8_lossy(&output.stderr));
    (
        output.status.code().unwrap_or(-1),
        combined.replace("\r\n", "\n"),
    )
}

fn assert_contains_all(output: &str, needles: &[&str]) {
    for needle in needles {
        assert!(
            output.contains(needle),
            "Expected output to contain {needle:?}.\nOutput:\n{output}"
        );
    }
}

#[test]
fn test_internal_link_checker_accepts_common_markdown_inline_forms() {
    let root = init_fixture(&[
        ("plain.md", "# Plain\n"),
        ("title.md", "# Title\n"),
        ("target-(one).md", "# Parentheses\n"),
        ("escaped).md", "# Escaped\n"),
        ("space target.md", "# Space\n"),
        ("developer's-guide.md", "# Apostrophe\n"),
        (
            "links.md",
            "# Links\n\
             [Plain](plain.md)\n\
             [Title](title.md \"Title text\")\n\
             [Single title](title.md 'Title text')\n\
             [ADR (0001)](plain.md)\n\
             [Parentheses](target-(one).md)\n\
             [Escaped](escaped\\).md)\n\
             [Angle](<space target.md>)\n\
             [Apostrophe](developer's-guide.md)\n\
             [Anchor](title.md#section \"Section\")\n\
             [Two](plain.md) [links](title.md)\n",
        ),
    ]);

    let (status, output) = run_checker(root.path(), &["links.md"]);

    assert_eq!(status, 0, "Valid links must pass.\nOutput:\n{output}");
    assert_contains_all(
        &output,
        &["All 11 internal link(s) in 1 Markdown file(s) are valid."],
    );
}

#[test]
fn test_internal_link_checker_reports_missing_absolute_untracked_and_escape() {
    let outside = unique_temp_dir("internal-links-outside");
    let outside_file = outside.path().join("outside.md");
    write_file(&outside_file, "# Outside\n");

    let root = init_fixture(&[("exists.md", "# Exists\n")]);
    let escape_link = relative_path_between(root.path(), &outside_file);
    write_file(
        &root.path().join("links.md"),
        &format!(
            "# Broken\n\
             [Missing](missing.md)\n\
             [Absolute](/etc/passwd)\n\
             [Untracked](untracked.md)\n\
             [Escape]({escape_link})\n\
             [Apostrophe](missing-developer's-guide.md)\n"
        ),
    );
    run_git(root.path(), "add links.md");
    write_file(&root.path().join("untracked.md"), "# Untracked\n");

    let (status, output) = run_checker(root.path(), &["--quiet", "links.md"]);

    assert_eq!(status, 1, "Broken links must fail.\nOutput:\n{output}");
    assert_contains_all(
        &output,
        &[
            "link 'missing.md' -> file not found",
            "absolute link '/etc/passwd' is not portable",
            "link 'untracked.md' -> target exists locally but is not tracked by git",
            "CI checks out tracked files only",
            "target resolves outside the repository",
            "Internal documentation links must stay within the repository",
            "link 'missing-developer's-guide.md' -> file not found",
            "Found 5 broken internal link(s) across 1 Markdown file(s).",
        ],
    );

    let (status, output) = run_checker(
        root.path(),
        &["--no-git-tracked-check", "--quiet", "links.md"],
    );
    assert_eq!(
        status, 1,
        "Missing and absolute links still fail without tracked checks.\nOutput:\n{output}"
    );
    assert!(
        !output.contains("not tracked by git") && !output.contains("outside the repository"),
        "Tracked and escape checks must be skipped without the tracked option.\nOutput:\n{output}"
    );
}

#[test]
fn test_internal_link_checker_accepts_tracked_directory_targets() {
    let root = init_fixture(&[
        ("docs/nested.md", "# Nested\n"),
        (
            "links.md",
            "# Directories\n[Docs](docs)\n[Docs slash](docs/)\n[File](docs/nested.md)\n",
        ),
    ]);

    let (status, output) = run_checker(root.path(), &["links.md"]);

    assert_eq!(
        status, 0,
        "Tracked directories must pass.\nOutput:\n{output}"
    );
    assert_contains_all(
        &output,
        &["All 3 internal link(s) in 1 Markdown file(s) are valid."],
    );
}

#[test]
fn test_internal_link_checker_ignores_code_spans_and_fences() {
    let root = init_fixture(&[
        ("plain.md", "# Plain\n"),
        (
            "code.md",
            "# Code\n\
             `[One](missing-one.md)`\n\
             ``[Two](missing-two.md)``\n\
             ```\n\
             [Three](missing-three.md)\n\
             ```\n\
             ~~~\n\
             [Four](missing-four.md)\n\
             ~~~\n\
             ``\n\
             [Five](missing-five.md)\n\
             ``\n\
             [`code` label](missing-label.md)\n",
        ),
        (
            "literal.md",
            "# Literal\n\
             \\`[Escaped opener](missing-escaped.md)\\`\n\
             `[Unmatched opener](missing-unmatched.md)\n",
        ),
    ]);

    let (status, output) = run_checker(root.path(), &["--quiet", "code.md"]);

    assert_eq!(
        status, 1,
        "The real link outside a code span must fail.\nOutput:\n{output}"
    );
    assert_contains_all(
        &output,
        &[
            "code.md:13: link 'missing-label.md' -> file not found",
            "Found 1 broken internal link(s) across 1 Markdown file(s).",
        ],
    );
    for ignored in [
        "missing-one.md",
        "missing-two.md",
        "missing-three.md",
        "missing-four.md",
        "missing-five.md",
    ] {
        assert!(
            !output.contains(ignored),
            "Links inside code spans and fences must be ignored: {ignored}\nOutput:\n{output}"
        );
    }

    let (status, output) = run_checker(root.path(), &["--quiet", "literal.md"]);

    assert_eq!(
        status, 1,
        "An escaped or unmatched backtick must not hide a real link.\nOutput:\n{output}"
    );
    assert_contains_all(
        &output,
        &[
            "link 'missing-escaped.md' -> file not found",
            "link 'missing-unmatched.md' -> file not found",
            "Found 2 broken internal link(s) across 1 Markdown file(s).",
        ],
    );
}

#[test]
fn test_internal_link_checker_flags_docs_mode_and_usage() {
    let root = init_fixture(&[
        ("root.md", "[Root](missing-root.md)\n"),
        ("docs/broken.md", "[Docs](missing-docs.md)\n"),
        ("docs/valid.md", "[Valid](../root.md)\n"),
    ]);

    let (status, output) = run_checker(root.path(), &["--docs-only", "--quiet"]);
    assert_eq!(
        status, 1,
        "docs-only mode must report the docs failure.\nOutput:\n{output}"
    );
    assert_contains_all(
        &output,
        &[
            "docs/broken.md:1: link 'missing-docs.md' -> file not found",
            "Found 1 broken internal link(s) across 2 Markdown file(s).",
        ],
    );
    assert!(
        !output.contains("missing-root.md"),
        "docs-only mode must not scan root Markdown files.\nOutput:\n{output}"
    );

    let (status, output) = run_checker(root.path(), &["--help"]);
    assert_eq!(status, 0, "Help must succeed.\nOutput:\n{output}");
    assert_contains_all(
        &output,
        &[
            "Usage: scripts/check-internal-links.sh [OPTIONS] [FILE...]",
            "--no-git-tracked-check",
        ],
    );

    let (status, output) = run_checker(root.path(), &["--bogus"]);
    assert_eq!(status, 2, "Unknown options must fail.\nOutput:\n{output}");
    assert_contains_all(&output, &["ERROR: unknown option: --bogus", "Usage:"]);

    let (status, output) = run_checker(root.path(), &["--quiet", "nothere.md"]);
    assert_eq!(
        status, 0,
        "A missing explicit file argument is skipped.\nOutput:\n{output}"
    );
    assert_contains_all(
        &output,
        &["WARN: skipping missing file argument: nothere.md"],
    );

    let (status, output) = run_checker(
        root.path(),
        &["--no-git-tracked-check", "--quiet", "--", "docs/valid.md"],
    );
    assert_eq!(
        status, 0,
        "The -- separator must pass explicit files.\nOutput:\n{output}"
    );
}

#[cfg(unix)]
#[test]
fn test_internal_link_checker_loads_tracked_paths_once_for_many_links() {
    let mut files = vec![("target.md", "# Target\n")];
    let mut links = String::from("# Many links\n");
    for _ in 0..40 {
        links.push_str("[Target](target.md)\n");
    }
    files.push(("links.md", links.as_str()));
    let root = init_fixture(&files);

    let fake_bin = root.path().join("fake-bin");
    let git_log = root.path().join("git.log");
    let real_git = bash_command()
        .arg("-lc")
        .arg("command -v git")
        .output()
        .expect("git lookup should run");
    assert!(real_git.status.success(), "git must be available");
    let real_git = String::from_utf8_lossy(&real_git.stdout).trim().to_string();
    write_file(
        &fake_bin.join("git"),
        &format!(
            "#!/usr/bin/env bash\nprintf '%s\\n' \"$*\" >> \"$GIT_LOG\"\nexec \"{real_git}\" \"$@\"\n"
        ),
    );
    let mut permissions = fs::metadata(fake_bin.join("git"))
        .expect("fake git metadata")
        .permissions();
    use std::os::unix::fs::PermissionsExt;
    permissions.set_mode(0o755);
    fs::set_permissions(fake_bin.join("git"), permissions).expect("fake git should be executable");

    let inherited_path = std::env::var("PATH").unwrap_or_default();
    let output = Command::new("bash")
        .arg("scripts/check-internal-links.sh")
        .arg("--quiet")
        .arg("links.md")
        .env("PATH", format!("{}:{inherited_path}", fake_bin.display()))
        .env("GIT_LOG", &git_log)
        .env_remove("GIT_INDEX_FILE")
        .current_dir(root.path())
        .output()
        .expect("checker should run with the fake git wrapper");
    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        output.status.success(),
        "Many links to tracked files must pass.\nOutput:\n{combined}"
    );

    let log = fs::read_to_string(&git_log).expect("git log should be readable");
    let ls_files_calls = log.lines().filter(|line| line.contains("ls-files")).count();
    assert_eq!(
        ls_files_calls, 2,
        "The checker must load the tracked file list once and the Markdown list once, \
         not once per link.\nGit log:\n{log}"
    );
}

#[cfg(unix)]
#[test]
fn test_internal_link_checker_handles_paths_with_spaces() {
    let root = init_fixture(&[
        ("space target.md", "# Space\n"),
        ("space dir/nested.md", "# Nested\n"),
        (
            "links.md",
            "[Space](<space target.md>)\n[Dir](<space dir/nested.md>)\n",
        ),
    ]);

    let (status, output) = run_checker(root.path(), &["links.md"]);

    assert_eq!(status, 0, "Paths with spaces must pass.\nOutput:\n{output}");
}

fn relative_path_between(from_directory: &Path, to_path: &Path) -> String {
    let from_components: Vec<_> = from_directory.components().collect();
    let to_components: Vec<_> = to_path.components().collect();
    let mut common_length = 0;
    while common_length < from_components.len()
        && common_length < to_components.len()
        && from_components[common_length] == to_components[common_length]
    {
        common_length += 1;
    }

    let mut parts: Vec<String> = Vec::new();
    for component in &from_components[common_length..] {
        if matches!(component, std::path::Component::Normal(_)) {
            parts.push("..".to_string());
        }
    }
    for component in &to_components[common_length..] {
        parts.push(component.as_os_str().to_string_lossy().to_string());
    }
    parts.join("/")
}
