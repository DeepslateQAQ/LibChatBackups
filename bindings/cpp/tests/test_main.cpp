// Focused end-to-end checks for the C++17 wrapper. Every case reads the
// synthetic ChatGPT export in LCB_FIXTURE_DIR and writes only into a private
// temporary directory.

#include <libchatbackups.hpp>

#include <algorithm>
#include <cstddef>
#include <cstdint>
#include <filesystem>
#include <fstream>
#include <iostream>
#include <iterator>
#include <random>
#include <stdexcept>
#include <string>
#include <string_view>
#include <system_error>
#include <type_traits>
#include <vector>

namespace fs = std::filesystem;
using lcb::Bytes;
using lcb::Json;

namespace {

[[noreturn]] void fail(std::string_view message) {
    throw std::runtime_error(std::string(message));
}

void require(bool condition, std::string_view message) {
    if (!condition) {
        fail(message);
    }
}

fs::path fixture() {
    return fs::path(LCB_FIXTURE_DIR);
}

Bytes read_file(const fs::path& path) {
    std::ifstream input(path, std::ios::binary);
    require(input.good(), "cannot open a fixture file");
    return Bytes(std::istreambuf_iterator<char>(input), std::istreambuf_iterator<char>());
}

Json decode(LcbBytes bytes) {
    const auto* data = bytes.len == 0 ? "" : reinterpret_cast<const char*>(bytes.ptr);
    return Json::parse(data, data + bytes.len);
}

Json last_error_json() {
    const auto error = lcb_last_error_json();
    require(error.ptr != nullptr && error.len != 0, "the last error payload is empty");
    return decode(error);
}

const Json& member(const Json& object, const char* key) {
    require(object.is_object() && object.contains(key),
            std::string("missing JSON member ") + key);
    return object.at(key);
}

const Json* find_by_id(const Json& rows, std::string_view id) {
    require(rows.is_array(), "expected a JSON array");
    for (const auto& row : rows) {
        if (row.is_object() && row.value("id", std::string{}) == id) {
            return &row;
        }
    }
    return nullptr;
}

class TempDir {
public:
    TempDir() {
        std::random_device entropy;
        std::mt19937_64 generator(entropy());
        const auto base = fs::temp_directory_path();
        for (int attempt = 0; attempt < 64; ++attempt) {
            auto candidate = base / ("lcb-cpp-" + std::to_string(generator()));
            std::error_code error;
            if (fs::create_directory(candidate, error) && !error) {
                path_ = std::move(candidate);
                return;
            }
        }
        fail("cannot create a temporary output directory");
    }

    TempDir(const TempDir&) = delete;
    TempDir& operator=(const TempDir&) = delete;

    ~TempDir() {
        std::error_code ignored;
        fs::remove_all(path_, ignored);
    }

    const fs::path& path() const { return path_; }

private:
    fs::path path_;
};

lcb::Json chatgpt_parse_options() {
    return Json{{"format", "chatgpt"}};
}

lcb::Document parse_fixture() {
    return lcb::parse(lcb::Input{fixture()}, chatgpt_parse_options());
}

Json cherry_write_options() {
    return Json{{"format", "cherry-studio"}, {"strict", false}};
}

void test_abi() {
    require(lcb::abi_version() == 1, "the wrapper reports the wrong ABI version");
    require(lcb_abi_version() == 1, "the native library reports the wrong ABI version");

    static_assert(!std::is_copy_constructible<lcb::Document>::value,
                  "Document must be move-only");
    static_assert(!std::is_copy_assignable<lcb::Document>::value,
                  "Document must be move-only");
    static_assert(std::is_move_constructible<lcb::Document>::value,
                  "Document must be movable");
    static_assert(std::is_move_assignable<lcb::Document>::value,
                  "Document must be movable");
    static_assert(!std::is_copy_constructible<lcb::Plan>::value,
                  "Plan must be move-only");
    static_assert(!std::is_copy_assignable<lcb::Plan>::value,
                  "Plan must be move-only");
    static_assert(std::is_move_constructible<lcb::Plan>::value,
                  "Plan must be movable");
}

void test_formats() {
    const auto formats = lcb::formats();
    require(formats.is_array(), "formats() must return a JSON array");

    const std::vector<std::string> expected{
        "chatgpt", "deepseek", "xai", "claude",
        "rikkahub", "kelivo", "cuplivo", "cherry-studio"};
    require(formats.size() == expected.size(),
            "the default registry must expose exactly eight formats");
    for (const auto& id : expected) {
        require(find_by_id(formats, id) != nullptr,
                std::string("missing format ") + id);
    }

    const auto* chatgpt = find_by_id(formats, "chatgpt");
    require(member(*chatgpt, "capabilities").value("read", false),
            "ChatGPT must be readable");
    require(!member(*chatgpt, "capabilities").value("write", true),
            "ChatGPT must stay read-only");

    const auto* cherry = find_by_id(formats, "cherry-studio");
    require(member(*cherry, "capabilities").value("read", false),
            "Cherry Studio must be readable");
    require(member(*cherry, "capabilities").value("write", false),
            "Cherry Studio must be writable");
}

void test_detect() {
    const auto detections = lcb::detect(lcb::Input{fixture()});
    require(detections.is_array(), "detect() must return a JSON array");

    const Json* hit = nullptr;
    std::size_t matched = 0;
    for (const auto& detection : detections) {
        if (detection.value("matched", false)) {
            ++matched;
            if (detection.value("id", std::string{}) == "chatgpt") {
                hit = &detection;
            }
        }
    }
    require(matched == 1, "exactly one format should match the fixture");
    require(hit != nullptr, "the ChatGPT shard set was not detected");
    require(hit->value("container", std::string{}) == "shards",
            "the fixture is a numbered shard set");
    require(!member(*hit, "evidence").empty(), "a hit needs evidence");

    std::vector<lcb::File> files;
    for (const char* name : {"conversations-000.json", "conversations-001.json"}) {
        files.push_back(lcb::File{name, read_file(fixture() / name)});
    }
    const auto buffered = lcb::detect(lcb::Input{files});
    const Json* buffered_hit = find_by_id(buffered, "chatgpt");
    require(buffered_hit != nullptr && buffered_hit->value("matched", false),
            "an in-memory shard list was not detected as ChatGPT");
}

void test_parse() {
    auto document = parse_fixture();
    require(document.format() == "chatgpt", "parse() recorded the wrong format");
    require(document.diagnostics().is_array(), "diagnostics must be a JSON array");

    const auto conversations = document.list("conversation", 0, 16);
    require(conversations.size() == 2, "the fixture holds two conversations");
    for (const auto& row : conversations) {
        require(row.at("kind") == "conversation", "wrong entity kind");
        require(!row.at("id").get<std::string>().empty(), "entities need an ID");
        require(row.at("data").is_object(), "entity data must be an object");
    }

    const auto trail = document.get("conversation", "gpt-trail");
    require(trail.at("data").at("title") == "Two trails", "conversation title lost");
    require(trail.at("data").at("active_node_id") == "9:gpt-trail:ridge-end",
            "the selected leaf was not projected");

    const auto conversations_past_end = document.list("conversation", 9, 16);
    require(conversations_past_end.empty(), "an offset past the end must be empty");
    require(document.list("conversation", 0, 0).empty(), "a zero limit must be empty");
    require(document.list("no_such_kind", 0, 16).empty(), "unknown kinds have no rows");
}

void test_entities() {
    auto document = parse_fixture();

    const auto messages = document.list("message", 0, 64);
    require(messages.size() == 9, "the fixture holds nine message nodes");
    for (const auto& row : messages) {
        require(row.at("kind") == "message", "wrong entity kind");
        const auto& data = row.at("data");
        require(!data.at("conversation_id").get<std::string>().empty(),
                "messages carry their conversation");
        require(data.at("parts").is_array(), "messages carry ordered parts");
        require(data.at("role").get<std::string>() == "user" ||
                    data.at("role").get<std::string>() == "assistant",
                "unexpected message role");
    }

    const auto first_page = document.list("message", 0, 3);
    const auto second_page = document.list("message", 3, 3);
    require(first_page.size() == 3 && second_page.size() == 3,
            "pagination returned the wrong page size");
    require(first_page.at(2).at("id") != second_page.at(0).at("id"),
            "consecutive pages overlap");

    const auto same = document.get("message", first_page.at(0).at("id").get<std::string>());
    require(same == first_page.at(0), "get() disagrees with list()");
    require(document.list("message", 9, 3).empty(), "the last message page ends at nine");
}

void test_assets() {
    auto document = parse_fixture();

    const auto assets = document.list("asset", 0, 16);
    require(assets.size() == 2, "the fixture references two assets");
    const Json* asset = find_by_id(assets, "file_ae1201");
    require(asset != nullptr, "the library attachment is missing");
    require(asset->at("data").at("entry") == "file_ae1201.dat",
            "the asset entry member was not bound");
    require(asset->at("data").at("size").get<std::size_t>() == 69,
            "the asset size was not recorded");

    const auto expected = read_file(fixture() / "file_ae1201.dat");
    require(expected.size() == 69, "unexpected fixture asset size");

    const auto full = document.read_asset("file_ae1201", 0, expected.size());
    require(full == expected, "read_asset() returned the wrong bytes");

    Bytes joined;
    for (std::size_t offset = 0; offset < expected.size(); offset += 16) {
        const auto chunk = document.read_asset("file_ae1201", offset, 16);
        require(!chunk.empty(), "a chunk inside the asset was empty");
        joined.insert(joined.end(), chunk.begin(), chunk.end());
    }
    require(joined == expected, "16-byte chunks did not reassemble the asset");

    const auto tail = document.read_asset("file_ae1201", 60, 64);
    require(tail.size() == 9, "the final chunk must stop at the asset end");
    require(std::equal(tail.begin(), tail.end(), expected.end() - 9),
            "the final chunk has the wrong bytes");

    require(document.read_asset("file_ae1201", expected.size(), 16).empty(),
            "an offset at EOF must return an empty range");
}

void test_apply() {
    auto document = parse_fixture();

    Json message;
    for (const auto& row : document.list("message", 0, 64)) {
        if (row.at("data").value("original_id", std::string{}) == "ridge-follow") {
            message = row;
        }
    }
    require(message.is_object(), "the target message is missing");
    const auto message_id = message.at("id").get<std::string>();

    Json edited = message;
    edited["data"]["parts"] = Json::array({
        Json{{"kind", "text"}, {"text", "Take the ridgeline."}}});
    const Bytes replacement{0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a,
                            0x00, 0x00, 0x00, 0x0d};

    std::vector<lcb::Edit> edits;
    edits.emplace_back(lcb::Put{edited});
    edits.emplace_back(lcb::ReplaceAsset{"file_ae1201", replacement});
    document.apply(edits);

    const auto updated = document.get("message", message_id);
    require(updated.at("data").at("parts").at(0).at("text") == "Take the ridgeline.",
            "the edited message text was not committed");
    require(document.read_asset("file_ae1201", 0, 1024) == replacement,
            "the replacement bytes were not committed");
    const auto asset = document.get("asset", "file_ae1201");
    require(asset.at("data").at("size").get<std::size_t>() == replacement.size(),
            "the replacement asset size was not recomputed");

    Json broken = updated;
    broken["data"]["parent_id"] = "9:gpt-trail:absent-node";
    bool rejected = false;
    try {
        document.apply(std::vector<lcb::Edit>{lcb::Put{broken}});
    } catch (const lcb::Error& error) {
        rejected = true;
        require(error.code == "edit.invalid", "a dangling parent must be edit.invalid");
    }
    require(rejected, "an invalid batch must be rejected");
    require(document.get("message", message_id) == updated,
            "a rejected batch must not change the document");
}

void test_prepare_write() {
    auto document = parse_fixture();
    auto plan = lcb::prepare(document, nullptr, cherry_write_options());
    require(plan.format() == "cherry-studio", "the plan targets the wrong format");
    require(plan.counts().is_object(), "plan counts must be a JSON object");
    require(plan.counts().at("conversation").get<std::size_t>() == 2,
            "the plan counts the wrong number of conversations");
    require(plan.diagnostics().is_array(), "plan diagnostics must be a JSON array");

    const TempDir output;
    const auto target = output.path() / "written.zip";
    const auto file_result = lcb::write(plan, lcb::Output{target, false});
    require(file_result.bytes.empty(), "a file write must not return bytes");
    require(file_result.path.has_value(), "a file write must report its path");
    require(fs::equivalent(*file_result.path, target), "the reported path is wrong");
    require(fs::file_size(target) > 0, "the written archive is empty");
    require(file_result.counts.at("message").get<std::size_t>() == 9,
            "the write result lost its counts");

    const auto memory_result = lcb::write(plan);
    require(!memory_result.bytes.empty(), "an in-memory write returned no bytes");
    require(!memory_result.path.has_value(), "an in-memory write reported a path");

    const auto readback = lcb::parse(lcb::File{"written.zip", memory_result.bytes},
                                     Json{{"format", "cherry-studio"}});
    require(readback.format() == "cherry-studio", "the written archive is unreadable");
    require(!readback.list("conversation", 0, 16).empty(),
            "the written archive has no conversations");

    bool refused = false;
    try {
        lcb::write(plan, lcb::Output{target, false});
    } catch (const lcb::Error&) {
        refused = true;
    }
    require(refused, "an existing output must not be overwritten without force");
    require(!lcb::write(plan, lcb::Output{target, true}).path->empty(),
            "force did not publish the archive");
}

void test_convert() {
    const TempDir output;
    const auto target = output.path() / "converted.zip";
    const auto result = lcb::convert(lcb::Input{fixture()}, chatgpt_parse_options(),
                                     nullptr, cherry_write_options(),
                                     lcb::Output{target, false});
    require(result.bytes.empty(), "a file convert must not return bytes");
    require(result.path.has_value(), "convert() did not report its destination");
    require(fs::equivalent(*result.path, target), "convert() wrote elsewhere");
    require(fs::file_size(target) > 0, "convert() wrote an empty archive");

    const auto readback = lcb::parse(lcb::Input{target});
    require(readback.format() == "cherry-studio", "the converted archive is unreadable");
    require(readback.list("conversation", 0, 16).size() == 2,
            "the converted archive lost a conversation");
    bool titled = false;
    for (const auto& row : readback.list("conversation", 0, 16)) {
        if (row.at("data").value("title", std::string{}) == "Two trails") {
            titled = true;
        }
    }
    require(titled, "the converted archive lost the conversation title");
}

void test_errors() {
    auto document = parse_fixture();

    bool caught = false;
    try {
        document.get("message", "does-not-exist");
    } catch (const lcb::Error& error) {
        caught = true;
        require(error.code == "entity.not_found", "the error code was not propagated");
        require(!error.message.empty(), "the error message was not propagated");
        require(error.diagnostics.is_array(), "error diagnostics must be a JSON array");

        // lcb_last_error_json() is borrowed until the next business call, so it
        // can be compared directly while this thread stays on the same error.
        const auto raw = last_error_json();
        require(raw.at("code") == error.code, "lcb_last_error_json code disagrees");
        require(raw.at("message") == error.message, "lcb_last_error_json message disagrees");
        require(raw.at("diagnostics") == error.diagnostics,
                "lcb_last_error_json diagnostics disagree");
    }
    require(caught, "get() accepted a missing entity");

    bool empty = false;
    try {
        lcb::parse(lcb::File{"unrelated.json", Bytes{'[', ']'}});
    } catch (const lcb::Error& error) {
        empty = true;
        require(error.code == "format.ambiguous",
                "an empty export must require an explicit format");
    }
    require(empty, "parse() accepted an unlabelled empty export");

    bool unknown = false;
    try {
        const std::string payload = R"({"hello":"world"})";
        lcb::parse(lcb::File{"unrelated.json",
                             Bytes(payload.begin(), payload.end())});
    } catch (const lcb::Error& error) {
        unknown = true;
        require(error.code == "format.unknown",
                "an unrelated file produced an unexpected error");
    }
    require(unknown, "parse() accepted an unrelated file");

    document.close();
    document.close();
    bool closed = false;
    try {
        static_cast<void>(document.format());
    } catch (const lcb::Error& error) {
        closed = true;
        require(error.code == "handle.closed", "a closed handle must report handle.closed");
    }
    require(closed, "a closed document must not answer queries");
}

struct Case {
    const char* name;
    void (*run)();
};

const Case cases[] = {
    {"abi", test_abi},
    {"formats", test_formats},
    {"detect", test_detect},
    {"parse", test_parse},
    {"entities", test_entities},
    {"assets", test_assets},
    {"apply", test_apply},
    {"prepare_write", test_prepare_write},
    {"convert", test_convert},
    {"errors", test_errors},
};

}  // namespace

int main(int argc, char** argv) {
    try {
        if (argc == 1) {
            for (const auto& test : cases) {
                test.run();
                std::cout << "[pass] " << test.name << '\n';
            }
            return 0;
        }
        if (argc == 2) {
            const std::string_view wanted = argv[1];
            for (const auto& test : cases) {
                if (wanted == test.name) {
                    test.run();
                    std::cout << "[pass] " << test.name << '\n';
                    return 0;
                }
            }
            std::cerr << "unknown test case: " << wanted << '\n';
            return 2;
        }
        std::cerr << "usage: lcb_cpp_tests [case]\n";
        return 2;
    } catch (const lcb::Error& error) {
        std::cerr << "[fail] " << error.code << ": " << error.message << '\n';
        return 1;
    } catch (const std::exception& error) {
        std::cerr << "[fail] " << error.what() << '\n';
        return 1;
    }
}
