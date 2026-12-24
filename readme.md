# LuaMagnetar

Lua 5.5 bot building tool for https://magnetar.gniady.dev/

```sh
Commands:
  init   Create or updates a Lua Magnetar project
  pack   Compile Lua files to bytecode and bundle into a Magnetar .wasm bot
  watch  Watch Lua files and rebuild automatically on changes
  info   Inspect bundled Lua modules and capacity inside a built .wasm bot
  types  Write LuaLS type definitions for magnetar:bot/io
  help   Print this message or the help of the given subcommand(s)
```


## Project Structure
- [./crates/cli/](./crates/cli/) - The `luamagnetar` cli for packing a Lua project into a .wasm  
- [./crates/runtime/](./crates/runtime/) - The Lua executor, the CLI embeds the compiled lua byte code directly into the WASM binary this produces.  
- [./crates/compiler/](./crates/compiler/) - Used by the CLI to pre-compile the Lua bytecode for faster startup.  
- [./crates/shared/](./crates/shared/) - A few shared config values, notably `BUNDLE_CAPACITY`.  
- [./lua-wasm32-wasip3/](./lua-wasm32-wasip3/) - Built from a modified version of Lua's Makefile. (I really should put this into a GH repo...)  
- [./build.bat](./build.bat) - Just a little helper to build all the 3 separate crates.  
- [./crates/wit_lua_gen/](./crates/wit_lua_gen/) - Parses the bot WIT to generate the Rust-to-Lua bindings and LuaLS types.  
- [./bot.wit](./bot.wit) - Vendored copy of the Magnetar bot WIT contract; runtime and CLI bindings and LuaLS types are generated from this file.  
- [./libsetjmp.a](./libsetjmp.a) - Copied from wasi-sdk sysroot.  


## AI Disclosure
Majority of this code was written by an LLM, it has been reviewed.  
*I just wanted to focus on writing a Lua based fleet, because I can.*
