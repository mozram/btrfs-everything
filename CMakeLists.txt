cmake_minimum_required(VERSION 3.21)

project(btrfs_everything VERSION 1.0.0 LANGUAGES C)

set(CMAKE_C_STANDARD 11)
set(CMAKE_C_STANDARD_REQUIRED ON)
set(CMAKE_C_EXTENSIONS ON)

add_executable(btrfs-everything
    src/main.c
)

target_compile_options(btrfs-everything PRIVATE
    -Wall
    -Wextra
    -Wpedantic
)

install(TARGETS btrfs-everything RUNTIME DESTINATION bin)
