use std::env;
use std::path::PathBuf;
use std::process::Command;

fn main() {
	println!("cargo:rustc-link-arg=-zstack-size=65536");
	
	let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").unwrap());
	let root_dir = manifest_dir.parent().unwrap().parent().unwrap();
	let out_dir = PathBuf::from(env::var("OUT_DIR").unwrap());

	let lua_lib_dir = root_dir.join("lua-wasm32-wasip3/lib");
	println!("cargo:rustc-link-search=native={}", lua_lib_dir.display());
	println!("cargo:rustc-link-search=native={}", root_dir.display());
	println!("cargo:rustc-link-lib=static=lua");
	println!("cargo:rustc-link-lib=static=setjmp");

	let wit_file = root_dir.join("../magnetar-cli/bot.wit");
	let gen_script = root_dir.join("gen_wit_lua.py");
	let rs_out = out_dir.join("wit_lua_bridge.rs");
	let lua_types_out = manifest_dir.join("target/magnetar_io.lua");

	println!("cargo:rerun-if-changed={}", wit_file.display());
	println!("cargo:rerun-if-changed={}", gen_script.display());

	let status = Command::new("python")
		.arg(&gen_script)
		.arg("--wit")
		.arg(&wit_file)
		.arg("--world")
		.arg("bot")
		.arg("--rust-out")
		.arg(&rs_out)
		.arg("--lua-out")
		.arg(&lua_types_out)
		.status()
		.expect("Failed to run python gen_wit_lua.py");
	assert!(status.success(), "gen_wit_lua.py failed");
}
