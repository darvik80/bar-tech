# The following five lines of boilerplate have to be in your project's
# CMakeLists in this exact order for cmake to work correctly
cmake_minimum_required(VERSION 3.22)
set(CMAKE_SUPPRESS_DEVELOPER_WARNINGS ON CACHE BOOL "" FORCE)

# Board overlay: ai (ST7789+ES8311) | gc9a01 (round LCD + PWM). See HARDWARE.md.
if(NOT DEFINED BAR_FACE_BOARD)
    set(BAR_FACE_BOARD "ai" CACHE STRING "bar-face board: ai | gc9a01")
endif()
set(_BF_BOARD_DEFAULTS "${CMAKE_CURRENT_LIST_DIR}/sdkconfig.defaults.${BAR_FACE_BOARD}")
if(NOT EXISTS "${_BF_BOARD_DEFAULTS}")
    message(FATAL_ERROR "Unknown BAR_FACE_BOARD='${BAR_FACE_BOARD}' (need ai or gc9a01)")
endif()
set(_LOG_DEFAULTS "${CMAKE_CURRENT_LIST_DIR}/../../tools/sdkconfig.logging.defaults")
set(SDKCONFIG_DEFAULTS "${CMAKE_CURRENT_LIST_DIR}/sdkconfig.defaults" "${_BF_BOARD_DEFAULTS}")
if(EXISTS "${_LOG_DEFAULTS}")
    list(INSERT SDKCONFIG_DEFAULTS 0 "${_LOG_DEFAULTS}")
endif()
# Last layer wins: an untracked sdkconfig.defaults.local carries the live platform
# host and device credentials, so they never reach the repository.
set(_BF_LOCAL_DEFAULTS "${CMAKE_CURRENT_LIST_DIR}/sdkconfig.defaults.local")
if(EXISTS "${_BF_LOCAL_DEFAULTS}")
    list(APPEND SDKCONFIG_DEFAULTS "${_BF_LOCAL_DEFAULTS}")
endif()
message(STATUS "bar-face board=${BAR_FACE_BOARD} defaults=${SDKCONFIG_DEFAULTS}")

# Cogitor IoT SDK arrives as managed components (see main/idf_component.yml), so
# no EXTRA_COMPONENT_DIRS are needed: components/ holds only bar-face code.

# Only main + transitive deps (skip unused local components).
set(COMPONENTS main)

include($ENV{IDF_PATH}/tools/cmake/project.cmake)

# Suppress ESP-IDF internal component warnings
idf_build_set_property(COMPILE_OPTIONS "-w" APPEND)

project(bar-face)

# srmodels only when voice enabled (16 MB layout). 8 MB phase1 skips models.
if(CONFIG_BAR_FACE_ENABLE_VOICE)
    cmake_language(DEFER CALL add_dependencies bar-face.elf srmodels_bin)
endif()
