// The commit a binary was built from, embedded by each app's build script.
//
// Include it from a build script and call it from `main`:
//
// ```ignore
// include!("../../build-support/git-version.rs");
// fn main() { emit_git_commit(); /* … */ }
// ```
//
// It sets `LIGHTCRAFT_GIT_COMMIT` to the short hash, with `-dirty` when the checkout has
// uncommitted changes, or `unknown` without git. A worktree's `.git` is a file, so the
// directories and the ref come from git itself; the emitted `rerun-if-changed` entries make an
// incremental build pick up a new commit instead of keeping the old hash.

use std::path::{Path, PathBuf};
use std::process::Command;

fn git(dir: &Path, args: &[&str]) -> Option<String> {
    let out = Command::new("git").args(args).current_dir(dir).output().ok()?;
    if !out.status.success() {
        return None;
    }
    Some(String::from_utf8(out.stdout).ok()?.trim().to_owned())
}

fn emit_git_commit() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=../../build-support/git-version.rs");
    let manifest = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap_or_default());
    let commit = git(&manifest, &["rev-parse", "--short", "HEAD"]).map(|hash| {
        let dirty = git(&manifest, &["status", "--porcelain"]).is_some_and(|status| !status.is_empty());
        if dirty { format!("{hash}-dirty") } else { hash }
    });
    // The hash must not survive a commit or a checkout in an incremental build: watch HEAD, the
    // branch it names (loose in the common .git dir, or in packed-refs) and the reflog, which every
    // commit, merge, reset and checkout appends to.
    if let Some(git_dir) = git(&manifest, &["rev-parse", "--absolute-git-dir"]) {
        let git_dir = PathBuf::from(git_dir);
        watch(git_dir.join("HEAD"));
        watch(git_dir.join("logs").join("HEAD"));
        watch(git_dir.join("packed-refs"));
        if let (Some(head_ref), Some(common)) = (
            git(&manifest, &["rev-parse", "--symbolic-full-name", "HEAD"]),
            git(&manifest, &["rev-parse", "--path-format=absolute", "--git-common-dir"]),
        ) {
            // A detached HEAD names no ref.
            if head_ref != "HEAD" {
                watch(Path::new(&common).join(&head_ref));
            }
        }
    }
    println!("cargo:rustc-env=LIGHTCRAFT_GIT_COMMIT={}", commit.as_deref().unwrap_or("unknown"));
}

fn watch(path: PathBuf) {
    if path.exists() {
        println!("cargo:rerun-if-changed={}", path.display());
    }
}
