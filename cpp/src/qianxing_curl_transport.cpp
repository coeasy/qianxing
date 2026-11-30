#include <qianxing_curl_transport.hpp>

#include <curl/curl.h>

#include <algorithm>
#include <cstdint>
#include <limits>
#include <memory>
#include <mutex>
#include <new>
#include <stdexcept>
#include <string>
#include <string_view>
#include <utility>

namespace qianxing {
namespace {

struct CurlDeleter {
    void operator()(CURL* handle) const noexcept {
        if (handle != nullptr) {
            curl_easy_cleanup(handle);
        }
    }
};

struct EasyReset {
    CURL* handle = nullptr;
    ~EasyReset() {
        if (handle != nullptr) {
            // Release pointers to request-local headers, buffers, and options
            // before their storage goes out of scope. libcurl keeps its
            // connection cache across curl_easy_reset().
            curl_easy_reset(handle);
        }
    }
};

struct HeaderListDeleter {
    void operator()(curl_slist* headers) const noexcept {
        if (headers != nullptr) {
            curl_slist_free_all(headers);
        }
    }
};

struct ResponseBuffer {
    std::string body;
    std::size_t limit = 0;
    bool exceeded_limit = false;
    bool allocation_failed = false;
};

void initialize_curl() {
    static std::once_flag once;
    static CURLcode result = CURLE_FAILED_INIT;
    std::call_once(once, [] { result = curl_global_init(CURL_GLOBAL_DEFAULT); });
    if (result != CURLE_OK) {
        throw std::runtime_error("libcurl global initialization failed");
    }
}

bool contains_control(std::string_view value) {
    return std::any_of(value.begin(), value.end(), [](unsigned char character) {
        return character < 0x20U || character == 0x7fU;
    });
}

bool valid_base_url(const std::string& value, bool& is_https) {
    if (value.empty() || contains_control(value) || value.find('?') != std::string::npos ||
        value.find('#') != std::string::npos) {
        return false;
    }
    constexpr std::string_view https_prefix = "https://";
    constexpr std::string_view http_prefix = "http://";
    std::size_t authority_start = 0;
    if (value.compare(0, https_prefix.size(), https_prefix) == 0) {
        is_https = true;
        authority_start = https_prefix.size();
    } else if (value.compare(0, http_prefix.size(), http_prefix) == 0) {
        is_https = false;
        authority_start = http_prefix.size();
    } else {
        return false;
    }
    const auto authority_end = value.find('/', authority_start);
    const auto authority = value.substr(authority_start, authority_end - authority_start);
    return !authority.empty() && authority.find('@') == std::string::npos;
}

std::size_t receive_body(char* data, std::size_t size, std::size_t count, void* context) noexcept {
    auto* buffer = static_cast<ResponseBuffer*>(context);
    if (size != 0 && count > (std::numeric_limits<std::size_t>::max)() / size) {
        buffer->exceeded_limit = true;
        return 0;
    }
    const std::size_t bytes = size * count;
    if (bytes > buffer->limit - (std::min)(buffer->limit, buffer->body.size())) {
        buffer->exceeded_limit = true;
        return 0;
    }
    try {
        buffer->body.append(data, bytes);
        return bytes;
    } catch (...) {
        buffer->allocation_failed = true;
        return 0;
    }
}

AppResponse transport_error(const char* message) {
    return {0, std::string("HTTP transport error: ") + message};
}

struct CurlTransportState {
    explicit CurlTransportState(CurlAppTransportOptions supplied)
        : options(std::move(supplied)), handle(nullptr) {
        bool https = false;
        while (!options.base_url.empty() && options.base_url.back() == '/') {
            options.base_url.pop_back();
        }
        if (!valid_base_url(options.base_url, https)) {
            throw std::invalid_argument("base_url must be an absolute http(s) URL without credentials, query, or fragment");
        }
        if (!https && !options.bearer_token.empty()) {
            throw std::invalid_argument("bearer authentication requires an HTTPS base_url");
        }
        if (contains_control(options.bearer_token) || contains_control(options.user_agent) ||
            options.user_agent.empty()) {
            throw std::invalid_argument("bearer_token and user_agent must be non-empty-safe header values");
        }
        if (options.timeout_ms <= 0 || options.connect_timeout_ms <= 0 ||
            options.connect_timeout_ms > options.timeout_ms || options.max_response_bytes == 0 ||
            static_cast<std::uintmax_t>(options.max_response_bytes) >
                static_cast<std::uintmax_t>((std::numeric_limits<curl_off_t>::max)())) {
            throw std::invalid_argument("HTTP timeouts and response limit must be positive and bounded");
        }
        if (options.client_certificate_path.empty() != options.client_key_path.empty()) {
            throw std::invalid_argument("mTLS requires both client certificate and client key paths");
        }
        if ((!options.ca_bundle_path.empty() || !options.client_certificate_path.empty()) && !https) {
            throw std::invalid_argument("custom CA and mTLS settings require an HTTPS base_url");
        }

        initialize_curl();
        handle.reset(curl_easy_init());
        if (!handle) {
            throw std::runtime_error("libcurl could not create an HTTP client");
        }
    }

    AppResponse request(std::string_view method, std::string_view path, std::string_view json_body) {
        if (method != "GET" && method != "POST") {
            return transport_error("only GET and POST are supported");
        }
        if (path.empty() || path.front() != '/' || path.rfind("//", 0) == 0 ||
            contains_control(path) || path.find('\\') != std::string_view::npos ||
            path.find('#') != std::string_view::npos) {
            return transport_error("path must be an absolute API path without a fragment");
        }
        if (method == "GET" && !json_body.empty()) {
            return transport_error("GET requests cannot include a body");
        }
        if (static_cast<std::uintmax_t>(json_body.size()) >
            static_cast<std::uintmax_t>((std::numeric_limits<curl_off_t>::max)())) {
            return transport_error("request body exceeds the supported size");
        }

        const std::string url = options.base_url + std::string(path);
        const std::string authorization = options.bearer_token.empty()
                                               ? std::string{}
                                               : "Authorization: Bearer " + options.bearer_token;
        std::unique_ptr<curl_slist, HeaderListDeleter> headers;
        auto append_header = [&headers](const char* value) {
            auto* appended = curl_slist_append(headers.get(), value);
            if (appended == nullptr) {
                throw std::bad_alloc();
            }
            headers.release();
            headers.reset(appended);
        };
        try {
            append_header("Accept: application/json");
            if (method == "POST") {
                append_header("Content-Type: application/json");
            }
            if (!authorization.empty()) {
                append_header(authorization.c_str());
            }
        } catch (const std::bad_alloc&) {
            return transport_error("could not allocate HTTP headers");
        }

        std::lock_guard<std::mutex> lock(mutex);
        ResponseBuffer response{{}, options.max_response_bytes, false, false};
        char error_buffer[CURL_ERROR_SIZE] = {};
        EasyReset reset{handle.get()};
        CURLcode option_result = CURLE_OK;
        auto set_option = [&](CURLoption option, auto value) {
            if (option_result == CURLE_OK) {
                option_result = curl_easy_setopt(handle.get(), option, value);
            }
        };
        set_option(CURLOPT_ERRORBUFFER, error_buffer);
        set_option(CURLOPT_URL, url.c_str());
        set_option(CURLOPT_NOSIGNAL, 1L);
        set_option(CURLOPT_FOLLOWLOCATION, 0L);
        set_option(CURLOPT_MAXREDIRS, 0L);
        set_option(CURLOPT_TIMEOUT_MS, options.timeout_ms);
        set_option(CURLOPT_CONNECTTIMEOUT_MS, options.connect_timeout_ms);
        set_option(CURLOPT_USERAGENT, options.user_agent.c_str());
        set_option(CURLOPT_HTTPHEADER, headers.get());
        set_option(CURLOPT_WRITEFUNCTION, &receive_body);
        set_option(CURLOPT_WRITEDATA, &response);
        set_option(CURLOPT_SSL_VERIFYPEER, 1L);
        set_option(CURLOPT_SSL_VERIFYHOST, 2L);
        set_option(CURLOPT_ACCEPT_ENCODING, "");
        if (!options.ca_bundle_path.empty()) {
            set_option(CURLOPT_CAINFO, options.ca_bundle_path.c_str());
        }
        if (!options.client_certificate_path.empty()) {
            set_option(CURLOPT_SSLCERT, options.client_certificate_path.c_str());
            set_option(CURLOPT_SSLKEY, options.client_key_path.c_str());
        }
        if (method == "GET") {
            set_option(CURLOPT_HTTPGET, 1L);
        } else {
            set_option(CURLOPT_POST, 1L);
            set_option(CURLOPT_POSTFIELDS, json_body.empty() ? "" : json_body.data());
            set_option(CURLOPT_POSTFIELDSIZE_LARGE, static_cast<curl_off_t>(json_body.size()));
        }
        if (option_result != CURLE_OK) {
            return transport_error("could not configure the libcurl request");
        }

        const CURLcode result = curl_easy_perform(handle.get());
        long status = 0;
        curl_easy_getinfo(handle.get(), CURLINFO_RESPONSE_CODE, &status);
        if (result != CURLE_OK) {
            if (response.exceeded_limit) {
                return transport_error("response body exceeds the configured limit");
            }
            if (response.allocation_failed) {
                return transport_error("could not buffer the HTTP response");
            }
            const char* detail = error_buffer[0] == '\0' ? curl_easy_strerror(result) : error_buffer;
            return transport_error(detail);
        }
        return {static_cast<int>(status), std::move(response.body)};
    }

    CurlAppTransportOptions options;
    std::unique_ptr<CURL, CurlDeleter> handle;
    std::mutex mutex;
};

}  // namespace

AppTransport make_curl_app_transport(CurlAppTransportOptions options) {
    auto state = std::make_shared<CurlTransportState>(std::move(options));
    return [state = std::move(state)](std::string_view method, std::string_view path,
                                     std::string_view body) {
        return state->request(method, path, body);
    };
}

}  // namespace qianxing
