using System.Text.Json;
using System.Text.Json.Serialization;

namespace LibChatBackups;

/// <summary>Input passed to detection, parsing and conversion.</summary>
public sealed class Input
{
    private readonly string? _path;
    private readonly string? _name;
    private readonly byte[]? _bytes;
    private readonly (string Name, byte[] Bytes)[]? _files;

    private Input(string? path, string? name, byte[]? bytes, (string, byte[])[]? files)
    {
        _path = path;
        _name = name;
        _bytes = bytes;
        _files = files;
    }

    /// <summary>Read a file, ZIP archive or directory by path.</summary>
    public static Input FromPath(string path)
    {
        if (string.IsNullOrEmpty(path))
        {
            throw new ArgumentException("A path is required.", nameof(path));
        }

        return new Input(path, null, null, null);
    }

    /// <summary>Use one in-memory file; <paramref name="name"/> is its relative name.</summary>
    public static Input FromBytes(string name, byte[] bytes)
    {
        if (string.IsNullOrEmpty(name))
        {
            throw new ArgumentException("A file name is required.", nameof(name));
        }

        ArgumentNullException.ThrowIfNull(bytes);
        return new Input(null, name, bytes, null);
    }

    /// <summary>Use a set of relative-path files held in memory.</summary>
    public static Input FromFiles(IEnumerable<(string Name, byte[] Bytes)> files)
    {
        ArgumentNullException.ThrowIfNull(files);
        var list = new List<(string Name, byte[] Bytes)>();
        foreach (var file in files)
        {
            if (string.IsNullOrEmpty(file.Name))
            {
                throw new ArgumentException("Every input file requires a relative name.", nameof(files));
            }

            ArgumentNullException.ThrowIfNull(file.Bytes, nameof(files));
            list.Add(file);
        }

        if (list.Count == 0)
        {
            throw new ArgumentException("At least one input file is required.", nameof(files));
        }

        return new Input(null, null, null, list.ToArray());
    }

    /// <summary>Use a map of relative file names to in-memory contents.</summary>
    public static Input FromFiles(IReadOnlyDictionary<string, byte[]> files)
    {
        ArgumentNullException.ThrowIfNull(files);
        return FromFiles(files.Select(pair => (pair.Key, pair.Value)));
    }

    /// <summary>Build the input JSON and list the native buffers it references.</summary>
    internal byte[] Serialize(out byte[][] buffers)
    {
        if (_path is not null)
        {
            buffers = Array.Empty<byte[]>();
            return JsonSerializer.SerializeToUtf8Bytes(
                new PathInputWire { Path = _path }, JsonWire.Options);
        }

        if (_bytes is not null)
        {
            buffers = new[] { _bytes };
            return JsonSerializer.SerializeToUtf8Bytes(
                new BytesInputWire { Name = _name!, BufferIndex = 0 }, JsonWire.Options);
        }

        var files = _files!;
        buffers = new byte[files.Length][];
        var entries = new FileInputWire[files.Length];
        for (var i = 0; i < files.Length; i++)
        {
            buffers[i] = files[i].Bytes;
            entries[i] = new FileInputWire { Name = files[i].Name, BufferIndex = i };
        }

        return JsonSerializer.SerializeToUtf8Bytes(
            new FilesInputWire { Files = entries }, JsonWire.Options);
    }

    private sealed class PathInputWire
    {
        [JsonPropertyName("path")]
        public string Path { get; init; } = string.Empty;
    }

    private sealed class BytesInputWire
    {
        [JsonPropertyName("name")]
        public string Name { get; init; } = string.Empty;

        [JsonPropertyName("buffer_index")]
        public int BufferIndex { get; init; }
    }

    private sealed class FileInputWire
    {
        [JsonPropertyName("name")]
        public string Name { get; init; } = string.Empty;

        [JsonPropertyName("buffer_index")]
        public int BufferIndex { get; init; }
    }

    private sealed class FilesInputWire
    {
        [JsonPropertyName("files")]
        public FileInputWire[] Files { get; init; } = Array.Empty<FileInputWire>();
    }
}

/// <summary>Options for parsing an input.</summary>
public sealed class ParseOptions
{
    public ParseOptions()
    {
    }

    public ParseOptions(string? format = null, string? password = null)
    {
        Format = format;
        Password = password;
    }

    /// <summary>Explicit format ID that resolves detection ambiguity.</summary>
    public string? Format { get; set; }

    /// <summary>Password for an encrypted envelope.</summary>
    public string? Password { get; set; }

    internal byte[] Serialize()
        => JsonSerializer.SerializeToUtf8Bytes(
            new ParseOptionsWire { Format = Format, Password = Password }, JsonWire.Options);

    private sealed class ParseOptionsWire
    {
        [JsonPropertyName("format")]
        public string? Format { get; init; }

        [JsonPropertyName("password")]
        public string? Password { get; init; }
    }
}

/// <summary>Options for preparing, writing and converting to a target format.</summary>
public sealed class WriteOptions
{
    public WriteOptions(string format)
    {
        if (string.IsNullOrEmpty(format))
        {
            throw new ArgumentException("A target format is required.", nameof(format));
        }

        Format = format;
    }

    /// <summary>Target format ID.</summary>
    public string Format { get; set; }

    /// <summary>Write the historical layout when the target supports it.</summary>
    public bool Legacy { get; set; }

    /// <summary>Refuse to publish when a loss diagnostic is present (default true).</summary>
    public bool Strict { get; set; } = true;

    /// <summary>Remove structured credentials from the projected output.</summary>
    public bool ExcludeCredentials { get; set; }

    /// <summary>Allow writing plaintext from an encrypted source.</summary>
    public bool AllowPlaintext { get; set; }

    /// <summary>Password used to encrypt the output envelope.</summary>
    public string? Password { get; set; }

    /// <summary>Output encryption algorithm (<c>aes256gcm</c> or <c>chacha20poly1305</c>).</summary>
    public string? Encryption { get; set; }

    internal byte[] Serialize()
        => JsonSerializer.SerializeToUtf8Bytes(
            new WriteOptionsWire
            {
                Format = Format,
                Legacy = Legacy,
                Strict = Strict,
                ExcludeCredentials = ExcludeCredentials,
                AllowPlaintext = AllowPlaintext,
                Password = Password,
                Encryption = Encryption,
            },
            JsonWire.Options);

    private sealed class WriteOptionsWire
    {
        [JsonPropertyName("format")]
        public string Format { get; init; } = string.Empty;

        [JsonPropertyName("legacy")]
        public bool Legacy { get; init; }

        [JsonPropertyName("strict")]
        public bool Strict { get; init; }

        [JsonPropertyName("exclude_credentials")]
        public bool ExcludeCredentials { get; init; }

        [JsonPropertyName("allow_plaintext")]
        public bool AllowPlaintext { get; init; }

        [JsonPropertyName("password")]
        public string? Password { get; init; }

        [JsonPropertyName("encryption")]
        public string? Encryption { get; init; }
    }
}

/// <summary>Destination for <see cref="Backups.Write"/> and <see cref="Backups.Convert"/>.</summary>
public sealed class Output
{
    private Output(string? path, bool force)
    {
        Path = path;
        Force = force;
    }

    /// <summary>Destination file path, or null to return bytes in memory.</summary>
    public string? Path { get; }

    /// <summary>Whether an existing destination may be replaced.</summary>
    public bool Force { get; }

    /// <summary>Return the native backup bytes in memory.</summary>
    public static Output Bytes() => new(null, false);

    /// <summary>Publish the native backup atomically to <paramref name="path"/>.</summary>
    public static Output ToPath(string path, bool force = false)
    {
        if (string.IsNullOrEmpty(path))
        {
            throw new ArgumentException("An output path is required.", nameof(path));
        }

        return new Output(path, force);
    }

    internal byte[] Serialize()
    {
        if (Path is null)
        {
            // The wire form uses JSON null to request an in-memory result.
            return Utf8.Bytes("null");
        }

        return JsonSerializer.SerializeToUtf8Bytes(
            new OutputWire { Path = Path, Force = Force }, JsonWire.Options);
    }

    private sealed class OutputWire
    {
        [JsonPropertyName("path")]
        public string Path { get; init; } = string.Empty;

        [JsonPropertyName("force")]
        public bool Force { get; init; }
    }
}

/// <summary>One edit request applied atomically by <see cref="Backups.Apply"/>.</summary>
public sealed class Edit
{
    internal enum Operation
    {
        Put,
        Remove,
        ReplaceAsset,
    }

    private Edit(Operation op, Entity? entity, string? kind, string? id, byte[]? bytes)
    {
        Op = op;
        EntityPayload = entity;
        RecordKind = kind;
        RecordId = id;
        AssetBytes = bytes;
    }

    internal Operation Op { get; }

    internal Entity? EntityPayload { get; }

    internal string? RecordKind { get; }

    internal string? RecordId { get; }

    internal byte[]? AssetBytes { get; }

    /// <summary>Add or fully replace the entity selected by kind and ID.</summary>
    public static Edit Put(Entity entity)
    {
        ArgumentNullException.ThrowIfNull(entity);
        return new Edit(Operation.Put, entity, null, null, null);
    }

    public static Edit Put(string kind, string id, JsonElement data)
        => Put(new Entity(kind, id, data));

    /// <summary>Delete the entity selected by kind and ID.</summary>
    public static Edit Remove(string kind, string id)
    {
        if (string.IsNullOrWhiteSpace(kind))
        {
            throw new ArgumentException("An entity requires a non-empty kind.", nameof(kind));
        }

        if (string.IsNullOrWhiteSpace(id))
        {
            throw new ArgumentException("An entity requires a non-empty ID.", nameof(id));
        }

        return new Edit(Operation.Remove, null, kind, id, null);
    }

    /// <summary>Replace the bytes of an existing asset, recalculating size and SHA-256.</summary>
    public static Edit ReplaceAsset(string id, byte[] bytes)
    {
        if (string.IsNullOrWhiteSpace(id))
        {
            throw new ArgumentException("An asset requires a non-empty ID.", nameof(id));
        }

        ArgumentNullException.ThrowIfNull(bytes);
        return new Edit(Operation.ReplaceAsset, null, null, id, bytes);
    }
}
