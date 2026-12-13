//! Cargo integration for the Tailwind assets.
//! Embed generated CSS and icons so the running app needs no build tools.
use std::{env, fs, path::Path, path::PathBuf, process::Command};

fn main() {
    let module = PathBuf::from(env::var_os("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR"));
    let root = module
        .join("../../..")
        .canonicalize()
        .expect("Platform root");
    let assets = module.join("assets");
    let output = PathBuf::from(env::var_os("OUT_DIR").expect("OUT_DIR"));
    embed_icons(&assets, &output);

    println!("cargo:rerun-if-env-changed=BILIBI_DEV_CSS");
    println!("cargo:rerun-if-env-changed=BILIBI_DEV_ASSETS");
    println!("cargo:rustc-check-cfg=cfg(bilibi_dev_assets)");
    if env::var_os("BILIBI_DEV_ASSETS").is_some() {
        // The development server serves the stylesheet and scripts from disk,
        // so no file under assets/ is a compiler input in this build.
        println!("cargo:rustc-cfg=bilibi_dev_assets");
    }
    let css = if let Some(prepared) = env::var_os("BILIBI_DEV_CSS") {
        // The launcher scans its sources before Cargo runs. include_str! tells
        // rustc and Cargo to track the CSS itself without regenerating icons.
        let prepared = PathBuf::from(prepared);
        assert!(
            prepared.is_absolute(),
            "BILIBI_DEV_CSS must be an absolute path"
        );
        prepared
    } else if let Some(directory) = env::var_os("BILIBI_DEV_ASSETS") {
        // Never embedded: src/assets.rs reads this directory on each request.
        let directory = PathBuf::from(directory);
        assert!(
            directory.is_absolute(),
            "BILIBI_DEV_ASSETS must be an absolute path"
        );
        directory.join("app.css")
    } else {
        build_css(&root, &module, &assets, &output)
    };
    println!(
        "cargo:rustc-env=BILIBI_EMBEDDED_CSS={}",
        css.to_str().expect("UTF-8 stylesheet path")
    );
}

fn build_css(root: &Path, module: &Path, assets: &Path, output: &Path) -> PathBuf {
    watch(&root.join("apps"), module, assets);
    println!(
        "cargo:rerun-if-changed={}",
        root.join(".gitignore").display()
    );
    let script = root.join("scripts/build-assets.sh");
    println!("cargo:rerun-if-changed={}", script.display());
    let css = output.join("app.css");
    let status = Command::new("bash")
        .arg(script)
        .arg("--output")
        .arg(&css)
        .status()
        .expect("run scripts/build-assets.sh (requires Node.js >=22 and npm)");
    assert!(
        status.success(),
        "UI asset build failed; see diagnostics above"
    );
    css
}

// Watch source trees, including additions and mounted containers. Split the
// ancestors of assets so npm's cache and the optional local output are excluded:
// neither is an input, and watching them can trigger redundant rebuilds.
fn watch(path: &Path, module: &Path, assets: &Path) {
    if path == assets.join("node_modules") || path == assets.join("app.css") {
        return;
    }
    if module.starts_with(path) || path == assets {
        for entry in fs::read_dir(path).expect("read UI source tree") {
            watch(&entry.expect("UI source entry").path(), module, assets);
        }
    } else {
        println!("cargo:rerun-if-changed={}", path.display());
    }
}

// The action vocabulary, backed by the vendored SVGs.
// Generate Rust data into OUT_DIR: deployed apps never read icon files or need
// Tailwind to discover a class name. Preserve SVG children verbatim so solid
// icons retain their fill-rule and clip-rule attributes.
fn embed_icons(assets: &Path, output: &Path) {
    let mut code = String::new();
    let sprites: [(&str, String); 4] = [
        ("icons.svg", String::from("<svg xmlns=\"http://www.w3.org/2000/svg\"><symbol id=\"missing-icon\" viewBox=\"0 0 24 24\"><rect x=\"4.5\" y=\"4.5\" width=\"15\" height=\"15\" rx=\"2\" stroke-dasharray=\"3 3\"/></symbol>")),
        ("icons-solid.svg", String::from("<svg xmlns=\"http://www.w3.org/2000/svg\">")),
        ("icons-mini.svg", String::from("<svg xmlns=\"http://www.w3.org/2000/svg\">")),
        ("icons-micro.svg", String::from("<svg xmlns=\"http://www.w3.org/2000/svg\">")),
    ];
    let mut symbols: [Vec<String>; 4] = Default::default();
    for (constant, directories) in [
        (
            "HEROICONS",
            vec![
                ("heroicons/24/outline", "", 24, 0usize),
                ("heroicons/24/solid", "-solid", 24, 1),
                ("heroicons/20/solid", "-mini", 20, 2),
                ("heroicons/16/solid", "-micro", 16, 3),
            ],
        ),
        ("GLYPHS", vec![("product-icons", "", 24, 0usize)]),
    ] {
        let mut icons = Vec::new();
        for (directory, suffix, size, sprite_idx) in directories {
            let sprite_path = format!("/assets/{}", sprites[sprite_idx].0);
            let directory = assets.join("vendor").join(directory);
            println!("cargo:rerun-if-changed={}", directory.display());
            for entry in fs::read_dir(directory).expect("vendored SVG directory") {
                let path = entry.expect("vendored SVG entry").path();
                if path.extension().is_none_or(|extension| extension != "svg") {
                    continue;
                }
                let name = format!("{}{suffix}", path.file_stem().unwrap().to_str().unwrap());
                let svg = fs::read_to_string(&path).expect("read vendored SVG");
                let (head, body) = svg.split_once('>').expect("SVG opening element");
                let body = body.trim().strip_suffix("</svg>").expect("SVG end");
                let attribute = |key: &str| {
                    head.split_once(&format!(" {key}=\""))
                        .and_then(|(_, rest)| rest.split_once('"'))
                        .map_or("", |(value, _)| value)
                };
                let view_box = attribute("viewBox");
                let fill = attribute("fill");
                let stroke_width = attribute("stroke-width");
                assert!(
                    !view_box.is_empty() && !fill.is_empty(),
                    "{}",
                    path.display()
                );
                symbols[sprite_idx].push(format!(
                    "<symbol id=\"{name}\" viewBox=\"{view_box}\">{body}</symbol>"
                ));
                icons.push((
                    name.clone(),
                    format!(
                        "SvgIcon {{ name: {name:?}, view_box: {view_box:?}, fill: {fill:?}, \
                     stroke_width: {stroke_width:?}, size: {size}, sprite: {sprite_path:?}, body: {body:?} }}"
                    ),
                ));
            }
        }
        icons.sort_by(|a, b| a.0.cmp(&b.0));
        assert!(icons.windows(2).all(|pair| pair[0].0 != pair[1].0));
        code.push_str(&format!("const {constant}: &[SvgIcon] = &[\n"));
        if constant == "GLYPHS" {
            code.push_str("MISSING,\n");
        }
        for (_, icon) in icons {
            code.push_str(&icon);
            code.push_str(",\n");
        }
        code.push_str("];\n");
    }
    for ((filename, mut svg), mut entries) in sprites.into_iter().zip(symbols) {
        entries.sort_unstable();
        for entry in entries {
            svg.push_str(&entry);
        }
        svg.push_str("</svg>");
        write_if_changed(&output.join(filename), svg.as_bytes()).expect("write SVG icon sprite");
    }
    let catalog: serde_json::Value = serde_json::from_str(
        &fs::read_to_string(assets.join("vendor/product-icons/catalog.json"))
            .expect("icon action vocabulary"),
    )
    .expect("icon action JSON");
    for (constant, key) in [("ACTIONS", "actions"), ("SHELL", "shell")] {
        code.push_str(&format!("const {constant}: &[(&str, &str)] = &[\n"));
        for (name, target) in catalog[key].as_object().expect("icon action mapping") {
            let target = target.as_str().expect("icon action target");
            code.push_str(&format!("({name:?}, {target:?}),\n"));
        }
        code.push_str("];\n");
    }
    write_if_changed(&output.join("icons.rs"), code.as_bytes())
        .expect("write embedded icon catalogue");
}

fn write_if_changed(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    if fs::read(path).is_ok_and(|old| old == bytes) {
        return Ok(());
    }
    fs::write(path, bytes)
}
