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
- [./lua-wasm32-wasip3/](./lua-wasm32-wasip3/) - Built from https://github.com/Avril112113/lua_wasm_wasi_sdk_build  
- [./build.bat](./build.bat) - Just a little helper to build all the 3 separate crates.  
- [./crates/wit_lua_gen/](./crates/wit_lua_gen/) - Parses the bot WIT to generate the Rust-to-Lua bindings and LuaLS types.  
- [./bot.wit](./bot.wit) - Vendored copy of the Magnetar bot WIT contract. Runtime/CLI bindings and LuaLS types are generated from this file; `init` and `types` write `library/magnetar_io.lua`.  
- [./libsetjmp.a](./libsetjmp.a) - Copied from wasi-sdk sysroot.  


## Project Layout
- `main.lua` is the required entrypoint and is bundled as module `main`.
- `foo/bar.lua` is bundled as module `foo.bar` (`require("foo.bar")`); `foo/init.lua` is bundled as module `foo` (`require("foo")`).
- Only `.lua` files are bundled. `library/` and `.vscode/` are ignored by `pack` and `watch`.
- Duplicate module names (for example `foo.lua` and `foo/init.lua`) are rejected with an error listing the conflicting files.
- `init` creates `main.lua`, `.vscode/settings.json`, and `library/magnetar_io.lua`; `types` writes the LuaLS definitions to `library/magnetar_io.lua` by default.


## Packaging and Watch
- `--strip` strips debug line numbers and local names from Lua bytecode: smaller bytecode and bundle with slightly lower startup/GC overhead, but tracebacks lose debug line info. Leave it off while developing.
- `pack` builds the bot in memory and writes the `.wasm` atomically (temp file in the output directory, then rename), so a failed build never leaves a partial output.
- `watch` rebuilds on saved `.lua` changes (debounced, ignoring `library/` and `.vscode/`) and restarts the optional command after `--` on success (for example `-- magnetar view combat --bot bot.wasm`).
- On a failed watch build, the previous child process keeps running and the existing output `.wasm` is left untouched; watch prints the error and says the previous process is still running. The child is stopped and waited on restart and on exit/Ctrl+C.


## Bot Authoring
Available standard libraries: base, package, coroutine, table, string, math, utf8, debug. There is no `io` or `os`; `require` only finds bundled modules.

Fuel and performance tips (ticks run at 100 Hz under a fuel and memory budget):
- Prefer flat accessors such as `Bot.get_motion_flat()` (returns `position.x, position.y, velocity.x, velocity.y, heading, angular_velocity`) to avoid allocating nested record tables; other record-returning bindings have `*_flat` variants too.
- Localize `Bot` functions, `coroutine.yield`, and similar hot lookups at the top of the chunk so functions capture them as upvalues, and precompute constants (for example `local SCAN_WIDTH = math.rad(30)`) instead of recomputing them per tick.
- Guard debug work with `if Bot.debug_enabled() then ... end`. `Bot.debug_enabled()` is cached and returns true in local play and false in the Arena and during validation. When debug is disabled, debug draw/text bindings are no-ops and `print` is suppressed; when enabled, local play prints and draws normally. Keep `string.format` and expensive string building inside the guard.
- Avoid per-tick table/string churn: reuse tables instead of allocating new ones, and avoid `string.format` or large concatenations in hot loops.
- Keep each tick small: instructions, allocations, and host calls consume fuel, and Magnetar's default craft memory limit is 4 MiB. Advance via one tick per `tick()` return, `coroutine.yield()`, or `Bot.sleep()`.


## Vector2 Support
Magnetar returns vector-like records (`Vector`, `Position`, `Velocity`, and any other WIT record whose only fields are numeric `x` and `y`) as Lua tables. To use a custom Vector2 library (for example `avmath.vector2`), register its metatable once during startup before retrieving records:

```lua
Bot.set_vector_metatable(MyVector2Metatable)
---@class Vector : MyVector2
```

`Bot.set_vector_metatable(metatable)` applies that metatable to every vector-like table created by the Bot bindings, including nested vectors and vectors inside lists; pass `nil` to clear it. Other vector-like records (`Position`, `Velocity`) inherit from `Vector` in the generated LuaLS types, so the single `---@class Vector : Vector2` annotation exposes Vector2 methods and operators on all of them. The `*_flat` accessors still return plain numbers and are unaffected.


## Entry Points and Ticking
- `tick()` is called once per tick; returning submits the tick's outputs and advances one tick.
- `run()` is an alternative coroutine loop; `coroutine.yield()` and `Bot.sleep()` both advance one tick while preserving the call stack and locals. If both `run` and `tick` are defined, `run` takes precedence.
- `Bot.sleep()` cannot be called during startup (top-level chunk code before ticking begins); the runtime guard rejects it with an error. Call it from `tick()` or `run()`.


## WIT Compound Type Mappings
When extending `bot.wit`, generated Lua bindings and LuaLS types map WIT types as follows:
- `record` parameters and returns use Lua tables keyed by snake_case field names.
- `list<T>` and `tuple<...>` use Lua sequence tables indexed from 1 (`{ v1, v2 }`); returns are new tables.
- `option<T>` maps to `nil` for none, otherwise a value of `T`.
- `variant` maps to a tagged table `{ tag = "<case-name>", value = <payload> }` using the original WIT case names; unit cases use `value = nil`.
- `result<ok, err>` uses the same tagged table with tags `"ok"` and `"err"`; unit sides use `value = nil`.
- `flags` are Lua integer bitmasks (bit N is the Nth flag; up to 64 flags).
- `char` is an integer Unicode codepoint.
- Functions returning a record also expose a `<name>_flat` variant that returns the record's leaves in depth-first field order.

Generated `library/magnetar_io.lua` files repeat this convention note in their header. Unsupported WIT resource/handle, future, stream, map, and error-context types fail generation with an explicit error.


## AI Disclosure
Majority of this code was written by an LLM, it has been reviewed.  
*I just wanted to focus on writing a Lua based fleet, because I can.*
