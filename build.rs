use std::path::Path;
use std::process::Command;

fn main() {
    let sources = [
        "runtime/main.ts",
        "runtime/provider.ts",
        "runtime/sandbox.ts",
        "runtime/ui_probe.ts",
        "runtime/build.mjs",
    ];
    for src in sources {
        println!("cargo:rerun-if-changed={src}");
    }
    let dists = [Path::new("src/dist/runtime.mjs"), Path::new("src/dist/ui_probe.mjs")];
    let needs_rebuild = dists.iter().any(|dist| {
        !dist.exists()
            || (Path::new("node_modules").exists()
            && dist
                .metadata()
                .and_then(|m| m.modified())
                .ok()
                .is_some_and(|dist_mtime| {
                    sources.iter().any(|s| {
                        Path::new(s)
                            .metadata()
                            .and_then(|m| m.modified())
                            .ok()
                            .is_some_and(|src_mtime| src_mtime > dist_mtime)
                    })
                }))
    });
    if needs_rebuild {
        let status = Command::new("node")
            .arg("runtime/build.mjs")
            .status()
            .expect("failed to spawn node runtime/build.mjs to refresh src/dist/runtime.mjs");
        assert!(status.success(), "node runtime/build.mjs failed");
    }
}
