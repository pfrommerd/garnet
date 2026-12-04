use std::{env, fs, path::PathBuf, process::Command};

fn run(command: &mut Command) {
    let status = command
        .status()
        .unwrap_or_else(|e| panic!("{command:?}: {e}"));
    assert!(status.success(), "{command:?} failed: {status}");
}

fn main() {
    let out = PathBuf::from(env::var_os("OUT_DIR").unwrap());
    let browser = out.join("browser");
    fs::create_dir_all(&browser).unwrap();
    for file in [
        "package.json",
        "package-lock.json",
        "build.mjs",
        "editor.js",
        "worker.js",
        "preview.test.mjs",
    ] {
        println!("cargo:rerun-if-changed=browser/{file}");
        fs::copy(format!("browser/{file}"), browser.join(file)).unwrap();
    }
    for input in ["../garnet-markdown", "../../Cargo.toml", "../../Cargo.lock"] {
        println!("cargo:rerun-if-changed={input}");
    }

    // An independent target directory avoids contending for the outer Cargo build's lock.
    let target = out.join("wasm-target");
    run(Command::new(env::var_os("CARGO").unwrap())
        .args([
            "build",
            "--locked",
            "--release",
            "--manifest-path",
            "../garnet-markdown/Cargo.toml",
            "--target",
            "wasm32-unknown-unknown",
            "--target-dir",
        ])
        .arg(&target)
        .env_remove("CARGO_ENCODED_RUSTFLAGS")
        .env_remove("RUSTFLAGS"));

    let npm = if cfg!(windows) { "npm.cmd" } else { "npm" };
    run(Command::new(npm).current_dir(&browser).args([
        "ci",
        "--include=dev",
        "--no-audit",
        "--no-fund",
        "--prefer-offline",
    ]));
    run(Command::new(npm)
        .current_dir(browser)
        .args(["run", "build", "--"])
        .arg(target.join("wasm32-unknown-unknown/release/garnet_markdown.wasm")));
}
