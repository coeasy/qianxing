#include <qianxing_curl_transport.hpp>

#include <cassert>
#include <stdexcept>
#include <string>

int main(int argc, char** argv) {
    assert(argc == 2);
    qianxing::CurlAppTransportOptions options;
    options.base_url = argv[1];
    options.timeout_ms = 2000;
    options.connect_timeout_ms = 1000;
    options.max_response_bytes = 64;
    auto transport = qianxing::make_curl_app_transport(options);
    qianxing::AppClient client(transport);

    const auto health = transport("GET", "/health", {});
    assert(health.status == 200);
    assert(health.body == R"({"ok":true})");

    const std::string request = R"({"schema_version":1})";
    const auto backtest = client.run_backtest(request);
    assert(backtest.status == 201);
    assert(backtest.body == "{}");

    const auto missing = transport("GET", "/missing", {});
    assert(missing.status == 404);
    assert(missing.body == "not found");

    const auto too_large = transport("GET", "/large", {});
    assert(too_large.status == 0);
    assert(too_large.body.find("exceeds the configured limit") != std::string::npos);

    auto timeout_options = options;
    timeout_options.timeout_ms = 250;
    timeout_options.connect_timeout_ms = 100;
    auto timeout_transport = qianxing::make_curl_app_transport(timeout_options);
    const auto timed_out = timeout_transport("GET", "/slow", {});
    assert(timed_out.status == 0);
    assert(timed_out.body.find("HTTP transport error:") == 0);

    const auto unsupported = transport("DELETE", "/health", {});
    assert(unsupported.status == 0);
    assert(unsupported.body.find("only GET and POST") != std::string::npos);

    bool rejected_insecure_token = false;
    try {
        options.bearer_token = "secret";
        (void)qianxing::make_curl_app_transport(options);
    } catch (const std::invalid_argument&) {
        rejected_insecure_token = true;
    }
    assert(rejected_insecure_token);
    return 0;
}
