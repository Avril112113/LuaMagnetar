use core::ffi::{c_char, c_int, c_long, c_longlong, c_void};
use core::ptr;

#[repr(C)]
pub struct timespec {
	pub tv_sec: c_longlong,
	pub tv_nsec: c_long,
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn clock_gettime(_clk_id: c_int, tp: *mut timespec) -> c_int {
	if !tp.is_null() {
		unsafe {
			(*tp).tv_sec = 0;
			(*tp).tv_nsec = 0;
		}
	}
	0
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn __clock_gettime(_clk_id: c_int, tp: *mut timespec) -> c_int {
	if !tp.is_null() {
		unsafe {
			(*tp).tv_sec = 0;
			(*tp).tv_nsec = 0;
		}
	}
	0
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn time(tloc: *mut c_longlong) -> c_longlong {
	if !tloc.is_null() {
		unsafe { *tloc = 0; }
	}
	0
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn gettimeofday(tv: *mut timespec, _tz: *mut c_void) -> c_int {
	if !tv.is_null() {
		unsafe {
			(*tv).tv_sec = 0;
			(*tv).tv_nsec = 0;
		}
	}
	0
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn clock() -> c_long {
	0
}

#[unsafe(no_mangle)] pub unsafe extern "C" fn fopen(_: *const c_char, _: *const c_char) -> *mut c_void { ptr::null_mut() }
#[unsafe(no_mangle)] pub unsafe extern "C" fn freopen(_: *const c_char, _: *const c_char, _: *mut c_void) -> *mut c_void { ptr::null_mut() }
#[unsafe(no_mangle)] pub unsafe extern "C" fn fclose(_: *mut c_void) -> c_int { 0 }
#[unsafe(no_mangle)] pub unsafe extern "C" fn fread(_: *mut c_void, _: usize, _: usize, _: *mut c_void) -> usize { 0 }
#[unsafe(no_mangle)] pub unsafe extern "C" fn getc(_: *mut c_void) -> c_int { -1 }
#[unsafe(no_mangle)] pub unsafe extern "C" fn fgetc(_: *mut c_void) -> c_int { -1 }
#[unsafe(no_mangle)] pub unsafe extern "C" fn fgets(_: *mut c_char, _: c_int, _: *mut c_void) -> *mut c_char { ptr::null_mut() }
#[unsafe(no_mangle)] pub unsafe extern "C" fn ungetc(_: c_int, _: *mut c_void) -> c_int { -1 }
#[unsafe(no_mangle)] pub unsafe extern "C" fn getenv(_: *const c_char) -> *mut c_char { ptr::null_mut() }

pub fn preserve_shims() {
	let ptrs: [*const (); 14] = [
		clock_gettime as *const (),
		__clock_gettime as *const (),
		time as *const (),
		gettimeofday as *const (),
		clock as *const (),
		fopen as *const (),
		freopen as *const (),
		fclose as *const (),
		fread as *const (),
		getc as *const (),
		fgetc as *const (),
		fgets as *const (),
		ungetc as *const (),
		getenv as *const (),
	];
	unsafe {
		core::ptr::read_volatile(&ptrs);
	}
}
