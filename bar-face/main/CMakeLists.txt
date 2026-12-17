# Speak WAVs next to face PNGs in project assets/
get_filename_component(BAR_FACE_ASSETS "${CMAKE_CURRENT_LIST_DIR}/../assets" ABSOLUTE)
set(BAR_FACE_BARMEN_SPEAK "${BAR_FACE_ASSETS}/barmen-speak.wav")
set(BAR_FACE_CAT_SPEAK "${BAR_FACE_ASSETS}/cat-speak.wav")
if(NOT EXISTS "${BAR_FACE_BARMEN_SPEAK}")
    message(FATAL_ERROR "Missing ${BAR_FACE_BARMEN_SPEAK}")
endif()
if(NOT EXISTS "${BAR_FACE_CAT_SPEAK}")
    message(FATAL_ERROR "Missing ${BAR_FACE_CAT_SPEAK}")
endif()

idf_component_register(
    SRCS
        "bar-face.cpp"
        "session_manager_service.cpp"
        "opus_codec.cpp"
        "wav_play.cpp"
        "pwm_speaker.cpp"
        "volume_buttons.cpp"
    INCLUDE_DIRS "."
    EMBED_FILES
        "${BAR_FACE_BARMEN_SPEAK}"
        "${BAR_FACE_CAT_SPEAK}"
    REQUIRES
        embed embed_core embed_mqtt cogitor_iot embed_display
        audio_bus voice_detection
        udp_audio esp-opus
        esp_timer log freertos
        esp_app_format esp_system
        driver
        heap
    PRIV_REQUIRES
        esp_ringbuf cjson
)

target_compile_features(${COMPONENT_LIB} PUBLIC cxx_std_20)
target_compile_options(${COMPONENT_LIB} PRIVATE -fno-exceptions)
# Ensure libhal.a is linked after libmbedcrypto.a to resolve sha_hal_* symbols
# that mbedtls hardware SHA acceleration requires.
target_link_libraries(${COMPONENT_LIB} INTERFACE idf::hal)
