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

# Cogitor brokers are served with a private CA, so the roots are pinned instead of
# the esp-tls bundle. An untracked certs/local_ca.pem appends a bench-instance root,
# which keeps one binary able to serve either platform. Symbol names come from the
# base name, so the merged bundle stays cogitor_ca.pem.
set(BAR_FACE_CA_PEM "${CMAKE_CURRENT_LIST_DIR}/certs/cogitor_ca.pem")
set(BAR_FACE_LOCAL_CA "${CMAKE_CURRENT_LIST_DIR}/certs/local_ca.pem")
set(BAR_FACE_EMBED_TXT "")
if(CONFIG_BAR_FACE_IOT_TLS)
    if(NOT EXISTS "${BAR_FACE_CA_PEM}")
        message(FATAL_ERROR "MQTTS needs the pinned CA at ${BAR_FACE_CA_PEM}")
    endif()
    if(EXISTS "${BAR_FACE_LOCAL_CA}")
        file(READ "${BAR_FACE_CA_PEM}" _BAR_FACE_CA_PINNED)
        file(READ "${BAR_FACE_LOCAL_CA}" _BAR_FACE_CA_LOCAL)
        set(BAR_FACE_CA_BUNDLE "${CMAKE_CURRENT_BINARY_DIR}/cogitor_ca.pem")
        file(GENERATE OUTPUT "${BAR_FACE_CA_BUNDLE}"
             CONTENT "${_BAR_FACE_CA_PINNED}\n${_BAR_FACE_CA_LOCAL}\n")
        set(BAR_FACE_EMBED_TXT "${BAR_FACE_CA_BUNDLE}")
    else()
        set(BAR_FACE_EMBED_TXT "certs/cogitor_ca.pem")
    endif()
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
    EMBED_TXTFILES ${BAR_FACE_EMBED_TXT}
    REQUIRES
        cogitor-core cogitor-esp32 cogitor-mqtt cogitor-iot
        cogitor-app cogitor-display cogitor-ota
        bar_support bar_display
        audio_bus voice_detection
        udp_audio esp-opus
        esp_timer log freertos
        esp_app_format esp_system
        # BootGuard reads the OTA state and arms rollback; bar-face.cpp opens NVS.
        app_update nvs_flash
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
