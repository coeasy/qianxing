cmake_minimum_required(VERSION 3.20)
project(qianxing_strategy_sdk VERSION 0.4.3 LANGUAGES CXX)

if(MSVC)
    # Project sources and comments are UTF-8; do not let the active Windows
    # code page reinterpret them during compilation.
    add_compile_options(/utf-8)
endif()

include(CTest)
include(GNUInstallDirs)
include(CMakePackageConfigHelpers)

if(POLICY CMP0135)
    cmake_policy(SET CMP0135 NEW)
endif()

add_executable(qianxing_ring_smoke tests/ring_smoke.cpp)
target_include_directories(qianxing_ring_smoke PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/include)
target_compile_features(qianxing_ring_smoke PRIVATE cxx_std_17)
add_test(NAME qianxing_ring_smoke COMMAND qianxing_ring_smoke)

add_executable(qianxing_app_client_smoke tests/app_client_smoke.cpp)
target_include_directories(qianxing_app_client_smoke PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/include)
target_compile_features(qianxing_app_client_smoke PRIVATE cxx_std_17)
add_test(NAME qianxing_app_client_smoke COMMAND qianxing_app_client_smoke)

add_executable(qianxing_strategy_update_contract tests/strategy_update_contract.cpp)
target_include_directories(qianxing_strategy_update_contract PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/include)
target_compile_features(qianxing_strategy_update_contract PRIVATE cxx_std_17)
add_test(NAME qianxing_strategy_update_contract COMMAND qianxing_strategy_update_contract)

# These contract checks use assert(); keep the checks active in optimized builds.
if(MSVC)
    target_compile_options(qianxing_ring_smoke PRIVATE /UNDEBUG)
    target_compile_options(qianxing_app_client_smoke PRIVATE /UNDEBUG)
    target_compile_options(qianxing_strategy_update_contract PRIVATE /UNDEBUG)
else()
    target_compile_options(qianxing_ring_smoke PRIVATE -UNDEBUG)
    target_compile_options(qianxing_app_client_smoke PRIVATE -UNDEBUG)
    target_compile_options(qianxing_strategy_update_contract PRIVATE -UNDEBUG)
endif()

add_library(qianxing_strategy_example SHARED examples/momentum_strategy.cpp)
target_include_directories(qianxing_strategy_example PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/include)
target_compile_features(qianxing_strategy_example PRIVATE cxx_std_17)

# Installable header-only SDK surface. Consumers get the stable C ABI and
# shared-memory ring headers without depending on this repository's build tree.
add_library(qianxing_strategy_sdk INTERFACE)
add_library(Qianxing::StrategySDK ALIAS qianxing_strategy_sdk)
set_target_properties(qianxing_strategy_sdk PROPERTIES EXPORT_NAME StrategySDK)
target_include_directories(qianxing_strategy_sdk INTERFACE
    $<BUILD_INTERFACE:${CMAKE_CURRENT_SOURCE_DIR}/include>
    $<INSTALL_INTERFACE:${CMAKE_INSTALL_INCLUDEDIR}>
)
target_compile_features(qianxing_strategy_sdk INTERFACE cxx_std_17)

# Optional production HTTP client. The core SDK remains header-only and has no
# libcurl requirement when the dependency is unavailable or this option is off.
option(QX_BUILD_CURL_TRANSPORT "Build the optional libcurl AppClient transport" ON)
option(QX_REQUIRE_CURL_TRANSPORT "Fail configuration when libcurl is unavailable" OFF)
if(QX_REQUIRE_CURL_TRANSPORT AND NOT QX_BUILD_CURL_TRANSPORT)
    message(FATAL_ERROR "QX_REQUIRE_CURL_TRANSPORT cannot be used with QX_BUILD_CURL_TRANSPORT=OFF")
endif()
set(QX_CURL_TRANSPORT_ENABLED FALSE)
if(QX_BUILD_CURL_TRANSPORT)
    find_package(CURL QUIET)
    if(CURL_FOUND)
        add_library(qianxing_curl_transport STATIC src/qianxing_curl_transport.cpp)
        add_library(Qianxing::CurlTransport ALIAS qianxing_curl_transport)
        set_target_properties(qianxing_curl_transport PROPERTIES
            EXPORT_NAME CurlTransport
            POSITION_INDEPENDENT_CODE ON
        )
        target_include_directories(qianxing_curl_transport PUBLIC
            $<BUILD_INTERFACE:${CMAKE_CURRENT_SOURCE_DIR}/include>
            $<INSTALL_INTERFACE:${CMAKE_INSTALL_INCLUDEDIR}>
        )
        target_compile_features(qianxing_curl_transport PUBLIC cxx_std_17)
        target_link_libraries(qianxing_curl_transport PUBLIC Qianxing::StrategySDK CURL::libcurl)
        set(QX_CURL_TRANSPORT_ENABLED TRUE)
        if(BUILD_TESTING)
            find_package(Python3 COMPONENTS Interpreter QUIET)
            if(Python3_Interpreter_FOUND)
                add_executable(qianxing_curl_transport_smoke tests/curl_transport_smoke.cpp)
                target_link_libraries(qianxing_curl_transport_smoke PRIVATE Qianxing::CurlTransport)
                target_compile_features(qianxing_curl_transport_smoke PRIVATE cxx_std_17)
                if(MSVC)
                    target_compile_options(qianxing_curl_transport_smoke PRIVATE /UNDEBUG)
                else()
                    target_compile_options(qianxing_curl_transport_smoke PRIVATE -UNDEBUG)
                endif()
                add_test(NAME qianxing_curl_transport_e2e
                    COMMAND ${Python3_EXECUTABLE}
                        ${CMAKE_CURRENT_SOURCE_DIR}/tests/curl_transport_e2e.py
                        $<TARGET_FILE:qianxing_curl_transport_smoke>)
            elseif(QX_REQUIRE_CURL_TRANSPORT)
                message(FATAL_ERROR "Python 3 is required for the curl transport protocol test")
            endif()
        endif()
    else()
        if(QX_REQUIRE_CURL_TRANSPORT)
            message(FATAL_ERROR "QX_REQUIRE_CURL_TRANSPORT is ON but libcurl was not found")
        endif()
        message(STATUS "libcurl not found; optional Qianxing::CurlTransport target is disabled")
    endif()
endif()

install(DIRECTORY include/ DESTINATION ${CMAKE_INSTALL_INCLUDEDIR})
install(TARGETS qianxing_strategy_sdk EXPORT QianxingStrategySDKTargets)
if(QX_CURL_TRANSPORT_ENABLED)
    install(TARGETS qianxing_curl_transport EXPORT QianxingStrategySDKTargets
        ARCHIVE DESTINATION ${CMAKE_INSTALL_LIBDIR}
        LIBRARY DESTINATION ${CMAKE_INSTALL_LIBDIR}
        RUNTIME DESTINATION ${CMAKE_INSTALL_BINDIR}
    )
endif()
install(EXPORT QianxingStrategySDKTargets
    FILE QianxingStrategySDKTargets.cmake
    NAMESPACE Qianxing::
    DESTINATION ${CMAKE_INSTALL_LIBDIR}/cmake/QianxingStrategySDK
)
configure_package_config_file(
    ${CMAKE_CURRENT_SOURCE_DIR}/cmake/QianxingStrategySDKConfig.cmake.in
    ${CMAKE_CURRENT_BINARY_DIR}/QianxingStrategySDKConfig.cmake
    INSTALL_DESTINATION ${CMAKE_INSTALL_LIBDIR}/cmake/QianxingStrategySDK
)
write_basic_package_version_file(
    ${CMAKE_CURRENT_BINARY_DIR}/QianxingStrategySDKConfigVersion.cmake
    VERSION ${PROJECT_VERSION}
    COMPATIBILITY SameMajorVersion
)
install(FILES
    ${CMAKE_CURRENT_BINARY_DIR}/QianxingStrategySDKConfig.cmake
    ${CMAKE_CURRENT_BINARY_DIR}/QianxingStrategySDKConfigVersion.cmake
    DESTINATION ${CMAKE_INSTALL_LIBDIR}/cmake/QianxingStrategySDK
)

option(QX_BUILD_JSONL_EXAMPLE "Build the external JSONL strategy example" OFF)
if(QX_BUILD_JSONL_EXAMPLE)
    find_package(nlohmann_json CONFIG QUIET)
    if(NOT TARGET nlohmann_json::nlohmann_json)
        # 优先使用已安装的 CONFIG 包；回退时固定版本和归档摘要，并从 codeload
        # 直接取源归档，避免 GitHub Release 的短期签名重定向被缓存后过期。
        include(FetchContent)
        set(JSON_BuildTests OFF CACHE INTERNAL "")
        set(JSON_Install OFF CACHE INTERNAL "")
        FetchContent_Declare(nlohmann_json
            URL https://codeload.github.com/nlohmann/json/tar.gz/refs/tags/v3.11.3
            URL_HASH SHA256=0d8ef5af7f9794e3263480193c491549b2ba6cc74bb018906202ada498a79406)
        FetchContent_MakeAvailable(nlohmann_json)
    endif()
    add_executable(qianxing_strategy_jsonl examples/jsonl_strategy.cpp)
    target_link_libraries(qianxing_strategy_jsonl PRIVATE nlohmann_json::nlohmann_json)
    target_include_directories(qianxing_strategy_jsonl PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/include)
    target_compile_features(qianxing_strategy_jsonl PRIVATE cxx_std_17)
endif()
