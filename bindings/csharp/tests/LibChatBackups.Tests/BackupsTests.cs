using System.Text;
using System.Text.Json;
using System.Text.Json.Nodes;

namespace LibChatBackups.Tests;

public sealed class BackupsTests
{
    private static string FixtureDir
    {
        get
        {
            var path = Path.Combine(AppContext.BaseDirectory, "fixtures", "chatgpt-parts");
            Assert.True(Directory.Exists(path), $"Missing synthetic fixture directory: {path}");
            return path;
        }
    }

    private static WriteOptions KelivoOptions() => new("kelivo") { Strict = false };

    [Fact]
    public void Formats_ExposeAllBuiltInFormatsAndCapabilities()
    {
        var formats = Backups.Formats();
        var byId = formats.ToDictionary(format => format.Id, StringComparer.Ordinal);

        foreach (var id in new[]
        {
            "rikkahub", "kelivo", "cuplivo", "cherry-studio",
            "chatgpt", "deepseek", "xai", "claude",
        })
        {
            Assert.True(byId.ContainsKey(id), $"Missing format {id}");
        }

        foreach (var id in new[] { "rikkahub", "kelivo", "cuplivo", "cherry-studio" })
        {
            var capabilities = byId[id].Capabilities;
            Assert.True(capabilities.Read);
            Assert.True(capabilities.Write);
            Assert.NotEmpty(capabilities.Entities);
        }

        foreach (var id in new[] { "chatgpt", "deepseek", "xai", "claude" })
        {
            var capabilities = byId[id].Capabilities;
            Assert.True(capabilities.Read);
            Assert.False(capabilities.Write);
        }
    }

    [Fact]
    public void DetectAndParse_FixtureDirectory_ReturnsChatGptDocument()
    {
        var input = Input.FromPath(FixtureDir);

        var detections = Backups.Detect(input);
        var chatGpt = detections.Single(detection => detection.Id == "chatgpt");
        Assert.True(chatGpt.Matched);
        Assert.False(chatGpt.RequiresPassword);
        Assert.NotEmpty(chatGpt.Evidence);

        using var document = Backups.Parse(input);
        Assert.Equal("chatgpt", document.Format);
        Assert.NotNull(document.Diagnostics);

        var conversations = document.List("conversation", 0, 10);
        Assert.Equal(2, conversations.Count);
        Assert.Equal(
            new HashSet<string>(StringComparer.Ordinal) { "gpt-trail", "gpt-sky" },
            conversations.Select(entity => entity.Id).ToHashSet(StringComparer.Ordinal));
    }

    [Fact]
    public void Parse_FromBytesAndFileSet_MatchesDirectoryInput()
    {
        var singleBytes = File.ReadAllBytes(Path.Combine(FixtureDir, "conversations-001.json"));
        var single = Input.FromBytes("conversations.json", singleBytes);
        Assert.Contains(Backups.Detect(single), detection => detection.Id == "chatgpt" && detection.Matched);

        using var fromBytes = Backups.Parse(single);
        Assert.Equal("chatgpt", fromBytes.Format);
        Assert.Equal("gpt-sky", Assert.Single(fromBytes.List("conversation", 0, 10)).Id);

        var files = Directory.EnumerateFiles(FixtureDir)
            .OrderBy(path => path, StringComparer.Ordinal)
            .Select(path => (Path.GetFileName(path)!, File.ReadAllBytes(path)))
            .ToArray();
        var set = Input.FromFiles(files);
        using var fromSet = Backups.Parse(set);
        Assert.Equal("chatgpt", fromSet.Format);
        Assert.Equal("Two trails", fromSet.Get("conversation", "gpt-trail").Data.GetProperty("title").GetString());
        Assert.Equal(
            new[] { "file-BC2402", "file_ae1201" },
            fromSet.List("asset", 0, 10)
                .Select(entity => entity.Id)
                .OrderBy(id => id, StringComparer.Ordinal)
                .ToArray());
    }

    [Fact]
    public void ListAndGet_PaginateAndReportNotFound()
    {
        using var document = Backups.Parse(Input.FromPath(FixtureDir));

        var all = document.List("conversation", 0, 10);
        Assert.Equal(2, all.Count);

        var first = Assert.Single(document.List("conversation", 0, 1));
        Assert.Equal(all[0].Id, first.Id);
        var second = Assert.Single(document.List("conversation", 1, 1));
        Assert.Equal(all[1].Id, second.Id);
        Assert.Empty(document.List("conversation", 2, 10));
        Assert.Empty(document.List("conversation", 0, 0));
        var messages = document.List("message", 0, 3);
        Assert.Equal(3, messages.Count);
        Assert.All(messages, entity => Assert.Equal("message", entity.Kind));

        var trail = document.Get("conversation", "gpt-trail");
        Assert.Equal("conversation", trail.Kind);
        Assert.Equal("gpt-trail", trail.Id);
        Assert.Equal(JsonValueKind.Object, trail.Data.ValueKind);
        Assert.Equal("Two trails", trail.Data.GetProperty("title").GetString());

        var missing = Assert.Throws<BackupException>(() => document.Get("conversation", "absent"));
        Assert.Equal("entity.not_found", missing.Code);
        Assert.NotEmpty(missing.Message);
    }

    [Fact]
    public void ReadAsset_ChunksMatchFixtureBytes()
    {
        using var document = Backups.Parse(Input.FromPath(FixtureDir));
        var expected = File.ReadAllBytes(Path.Combine(FixtureDir, "file_ae1201.dat"));

        var whole = document.ReadAsset("file_ae1201", 0, expected.Length);
        Assert.Equal(expected, whole);

        // 64-bit offset parameter and a range in the middle of the asset.
        var chunk = document.ReadAsset("file_ae1201", 7L, 12);
        Assert.Equal(expected[7..19], chunk);

        // Offsets at or beyond EOF return an empty range.
        Assert.Empty(document.ReadAsset("file_ae1201", expected.Length, 4));
        Assert.Empty(document.ReadAsset("file_ae1201", 4096L, 8));

        var missing = Assert.Throws<BackupException>(() => document.ReadAsset("absent", 0, 1));
        Assert.Equal("entity.not_found", missing.Code);
    }

    [Fact]
    public void Apply_UpdatesRecordsReplacesAssetsAndRollsBackInvalidBatches()
    {
        using var document = Backups.Parse(Input.FromPath(FixtureDir));

        var conversation = document.Get("conversation", "gpt-trail");
        var node = JsonNode.Parse(conversation.Data.GetRawText())!.AsObject();
        node["title"] = "Edited trail";
        var editedData = JsonSerializer.SerializeToElement(node);

        document.Apply(new[]
        {
            Edit.Put(new Entity("conversation", "gpt-trail", editedData)),
        });
        Assert.Equal("Edited trail", document.Get("conversation", "gpt-trail").Data.GetProperty("title").GetString());

        var replacement = new byte[] { 0, 1, 2, 3, 4, 5, 6, 7, 8, 9 };
        document.Apply(new[]
        {
            Edit.ReplaceAsset("file_ae1201", replacement),
        });
        Assert.Equal(replacement, document.ReadAsset("file_ae1201", 0, 100));
        var asset = document.Get("asset", "file_ae1201");
        Assert.Equal(replacement.Length, asset.Data.GetProperty("size").GetInt64());
        Assert.Equal(64, asset.Data.GetProperty("sha256").GetString()!.Length);

        // A batch with an invalid removal must leave the document untouched.
        var before = document.Get("conversation", "gpt-trail").Data.GetRawText();
        var invalid = Assert.Throws<BackupException>(() => document.Apply(new[]
        {
            Edit.Remove("conversation", "gpt-trail"),
            Edit.Remove("conversation", "does-not-exist"),
        }));
        Assert.Equal("edit.invalid", invalid.Code);
        Assert.Equal(before, document.Get("conversation", "gpt-trail").Data.GetRawText());
    }

    [Fact]
    public void PrepareWriteToTemporaryFile_AndConvertToKelivoBytes()
    {
        var input = Input.FromPath(FixtureDir);
        using var document = Backups.Parse(input);
        var options = KelivoOptions();

        using var plan = Backups.Prepare(document, null, options);
        Assert.Equal("kelivo", plan.Format);
        Assert.True(plan.Counts.ContainsKey("conversation"));
        Assert.True(plan.Counts["conversation"] >= 2);
        Assert.NotNull(plan.Diagnostics);

        var directory = Path.Combine(Path.GetTempPath(), "lcb-csharp-" + Guid.NewGuid().ToString("N"));
        Directory.CreateDirectory(directory);
        try
        {
            var target = Path.Combine(directory, "output.zip");
            var result = Backups.Write(plan, Output.ToPath(target));

            Assert.True(File.Exists(target));
            var written = File.ReadAllBytes(target);
            Assert.True(written.Length > 4);
            Assert.Equal((byte)'P', written[0]);
            Assert.Equal((byte)'K', written[1]);
            Assert.Equal(Path.GetFullPath(target), Path.GetFullPath(result.Path!));
            Assert.Null(result.Bytes);
            Assert.NotEmpty(result.Counts);

            var converted = Backups.Convert(input, null, null, options, Output.Bytes());
            Assert.NotNull(converted.Bytes);
            Assert.True(converted.Bytes!.Length > 4);
            Assert.Equal((byte)'P', converted.Bytes[0]);
            Assert.Equal((byte)'K', converted.Bytes[1]);
            Assert.Null(converted.Path);
            Assert.NotEmpty(converted.Counts);
        }
        finally
        {
            Directory.Delete(directory, recursive: true);
        }
    }

    [Fact]
    public void PrepareAndConvert_AcceptAnExistingBaseDocument()
    {
        var input = Input.FromPath(FixtureDir);
        var options = KelivoOptions();

        var initial = Backups.Convert(input, null, null, options, Output.Bytes());
        Assert.NotNull(initial.Bytes);
        using var baseDocument = Backups.Parse(Input.FromBytes("base.zip", initial.Bytes!));
        Assert.Equal("kelivo", baseDocument.Format);

        using var document = Backups.Parse(input);
        using var plan = Backups.Prepare(document, baseDocument, options);
        Assert.Equal("kelivo", plan.Format);
        var merged = Backups.Write(plan, Output.Bytes());
        Assert.NotNull(merged.Bytes);
        Assert.True(merged.Bytes!.Length > 4);

        var converted = Backups.Convert(input, null, baseDocument, options, Output.Bytes());
        Assert.NotNull(converted.Bytes);
        Assert.True(converted.Bytes!.Length > 4);
    }

    [Fact]
    public void Errors_ExposeSharedCodeMessageAndDiagnostics()
    {
        var unknown = Input.FromBytes("notes.txt", Encoding.UTF8.GetBytes("plain text, not a backup"));
        var detectError = Assert.Throws<BackupException>(() => Backups.Detect(unknown));
        Assert.Equal("format.unknown", detectError.Code);
        Assert.NotEmpty(detectError.Message);
        Assert.NotNull(detectError.Diagnostics);

        var parseError = Assert.Throws<BackupException>(() => Backups.Parse(unknown));
        Assert.Equal("format.unknown", parseError.Code);

        var fixture = Input.FromPath(FixtureDir);
        var mismatch = Assert.Throws<BackupException>(
            () => Backups.Parse(fixture, new ParseOptions(format: "kelivo")));
        Assert.Equal("format.mismatch", mismatch.Code);

        var readOnly = Assert.Throws<BackupException>(
            () => Backups.Convert(fixture, null, null, new WriteOptions("chatgpt"), Output.Bytes()));
        Assert.Equal("format.read_only", readOnly.Code);
    }

    [Fact]
    public void DisposedHandles_AreIdempotentAndThrowHandleClosed()
    {
        var input = Input.FromPath(FixtureDir);

        var document = Backups.Parse(input);
        document.Dispose();
        document.Dispose();

        // Metadata copies remain readable after release.
        Assert.Equal("chatgpt", document.Format);
        Assert.NotNull(document.Diagnostics);

        Assert.Equal("handle.closed", Assert.Throws<BackupException>(
            () => document.List("conversation", 0, 10)).Code);
        Assert.Equal("handle.closed", Assert.Throws<BackupException>(
            () => document.Get("conversation", "gpt-trail")).Code);
        Assert.Equal("handle.closed", Assert.Throws<BackupException>(
            () => document.ReadAsset("file_ae1201", 0, 1)).Code);
        Assert.Equal("handle.closed", Assert.Throws<BackupException>(
            () => document.Apply(new[] { Edit.Remove("conversation", "gpt-trail") })).Code);
        Assert.Equal("handle.closed", Assert.Throws<BackupException>(
            () => Backups.Prepare(document, null, KelivoOptions())).Code);

        var live = Backups.Parse(input);
        var plan = Backups.Prepare(live, null, KelivoOptions());
        plan.Dispose();
        plan.Dispose();
        live.Dispose();

        Assert.Equal("kelivo", plan.Format);
        Assert.NotNull(plan.Counts);
        Assert.Equal("handle.closed", Assert.Throws<BackupException>(
            () => Backups.Write(plan, Output.Bytes())).Code);

        using var another = Backups.Parse(input);
        using var baseDocument = Backups.Parse(input);
        baseDocument.Dispose();
        Assert.Equal("handle.closed", Assert.Throws<BackupException>(
            () => Backups.Prepare(another, baseDocument, KelivoOptions())).Code);
    }
}
