cmake_minimum_required(VERSION 3.20)

set(LCB_FIXTURE_DIR
    "${CMAKE_CURRENT_LIST_DIR}/../../../tests/fixtures/chatgpt-parts"
    CACHE PATH "Synthetic ChatGPT export used by the binding tests")
if(NOT EXISTS "${LCB_FIXTURE_DIR}/conversations-000.json")
    message(FATAL_ERROR
        "ChatGPT test fixture not found in ${LCB_FIXTURE_DIR}")
endif()

add_executable(lcb_cpp_tests test_main.cpp)
target_link_libraries(lcb_cpp_tests PRIVATE LibChatBackups::lcb)
target_compile_definitions(lcb_cpp_tests PRIVATE
    LCB_FIXTURE_DIR="${LCB_FIXTURE_DIR}")
set_target_properties(lcb_cpp_tests PROPERTIES CXX_EXTENSIONS OFF)
if(MSVC)
    target_compile_options(lcb_cpp_tests PRIVATE /utf-8 /W4)
else()
    target_compile_options(lcb_cpp_tests PRIVATE -Wall -Wextra -Wpedantic)
endif()

get_target_property(_lcb_native_type LibChatBackups::lcb_native TYPE)
if(WIN32 AND _lcb_native_type STREQUAL "SHARED_LIBRARY")
    set_target_properties(lcb_cpp_tests PROPERTIES
        RUNTIME_OUTPUT_DIRECTORY "${CMAKE_CURRENT_BINARY_DIR}/lcb_cpp_tests")
    add_custom_command(TARGET lcb_cpp_tests POST_BUILD
        COMMAND "${CMAKE_COMMAND}" -E copy_if_different
            "$<TARGET_FILE:LibChatBackups::lcb_native>"
            "$<TARGET_FILE_DIR:lcb_cpp_tests>"
        VERBATIM)
endif()

foreach(case IN ITEMS
        abi formats detect parse entities assets apply prepare_write convert errors)
    add_test(NAME lcb_cpp_${case} COMMAND lcb_cpp_tests ${case})
endforeach()
