cmake_minimum_required(VERSION 3.21)

project(krunner_btrfs_everything LANGUAGES CXX)

set(KDE_INSTALL_USE_QT_SYS_PATHS ON)

find_package(ECM REQUIRED NO_MODULE)
set(CMAKE_MODULE_PATH ${ECM_MODULE_PATH})

include(KDEInstallDirs)
include(KDECMakeSettings)
include(KDECompilerSettings NO_POLICY_SCOPE)

set(KDE_INSTALL_PLUGINDIR "${KDE_INSTALL_LIBDIR}/qt6/plugins")

find_package(Qt6 REQUIRED COMPONENTS Core Gui)
find_package(KF6CoreAddons REQUIRED)
find_package(KF6Runner REQUIRED)
find_package(SQLite3 REQUIRED)

set(CMAKE_LIBRARY_OUTPUT_DIRECTORY "${CMAKE_BINARY_DIR}/lib")

kcoreaddons_add_plugin(krunner_btrfs_everything
    SOURCES runner.cpp
    INSTALL_NAMESPACE "kf6/krunner"
)

target_compile_features(krunner_btrfs_everything PRIVATE cxx_std_20)
target_compile_options(krunner_btrfs_everything PRIVATE
    -Wall
    -Wextra
    -Wpedantic
)
target_link_libraries(krunner_btrfs_everything PRIVATE
    KF6::Runner
    Qt6::Core
    Qt6::Gui
    SQLite3::SQLite3
)
