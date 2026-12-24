//! The plugin's launcher and manifests.

use std::{
    fs,
    path::{Path, PathBuf},
    process::{Command, Output},
};

use tempfile::TempDir;

const ROOT: &str = env!("CARGO_MANIFEST_DIR");

fn manifest() -> serde_json::Value {
    let text = fs::read_to_string(Path::new(ROOT).join(".claude-plugin/plugin.json")).unwrap();
    serde_json::from_str(&text).unwrap()
}

#[test]
fn plugin_and_binary_versions_match() {
    assert_eq!(manifest()["version"], env!("CARGO_PKG_VERSION"));
}

fn sh(dir: &Path, script: &str) -> Output {
    Command::new("sh").args(["-c", script]).current_dir(dir).output().unwrap()
}

/// An installed plugin beside a mirror holding a release for this machine.
fn install() -> (TempDir, PathBuf) {
    let tmp = tempfile::tempdir().unwrap();
    let plugin = tmp.path().join("plug in");
    let mirror = tmp.path().join("mirror");
    for dir in [&plugin.join("bin"), &plugin.join(".claude-plugin"), &mirror] {
        fs::create_dir_all(dir).unwrap();
    }
    for file in ["bin/agentboard", ".claude-plugin/plugin.json"] {
        fs::copy(Path::new(ROOT).join(file), plugin.join(file)).unwrap();
    }
    let built = Path::new(env!("CARGO_BIN_EXE_agentboard"));
    let name = built.file_name().unwrap();
    fs::copy(built, mirror.join(name)).unwrap();

    let arch = std::env::consts::ARCH;
    let target = match std::env::consts::OS {
        "linux" => format!("{arch}-unknown-linux-musl"),
        "macos" => format!("{arch}-apple-darwin"),
        "windows" => "$(uname -m)-pc-windows-msvc".to_owned(),
        os => panic!("no release for {os}"),
    };
    let packed = sh(
        &mirror,
        &format!(
            "tar -czf agentboard-{target}.tar.gz {} &&
             {{ sha256sum *.tar.gz || shasum -a 256 *.tar.gz; }} >SHA256SUMS 2>/dev/null",
            name.display()
        ),
    );
    assert!(packed.status.success(), "{packed:?}");
    (tmp, plugin)
}

fn launch(plugin: &Path, args: &str) -> Output {
    let mirror = "file:///$(cd ../mirror && { pwd -W 2>/dev/null || pwd; })";
    sh(plugin, &format!("AGENTBOARD_MIRROR=\"{mirror}\" ./bin/agentboard {args}"))
}

#[test]
fn the_launcher_installs_the_release_and_then_runs_it() {
    let (_tmp, plugin) = install();
    let version = launch(&plugin, "--version");
    let expected = format!("agentboard {}", env!("CARGO_PKG_VERSION"));
    assert_eq!(String::from_utf8_lossy(&version.stdout).trim(), expected, "{version:?}");
    assert_eq!(fs::read_dir(plugin.join(".bin")).unwrap().count(), 1);
}

#[test]
fn the_launcher_rejects_a_corrupt_download() {
    let (_tmp, plugin) = install();
    let corrupted = sh(&plugin, "for f in ../mirror/*.tar.gz; do echo x >>\"$f\"; done");
    assert!(corrupted.status.success());
    let launched = launch(&plugin, "--version");
    assert!(!launched.status.success());
    assert!(
        String::from_utf8_lossy(&launched.stderr).contains("checksum mismatch"),
        "{launched:?}"
    );
    assert_eq!(fs::read_dir(plugin.join(".bin")).unwrap().count(), 0);
}
