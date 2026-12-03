#ifndef QIANXING_CURL_TRANSPORT_HPP
#define QIANXING_CURL_TRANSPORT_HPP

#include <qianxing_app.hpp>

#include <cstddef>
#include <string>

namespace qianxing {

// Configuration for the optional libcurl-backed application HTTP transport.
// TLS peer and hostname verification are always enabled for HTTPS requests.
struct CurlAppTransportOptions {
    std::string base_url;
    std::string bearer_token;
    std::string ca_bundle_path;
    std::string client_certificate_path;
    std::string client_key_path;
    std::string user_agent = "Qianxing-Cpp-SDK/0.4.4";
    long timeout_ms = 30000;
    long connect_timeout_ms = 5000;
    std::size_t max_response_bytes = 16U * 1024U * 1024U;
};

// Creates a synchronous GET/POST transport suitable for AppClient. A single
// easy handle is protected by a mutex, so calls are thread-safe and can reuse
// its HTTP keep-alive connections. Requests are never retried automatically.
// Invalid configuration throws std::invalid_argument; network errors return
// AppResponse{0, diagnostic}.
AppTransport make_curl_app_transport(CurlAppTransportOptions options);

}  // namespace qianxing

#endif  // QIANXING_CURL_TRANSPORT_HPP
