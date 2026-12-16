using System.Collections.ObjectModel;
using System.Text.Json;

namespace LibChatBackups;

/// <summary>One independently editable record copied out of a document.</summary>
public sealed class Entity
{
    private Entity(string kind, string id, JsonElement data, bool clone)
    {
        Kind = kind;
        Id = id;
        Data = clone ? data.Clone() : data;
    }

    /// <summary>Create a record for a <c>put</c> edit.</summary>
    public Entity(string kind, string id, JsonElement data)
        : this(
            string.IsNullOrWhiteSpace(kind)
                ? throw new ArgumentException("An entity requires a non-empty kind.", nameof(kind))
                : kind,
            string.IsNullOrWhiteSpace(id)
                ? throw new ArgumentException("An entity requires a non-empty ID.", nameof(id))
                : id,
            data.ValueKind == JsonValueKind.Object
                ? data
                : throw new ArgumentException("An entity requires an object payload.", nameof(data)),
            clone: true)
    {
    }

    internal static Entity FromOwned(string kind, string id, JsonElement data)
        => new(kind, id, data, clone: false);

    /// <summary>Lowercase singular snake_case entity kind.</summary>
    public string Kind { get; }

    /// <summary>Source-scoped entity identifier.</summary>
    public string Id { get; }

    /// <summary>JSON object payload using the shared snake_case keys.</summary>
    public JsonElement Data { get; }
}

/// <summary>A structured diagnostic emitted while parsing, preparing or writing.</summary>
public sealed class Diagnostic
{
    internal Diagnostic(string code, string category, long count, string detail, string severity, string? path)
    {
        Code = code;
        Category = category;
        Count = count;
        Detail = detail;
        Severity = severity;
        Path = path;
    }

    public string Code { get; }

    public string Category { get; }

    public long Count { get; }

    public string Detail { get; }

    /// <summary>One of <c>info</c>, <c>loss</c> or <c>error</c>.</summary>
    public string Severity { get; }

    public string? Path { get; }
}

/// <summary>Result of format detection for one candidate format.</summary>
public sealed class Detection
{
    internal Detection(
        string id, bool matched, IReadOnlyList<string> evidence, string container,
        uint? formatVersion, uint? schemaVersion, bool requiresPassword, bool shared)
    {
        Id = id;
        Matched = matched;
        Evidence = evidence;
        Container = container;
        FormatVersion = formatVersion;
        SchemaVersion = schemaVersion;
        RequiresPassword = requiresPassword;
        Shared = shared;
    }

    public string Id { get; }

    public bool Matched { get; }

    public IReadOnlyList<string> Evidence { get; }

    public string Container { get; }

    public uint? FormatVersion { get; }

    public uint? SchemaVersion { get; }

    public bool RequiresPassword { get; }

    public bool Shared { get; }
}

/// <summary>Declared capabilities of a registered format.</summary>
public sealed class FormatCapabilities
{
    internal FormatCapabilities(
        bool read, bool write, IReadOnlyList<string> versions, IReadOnlyList<string> containers,
        IReadOnlyList<string> entities, IReadOnlyList<string> encryption, bool legacy)
    {
        Read = read;
        Write = write;
        Versions = versions;
        Containers = containers;
        Entities = entities;
        Encryption = encryption;
        Legacy = legacy;
    }

    public bool Read { get; }

    public bool Write { get; }

    public IReadOnlyList<string> Versions { get; }

    public IReadOnlyList<string> Containers { get; }

    public IReadOnlyList<string> Entities { get; }

    public IReadOnlyList<string> Encryption { get; }

    public bool Legacy { get; }
}

/// <summary>A registered format and its capabilities.</summary>
public sealed class FormatInfo
{
    internal FormatInfo(string id, FormatCapabilities capabilities)
    {
        Id = id;
        Capabilities = capabilities;
    }

    public string Id { get; }

    public FormatCapabilities Capabilities { get; }
}

/// <summary>Outcome of writing or converting a backup.</summary>
public sealed class WriteResult
{
    internal WriteResult(
        byte[]? bytes, string? path, IReadOnlyDictionary<string, long> counts, Diagnostic[] diagnostics)
    {
        Bytes = bytes;
        Path = path;
        Counts = counts;
        Diagnostics = diagnostics.Length == 0
            ? Array.Empty<Diagnostic>()
            : new ReadOnlyCollection<Diagnostic>(diagnostics);
    }

    /// <summary>Written backup bytes when the output was requested in memory.</summary>
    public byte[]? Bytes { get; }

    /// <summary>Published destination path when the output was written to a file.</summary>
    public string? Path { get; }

    public IReadOnlyDictionary<string, long> Counts { get; }

    public IReadOnlyList<Diagnostic> Diagnostics { get; }
}

internal static class ReadOnlyCollections
{
    internal static IReadOnlyList<T> List<T>(T[] items)
        => items.Length == 0 ? Array.Empty<T>() : new ReadOnlyCollection<T>(items);

    internal static IReadOnlyDictionary<string, long> Counts(Dictionary<string, long> counts)
        => new ReadOnlyDictionary<string, long>(counts);
}
