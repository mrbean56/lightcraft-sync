//! Embeds the source commit in `lightcraft-cli --version`.
include!("../../build-support/git-version.rs");

fn main() {
    emit_git_commit();
}
