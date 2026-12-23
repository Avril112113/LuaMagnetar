#![no_std]

pub const BUNDLE_MAGIC: &[u8; 16] = b"LUAMAGNETAR_V1\0\0";
pub const BUNDLE_CAPACITY: usize = 512 * 1024; // 512 KiB
