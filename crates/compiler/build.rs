use std::env;
use std::path::PathBuf;

fn main() {
	let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").unwrap());
	let root_dir = manifest_dir.parent().unwrap().parent().unwrap();

	let lua_lib_dir = root_dir.join("lua-wasm32-wasip3/lib");
	println!("cargo:rerun-if-changed={}", lua_lib_dir.join("liblua.a").display());
	println!("cargo:rustc-link-search=native={}", lua_lib_dir.display());
	println!("cargo:rustc-link-search=native={}", root_dir.display());
	println!("cargo:rustc-link-lib=static=lua");
	println!("cargo:rustc-link-lib=static=setjmp");
}
