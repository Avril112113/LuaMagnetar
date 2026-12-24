use std::env;
use std::fs;
use std::io;
use std::path::PathBuf;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    // 256 KiB stack still fits within Magnetar's default 4 MiB craft memory limit.
    println!("cargo:rustc-link-arg=-zstack-size=262144");

    let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR")?);
    let root_dir = manifest_dir
        .parent()
        .and_then(|dir| dir.parent())
        .ok_or_else(|| io::Error::other("runtime crate should live under crates/"))?;
    let out_dir = PathBuf::from(env::var("OUT_DIR")?);

    let lua_lib_dir = root_dir.join("lua-wasm32-wasip3/lib");
    println!("cargo:rustc-link-search=native={}", lua_lib_dir.display());
    println!("cargo:rustc-link-search=native={}", root_dir.display());
    println!("cargo:rustc-link-lib=static=lua");
    println!("cargo:rustc-link-lib=static=setjmp");

    let wit_file = root_dir.join("../magnetar-cli/bot.wit");
    let bridge_out = out_dir.join("wit_lua_bridge.rs");
    println!("cargo:rerun-if-changed={}", wit_file.display());

    let generated = luamagnetar_wit_lua::generate(&wit_file, "bot").map_err(io::Error::other)?;
    fs::write(&bridge_out, generated.rust_bridge)?;
    Ok(())
}
