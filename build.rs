use std::{env, fs, path::PathBuf, process::Command};

fn build_web() {
    println!("cargo:rerun-if-env-changed=SOFTSCREEN_VERSION");
    for input in [
        "web/src",
        "web/index.html",
        "web/tsconfig.json",
        "web/vite.config.ts",
        "web/package.json",
        "web/package-lock.json",
        "web/node_modules/.package-lock.json",
        "assets/Inter-Regular.ttf",
        "packaging/icons/app.svg",
    ] {
        println!("cargo:rerun-if-changed={input}");
    }
    let out = PathBuf::from(env::var_os("OUT_DIR").unwrap());
    let dist = out.join("web");
    let status = Command::new("node")
        .current_dir("web")
        .args([
            "node_modules/vite/bin/vite.js",
            "build",
            "--emptyOutDir",
            "--outDir",
        ])
        .arg(&dist)
        .status()
        .expect("Building the sender requires Node.js 24 or newer on PATH");
    assert!(
        status.success(),
        "Sender build failed. Run npm ci in web/ before cargo build."
    );

    let mut assets: Vec<_> = fs::read_dir(dist.join("assets"))
        .expect("Missing Vite assets")
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    assets.sort();
    let mut routes = String::from("match path {\n");
    for name in assets {
        let mime = match name.rsplit('.').next() {
            Some("js") => "text/javascript; charset=utf-8",
            Some("css") => "text/css; charset=utf-8",
            Some("ttf") => "font/ttf",
            _ => panic!("Unknown sender asset type: {name}"),
        };
        let path = format!("/assets/{name}");
        routes.push_str(&format!(
            "{path:?} => Some(({mime:?}, include_bytes!(concat!(env!(\"OUT_DIR\"), \"/web\", {path:?})))),\n"
        ));
    }
    routes.push_str("_ => None }");
    fs::write(out.join("web_assets.rs"), routes).expect("Could not write sender asset routes");
}

fn main() {
    build_web();
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=packaging/windows/softscreen.rc");
    println!("cargo:rerun-if-changed=packaging/windows/softscreen.ico");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        embed_resource::compile_for(
            "packaging/windows/softscreen.rc",
            ["softscreen"],
            embed_resource::ParamsIncludeDirs(["packaging/windows"]),
        )
        .manifest_required()
        .expect("Could not embed the Softscreen icon");
    }
}
