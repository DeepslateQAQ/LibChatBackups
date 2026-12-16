using System.Text.Json;
using System.Text.Json.Serialization;

namespace LibChatBackups;

/// <summary>Decoding of the snake_case JSON payloads returned by the C ABI.</summary>
internal static class JsonWire
{
    internal static readonly JsonSerializerOptions Options = new()
    {
        DefaultIgnoreCondition = JsonIgnoreCondition.WhenWritingNull,
    };

    internal static InvalidOperationException InvalidPayload()
        => new("The native library returned an unexpected payload.");

    internal static JsonDocument Parse(string json)
    {
        try
        {
            return JsonDocument.Parse(json);
        }
        catch (JsonException)
        {
            throw InvalidPayload();
        }
    }

    internal static string RequiredString(JsonElement obj, string name)
    {
        if (obj.ValueKind == JsonValueKind.Object
            && obj.TryGetProperty(name, out var value)
            && value.ValueKind == JsonValueKind.String)
        {
            return value.GetString()!;
        }

        throw InvalidPayload();
    }

    internal static string? OptionalString(JsonElement obj, string name)
    {
        if (obj.ValueKind == JsonValueKind.Object
            && obj.TryGetProperty(name, out var value)
            && value.ValueKind == JsonValueKind.String)
        {
            return value.GetString();
        }

        return null;
    }

    internal static bool Boolean(JsonElement obj, string name)
    {
        if (obj.ValueKind == JsonValueKind.Object
            && obj.TryGetProperty(name, out var value))
        {
            if (value.ValueKind == JsonValueKind.True)
            {
                return true;
            }

            if (value.ValueKind == JsonValueKind.False)
            {
                return false;
            }
        }

        throw InvalidPayload();
    }

    internal static long Int64(JsonElement obj, string name)
    {
        if (obj.ValueKind == JsonValueKind.Object
            && obj.TryGetProperty(name, out var value)
            && value.ValueKind == JsonValueKind.Number
            && value.TryGetInt64(out var number))
        {
            return number;
        }

        throw InvalidPayload();
    }

    internal static uint? OptionalUInt32(JsonElement obj, string name)
    {
        if (obj.ValueKind == JsonValueKind.Object
            && obj.TryGetProperty(name, out var value)
            && value.ValueKind == JsonValueKind.Number
            && value.TryGetUInt32(out var number))
        {
            return number;
        }

        return null;
    }

    internal static string[] StringArray(JsonElement obj, string name)
    {
        if (obj.ValueKind != JsonValueKind.Object
            || !obj.TryGetProperty(name, out var value)
            || value.ValueKind != JsonValueKind.Array)
        {
            throw InvalidPayload();
        }

        var result = new string[value.GetArrayLength()];
        var index = 0;
        foreach (var item in value.EnumerateArray())
        {
            if (item.ValueKind != JsonValueKind.String)
            {
                throw InvalidPayload();
            }

            result[index++] = item.GetString()!;
        }

        return result;
    }

    internal static Diagnostic[] Diagnostics(JsonElement obj, string name)
    {
        if (obj.ValueKind != JsonValueKind.Object
            || !obj.TryGetProperty(name, out var value)
            || value.ValueKind != JsonValueKind.Array)
        {
            throw InvalidPayload();
        }

        var result = new Diagnostic[value.GetArrayLength()];
        var index = 0;
        foreach (var item in value.EnumerateArray())
        {
            if (item.ValueKind != JsonValueKind.Object)
            {
                throw InvalidPayload();
            }

            result[index++] = new Diagnostic(
                RequiredString(item, "code"),
                RequiredString(item, "category"),
                Int64(item, "count"),
                RequiredString(item, "detail"),
                RequiredString(item, "severity"),
                OptionalString(item, "path"));
        }

        return result;
    }

    internal static IReadOnlyDictionary<string, long> Counts(JsonElement obj, string name)
    {
        if (obj.ValueKind != JsonValueKind.Object
            || !obj.TryGetProperty(name, out var value)
            || value.ValueKind != JsonValueKind.Object)
        {
            throw InvalidPayload();
        }

        var counts = new Dictionary<string, long>(StringComparer.Ordinal);
        foreach (var property in value.EnumerateObject())
        {
            if (property.Value.ValueKind != JsonValueKind.Number
                || !property.Value.TryGetInt64(out var count))
            {
                throw InvalidPayload();
            }

            counts[property.Name] = count;
        }

        return ReadOnlyCollections.Counts(counts);
    }

    internal static Entity ParseEntity(JsonElement element)
    {
        if (element.ValueKind != JsonValueKind.Object
            || !element.TryGetProperty("data", out var data)
            || data.ValueKind != JsonValueKind.Object)
        {
            throw InvalidPayload();
        }

        return Entity.FromOwned(RequiredString(element, "kind"), RequiredString(element, "id"), data.Clone());
    }

    internal static Detection ParseDetection(JsonElement element)
    {
        if (element.ValueKind != JsonValueKind.Object)
        {
            throw InvalidPayload();
        }

        return new Detection(
            RequiredString(element, "id"),
            Boolean(element, "matched"),
            ReadOnlyCollections.List(StringArray(element, "evidence")),
            RequiredString(element, "container"),
            OptionalUInt32(element, "format_version"),
            OptionalUInt32(element, "schema_version"),
            Boolean(element, "requires_password"),
            Boolean(element, "shared"));
    }

    internal static FormatInfo ParseFormat(JsonElement element)
    {
        if (element.ValueKind != JsonValueKind.Object
            || !element.TryGetProperty("capabilities", out var capabilities)
            || capabilities.ValueKind != JsonValueKind.Object)
        {
            throw InvalidPayload();
        }

        var parsed = new FormatCapabilities(
            Boolean(capabilities, "read"),
            Boolean(capabilities, "write"),
            ReadOnlyCollections.List(StringArray(capabilities, "versions")),
            ReadOnlyCollections.List(StringArray(capabilities, "containers")),
            ReadOnlyCollections.List(StringArray(capabilities, "entities")),
            ReadOnlyCollections.List(StringArray(capabilities, "encryption")),
            Boolean(capabilities, "legacy"));
        return new FormatInfo(RequiredString(element, "id"), parsed);
    }
}
