use std::path::{Path, PathBuf};

fn main() {
    let manifest_dir = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap());
    let lvgl_root = manifest_dir.join("vendor").join("lvgl-sys").join("vendor");
    let lvgl_src = lvgl_root.join("lvgl").join("src");
    let lv_config_dir = lvgl_root.join("include");
    let c_driver = manifest_dir.join("c_driver");

    println!("cargo:rerun-if-changed={}", c_driver.join("driver.c").display());
    println!("cargo:rerun-if-changed={}", c_driver.join("driver.h").display());
    println!("cargo:rerun-if-changed={}", c_driver.join("btc_mask.h").display());
    println!("cargo:rerun-if-changed={}", c_driver.join("ui_assets.h").display());
    println!("cargo:rerun-if-changed={}", c_driver.join("ui_fonts.h").display());
    println!("cargo:rerun-if-changed={}", c_driver.join("karpuz_anim.h").display());
    println!("cargo:rerun-if-changed={}", c_driver.join("tinf.h").display());
    println!("cargo:rerun-if-changed={}", c_driver.join("tinflate.c").display());

    let mut build = cc::Build::new();
    build.flag("-march=rv64gc");
    build.flag("-mabi=lp64d");
    add_c_files(&mut build, &lvgl_src);
    build
        .file(c_driver.join("driver.c"))
        .file(c_driver.join("tinflate.c"))
        .define("LV_CONF_INCLUDE_SIMPLE", Some("1"))
        .include(&lvgl_src)
        .include(&lvgl_root)
        .include(&lv_config_dir)
        .include(&c_driver)
        .warnings(false)
        .compile("nano3s_ui_driver");
}

fn add_c_files(build: &mut cc::Build, dir: &Path) {
    for entry in dir.read_dir().unwrap() {
        let entry = entry.unwrap();
        let path = entry.path();
        if entry.file_type().unwrap().is_dir() {
            add_c_files(build, &path);
        } else if path.extension().and_then(|s| s.to_str()) == Some("c") {
            build.file(&path);
        }
    }
}
