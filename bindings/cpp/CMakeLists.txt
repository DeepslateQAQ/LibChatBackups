cmake_minimum_required(VERSION 3.20)

project(LibChatBackups VERSION 0.2.0 LANGUAGES CXX
    HOMEPAGE_URL "https://github.com/DeepslateQAQ/LibChatBackups")

include(GNUInstallDirs)
include(CMakePackageConfigHelpers)

option(LCB_BUILD_TESTS "Build the C++ binding tests" OFF)
option(LCB_USE_SHARED "Link the shared LibChatBackups C ABI library" ON)
option(LCB_INSTALL_NATIVE_LIBRARY "Install the native C ABI library" ON)

set(LCB_C_HEADER_DIR
    "${CMAKE_CURRENT_SOURCE_DIR}/../../crates/lcb-ffi/include"
    CACHE PATH "Directory containing libchatbackups.h")
set(LCB_LIBRARY_DIR
    "${CMAKE_CURRENT_SOURCE_DIR}/../../target/release"
    CACHE PATH "Directory containing liblcb_ffi.so/.dylib/lcb_ffi.dll")
set(LCB_NATIVE_LIBRARY "" CACHE FILEPATH
    "Explicit path to the C ABI library (the DLL for shared Windows builds)")

if(NOT EXISTS "${LCB_C_HEADER_DIR}/libchatbackups.h")
    message(FATAL_ERROR
        "libchatbackups.h not found in ${LCB_C_HEADER_DIR}. "
        "Build it with `cargo build --locked --release -p lcb-ffi`.")
endif()
if(NOT EXISTS "${CMAKE_CURRENT_SOURCE_DIR}/include/libchatbackups.hpp")
    message(FATAL_ERROR "bindings/cpp/include/libchatbackups.hpp is missing")
endif()
if(NOT EXISTS "${CMAKE_CURRENT_SOURCE_DIR}/include/nlohmann/json.hpp")
    message(FATAL_ERROR "bindings/cpp/include/nlohmann/json.hpp is missing")
endif()

if(LCB_USE_SHARED)
    set(LCB_NATIVE_TYPE SHARED)
    if(WIN32)
        set(_lcb_filename lcb_ffi.dll)
    else()
        set(_lcb_filename "liblcb_ffi${CMAKE_SHARED_LIBRARY_SUFFIX}")
    endif()
else()
    set(LCB_NATIVE_TYPE STATIC)
    set(_lcb_filename "${CMAKE_STATIC_LIBRARY_PREFIX}lcb_ffi${CMAKE_STATIC_LIBRARY_SUFFIX}")
endif()

if(LCB_NATIVE_LIBRARY)
    get_filename_component(LCB_NATIVE_LIBRARY "${LCB_NATIVE_LIBRARY}" ABSOLUTE)
    if(NOT EXISTS "${LCB_NATIVE_LIBRARY}")
        message(FATAL_ERROR
            "LCB_NATIVE_LIBRARY does not exist: ${LCB_NATIVE_LIBRARY}")
    endif()
else()
    get_filename_component(_lcb_library_dir "${LCB_LIBRARY_DIR}" ABSOLUTE
        BASE_DIR "${CMAKE_CURRENT_SOURCE_DIR}")

    unset(_lcb_found_library CACHE)
    find_file(_lcb_found_library NAMES "${_lcb_filename}"
        HINTS "${_lcb_library_dir}" NO_DEFAULT_PATH)
    if(NOT _lcb_found_library)
        message(FATAL_ERROR
            "LibChatBackups native library ${_lcb_filename} not found in "
            "${_lcb_library_dir}. Build it with "
            "`cargo build --locked --release -p lcb-ffi` and pass "
            "-DLCB_LIBRARY_DIR=<target/release>.")
    endif()
    set(LCB_NATIVE_LIBRARY "${_lcb_found_library}")
endif()

message(STATUS "LibChatBackups native library: ${LCB_NATIVE_LIBRARY}")
message(STATUS "LibChatBackups C header: ${LCB_C_HEADER_DIR}/libchatbackups.h")

get_filename_component(LCB_NATIVE_NAME "${LCB_NATIVE_LIBRARY}" NAME)
set(LCB_NATIVE_DESTINATION "${CMAKE_INSTALL_LIBDIR}")
add_library(lcb_native ${LCB_NATIVE_TYPE} IMPORTED GLOBAL)
add_library(LibChatBackups::lcb_native ALIAS lcb_native)
set_target_properties(lcb_native PROPERTIES
    IMPORTED_LOCATION "${LCB_NATIVE_LIBRARY}"
    INTERFACE_INCLUDE_DIRECTORIES "${LCB_C_HEADER_DIR}")
if(WIN32 AND LCB_USE_SHARED)
    # Cargo's lcb_ffi.lib is the static library, not the DLL import library.
    get_filename_component(_lcb_native_dir "${LCB_NATIVE_LIBRARY}" DIRECTORY)
    unset(_lcb_implib CACHE)
    find_file(_lcb_implib NAMES lcb_ffi.dll.lib liblcb_ffi.dll.a
        PATHS "${_lcb_native_dir}" NO_DEFAULT_PATH REQUIRED)
    set_target_properties(lcb_native PROPERTIES IMPORTED_IMPLIB "${_lcb_implib}")
    get_filename_component(LCB_IMPLIB_NAME "${_lcb_implib}" NAME)
    set(LCB_NATIVE_DESTINATION "${CMAKE_INSTALL_BINDIR}")
endif()

# C++17 RAII wrapper target.
add_library(lcb INTERFACE)
target_include_directories(lcb INTERFACE
    "$<BUILD_INTERFACE:${CMAKE_CURRENT_SOURCE_DIR}/include>"
    "$<INSTALL_INTERFACE:${CMAKE_INSTALL_INCLUDEDIR}>")
target_link_libraries(lcb INTERFACE lcb_native)
target_compile_features(lcb INTERFACE cxx_std_17)
add_library(LibChatBackups::lcb ALIAS lcb)

if(LCB_BUILD_TESTS)
    enable_testing()
    add_subdirectory(tests)
endif()

# ---------------------------------------------------------------------------
# Installation
# ---------------------------------------------------------------------------

install(FILES
    "${CMAKE_CURRENT_SOURCE_DIR}/include/libchatbackups.hpp"
    "${LCB_C_HEADER_DIR}/libchatbackups.h"
    DESTINATION "${CMAKE_INSTALL_INCLUDEDIR}")
install(FILES
    "${CMAKE_CURRENT_SOURCE_DIR}/include/nlohmann/json.hpp"
    DESTINATION "${CMAKE_INSTALL_INCLUDEDIR}/nlohmann")
install(FILES
    "${CMAKE_CURRENT_SOURCE_DIR}/third_party/NOTICE"
    "${CMAKE_CURRENT_SOURCE_DIR}/third_party/nlohmann-json-LICENSE.txt"
    DESTINATION "${CMAKE_INSTALL_DOCDIR}")

if(LCB_INSTALL_NATIVE_LIBRARY)
    install(FILES "${LCB_NATIVE_LIBRARY}" DESTINATION "${LCB_NATIVE_DESTINATION}")
    if(WIN32 AND LCB_USE_SHARED)
        install(FILES "${_lcb_implib}" DESTINATION "${CMAKE_INSTALL_LIBDIR}")
    endif()
endif()

set(LCB_CMAKE_INSTALL_DIR "${CMAKE_INSTALL_LIBDIR}/cmake/LibChatBackups")

configure_package_config_file(
    "${CMAKE_CURRENT_SOURCE_DIR}/cmake/LibChatBackupsConfig.cmake.in"
    "${CMAKE_CURRENT_BINARY_DIR}/LibChatBackupsConfig.cmake"
    INSTALL_DESTINATION "${LCB_CMAKE_INSTALL_DIR}"
    PATH_VARS CMAKE_INSTALL_INCLUDEDIR CMAKE_INSTALL_LIBDIR LCB_NATIVE_DESTINATION)

write_basic_package_version_file(
    "${CMAKE_CURRENT_BINARY_DIR}/LibChatBackupsConfigVersion.cmake"
    VERSION "${PROJECT_VERSION}"
    COMPATIBILITY SameMajorVersion)

install(FILES
    "${CMAKE_CURRENT_BINARY_DIR}/LibChatBackupsConfig.cmake"
    "${CMAKE_CURRENT_BINARY_DIR}/LibChatBackupsConfigVersion.cmake"
    DESTINATION "${LCB_CMAKE_INSTALL_DIR}")
