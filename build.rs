use std::{env, fs, path::PathBuf};

fn main() {
    // Bin-only link arg; the bin has `test = false`, so `cargo test` runs the lib tests unelevated.
    println!("cargo:rerun-if-changed=dirstat.manifest");
    println!("cargo:rerun-if-changed=assets/dirstat.ico");
    let dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").unwrap());
    let manifest = dir.join("dirstat.manifest");
    let icon = dir.join("assets").join("dirstat.ico");
    let rc = PathBuf::from(env::var("OUT_DIR").unwrap()).join("dirstat.rc");
    // Manifest resource id 1 (RT_MANIFEST = 24) and application icon resource id 1.
    let script = format!(
        "1 24 \"{}\"\n1 ICON \"{}\"\n",
        manifest.display().to_string().replace('\\', "/"),
        icon.display().to_string().replace('\\', "/"),
    );
    fs::write(&rc, script).unwrap();
    embed_resource::compile(&rc, embed_resource::NONE).manifest_required().unwrap();
}
