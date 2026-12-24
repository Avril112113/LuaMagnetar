#![allow(non_snake_case, non_camel_case_types, unused_unsafe, unused_variables)]

mod libc_shims;

use core::ffi::{c_char, c_int};
use mlua_sys::*;
use luamagnetar_shared::{BUNDLE_CAPACITY, BUNDLE_MAGIC};

wit_bindgen::generate!({
	path: "../../../magnetar-cli/bot.wit",
	world: "bot",
});


include!(concat!(env!("OUT_DIR"), "/wit_lua_bridge.rs"));

#[repr(C, align(16))]
struct BundleStorage {
	magic: [u8; 16],
	payload_len: u32,
	data: [u8; BUNDLE_CAPACITY],
}

#[used]
static mut LUA_BUNDLE: BundleStorage = BundleStorage {
	magic: *BUNDLE_MAGIC,
	payload_len: 0,
	data: [0u8; BUNDLE_CAPACITY],
};

unsafe fn bundle_slice() -> &'static [u8] {
	let len = unsafe { core::ptr::read_volatile(&raw const LUA_BUNDLE.payload_len) } as usize;
	if len == 0 || len > BUNDLE_CAPACITY {
		return &[];
	}
	unsafe { &(&raw const LUA_BUNDLE.data).as_ref().unwrap()[..len] }
}

fn read_u32(buf: &[u8], pos: &mut usize) -> Option<usize> {
	let bytes: [u8; 4] = buf.get(*pos..*pos + 4)?.try_into().ok()?;
	*pos += 4;
	Some(u32::from_le_bytes(bytes) as usize)
}

unsafe fn register_bundled_modules(l: *mut lua_State) {
	let buf = unsafe { bundle_slice() };
	let mut pos = 0;
	let Some(raw_count) = read_u32(buf, &mut pos) else { return };
	let count = raw_count & 0x7FFF_FFFF;

	unsafe {
		lua_getglobal(l, c"package".as_ptr());

		lua_getfield(l, -1, c"preload".as_ptr());
		for _ in 0..count {
			let Some(nlen) = read_u32(buf, &mut pos) else { break };
			let Some(name_bytes) = buf.get(pos..pos + nlen) else { break };
			pos += nlen;

			let Some(clen) = read_u32(buf, &mut pos) else { break };
			pos += clen;

			let Some(dlen) = read_u32(buf, &mut pos) else { break };
			pos += dlen;

			let mut cname = Vec::with_capacity(nlen + 1);
			cname.extend_from_slice(name_bytes);
			cname.push(0);

			lua_pushcfunction(l, load_bundled);
			lua_setfield(l, -2, cname.as_ptr() as *const c_char);
		}
		lua_pop(l, 1);

		lua_pushstring(l, c"".as_ptr());
		lua_setfield(l, -2, c"path".as_ptr());

		lua_pushstring(l, c"".as_ptr());
		lua_setfield(l, -2, c"cpath".as_ptr());

		lua_getfield(l, -1, c"searchers".as_ptr());
		for i in 2..luaL_len(l, -1) {
			lua_pushnil(l);
			lua_seti(l, -2, i);
		}
		lua_pop(l, 1);

		lua_pop(l, 1);
	}
}

unsafe extern "C-unwind" fn load_bundled(L: *mut lua_State) -> c_int {
	unsafe {
		let mut req_len = 0usize;
		let name_ptr = lua_tolstring(L, 1, &mut req_len);
		if name_ptr.is_null() {
			return luaL_error(L, c"missing module name".as_ptr());
		}
		let req_name = core::slice::from_raw_parts(name_ptr as *const u8, req_len);

		let buf = bundle_slice();
		let mut pos = 0;
		let Some(raw_count) = read_u32(buf, &mut pos) else {
			return luaL_error(L, c"corrupt lua bundle".as_ptr());
		};
		let count = raw_count & 0x7FFF_FFFF;

		for _ in 0..count {
			let Some(nlen) = read_u32(buf, &mut pos) else { break };
			let Some(name_bytes) = buf.get(pos..pos + nlen) else { break };
			pos += nlen;

			let Some(clen) = read_u32(buf, &mut pos) else { break };
			let Some(chunk_bytes) = buf.get(pos..pos + clen) else { break };
			pos += clen;

			let Some(dlen) = read_u32(buf, &mut pos) else { break };
			let Some(code) = buf.get(pos..pos + dlen) else { break };
			pos += dlen;

			if name_bytes == req_name {
				if luaL_loadbuffer(
					L,
					code.as_ptr() as *const c_char,
					code.len(),
					chunk_bytes.as_ptr() as *const c_char,
				) != LUA_OK
				{
					return luaL_error(L, c"%s".as_ptr(), lua_tostring(L, -1));
				}
				lua_call(L, 0, 1);
				return 1;
			}
		}

		luaL_error(L, c"module not found".as_ptr())
	}
}

// unsafe extern "C-unwind" fn lua_print(L: *mut lua_State) -> c_int {
// 	unsafe {
// 		let n = lua_gettop(L);
// 		if !io::debug_enabled() {
// 			return 0;
// 		}
// 		let mut line = String::new();
// 		for i in 1..=n {
// 			let mut len = 0usize;
// 			let ptr = luaL_tolstring(L, i, &mut len);
// 			if i > 1 {
// 				line.push('\t');
// 			}
// 			if !ptr.is_null() {
// 				line.push_str(&String::from_utf8_lossy(core::slice::from_raw_parts(ptr as *const u8, len)));
// 			}
// 			lua_pop(L, 1);
// 		}
// 		println!("{}", line);
// 		0
// 	}
// }

static mut LUA_STATE: *mut lua_State = core::ptr::null_mut();

/// Stops the Wasm instance with a trap; used for unrecoverable runtime errors.
fn trap() -> ! {
	#[cfg(target_arch = "wasm32")]
	unsafe {
		core::arch::wasm32::unreachable()
	}
	#[cfg(not(target_arch = "wasm32"))]
	{
		panic!("wasm trap requested")
	}
}

/// Protected-call error handler: returns the error message with a traceback.
unsafe extern "C-unwind" fn lua_error_handler(L: *mut lua_State) -> c_int {
	unsafe {
		let mut msg_len = 0usize;
		let msg = lua_tolstring(L, 1, &mut msg_len);
		if msg.is_null() {
			// Non-string error objects are described by type instead of passing
			// a null pointer to the formatter.
			let type_name = luaL_typename(L, 1);
			if type_name.is_null() {
				luaL_traceback(L, L, c"(error object is not a string)".as_ptr(), 1);
			} else {
				lua_pushfstring(L, c"(error object is a %s value)".as_ptr(), type_name);
				let fallback = lua_tostring(L, -1);
				if fallback.is_null() {
					luaL_traceback(L, L, c"(error object is not a string)".as_ptr(), 1);
				} else {
					luaL_traceback(L, L, fallback, 1);
				}
			}
		} else {
			luaL_traceback(L, L, msg, 1);
		}
		1
	}
}

unsafe fn push_traceback_handler(l: *mut lua_State) -> c_int {
	unsafe {
		lua_pushcfunction(l, lua_error_handler);
		lua_gettop(l)
	}
}

unsafe fn print_lua_error(l: *mut lua_State) {
	unsafe {
		let mut len = 0usize;
		let err = lua_tolstring(l, -1, &mut len);
		if err.is_null() {
			let type_name = luaL_typename(l, -1);
			if type_name.is_null() {
				eprintln!("(error object is not a string)");
			} else {
				let type_name = core::ffi::CStr::from_ptr(type_name).to_string_lossy();
				eprintln!("(error object is not a string, got {type_name})");
			}
		} else {
			let bytes = core::slice::from_raw_parts(err as *const u8, len);
			eprintln!("{}", String::from_utf8_lossy(bytes));
		}
	}
}

/// Prints an error object from `err_state` and a traceback generated from it,
/// without letting traceback generation hide the original error.
unsafe fn report_lua_error(l: *mut lua_State, err_state: *mut lua_State) {
	unsafe {
		print_lua_error(err_state);
		let top = lua_gettop(l);
		luaL_traceback(l, err_state, core::ptr::null(), 0);
		if lua_gettop(l) == top + 1 {
			print_lua_error(l);
			lua_pop(l, 1);
		}
	}
}

unsafe fn get_or_init_lua() -> *mut lua_State {
	unsafe {
		if !LUA_STATE.is_null() {
			return LUA_STATE;
		}

		libc_shims::preserve_shims();

		let l = luaL_newstate();
		if l.is_null() {
			eprintln!("Luamagnetar runtime: failed to allocate Lua state (out of memory)");
			trap();
		}
		for (name, func) in [
			(c"_G", luaopen_base as lua_CFunction),
			(c"package", luaopen_package),
			(c"coroutine", luaopen_coroutine),
			(c"table", luaopen_table),
			(c"string", luaopen_string),
			(c"math", luaopen_math),
			(c"utf8", luaopen_utf8),
			(c"debug", luaopen_debug),
		] {
			luaL_requiref(l, name.as_ptr(), func, 1);
			lua_pop(l, 1);
		}

		// lua_pushcfunction(l, lua_print);
		// lua_setglobal(l, c"print".as_ptr());

		register_Bot(l);
		register_bundled_modules(l);

		let errfunc = push_traceback_handler(l);
		lua_getglobal(l, c"require".as_ptr());
		lua_pushstring(l, c"main".as_ptr());
		if lua_pcall(l, 1, 0, errfunc) != LUA_OK {
			print_lua_error(l);
			lua_pop(l, 1);
			lua_remove(l, errfunc);
			trap();
		}
		lua_remove(l, errfunc);

		LUA_STATE = l;
		l
	}
}

struct Bot;
static mut RUN_THREAD: *mut lua_State = core::ptr::null_mut();

impl Guest for Bot {
	fn tick() {
		unsafe {
			let l = get_or_init_lua();

			// 1. Imperative `run()` coroutine (supports both `coroutine.yield()` and `magnetar.sleep()`)
			lua_getglobal(l, c"run".as_ptr());
			let has_run = lua_isfunction(l, -1) != 0;
			lua_pop(l, 1);

			if has_run {
				if RUN_THREAD.is_null() {
					let co = lua_newthread(l);
					if co.is_null() {
						eprintln!("Luamagnetar runtime: failed to create Lua thread (out of memory)");
						trap();
					}
					lua_setglobal(l, c"__magnetar_run_co".as_ptr()); // anchor in global so GC never collects it
					lua_getglobal(co, c"run".as_ptr());
					RUN_THREAD = co;
				}

				let mut nres: c_int = 0;
				let status = lua_resume(RUN_THREAD, l, 0, &mut nres);

				if status == LUA_YIELD {
					if nres > 0 {
						lua_pop(RUN_THREAD, nres);
					}
					lua_gc(l, LUA_GCSTEP, 2);
					return;
				} else if status == LUA_OK {
					if nres > 0 {
						lua_pop(RUN_THREAD, nres);
					}
					RUN_THREAD = core::ptr::null_mut();
					lua_pushnil(l);
					lua_setglobal(l, c"__magnetar_run_co".as_ptr());
					lua_gc(l, LUA_GCSTEP, 2);
					return;
				} else {
					report_lua_error(l, RUN_THREAD);
					RUN_THREAD = core::ptr::null_mut();
					lua_pushnil(l);
					lua_setglobal(l, c"__magnetar_run_co".as_ptr());
					trap();
				}
			}

			// 2. Per-frame `tick()` callback
			let errfunc = push_traceback_handler(l);
			lua_getglobal(l, c"tick".as_ptr());
			if lua_isfunction(l, -1) != 0 {
				if lua_pcall(l, 0, 0, errfunc) != LUA_OK {
					print_lua_error(l);
					lua_pop(l, 1);
					lua_remove(l, errfunc);
					trap();
				}
			} else {
				lua_pop(l, 1);
			}
			lua_remove(l, errfunc);

			lua_gc(l, LUA_GCSTEP, 2);
		}
	}
}

export!(Bot);
