idf_component_register(
    INCLUDE_DIRS
        "include"
    REQUIRES
        cogitor-core
        cogitor-esp32
        freertos
        esp_timer
        heap
)

target_compile_features(${COMPONENT_LIB} INTERFACE cxx_std_20)
target_compile_options(${COMPONENT_LIB} INTERFACE
    $<$<COMPILE_LANGUAGE:CXX>:-fno-exceptions>
    $<$<COMPILE_LANGUAGE:CXX>:-fno-rtti>)
