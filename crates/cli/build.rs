use std::env;
use std::fs;
use std::io;
use std::path::PathBuf;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR")?);
    let root_dir = manifest_dir
        .parent()
        .and_then(|dir| dir.parent())
        .ok_or_else(|| io::Error::other("cli crate should live under crates/"))?;
    let out_dir = PathBuf::from(env::var("OUT_DIR")?);

    let wit_file = root_dir.join("../magnetar-cli/bot.wit");
    println!("cargo:rerun-if-changed={}", wit_file.display());

    let generated = luamagnetar_wit_lua::generate(&wit_file, "bot").map_err(io::Error::other)?;
    fs::write(out_dir.join("magnetar_io.lua"), generated.lua_types)?;
    Ok(())
}
