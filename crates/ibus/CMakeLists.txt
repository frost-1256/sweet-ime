# IBus engine: the Rust engine (the static library the fcitx5 addon also
# uses) plus a small C frontend built on libibus.
cmake_minimum_required(VERSION 3.16)
project(sweet-ime-ibus LANGUAGES C)

set(CMAKE_C_STANDARD 11)
set(CMAKE_C_STANDARD_REQUIRED ON)

include(GNUInstallDirs)
find_package(PkgConfig REQUIRED)
# Input purposes and IBusEngineClass::set_content_type need IBus 1.5.4.
pkg_check_modules(IBUS REQUIRED IMPORTED_TARGET ibus-1.0>=1.5.4)
find_package(Threads REQUIRED)

set(SWEET_DATADIR "${CMAKE_INSTALL_FULL_DATADIR}/sweet-ime" CACHE PATH "Where system.dict is installed")
# STRING, not FILEPATH: a bare name must stay bare so it is looked up in PATH.
set(SWEET_SETTINGS "${CMAKE_INSTALL_FULL_BINDIR}/sweet-settings" CACHE STRING "Settings app path or name in PATH")

# The component file shows the Sweet IME version.
file(STRINGS "${CMAKE_CURRENT_SOURCE_DIR}/../../Cargo.toml" SWEET_VERSION_LINE
     REGEX "^version = \"[^\"]+\"" LIMIT_COUNT 1)
string(REGEX REPLACE "^version = \"([^\"]+)\".*" "\\1" SWEET_VERSION "${SWEET_VERSION_LINE}")

if(DEFINED ENV{CARGO_TARGET_DIR})
    set(CARGO_TARGET_DIR "$ENV{CARGO_TARGET_DIR}")
else()
    set(CARGO_TARGET_DIR "${CMAKE_BINARY_DIR}/cargo")
endif()
set(SWEET_RUST_LIB "${CARGO_TARGET_DIR}/release/libsweet_fcitx5.a")

add_custom_target(sweet_ibus_rust
    COMMAND ${CMAKE_COMMAND} -E env
        "CARGO_TARGET_DIR=${CARGO_TARGET_DIR}"
        "SWEET_IME_DATADIR=${SWEET_DATADIR}"
        "SWEET_IME_BINDIR=${CMAKE_INSTALL_FULL_BINDIR}"
        cargo build --release --locked -p sweet-fcitx5
    WORKING_DIRECTORY "${CMAKE_CURRENT_SOURCE_DIR}"
    BYPRODUCTS "${SWEET_RUST_LIB}"
    USES_TERMINAL
    COMMENT "Building the Rust engine")

add_executable(ibus-engine-sweetime src/engine.c)
add_dependencies(ibus-engine-sweetime sweet_ibus_rust)
target_include_directories(ibus-engine-sweetime PRIVATE "${CMAKE_CURRENT_SOURCE_DIR}/../fcitx5/cpp")
target_compile_definitions(ibus-engine-sweetime PRIVATE "SWEET_SETTINGS_PATH=\"${SWEET_SETTINGS}\"")
target_compile_options(ibus-engine-sweetime PRIVATE -Wall -Wextra)
target_link_libraries(ibus-engine-sweetime PRIVATE PkgConfig::IBUS "${SWEET_RUST_LIB}" Threads::Threads
    ${CMAKE_DL_LIBS} m)
target_link_options(ibus-engine-sweetime PRIVATE "LINKER:--as-needed")

set(SWEET_ENGINE_EXEC "${CMAKE_INSTALL_FULL_LIBEXECDIR}/ibus-engine-sweetime")
configure_file(data/sweetime.xml.in "${CMAKE_CURRENT_BINARY_DIR}/sweetime.xml" @ONLY)
install(TARGETS ibus-engine-sweetime DESTINATION "${CMAKE_INSTALL_LIBEXECDIR}")
install(FILES "${CMAKE_CURRENT_BINARY_DIR}/sweetime.xml" DESTINATION "${CMAKE_INSTALL_DATADIR}/ibus/component")
