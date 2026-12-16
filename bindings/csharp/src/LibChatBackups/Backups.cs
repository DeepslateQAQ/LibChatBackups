using System.Text.Json;
using System.Text.Json.Serialization;

namespace LibChatBackups;

/// <summary>
/// Static entry points over the shared native codec core. Methods mirror the
/// C ABI operations in PascalCase and return managed value copies.
/// </summary>
public static class Backups
{
    /// <summary>Return every built-in format and its declared capabilities.</summary>
    public static IReadOnlyList<FormatInfo> Formats()
    {
        NativeMethods.EnsureInitialized();
        var status = NativeMethods.lcb_formats(out var outJson);
        ThrowIfFailed(status);
        var json = NativeMethods.TakeOwnedJson(outJson);
        using var document = JsonWire.Parse(json);
        var root = document.RootElement;
        if (root.ValueKind != JsonValueKind.Array)
        {
            throw JsonWire.InvalidPayload();
        }

        var formats = new FormatInfo[root.GetArrayLength()];
        var index = 0;
        foreach (var item in root.EnumerateArray())
        {
            formats[index++] = JsonWire.ParseFormat(item);
        }

        return ReadOnlyCollections.List(formats);
    }

    /// <summary>Detect the formats matching an input.</summary>
    public static IReadOnlyList<Detection> Detect(Input input)
    {
        ArgumentNullException.ThrowIfNull(input);
        NativeMethods.EnsureInitialized();
        var inputJson = input.Serialize(out var buffers);
        int status;
        LcbBytes outJson = default;
        using (var inputArg = new PinnedBytes(inputJson))
        using (var nativeBuffers = new NativeBuffers(buffers))
        {
            status = NativeMethods.lcb_detect(
                inputArg.Value, nativeBuffers.Descriptors, nativeBuffers.Count, out outJson);
        }

        ThrowIfFailed(status);
        var json = NativeMethods.TakeOwnedJson(outJson);
        using var document = JsonWire.Parse(json);
        var root = document.RootElement;
        if (root.ValueKind != JsonValueKind.Array)
        {
            throw JsonWire.InvalidPayload();
        }

        var detections = new Detection[root.GetArrayLength()];
        var index = 0;
        foreach (var item in root.EnumerateArray())
        {
            detections[index++] = JsonWire.ParseDetection(item);
        }

        return ReadOnlyCollections.List(detections);
    }

    /// <summary>Parse an input into an editable document.</summary>
    public static Document Parse(Input input, ParseOptions? options = null)
    {
        ArgumentNullException.ThrowIfNull(input);
        NativeMethods.EnsureInitialized();
        var inputJson = input.Serialize(out var buffers);
        var optionsJson = (options ?? new ParseOptions()).Serialize();
        int status;
        var documentPtr = IntPtr.Zero;
        LcbBytes outJson = default;
        using (var inputArg = new PinnedBytes(inputJson))
        using (var optionsArg = new PinnedBytes(optionsJson))
        using (var nativeBuffers = new NativeBuffers(buffers))
        {
            status = NativeMethods.lcb_parse(
                inputArg.Value, nativeBuffers.Descriptors, nativeBuffers.Count, optionsArg.Value,
                out documentPtr, out outJson);
        }

        ThrowIfFailed(status);
        try
        {
            var metadata = NativeMethods.TakeOwnedJson(outJson);
            using var parsed = JsonWire.Parse(metadata);
            var format = JsonWire.RequiredString(parsed.RootElement, "format");
            var diagnostics = JsonWire.Diagnostics(parsed.RootElement, "diagnostics");
            return new Document(new DocumentHandle(documentPtr), format, diagnostics);
        }
        catch
        {
            if (documentPtr != IntPtr.Zero)
            {
                NativeMethods.lcb_document_free(documentPtr);
            }

            throw;
        }
    }

    /// <summary>Freeze a write preview for a target format, optionally merging into a base backup.</summary>
    public static Plan Prepare(Document document, Document? baseDocument, WriteOptions options)
    {
        ArgumentNullException.ThrowIfNull(document);
        ArgumentNullException.ThrowIfNull(options);
        NativeMethods.EnsureInitialized();
        var documentHandle = document.OpenHandle();
        var baseHandle = baseDocument?.OpenHandle();
        var optionsJson = options.Serialize();
        var documentAdded = false;
        var baseAdded = false;
        int status;
        var planPtr = IntPtr.Zero;
        LcbBytes outJson = default;
        documentHandle.DangerousAddRef(ref documentAdded);
        try
        {
            if (baseHandle is not null)
            {
                baseHandle.DangerousAddRef(ref baseAdded);
            }

            using var optionsArg = new PinnedBytes(optionsJson);
            status = NativeMethods.lcb_prepare(
                documentHandle.DangerousGetHandle(),
                baseHandle is null ? IntPtr.Zero : baseHandle.DangerousGetHandle(),
                optionsArg.Value, out planPtr, out outJson);
        }
        finally
        {
            if (baseAdded)
            {
                baseHandle!.DangerousRelease();
            }

            if (documentAdded)
            {
                documentHandle.DangerousRelease();
            }
        }

        ThrowIfFailed(status);
        try
        {
            var metadata = NativeMethods.TakeOwnedJson(outJson);
            using var parsed = JsonWire.Parse(metadata);
            var format = JsonWire.RequiredString(parsed.RootElement, "format");
            var counts = JsonWire.Counts(parsed.RootElement, "counts");
            var diagnostics = JsonWire.Diagnostics(parsed.RootElement, "diagnostics");
            return new Plan(new PlanHandle(planPtr), format, counts, diagnostics);
        }
        catch
        {
            if (planPtr != IntPtr.Zero)
            {
                NativeMethods.lcb_plan_free(planPtr);
            }

            throw;
        }
    }

    /// <summary>Write a prepared plan to memory or to a destination path.</summary>
    public static WriteResult Write(Plan plan, Output? output = null)
    {
        ArgumentNullException.ThrowIfNull(plan);
        NativeMethods.EnsureInitialized();
        var handle = plan.OpenHandle();
        var outputJson = (output ?? Output.Bytes()).Serialize();
        var added = false;
        int status;
        LcbBytes outBytes = default;
        LcbBytes outJson = default;
        handle.DangerousAddRef(ref added);
        try
        {
            using var outputArg = new PinnedBytes(outputJson);
            status = NativeMethods.lcb_write(
                handle.DangerousGetHandle(), outputArg.Value, out outBytes, out outJson);
        }
        finally
        {
            if (added)
            {
                handle.DangerousRelease();
            }
        }

        ThrowIfFailed(status);
        var bytes = NativeMethods.TakeOwnedBytes(outBytes);
        var metadata = NativeMethods.TakeOwnedJson(outJson);
        return BuildWriteResult(bytes, metadata);
    }

    /// <summary>Parse, prepare and write in one call.</summary>
    public static WriteResult Convert(
        Input input, ParseOptions? parseOptions, Document? baseDocument,
        WriteOptions writeOptions, Output? output = null)
    {
        ArgumentNullException.ThrowIfNull(input);
        ArgumentNullException.ThrowIfNull(writeOptions);
        NativeMethods.EnsureInitialized();
        var inputJson = input.Serialize(out var buffers);
        var parseJson = (parseOptions ?? new ParseOptions()).Serialize();
        var writeJson = writeOptions.Serialize();
        var outputJson = (output ?? Output.Bytes()).Serialize();
        var baseHandle = baseDocument?.OpenHandle();
        var baseAdded = false;
        int status;
        LcbBytes outBytes = default;
        LcbBytes outJson = default;
        try
        {
            if (baseHandle is not null)
            {
                baseHandle.DangerousAddRef(ref baseAdded);
            }

            using var inputArg = new PinnedBytes(inputJson);
            using var parseArg = new PinnedBytes(parseJson);
            using var writeArg = new PinnedBytes(writeJson);
            using var outputArg = new PinnedBytes(outputJson);
            using var nativeBuffers = new NativeBuffers(buffers);
            status = NativeMethods.lcb_convert(
                inputArg.Value, nativeBuffers.Descriptors, nativeBuffers.Count, parseArg.Value,
                baseHandle is null ? IntPtr.Zero : baseHandle.DangerousGetHandle(),
                writeArg.Value, outputArg.Value, out outBytes, out outJson);
        }
        finally
        {
            if (baseAdded)
            {
                baseHandle!.DangerousRelease();
            }
        }

        ThrowIfFailed(status);
        var bytes = NativeMethods.TakeOwnedBytes(outBytes);
        var metadata = NativeMethods.TakeOwnedJson(outJson);
        return BuildWriteResult(bytes, metadata);
    }

    /// <summary>Return a source-ordered page of entities of one kind.</summary>
    public static IReadOnlyList<Entity> List(Document document, string kind, long offset, long limit)
    {
        ArgumentNullException.ThrowIfNull(document);
        ArgumentNullException.ThrowIfNull(kind);
        if (offset < 0)
        {
            throw new ArgumentOutOfRangeException(nameof(offset));
        }

        if (limit < 0)
        {
            throw new ArgumentOutOfRangeException(nameof(limit));
        }

        if ((ulong)offset > (ulong)nuint.MaxValue)
        {
            throw new ArgumentOutOfRangeException(nameof(offset));
        }

        if ((ulong)limit > (ulong)nuint.MaxValue)
        {
            throw new ArgumentOutOfRangeException(nameof(limit));
        }

        NativeMethods.EnsureInitialized();
        var handle = document.OpenHandle();
        var kindJson = Utf8.JsonString(kind);
        var added = false;
        int status;
        LcbBytes outJson = default;
        handle.DangerousAddRef(ref added);
        try
        {
            using var kindArg = new PinnedBytes(kindJson);
            status = NativeMethods.lcb_list(
                handle.DangerousGetHandle(), kindArg.Value, (nuint)offset, (nuint)limit, out outJson);
        }
        finally
        {
            if (added)
            {
                handle.DangerousRelease();
            }
        }

        ThrowIfFailed(status);
        var json = NativeMethods.TakeOwnedJson(outJson);
        using var parsed = JsonWire.Parse(json);
        var root = parsed.RootElement;
        if (root.ValueKind != JsonValueKind.Array)
        {
            throw JsonWire.InvalidPayload();
        }

        var entities = new Entity[root.GetArrayLength()];
        var index = 0;
        foreach (var item in root.EnumerateArray())
        {
            entities[index++] = JsonWire.ParseEntity(item);
        }

        return ReadOnlyCollections.List(entities);
    }

    /// <summary>Return one entity by kind and ID.</summary>
    public static Entity Get(Document document, string kind, string id)
    {
        ArgumentNullException.ThrowIfNull(document);
        ArgumentNullException.ThrowIfNull(kind);
        ArgumentNullException.ThrowIfNull(id);
        NativeMethods.EnsureInitialized();
        var handle = document.OpenHandle();
        var kindJson = Utf8.JsonString(kind);
        var idJson = Utf8.JsonString(id);
        var added = false;
        int status;
        LcbBytes outJson = default;
        handle.DangerousAddRef(ref added);
        try
        {
            using var kindArg = new PinnedBytes(kindJson);
            using var idArg = new PinnedBytes(idJson);
            status = NativeMethods.lcb_get(
                handle.DangerousGetHandle(), kindArg.Value, idArg.Value, out outJson);
        }
        finally
        {
            if (added)
            {
                handle.DangerousRelease();
            }
        }

        ThrowIfFailed(status);
        var json = NativeMethods.TakeOwnedJson(outJson);
        using var parsed = JsonWire.Parse(json);
        return JsonWire.ParseEntity(parsed.RootElement);
    }

    /// <summary>Read a byte range from the content of one asset.</summary>
    public static byte[] ReadAsset(Document document, string id, long offset, int length)
    {
        ArgumentNullException.ThrowIfNull(document);
        ArgumentNullException.ThrowIfNull(id);
        if (offset < 0)
        {
            throw new ArgumentOutOfRangeException(nameof(offset));
        }

        if (length < 0)
        {
            throw new ArgumentOutOfRangeException(nameof(length));
        }

        NativeMethods.EnsureInitialized();
        var handle = document.OpenHandle();
        var idJson = Utf8.JsonString(id);
        var added = false;
        int status;
        LcbBytes outBytes = default;
        handle.DangerousAddRef(ref added);
        try
        {
            using var idArg = new PinnedBytes(idJson);
            status = NativeMethods.lcb_read_asset(
                handle.DangerousGetHandle(), idArg.Value, (ulong)offset, (nuint)length, out outBytes);
        }
        finally
        {
            if (added)
            {
                handle.DangerousRelease();
            }
        }

        ThrowIfFailed(status);
        return NativeMethods.TakeOwnedBytes(outBytes);
    }

    /// <summary>Apply edits atomically; an invalid batch rolls back completely.</summary>
    public static void Apply(Document document, IReadOnlyList<Edit> edits)
    {
        ArgumentNullException.ThrowIfNull(document);
        ArgumentNullException.ThrowIfNull(edits);
        NativeMethods.EnsureInitialized();
        var handle = document.OpenHandle();
        var buffers = new List<byte[]>();
        var wireEdits = new EditWire[edits.Count];
        for (var i = 0; i < edits.Count; i++)
        {
            var edit = edits[i]
                ?? throw new ArgumentException("Edits cannot contain null entries.", nameof(edits));
            switch (edit.Op)
            {
                case Edit.Operation.Put:
                {
                    var entity = edit.EntityPayload!;
                    wireEdits[i] = new EditWire
                    {
                        Op = "put",
                        Entity = new EntityWire
                        {
                            Kind = entity.Kind,
                            Id = entity.Id,
                            Data = entity.Data,
                        },
                    };
                    break;
                }

                case Edit.Operation.Remove:
                    wireEdits[i] = new EditWire
                    {
                        Op = "remove",
                        Kind = edit.RecordKind,
                        Id = edit.RecordId,
                    };
                    break;

                case Edit.Operation.ReplaceAsset:
                    wireEdits[i] = new EditWire
                    {
                        Op = "replace_asset",
                        Id = edit.RecordId,
                        BufferIndex = buffers.Count,
                    };
                    buffers.Add(edit.AssetBytes!);
                    break;

                default:
                    throw new InvalidOperationException("Unknown edit operation.");
            }
        }

        var editsJson = JsonSerializer.SerializeToUtf8Bytes(wireEdits, JsonWire.Options);
        var added = false;
        int status;
        handle.DangerousAddRef(ref added);
        try
        {
            using var editsArg = new PinnedBytes(editsJson);
            using var nativeBuffers = new NativeBuffers(buffers.ToArray());
            status = NativeMethods.lcb_apply(
                handle.DangerousGetHandle(), editsArg.Value,
                nativeBuffers.Descriptors, nativeBuffers.Count);
        }
        finally
        {
            if (added)
            {
                handle.DangerousRelease();
            }
        }

        ThrowIfFailed(status);
    }

    private static WriteResult BuildWriteResult(byte[] bytes, string metadata)
    {
        using var parsed = JsonWire.Parse(metadata);
        var root = parsed.RootElement;
        if (root.ValueKind != JsonValueKind.Object)
        {
            throw JsonWire.InvalidPayload();
        }

        var path = JsonWire.OptionalString(root, "path");
        var counts = JsonWire.Counts(root, "counts");
        var diagnostics = JsonWire.Diagnostics(root, "diagnostics");
        return new WriteResult(bytes.Length == 0 ? null : bytes, path, counts, diagnostics);
    }

    private static void ThrowIfFailed(int status)
    {
        if (status == NativeMethods.StatusOk)
        {
            return;
        }

        // Copy the thread-local error JSON before any further native call.
        var errorJson = NativeMethods.TakeLastError();
        throw BackupException.FromWire(errorJson);
    }

    private sealed class EditWire
    {
        [JsonPropertyName("op")]
        public string Op { get; init; } = string.Empty;

        [JsonPropertyName("entity")]
        public EntityWire? Entity { get; init; }

        [JsonPropertyName("kind")]
        public string? Kind { get; init; }

        [JsonPropertyName("id")]
        public string? Id { get; init; }

        [JsonPropertyName("buffer_index")]
        public int? BufferIndex { get; init; }
    }

    private sealed class EntityWire
    {
        [JsonPropertyName("kind")]
        public string Kind { get; init; } = string.Empty;

        [JsonPropertyName("id")]
        public string Id { get; init; } = string.Empty;

        [JsonPropertyName("data")]
        public JsonElement Data { get; init; }
    }
}
