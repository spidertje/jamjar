#------------------------------------------------------------------------
# jamjar VST3 — built against the MIT Steinberg VST3 SDK.
#
# cmake -S vst3 -B target/vst3 -DVST3SDK_PATH=~/.vst3sdk
# cmake --build target/vst3
#
# tools/vst3_build.sh wraps this (clones the SDK on first run, builds the
# Rust core first, then this project).
#------------------------------------------------------------------------
cmake_minimum_required(VERSION 3.25)
project(jamjar-vst3 VERSION 0.1.0 LANGUAGES CXX C)

if(NOT DEFINED VST3SDK_PATH)
    message(FATAL_ERROR "pass -DVST3SDK_PATH=<path to a vst3sdk checkout>")
endif()

set(SMTG_ENABLE_VST3_PLUGIN_EXAMPLES OFF CACHE BOOL "" FORCE)
set(SMTG_ENABLE_VST3_HOSTING_EXAMPLES OFF CACHE BOOL "" FORCE)
set(SMTG_ENABLE_VSTGUI_SUPPORT OFF CACHE BOOL "" FORCE)
add_subdirectory(${VST3SDK_PATH} ${CMAKE_CURRENT_BINARY_DIR}/vst3sdk EXCLUDE_FROM_ALL)

#------------------------------------------------------------------------
# the plug-in
#------------------------------------------------------------------------
smtg_add_vst3plugin(JamJar
    source/jamjar_vst3.cpp
    source/jamjar_ids.h
)
# module entry points (the SDK helper's public_sdk_SOURCE_DIR is not visible
# from outside the SDK's own subdirectory, so pick the right main by hand)
if(APPLE)
    target_sources(JamJar PRIVATE ${VST3SDK_PATH}/public.sdk/source/main/macmain.cpp)
elseif(WIN32)
    target_sources(JamJar PRIVATE ${VST3SDK_PATH}/public.sdk/source/main/dllmain.cpp)
else()
    target_sources(JamJar PRIVATE ${VST3SDK_PATH}/public.sdk/source/main/linuxmain.cpp)
endif()

# Rust core (crates/vst3core): shared library living NEXT to the plugin
# binary inside the bundle; $ORIGIN/@loader_path rpath resolves it there.
if(NOT DEFINED JAMJAR_CORE_DIR)
    set(JAMJAR_CORE_DIR ${CMAKE_CURRENT_SOURCE_DIR}/../target/release)
endif()
if(APPLE)
    set(JAMJAR_CORE_LIB ${JAMJAR_CORE_DIR}/libjamjar_vst3core.dylib)
elseif(WIN32)
    set(JAMJAR_CORE_LIB ${JAMJAR_CORE_DIR}/jamjar_vst3core.dll)
else()
    set(JAMJAR_CORE_LIB ${JAMJAR_CORE_DIR}/libjamjar_vst3core.so)
endif()
if(NOT EXISTS ${JAMJAR_CORE_LIB})
    message(FATAL_ERROR "core lib not found: ${JAMJAR_CORE_LIB} (run cargo build --release -p jamjar-vst3core)")
endif()

add_library(jamjar_core SHARED IMPORTED GLOBAL)
set_target_properties(jamjar_core PROPERTIES
    IMPORTED_LOCATION ${JAMJAR_CORE_LIB}
    IMPORTED_IMPLIB ${JAMJAR_CORE_DIR}/jamjar_vst3core.lib)

target_link_libraries(JamJar PRIVATE jamjar_core sdk)

if(APPLE)
    set_target_properties(JamJar PROPERTIES INSTALL_RPATH "@loader_path" BUILD_WITH_INSTALL_RPATH TRUE)
else()
    set_target_properties(JamJar PROPERTIES INSTALL_RPATH "$ORIGIN" BUILD_WITH_INSTALL_RPATH TRUE)
endif()
# The session runs a background network thread; hosts dlclose modules, and a
# still-running thread landing on unmapped code is a SIGSEGV. nodelete makes
# the unload a no-op (matches the kComponentNonDiscardable promise).
if(NOT APPLE)
    target_link_options(JamJar PRIVATE -Wl,-z,nodelete)
endif()
add_custom_command(TARGET JamJar POST_BUILD
    COMMAND ${CMAKE_COMMAND} -E copy_if_different ${JAMJAR_CORE_LIB} $<TARGET_FILE_DIR:JamJar>/)

#------------------------------------------------------------------------
# headless live gate: loads the built bundle like a host would, feeds
# transport + a signal, listens for click + others over a live hub.
#------------------------------------------------------------------------
add_executable(jamjar-vst3check check/main.cpp)
target_compile_options(jamjar-vst3check PRIVATE -g)
target_link_options(jamjar-vst3check PRIVATE -rdynamic)
target_include_directories(jamjar-vst3check PRIVATE ${VST3SDK_PATH})
target_compile_features(jamjar-vst3check PRIVATE cxx_std_17)
if(UNIX AND NOT APPLE)
    target_link_libraries(jamjar-vst3check PRIVATE sdk pluginterfaces base dl)
    target_link_options(jamjar-vst3check PRIVATE -Wl,-z,nodelete)
endif()
