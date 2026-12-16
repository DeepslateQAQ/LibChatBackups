#ifndef LIBCHATBACKUPS_HPP
#define LIBCHATBACKUPS_HPP

#include <libchatbackups.h>
#include <nlohmann/json.hpp>

#include <cstddef>
#include <cstdint>
#include <exception>
#include <filesystem>
#include <memory>
#include <optional>
#include <string>
#include <string_view>
#include <type_traits>
#include <utility>
#include <variant>
#include <vector>

namespace lcb {

using Json = nlohmann::json;
using Bytes = std::vector<std::uint8_t>;

struct File {
    std::string name;
    Bytes bytes;
};

using Input = std::variant<std::filesystem::path, File, std::vector<File>>;

// Omit the output argument to return the native backup in memory.
struct Output {
    std::filesystem::path path;
    bool force = false;
};

struct WriteResult {
    Bytes bytes;
    std::optional<std::filesystem::path> path;
    Json counts;
    Json diagnostics;
};

struct Put {
    Json entity;
};

struct Remove {
    std::string kind;
    std::string id;
};

struct ReplaceAsset {
    std::string id;
    Bytes bytes;
};

using Edit = std::variant<Put, Remove, ReplaceAsset>;

class Error : public std::exception {
public:
    Error(std::string code, std::string message, Json diagnostics = Json::array())
        : code(std::move(code)), message(std::move(message)), diagnostics(std::move(diagnostics)) {}

    const char* what() const noexcept override { return message.c_str(); }

    std::string code;
    std::string message;
    Json diagnostics;
};

inline std::uint32_t abi_version() noexcept { return lcb_abi_version(); }

namespace detail {

inline void check_abi() {
    static const auto version = abi_version();
    if (version != 1) {
        throw Error("abi.mismatch", "LibChatBackups requires native ABI version 1.");
    }
}

// The C ABI borrows both kinds of input for the duration of the call.
inline LcbBytes view(std::string_view text) noexcept {
    return {reinterpret_cast<std::uint8_t*>(const_cast<char*>(text.data())), text.size()};
}

inline LcbBytes view(const Bytes& data) noexcept {
    return {const_cast<std::uint8_t*>(data.data()), data.size()};
}

inline Json decode_json(LcbBytes bytes) {
    const auto* data = bytes.len == 0 ? "" : reinterpret_cast<const char*>(bytes.ptr);
    return Json::parse(data, data + bytes.len);
}

inline void check(LcbStatus status) {
    if (status != 0) {
        auto error = decode_json(lcb_last_error_json());
        throw Error(error.at("code").get<std::string>(), error.at("message").get<std::string>(),
                    std::move(error.at("diagnostics")));
    }
}

struct NativeBytes {
    NativeBytes() = default;
    NativeBytes(const NativeBytes&) = delete;
    NativeBytes& operator=(const NativeBytes&) = delete;

    ~NativeBytes() {
        if (value.ptr) {
            lcb_bytes_free(value);
        }
    }

    Json json() const { return decode_json(value); }
    Bytes bytes() const {
        return value.len == 0 ? Bytes{} : Bytes(value.ptr, value.ptr + value.len);
    }

    LcbBytes value{};
};

template <typename T, void (*Free)(T*)>
struct NativeDelete {
    void operator()(T* handle) const noexcept { Free(handle); }
};

using DocumentHandle = std::unique_ptr<LcbDocument, NativeDelete<LcbDocument, lcb_document_free>>;
using PlanHandle = std::unique_ptr<LcbPlan, NativeDelete<LcbPlan, lcb_plan_free>>;

template <typename T, typename Deleter>
T* require_open(const std::unique_ptr<T, Deleter>& handle) {
    if (!handle) {
        throw Error("handle.closed", "LibChatBackups handle is closed.");
    }
    return handle.get();
}

inline std::string utf8_path(const std::filesystem::path& path) {
#if defined(__cpp_lib_char8_t)
    const auto text = path.u8string();
    return {reinterpret_cast<const char*>(text.data()), text.size()};
#else
    return path.u8string();
#endif
}

inline std::filesystem::path path_from_utf8(const std::string& text) {
#if defined(__cpp_lib_char8_t)
    return std::filesystem::path(reinterpret_cast<const char8_t*>(text.c_str()));
#else
#if defined(__GNUC__)
#pragma GCC diagnostic push
#pragma GCC diagnostic ignored "-Wdeprecated-declarations"
#endif
    auto path = std::filesystem::u8path(text);
#if defined(__GNUC__)
#pragma GCC diagnostic pop
#endif
    return path;
#endif
}

template <typename Use>
LcbStatus with_input(const Input& input, Use&& use) {
    return std::visit([&](const auto& value) {
        using T = std::decay_t<decltype(value)>;
        if constexpr (std::is_same_v<T, std::filesystem::path>) {
            const auto json = Json{{"path", utf8_path(value)}}.dump();
            return use(view(json), nullptr, 0);
        } else if constexpr (std::is_same_v<T, File>) {
            const auto json = Json{{"name", value.name}, {"buffer_index", 0}}.dump();
            const auto buffer = view(value.bytes);
            return use(view(json), &buffer, 1);
        } else {
            auto files = Json::array();
            files.get_ref<Json::array_t&>().reserve(value.size());
            std::vector<LcbBytes> buffers;
            buffers.reserve(value.size());
            for (const auto& file : value) {
                files.push_back({{"name", file.name}, {"buffer_index", buffers.size()}});
                buffers.push_back(view(file.bytes));
            }
            const auto json = Json{{"files", std::move(files)}}.dump();
            return use(view(json), buffers.data(), buffers.size());
        }
    }, input);
}

inline std::string output_json(const std::optional<Output>& output) {
    return output ? Json{{"path", utf8_path(output->path)}, {"force", output->force}}.dump()
                  : "null";
}

inline WriteResult write_result(const NativeBytes& bytes, const NativeBytes& json) {
    auto meta = json.json();
    const auto& path = meta.at("path");
    std::optional<std::filesystem::path> destination;
    if (!path.is_null()) {
        destination = path_from_utf8(path.get_ref<const std::string&>());
    }
    return {bytes.bytes(), std::move(destination), std::move(meta.at("counts")),
            std::move(meta.at("diagnostics"))};
}

}  // namespace detail

class Plan;

class Document {
public:
    Document(Document&&) noexcept = default;
    Document& operator=(Document&&) noexcept = default;
    Document(const Document&) = delete;
    Document& operator=(const Document&) = delete;

    void close() noexcept {
        handle_.reset();
        metadata_ = nullptr;
    }

    std::string format() const {
        native();
        return metadata_.at("format").get<std::string>();
    }

    Json diagnostics() const {
        native();
        return metadata_.at("diagnostics");
    }

    Json list(std::string_view kind, std::size_t offset, std::size_t limit) const {
        const auto* doc = native();
        const auto kind_json = Json(kind).dump();
        detail::NativeBytes result;
        detail::check(lcb_list(doc, detail::view(kind_json), offset, limit, &result.value));
        return result.json();
    }

    Json get(std::string_view kind, std::string_view id) const {
        const auto* doc = native();
        const auto kind_json = Json(kind).dump();
        const auto id_json = Json(id).dump();
        detail::NativeBytes result;
        detail::check(lcb_get(doc, detail::view(kind_json), detail::view(id_json), &result.value));
        return result.json();
    }

    Bytes read_asset(std::string_view id, std::uint64_t offset, std::size_t length) const {
        const auto* doc = native();
        const auto id_json = Json(id).dump();
        detail::NativeBytes result;
        detail::check(lcb_read_asset(doc, detail::view(id_json), offset, length, &result.value));
        return result.bytes();
    }

    void apply(const std::vector<Edit>& edits) {
        auto* doc = native();
        auto rows = Json::array();
        rows.get_ref<Json::array_t&>().reserve(edits.size());
        std::vector<LcbBytes> buffers;
        for (const auto& edit : edits) {
            std::visit([&](const auto& value) {
                using T = std::decay_t<decltype(value)>;
                if constexpr (std::is_same_v<T, Put>) {
                    rows.push_back({{"op", "put"}, {"entity", value.entity}});
                } else if constexpr (std::is_same_v<T, Remove>) {
                    rows.push_back({{"op", "remove"}, {"kind", value.kind}, {"id", value.id}});
                } else {
                    rows.push_back({{"op", "replace_asset"}, {"id", value.id},
                                    {"buffer_index", buffers.size()}});
                    buffers.push_back(detail::view(value.bytes));
                }
            }, edit);
        }
        const auto json = rows.dump();
        detail::check(lcb_apply(doc, detail::view(json), buffers.data(), buffers.size()));
    }

private:
    friend Document parse(const Input&, const Json&);
    friend Plan prepare(const Document&, const Document*, const Json&);
    friend WriteResult convert(const Input&, const Json&, const Document*, const Json&,
                               const std::optional<Output>&);

    Document(detail::DocumentHandle handle, Json metadata)
        : handle_(std::move(handle)), metadata_(std::move(metadata)) {}

    LcbDocument* native() const { return detail::require_open(handle_); }

    detail::DocumentHandle handle_;
    Json metadata_;
};

class Plan {
public:
    Plan(Plan&&) noexcept = default;
    Plan& operator=(Plan&&) noexcept = default;
    Plan(const Plan&) = delete;
    Plan& operator=(const Plan&) = delete;

    void close() noexcept {
        handle_.reset();
        metadata_ = nullptr;
    }

    std::string format() const {
        detail::require_open(handle_);
        return metadata_.at("format").get<std::string>();
    }

    Json counts() const {
        detail::require_open(handle_);
        return metadata_.at("counts");
    }

    Json diagnostics() const {
        detail::require_open(handle_);
        return metadata_.at("diagnostics");
    }

private:
    friend Plan prepare(const Document&, const Document*, const Json&);
    friend WriteResult write(const Plan&, const std::optional<Output>&);

    Plan(detail::PlanHandle handle, Json metadata)
        : handle_(std::move(handle)), metadata_(std::move(metadata)) {}

    detail::PlanHandle handle_;
    Json metadata_;
};

inline Json formats() {
    detail::check_abi();
    detail::NativeBytes result;
    detail::check(lcb_formats(&result.value));
    return result.json();
}

inline Json detect(const Input& input) {
    detail::check_abi();
    detail::NativeBytes result;
    detail::check(detail::with_input(input, [&](LcbBytes json, const LcbBytes* buffers,
                                                std::size_t count) {
        return lcb_detect(json, buffers, count, &result.value);
    }));
    return result.json();
}

inline Document parse(const Input& input, const Json& options = Json::object()) {
    detail::check_abi();
    const auto options_json = options.dump();
    LcbDocument* raw = nullptr;
    detail::NativeBytes metadata;
    const auto status = detail::with_input(input, [&](LcbBytes json, const LcbBytes* buffers,
                                                      std::size_t count) {
        return lcb_parse(json, buffers, count, detail::view(options_json), &raw, &metadata.value);
    });
    detail::DocumentHandle handle(raw);
    detail::check(status);
    return Document(std::move(handle), metadata.json());
}

inline Plan prepare(const Document& document, const Document* base, const Json& options) {
    const auto* doc = document.native();
    const auto* original = base ? base->native() : nullptr;
    const auto options_json = options.dump();
    LcbPlan* raw = nullptr;
    detail::NativeBytes metadata;
    const auto status = lcb_prepare(doc, original, detail::view(options_json), &raw, &metadata.value);
    detail::PlanHandle handle(raw);
    detail::check(status);
    return Plan(std::move(handle), metadata.json());
}

inline WriteResult write(const Plan& plan, const std::optional<Output>& output = std::nullopt) {
    const auto* native_plan = detail::require_open(plan.handle_);
    const auto output_json = detail::output_json(output);
    detail::NativeBytes bytes;
    detail::NativeBytes metadata;
    detail::check(lcb_write(native_plan, detail::view(output_json), &bytes.value, &metadata.value));
    return detail::write_result(bytes, metadata);
}

inline WriteResult convert(const Input& input, const Json& parse_options, const Document* base,
                           const Json& write_options,
                           const std::optional<Output>& output = std::nullopt) {
    detail::check_abi();
    const auto* original = base ? base->native() : nullptr;
    const auto parse_json = parse_options.dump();
    const auto write_json = write_options.dump();
    const auto output_json = detail::output_json(output);
    detail::NativeBytes bytes;
    detail::NativeBytes metadata;
    detail::check(detail::with_input(input, [&](LcbBytes json, const LcbBytes* buffers,
                                                std::size_t count) {
        return lcb_convert(json, buffers, count, detail::view(parse_json), original,
                           detail::view(write_json), detail::view(output_json),
                           &bytes.value, &metadata.value);
    }));
    return detail::write_result(bytes, metadata);
}

}  // namespace lcb

#endif
