# Generated CMake package for Lua 5.5.1 (wasm32-wasip3)
if(NOT TARGET Lua::Lua)
  add_library(Lua::Lua STATIC IMPORTED)

  set_target_properties(Lua::Lua PROPERTIES
    IMPORTED_LOCATION "${CMAKE_CURRENT_LIST_DIR}/lib/liblua.a"
    INTERFACE_INCLUDE_DIRECTORIES "${CMAKE_CURRENT_LIST_DIR}/include"
    INTERFACE_COMPILE_OPTIONS "-fno-exceptions;SHELL:-mllvm -wasm-use-legacy-eh=false;SHELL:-mllvm -wasm-enable-sjlj"
    INTERFACE_LINK_LIBRARIES "m;wasi-emulated-signal;wasi-emulated-process-clocks;setjmp"
  )
endif()
