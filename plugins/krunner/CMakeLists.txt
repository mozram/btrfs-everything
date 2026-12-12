cmake_minimum_required(VERSION 3.21)

project(cari_krunner LANGUAGES C)

set(CMAKE_C_STANDARD 17)
set(CMAKE_C_STANDARD_REQUIRED ON)
set(CMAKE_C_EXTENSIONS ON)

find_package(PkgConfig REQUIRED)
pkg_check_modules(SYSTEMD REQUIRED IMPORTED_TARGET libsystemd)

add_executable(cari-krunner src/main.c)
target_compile_options(cari-krunner PRIVATE -Wall -Wextra -Wpedantic)
target_link_libraries(cari-krunner PRIVATE PkgConfig::SYSTEMD)

include(GNUInstallDirs)
install(TARGETS cari-krunner RUNTIME DESTINATION ${CMAKE_INSTALL_BINDIR})
