# ── Face assets ────────────────────────────────────────────────────────
# Every assets/*.png in the project is embedded raw and decoded at runtime.
#
# Anchored to the component, not CMAKE_SOURCE_DIR: ESP-IDF also includes
# component CMakeLists in script mode while collecting requirements, and there
# CMAKE_SOURCE_DIR points at the build tree.
#
# file(GLOB) without CONFIGURE_DEPENDS on purpose: CONFIGURE_DEPENDS is invalid
# in that script mode. tools/import-images.ps1 touches this file to force a
# reconfigure after new assets land.

set(ASSET_DIR "${CMAKE_CURRENT_LIST_DIR}/../../assets")
file(GLOB ASSET_PNGS "${ASSET_DIR}/*.png")
list(SORT ASSET_PNGS)
if(NOT ASSET_PNGS)
    message(FATAL_ERROR "No face PNGs found in ${ASSET_DIR}")
endif()

set(GEN_DIR "${CMAKE_CURRENT_BINARY_DIR}/generated")
file(MAKE_DIRECTORY "${GEN_DIR}")
set(GEN_CPP "${GEN_DIR}/asset_table.cpp")
set(GEN_CONTENT "#include \"asset_table.h\"\n\n#include <cstring>\n\n")
set(TABLE "")
foreach(png ${ASSET_PNGS})
    get_filename_component(fname "${png}" NAME)
    string(MAKE_C_IDENTIFIER "${fname}" sym)
    string(APPEND GEN_CONTENT
        "extern \"C\" const uint8_t _binary_${sym}_start[];\n"
        "extern \"C\" const uint8_t _binary_${sym}_end[];\n")
    string(APPEND TABLE
        "    {\"${fname}\", _binary_${sym}_start,\n"
        "     static_cast<size_t>(_binary_${sym}_end - _binary_${sym}_start)},\n")
endforeach()
string(APPEND GEN_CONTENT
    "\nnamespace bar::display {\n\nnamespace {\n\n// Linker-resolved, not constexpr: the _end - _start difference of two\n// embedded blobs is only known at link time.\nconst ImageAsset kImages[] = {\n"
    "${TABLE}"
    "    {nullptr, nullptr, 0}, // sentinel\n"
    "};\n\n} // namespace\n\n"
    "const ImageAsset* findImage(const char* name)\n{\n"
    "    if (name == nullptr) return nullptr;\n"
    "    for (const ImageAsset* img = kImages; img->name != nullptr; ++img) {\n"
    "        if (std::strcmp(img->name, name) == 0) return img;\n"
    "    }\n"
    "    return nullptr;\n"
    "}\n\n} // namespace bar::display\n")
file(WRITE "${GEN_CPP}" "${GEN_CONTENT}")

idf_component_register(
    SRCS
        "src/face_display.cpp"
        "src/panel_probe.cpp"
        "src/decoders/png_decoder.cpp"
        "src/decoders/tiny_inflate.cpp"
        "${GEN_CPP}"
    INCLUDE_DIRS
        "include"
    EMBED_FILES
        ${ASSET_PNGS}
    REQUIRES
        bar_support
        cogitor-core
        cogitor-display
        cogitor-esp32
    PRIV_REQUIRES
        log
        freertos
        esp_timer
        esp_lcd
        driver
)

target_compile_features(${COMPONENT_LIB} PUBLIC cxx_std_20)
target_compile_options(${COMPONENT_LIB} PRIVATE
    $<$<COMPILE_LANGUAGE:CXX>:-fno-exceptions>
    $<$<COMPILE_LANGUAGE:CXX>:-fno-rtti>)

# src/decoders/*.cpp include each other plainly and the generated table needs
# the hand-written asset_table.h next to it.
target_include_directories(${COMPONENT_LIB} PRIVATE src)
