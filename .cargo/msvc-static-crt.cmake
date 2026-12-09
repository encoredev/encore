# Static MSVC runtime for CMake-built C deps, matching `+crt-static`.
set(CMAKE_MSVC_RUNTIME_LIBRARY "MultiThreaded$<$<CONFIG:Debug>:Debug>")
