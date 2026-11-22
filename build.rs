use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

fn git(args: &[&str]) -> String {
    let output = Command::new("git").args(args).output().expect("git must be installed to build tlink");

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        panic!("git {:?} failed: {stderr}", args);
    }

    let text = String::from_utf8(output.stdout).expect("git output must be valid utf-8").trim().to_owned();

    if text.is_empty() {
        panic!("git {:?} returned empty output", args);
    }

    text
}

fn main() {
    println!("cargo:rerun-if-changed=.git/HEAD");

    if let Ok(head) = std::fs::read_to_string(".git/HEAD")
        && let Some(reference) = head.trim().strip_prefix("ref: ")
    {
        println!("cargo:rerun-if-changed=.git/{reference}");
    }

    let commit      = git(&["rev-parse", "--short", "HEAD"]);
    let branch      = git(&["rev-parse", "--abbrev-ref", "HEAD"]);
    let commit_secs = git(&["log", "-1", "--format=%ct"]).parse::<i64>().expect("git commit time must be an integer");
    let commit_ms   = commit_secs * 1_000;
    let build_ms    = SystemTime::now().duration_since(UNIX_EPOCH).expect("system clock is before the unix epoch").as_millis();

    println!("cargo:rustc-env=TLINK_GIT_COMMIT={commit}");
    println!("cargo:rustc-env=TLINK_GIT_BRANCH={branch}");
    println!("cargo:rustc-env=TLINK_GIT_TIME={commit_ms}");
    println!("cargo:rustc-env=TLINK_BUILD_TIME={build_ms}");
}
