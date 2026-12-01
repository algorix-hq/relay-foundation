use std::path::Path;
use std::process::Command;

const ALLOWED_FILES: [&str; 2] = ["AGENTS.md", "EXAMPLES.md"];
const ALLOWED_DIRECTORIES: [&str; 1] = ["skills/work-with-relay/"];
const MARKDOWN_EXTENSIONS: [&str; 4] = [".md", ".mdx", ".mdc", ".markdown"];

fn markdown_outside_allowlist<'a>(paths: impl IntoIterator<Item = &'a str>) -> Vec<&'a str> {
    paths
        .into_iter()
        .filter(|path| {
            let lowercase = path.to_ascii_lowercase();
            MARKDOWN_EXTENSIONS
                .iter()
                .any(|extension| lowercase.ends_with(extension))
        })
        .filter(|path| !ALLOWED_FILES.contains(path))
        .filter(|path| {
            !ALLOWED_DIRECTORIES
                .iter()
                .any(|directory| path.starts_with(directory))
        })
        .collect()
}

#[test]
fn tracked_markdown_stays_inside_the_allowlist() {
    let repository = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let listing = Command::new("git")
        .args(["ls-files", "-z"])
        .current_dir(&repository)
        .output()
        .expect("git lists the tracked files");
    assert!(listing.status.success(), "git ls-files failed");
    let listing = String::from_utf8(listing.stdout).expect("tracked paths are UTF-8");
    let present = listing
        .split('\0')
        .filter(|path| repository.join(path).is_file());

    let stray = markdown_outside_allowlist(present);

    assert!(
        stray.is_empty(),
        "markdown outside the allowlist: {stray:?}\n\
         This repository keeps no prose documents; they go stale and nothing enforces them. \
         Move the content instead:\n\
         - a rule: a type, a lint or a test, with the reason in its failure message\n\
         - how to build, run or verify: a script under scripts/\n\
         - design and plans: the Relay page in Notion\n\
         - what changed and why: the commit message"
    );
}

#[test]
fn markdown_outside_the_allowlist_is_reported() {
    let stray = markdown_outside_allowlist([
        "AGENTS.md",
        "EXAMPLES.md",
        "skills/work-with-relay/references/client.md",
        "crates/relay-protocol/src/lib.rs",
        "docs/plan.md",
        "crates/relay-bridge/README.MD",
        "skills/other/SKILL.md",
    ]);

    assert_eq!(
        stray,
        [
            "docs/plan.md",
            "crates/relay-bridge/README.MD",
            "skills/other/SKILL.md"
        ]
    );
}
